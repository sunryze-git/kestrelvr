//! Pairing, authentication and encryption (protocol.md section 9).

mod common;

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag};
use common::{
    Keys, TIMEOUT, bitstream, client_config, loopback, metadata, server_config, settings,
    start_session, wait_for,
};
use hkdf::Hkdf;
use kestrel_proto::ViewSize;
use kestrel_proto::clock::ClockSync;
use kestrel_proto::control::{
    self, AuthMessage, Close, CloseReason, ControlMessage, Hello, PairFinish, PairStart,
    ProtocolVersion, Received, Sealed, SessionRequest,
};
use kestrel_proto::datagram::{Header, PacketHeader, StreamId};
use kestrel_proto::input::{Haptics, HeadPose, InputRecord};
use kestrel_proto::{Hand, Pose, PoseFlags, Velocity};
use kestrel_transport::{
    Client, ClientEvent, CloseCause, Error, Eye, Pair, PairingCode, PairingError, PairingRequest,
    PublicKey, Server, ServerEvent,
};
use sha2::{Digest, Sha256};

fn pairing_code(events: &Receiver<ClientEvent>) -> PairingCode {
    wait_for(events, "the pairing code", |event| match event {
        ClientEvent::PairingCode(code) => Some(code),
        _ => None,
    })
}

fn closed(events: &Receiver<ClientEvent>) -> CloseCause {
    wait_for(events, "the end of the session", |event| match event {
        ClientEvent::Closed(cause) => Some(cause),
        _ => None,
    })
}

fn next_request(requests: &Receiver<PairingRequest>) -> PairingRequest {
    requests
        .recv_timeout(TIMEOUT)
        .expect("the headset asks to pair")
}

/// A code that differs from `code` in its last digit.
fn other_code(code: &PairingCode) -> PairingCode {
    let mut digits = code.to_string().replace(' ', "");
    let last = digits.pop().expect("six digits");
    digits.push(if last == '0' { '1' } else { '0' });
    digits.parse().expect("six digits")
}

#[test]
fn pairing_with_the_right_code_stores_both_keys_and_streams() {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let requests = server.accept_pairing();
    let mut config = client_config(server.local_addr(), &keys);
    config.pair = Pair::Always;
    let (client, receivers) = Client::connect(config).expect("client starts");

    let code = pairing_code(&receivers.events);
    let request = next_request(&requests);
    assert_eq!(request.device_name(), Some("test headset"));
    request.enter_code(code).expect("pairing succeeds");
    wait_for(&receivers.events, "the paired event", |event| {
        matches!(event, ClientEvent::Paired { server_name } if server_name.as_deref() == Some("test server"))
            .then_some(())
    });

    let headsets = keys.server.headsets().expect("headsets readable");
    assert_eq!(headsets.len(), 1);
    assert_eq!(headsets[0].public_key, keys.client.public_key());
    assert_eq!(headsets[0].name.as_deref(), Some("test headset"));
    assert_eq!(
        keys.client
            .server_key(&server.local_addr().to_string())
            .expect("servers readable"),
        Some(keys.server.public_key())
    );

    let session = start_session(&server, (client, receivers));
    let sent = bitstream(50_000, 3);
    let frame = session.round_trip(Eye::Left, &metadata(5, true), &sent);
    assert_eq!(frame.bitstream(), sent.as_slice());
    drop(session);

    // The next connection authenticates with the stored keys.
    let client = Client::connect(client_config(server.local_addr(), &keys)).expect("client starts");
    let session = start_session(&server, client);
    assert!(
        requests.try_recv().is_err(),
        "a paired headset does not pair again"
    );
    session.round_trip(Eye::Right, &metadata(6, true), &sent);
}

#[test]
fn a_key_found_by_fingerprint_authenticates_at_a_new_address() {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    keys.server
        .add_headset(keys.client.public_key(), None)
        .expect("headset stored");
    keys.client
        .add_server("192.0.2.1:9770", None, keys.server.public_key())
        .expect("server stored");

    let mut config = client_config(server.local_addr(), &keys);
    assert!(matches!(
        Client::connect(config.clone()),
        Err(Error::NotPaired { .. })
    ));
    config.server_key = keys
        .client
        .servers()
        .expect("servers readable")
        .into_iter()
        .map(|server| server.public_key)
        .find(|key| key.fingerprint() == keys.server.public_key().fingerprint());
    let session = start_session(&server, Client::connect(config).expect("client starts"));
    session.round_trip(Eye::Left, &metadata(1, true), &bitstream(1000, 1));
}

#[test]
fn a_paired_server_at_a_new_address_does_not_pair_again() {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let requests = server.accept_pairing();
    let address = server.local_addr();
    keys.server
        .add_headset(keys.client.public_key(), None)
        .expect("headset stored");
    // Two PCs of that name, the wrong one stored last and so tried first.
    for (port, key) in [
        (1, keys.server.public_key()),
        (2, Keys::unpaired().server.public_key()),
    ] {
        keys.client
            .add_server(&format!("192.0.2.1:{port}"), Some("test server"), key)
            .expect("server stored");
    }

    let mut config = client_config(address, &keys);
    config.pair = Pair::IfUnknown;
    let session = start_session(&server, Client::connect(config).expect("client starts"));
    session.round_trip(Eye::Left, &metadata(1, true), &bitstream(1000, 1));
    assert!(requests.try_recv().is_err(), "no code was needed");
    drop(session);

    // It is known at the new address from now on.
    let session = start_session(
        &server,
        Client::connect(client_config(address, &keys)).expect("client starts"),
    );
    session.round_trip(Eye::Left, &metadata(2, true), &bitstream(1000, 2));
}

#[test]
fn a_server_without_a_stored_key_pairs() {
    // `stored` keys carry this server's name or address, but it holds none
    // of them, or it does not know the headset.
    let impostor = Keys::unpaired().server.public_key();
    for (what, own_key) in [("another PC's key", false), ("a forgotten headset", true)] {
        let keys = Keys::unpaired();
        let server = Server::bind(server_config(&keys)).expect("server binds");
        let requests = server.accept_pairing();
        let address = server.local_addr();
        let key = if own_key {
            keys.server.public_key()
        } else {
            impostor
        };
        keys.client
            .add_server(&address.to_string(), Some("test server"), key)
            .expect("server stored");

        let mut config = client_config(address, &keys);
        config.pair = Pair::IfUnknown;
        let (client, receivers) = Client::connect(config).expect("client starts");
        let code = pairing_code(&receivers.events);
        next_request(&requests).enter_code(code).expect(what);
        let _session = start_session(&server, (client, receivers));
        assert_eq!(
            keys.client.server_key(&address.to_string()).expect(what),
            Some(keys.server.public_key())
        );
    }
}

#[test]
fn a_wrong_code_fails_on_both_sides_and_is_used_up() {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let requests = server.accept_pairing();
    let mut config = client_config(server.local_addr(), &keys);
    config.pair = Pair::Always;
    let (_client, receivers) = Client::connect(config).expect("client starts");

    let code = pairing_code(&receivers.events);
    let error = next_request(&requests)
        .enter_code(other_code(&code))
        .expect_err("the code does not match");
    assert!(matches!(error, PairingError::WrongCode), "{error:?}");
    assert_eq!(
        closed(&receivers.events),
        CloseCause::PairingFailed("the code did not match".into())
    );
    assert_eq!(keys.server.headsets().expect("readable"), []);
    assert_eq!(keys.client.servers().expect("readable"), []);
    // The client does not retry on its own, so no new request arrives.
    assert!(matches!(
        requests.recv_timeout(Duration::from_secs(1)),
        Err(RecvTimeoutError::Timeout)
    ));
}

#[test]
fn pairing_needs_the_pc_to_allow_it() {
    let keys = Keys::unpaired();
    let mut config = server_config(&keys);
    config.pairing_off_detail = "Pairing is off on this PC.".into();
    let server = Server::bind(config).expect("server binds");
    let mut client = client_config(server.local_addr(), &keys);
    client.pair = Pair::Always;
    let (_client, receivers) = Client::connect(client).expect("client starts");
    assert_eq!(
        closed(&receivers.events),
        CloseCause::Peer {
            reason: CloseReason::PAIRING_FAILED,
            detail: Some("Pairing is off on this PC.".into()),
        }
    );

    // Dropping the receiver turns pairing off again.
    drop(server.accept_pairing());
    let mut client = client_config(server.local_addr(), &keys);
    client.pair = Pair::Always;
    let (_client, receivers) = Client::connect(client).expect("client starts");
    assert!(matches!(
        closed(&receivers.events),
        CloseCause::Peer {
            reason: CloseReason::PAIRING_FAILED,
            ..
        }
    ));
}

#[test]
fn unpaired_or_impostor_clients_are_rejected() {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let address = server.local_addr();
    assert!(matches!(
        Client::connect(client_config(address, &keys)),
        Err(Error::NotPaired { .. })
    ));

    // The client trusts the server, but the server does not know it.
    keys.trust_server_at(address);
    let (_client, receivers) =
        Client::connect(client_config(address, &keys)).expect("client starts");
    assert!(matches!(
        closed(&receivers.events),
        CloseCause::Peer {
            reason: CloseReason::AUTH_FAILED,
            ..
        }
    ));

    // A client that trusts another key cannot reach this server either.
    let impostor = Keys::unpaired();
    impostor
        .client
        .add_server(&address.to_string(), None, PublicKey([7; 32]))
        .expect("server stored");
    keys.server
        .add_headset(impostor.client.public_key(), None)
        .expect("headset stored");
    let (_client, receivers) =
        Client::connect(client_config(address, &impostor)).expect("client starts");
    assert!(matches!(
        closed(&receivers.events),
        CloseCause::Peer {
            reason: CloseReason::AUTH_FAILED,
            ..
        }
    ));
    assert!(
        server
            .accept_timeout(Duration::from_millis(200))
            .expect("server runs")
            .is_none()
    );
}

/// A raw peer that speaks the protocol from protocol.md section 9 with its
/// own code, so the test checks the wire format as well as the transport.
struct RawClient {
    stream: TcpStream,
    buf: Vec<u8>,
    control_c2s: ChaCha20Poly1305,
    control_s2c: ChaCha20Poly1305,
    sent: u64,
    received: u64,
    datagram_s2c: [u8; 32],
    datagram_c2s: [u8; 32],
    udp: UdpSocket,
}

fn hello() -> ControlMessage {
    ControlMessage::Hello(Hello {
        version: ProtocolVersion::CURRENT,
        capabilities: common::server_capabilities(),
        device_name: Some("raw".into()),
        view_size: ViewSize {
            width: 64,
            height: 64,
        },
        refresh_rates_millihertz: vec![90_000],
        vendor_id: None,
        display_refresh_millihertz: None,
        foveation: None,
        codec: None,
        blend: kestrel_proto::control::BlendSet::empty(),
        eye_fovs: None,
        ipd_micrometers: None,
    })
}

fn nonce(prefix: u32, counter: u64) -> Nonce {
    let mut nonce = Nonce::default();
    nonce[..4].copy_from_slice(&prefix.to_le_bytes());
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    nonce
}

impl RawClient {
    /// Authenticates with `secret` and the server's key.
    fn connect(server: &Server, secret: &[u8], server_key: PublicKey) -> Self {
        let mut stream = TcpStream::connect(server.local_addr()).expect("connects");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut buf = Vec::new();
        let mut hello_frame = Vec::new();
        hello().encode(&mut hello_frame).expect("encodes");
        stream.write_all(&hello_frame).expect("write");
        let welcome_frame = read_frame(&mut stream, &mut buf);
        let th: [u8; 32] = Sha256::new()
            .chain_update(&hello_frame)
            .chain_update(&welcome_frame)
            .finalize()
            .into();

        let mut noise = snow::Builder::new(
            "Noise_IK_25519_ChaChaPoly_SHA256"
                .parse()
                .expect("valid name"),
        )
        .local_private_key(secret)
        .and_then(|builder| builder.remote_public_key(&server_key.0))
        .and_then(|builder| builder.prologue(&th))
        .and_then(snow::Builder::build_initiator)
        .expect("initiator");
        let mut message = vec![0; 128];
        let len = noise.write_message(&[], &mut message).expect("message 1");
        message.truncate(len);
        assert_eq!(len, 96);
        send_plain(
            &mut stream,
            &ControlMessage::AuthInit(AuthMessage { noise: message }),
        );
        let response = match control::decode_frame(&read_frame(&mut stream, &mut buf)) {
            Ok(Some((Received::Message(ControlMessage::AuthResponse(response)), _))) => response,
            other => panic!("expected AuthResponse, got {other:?}"),
        };
        assert_eq!(response.noise.len(), 48);
        noise
            .read_message(&response.noise, &mut [0; 64])
            .expect("message 2");
        let (k1, k2) = noise.dangerously_get_raw_split();
        let hkdf = Hkdf::<Sha256>::new(Some(noise.get_handshake_hash()), &[k1, k2].concat());
        let key = |label: &str| {
            let mut key = [0; 32];
            hkdf.expand(label.as_bytes(), &mut key).expect("expands");
            key
        };
        let cipher = |label| ChaCha20Poly1305::new(&key(label).into());
        Self {
            stream,
            buf,
            control_c2s: cipher("KestrelVR 1 control c2s"),
            control_s2c: cipher("KestrelVR 1 control s2c"),
            sent: 0,
            received: 0,
            datagram_s2c: key("KestrelVR 1 datagram s2c"),
            datagram_c2s: key("KestrelVR 1 datagram c2s"),
            udp: UdpSocket::bind(loopback()).expect("binds"),
        }
    }

    fn send_sealed(&mut self, message: &ControlMessage) {
        let mut inner = Vec::new();
        message.encode_inner(&mut inner).expect("encodes");
        let tag = self
            .control_c2s
            .encrypt_inout_detached(&nonce(0, self.sent), &[], inner.as_mut_slice().into())
            .expect("encrypts");
        self.sent += 1;
        inner.extend_from_slice(&tag);
        send_plain(
            &mut self.stream,
            &ControlMessage::Sealed(Sealed { ciphertext: inner }),
        );
    }

    /// The next sealed message other than `Heartbeat`.
    fn receive_sealed(&mut self) -> ControlMessage {
        loop {
            let frame = read_frame(&mut self.stream, &mut self.buf);
            let mut sealed = match control::decode_frame(&frame) {
                Ok(Some((Received::Message(ControlMessage::Sealed(sealed)), _))) => sealed,
                other => panic!("expected a sealed frame, got {other:?}"),
            };
            let body_len = sealed.ciphertext.len() - 16;
            let (inner, tag) = sealed.ciphertext.split_at_mut(body_len);
            self.control_s2c
                .decrypt_inout_detached(
                    &nonce(0, self.received),
                    &[],
                    inner.into(),
                    &Tag::try_from(&*tag).expect("tag"),
                )
                .expect("the server's frame decrypts");
            self.received += 1;
            match ControlMessage::decode_inner(inner).expect("inner message") {
                Received::Message(ControlMessage::Heartbeat) => {}
                Received::Message(message) => return message,
                Received::Unknown(kind) => panic!("unknown message type {kind}"),
            }
        }
    }

    /// Reads `SessionAccept` and the server's first datagram, a clock query,
    /// and answers it. The server's `Settings` follow the answer.
    fn answer_clock_query(&mut self) {
        let ControlMessage::SessionAccept(accept) = self.receive_sealed() else {
            panic!("expected SessionAccept");
        };
        let cipher = ChaCha20Poly1305::new(&self.datagram_s2c.into());
        self.udp
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut datagram = [0; 2048];
        let (len, from) = self
            .udp
            .recv_from(&mut datagram)
            .expect("a datagram arrives");
        assert_eq!(from.port(), accept.udp_port);
        let (header, header_len) = Header::decode(&datagram[..len]).expect("header");
        assert_eq!(header.stream(), StreamId::CLOCK_SYNC);
        let (associated, rest) = datagram[..len].split_at_mut(header_len);
        let (body, tag) = rest.split_at_mut(rest.len() - 16);
        cipher
            .decrypt_inout_detached(
                &nonce(1, header.counter()),
                associated,
                body.into(),
                &Tag::try_from(&*tag).expect("tag"),
            )
            .expect("the datagram decrypts with the specified nonce and associated data");
        let Ok(ClockSync::Query { server_send_ns }) = ClockSync::decode(body) else {
            panic!("expected a clock query");
        };

        let mut answer = Vec::new();
        PacketHeader {
            stream: StreamId::CLOCK_SYNC,
            counter: 0,
        }
        .encode(&mut answer);
        let mut body = Vec::new();
        ClockSync::Response {
            server_send_ns,
            client_receive: 1,
            client_send: 1,
        }
        .encode(&mut body);
        let tag = ChaCha20Poly1305::new(&self.datagram_c2s.into())
            .encrypt_inout_detached(&nonce(0, 0), &answer, body.as_mut_slice().into())
            .expect("encrypts");
        answer.extend_from_slice(&body);
        answer.extend_from_slice(&tag);
        self.udp.send_to(&answer, from).expect("sent");
    }

    fn request_session(&mut self) {
        let udp_port = self.udp.local_addr().expect("addr").port();
        self.send_sealed(&ControlMessage::SessionRequest(SessionRequest {
            udp_port,
            resume: None,
        }));
    }
}

fn send_plain(stream: &mut TcpStream, message: &ControlMessage) {
    let mut frame = Vec::new();
    message.encode(&mut frame).expect("encodes");
    stream.write_all(&frame).expect("write");
}

/// Reads the next whole frame other than a plaintext heartbeat.
fn read_frame(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Vec<u8> {
    loop {
        if let Some((received, len)) = control::decode_frame(buf).expect("valid frame") {
            let frame: Vec<u8> = buf.drain(..len).collect();
            if received != Received::Message(ControlMessage::Heartbeat) {
                return frame;
            }
            continue;
        }
        let mut chunk = [0; 4096];
        let len = stream.read(&mut chunk).expect("read");
        assert_ne!(len, 0, "connection closed");
        buf.extend_from_slice(&chunk[..len]);
    }
}

/// Whether the server closed the connection, after any frames in flight.
fn is_closed(stream: &mut TcpStream) -> bool {
    let mut chunk = [0; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::ConnectionReset => return true,
            Err(_) => return false,
        }
    }
}

fn raw_keys(keys: &Keys) -> (Vec<u8>, PublicKey) {
    let pair = snow::Builder::new(
        "Noise_IK_25519_ChaChaPoly_SHA256"
            .parse()
            .expect("valid name"),
    )
    .generate_keypair()
    .expect("key pair");
    let public = PublicKey(pair.public.as_slice().try_into().expect("32 bytes"));
    keys.server
        .add_headset(public, Some("raw"))
        .expect("headset stored");
    (pair.private, public)
}

#[test]
fn an_independent_peer_reads_sealed_frames_and_datagrams() {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let (secret, public) = raw_keys(&keys);
    let mut raw = RawClient::connect(&server, &secret, keys.server.public_key());
    raw.request_session();
    let incoming = server.accept().expect("raw client arrives");
    assert_eq!(incoming.client_key(), public);
    let session = thread::spawn(move || incoming.accept(settings()));
    raw.answer_clock_query();
    assert!(matches!(raw.receive_sealed(), ControlMessage::Settings(_)));
    session
        .join()
        .expect("no panic")
        .expect("the server reads the answer");
}

#[test]
fn a_second_session_request_is_a_protocol_error() {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let (secret, _) = raw_keys(&keys);
    let mut raw = RawClient::connect(&server, &secret, keys.server.public_key());
    raw.request_session();
    let incoming = server.accept().expect("raw client arrives");
    let session = thread::spawn(move || incoming.accept(settings()));
    raw.answer_clock_query();
    let _session = session.join().expect("no panic").expect("session starts");
    raw.request_session();
    loop {
        match raw.receive_sealed() {
            ControlMessage::Settings(_) => {}
            ControlMessage::Close(Close { reason, .. }) => {
                assert_eq!(reason, CloseReason::PROTOCOL_ERROR);
                break;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn plaintext_after_authentication_cuts_the_link() {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let (secret, _) = raw_keys(&keys);
    let mut raw = RawClient::connect(&server, &secret, keys.server.public_key());
    send_plain(
        &mut raw.stream,
        &ControlMessage::SessionRequest(SessionRequest {
            udp_port: 1,
            resume: None,
        }),
    );
    assert!(is_closed(&mut raw.stream), "the server ends the connection");
    assert!(
        server
            .accept_timeout(Duration::from_millis(200))
            .expect("server runs")
            .is_none()
    );
}

#[test]
fn each_entered_code_serves_one_guess() {
    // The ristretto255 base point, a valid share for any code.
    const SHARE: [u8; 32] = [
        0xe2, 0xf2, 0xae, 0x0a, 0x6a, 0xbc, 0x4e, 0x71, 0xa8, 0x84, 0xa9, 0x61, 0xc5, 0x00, 0x51,
        0x5f, 0x58, 0xe3, 0x0b, 0x6a, 0xa5, 0x82, 0xdd, 0x8d, 0xb6, 0xa6, 0x59, 0x45, 0xe0, 0x8d,
        0x2d, 0x76,
    ];
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let requests = server.accept_pairing();
    let start = ControlMessage::PairStart(PairStart {
        suite: 1,
        share: SHARE.to_vec(),
    });
    let guess = |stream: &mut TcpStream, buf: &mut Vec<u8>| {
        send_plain(stream, &hello());
        read_frame(stream, buf);
        send_plain(stream, &start);
    };

    let mut attacker = TcpStream::connect(server.local_addr()).expect("connects");
    let mut buf = Vec::new();
    guess(&mut attacker, &mut buf);
    let request = next_request(&requests);
    // A second headset cannot start a run while one waits for its code.
    let mut other = TcpStream::connect(server.local_addr()).expect("connects");
    let mut other_buf = Vec::new();
    guess(&mut other, &mut other_buf);
    assert!(matches!(
        control::decode_frame(&read_frame(&mut other, &mut other_buf)),
        Ok(Some((
            Received::Message(ControlMessage::Close(Close {
                reason: CloseReason::PAIRING_FAILED,
                ..
            })),
            _
        )))
    ));

    let user = thread::spawn(move || request.enter_code("123456".parse().expect("code")));
    assert!(matches!(
        control::decode_frame(&read_frame(&mut attacker, &mut buf)),
        Ok(Some((
            Received::Message(ControlMessage::PairResponse(_)),
            _
        )))
    ));
    // Without the code the attacker can only guess the confirmation.
    send_plain(
        &mut attacker,
        &ControlMessage::PairFinish(PairFinish {
            confirm: vec![0; 64],
            sealed_key: vec![0; 48],
        }),
    );
    let outcome = user.join().expect("user thread");
    assert!(
        matches!(outcome, Err(PairingError::WrongCode)),
        "{outcome:?}"
    );
    assert!(matches!(
        control::decode_frame(&read_frame(&mut attacker, &mut buf)),
        Ok(Some((
            Received::Message(ControlMessage::Close(Close {
                reason: CloseReason::PAIRING_FAILED,
                ..
            })),
            _
        )))
    ));
    assert!(
        is_closed(&mut attacker),
        "no second guess on the connection"
    );

    // Another guess needs the user to enter a code again.
    let mut attacker = TcpStream::connect(server.local_addr()).expect("connects");
    let mut buf = Vec::new();
    guess(&mut attacker, &mut buf);
    drop(next_request(&requests));
    assert!(matches!(
        control::decode_frame(&read_frame(&mut attacker, &mut buf)),
        Ok(Some((
            Received::Message(ControlMessage::Close(Close {
                reason: CloseReason::PAIRING_FAILED,
                message: Some(detail),
                ..
            })),
            _
        ))) if detail == "Pairing was cancelled on the PC."
    ));
    assert_eq!(keys.server.headsets().expect("readable"), []);
}

/// Relays datagrams in one direction, sending each one twice unchanged and
/// once more with one bit flipped.
struct Meddler {
    listen: SocketAddr,
    target: Arc<Mutex<Option<SocketAddr>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Meddler {
    fn new() -> Self {
        let socket = UdpSocket::bind(loopback()).expect("binds");
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .expect("timeout");
        let target = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let listen = socket.local_addr().expect("addr");
        let thread = {
            let (target, stop) = (Arc::clone(&target), Arc::clone(&stop));
            thread::spawn(move || {
                let mut buf = vec![0; 65_536];
                while !stop.load(Ordering::Relaxed) {
                    let Ok(len) = socket.recv(&mut buf) else {
                        continue;
                    };
                    let Some(to) = *target.lock().expect("lock") else {
                        continue;
                    };
                    let datagram = &mut buf[..len];
                    let _ = socket.send_to(datagram, to);
                    let _ = socket.send_to(datagram, to);
                    datagram[len - 1] ^= 1;
                    let _ = socket.send_to(datagram, to);
                }
            })
        };
        Self {
            listen,
            target,
            stop,
            thread: Some(thread),
        }
    }

    fn set_target(&self, to: SocketAddr) {
        *self.target.lock().expect("lock") = Some(to);
    }
}

impl Drop for Meddler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn tampered_and_replayed_datagrams_are_dropped() {
    const COUNT: u16 = 50;
    let (upstream, downstream) = (Meddler::new(), Meddler::new());
    let keys = Keys::unpaired();
    let mut config = server_config(&keys);
    config.advertised_udp_port = Some(upstream.listen.port());
    let server = Server::bind(config).expect("server binds");
    upstream.set_target(server.udp_addr());
    let keys = keys.paired_at(server.local_addr());
    let mut config = client_config(server.local_addr(), &keys);
    config.advertised_udp_port = Some(downstream.listen.port());
    let (client, receivers) = Client::connect(config).expect("client starts");
    downstream.set_target(client.local_udp_addr());
    let session = start_session(&server, (client, receivers));

    for n in 1..=COUNT {
        let time = i64::from(n);
        session
            .client
            .send_input(&[InputRecord::HeadPose(HeadPose {
                time,
                flags: PoseFlags::all(),
                pose: Pose::default(),
                velocity: Velocity::default(),
            })])
            .expect("sent");
        session
            .server
            .send_haptics(&[Haptics {
                hand: Hand::Left,
                duration_ns: time,
                frequency_hz: 0.0,
                amplitude: 1.0,
            }])
            .expect("sent");
        thread::sleep(Duration::from_millis(2));
    }
    let expected: Vec<i64> = (1..=i64::from(COUNT)).collect();
    let mut poses = Vec::new();
    while let Ok(event) = session.events.recv_timeout(Duration::from_millis(500)) {
        if let ServerEvent::Input(InputRecord::HeadPose(pose)) = event {
            poses.push(pose.time);
        }
    }
    assert_eq!(poses, expected, "the server sees each pose once");
    let mut haptics = Vec::new();
    while let Ok(event) = session
        .receivers
        .events
        .recv_timeout(Duration::from_millis(500))
    {
        if let ClientEvent::Haptics(haptic) = event {
            haptics.push(haptic.duration_ns);
        }
    }
    assert_eq!(
        haptics, expected,
        "the client sees each haptics record once"
    );
}
