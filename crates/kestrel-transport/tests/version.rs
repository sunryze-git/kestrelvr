//! Peers with another major version, played by raw sockets.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::time::Duration;

use kestrel_proto::ViewSize;
use kestrel_proto::control::{
    self, AudioSet, Capabilities, Close, CloseReason, CodecSet, ControlMessage, FecSet, Hello,
    ProtocolVersion, Received, TrackingSet, Welcome,
};
use kestrel_transport::{
    Client, ClientConfig, ClientEvent, ClientKeys, CloseCause, Error, PublicKey, Server,
    ServerConfig, ServerKeys,
};
use tempfile::TempDir;

const NEXT_MAJOR: ProtocolVersion = ProtocolVersion {
    major: ProtocolVersion::CURRENT.major + 1,
    minor: 0,
};

fn capabilities() -> Capabilities {
    Capabilities {
        codecs: CodecSet::H265,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking: TrackingSet::empty(),
        audio: AudioSet::empty(),
    }
}

fn loopback() -> SocketAddr {
    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)
}

fn send(stream: &mut TcpStream, message: &ControlMessage) {
    let mut frame = Vec::new();
    message.encode(&mut frame).expect("encodes");
    stream.write_all(&frame).expect("write");
}

/// Reads control frames until one that is not a heartbeat.
fn receive(stream: &mut TcpStream, buf: &mut Vec<u8>) -> ControlMessage {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    loop {
        if let Some((received, len)) = control::decode_frame(buf).expect("valid frame") {
            buf.drain(..len);
            match received {
                Received::Message(ControlMessage::Heartbeat) => continue,
                Received::Message(message) => return message,
                Received::Unknown(kind) => panic!("unknown message type {kind}"),
            }
        }
        let mut chunk = [0; 4096];
        let len = stream.read(&mut chunk).expect("read");
        assert_ne!(len, 0, "connection closed");
        buf.extend_from_slice(&chunk[..len]);
    }
}

/// A client of a server that only gets as far as `Welcome`, so the key it
/// trusts does not matter.
fn client_to(server: SocketAddr) -> (Client, Receiver<ClientEvent>, TempDir) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let keys = ClientKeys::open(dir.path()).expect("client keys");
    keys.add_server(&server.to_string(), None, PublicKey([9; 32]))
        .expect("server stored");
    let mut config = ClientConfig::new(
        server,
        capabilities(),
        ViewSize {
            width: 1832,
            height: 1920,
        },
        vec![90_000],
        keys,
    );
    config.udp_bind = loopback();
    let (client, receivers) = Client::connect(config).expect("client starts");
    (client, receivers.events, dir)
}

fn server() -> (Server, TempDir) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let keys = ServerKeys::open(dir.path()).expect("server keys");
    let server = Server::bind(ServerConfig::new(loopback(), capabilities(), keys)).expect("binds");
    (server, dir)
}

fn closed(events: &Receiver<ClientEvent>) -> CloseCause {
    match events.recv_timeout(Duration::from_secs(5)) {
        Ok(ClientEvent::Closed(cause)) => cause,
        Ok(other) => panic!("unexpected event {other:?}"),
        Err(error) => panic!("no close event: {error}"),
    }
}

#[test]
fn server_turns_away_a_newer_major_version() {
    let (server, _keys) = server();
    let mut stream = TcpStream::connect(server.local_addr()).expect("connects");
    send(
        &mut stream,
        &ControlMessage::Hello(Hello {
            version: NEXT_MAJOR,
            capabilities: capabilities(),
            device_name: None,
            view_size: ViewSize {
                width: 1,
                height: 1,
            },
            refresh_rates_millihertz: vec![90_000],
            vendor_id: None,
            display_refresh_millihertz: None,
            foveation: None,
            codec: None,
            blend: kestrel_proto::control::BlendSet::empty(),
            eye_fovs: None,
            ipd_micrometers: None,
        }),
    );
    let reply = receive(&mut stream, &mut Vec::new());
    assert_eq!(
        reply,
        ControlMessage::Close(Close {
            reason: CloseReason::VERSION_MISMATCH,
            version: Some(ProtocolVersion::CURRENT),
            message: None,
        })
    );
    let error = server.accept().expect_err("no session");
    assert!(matches!(
        error,
        Error::VersionMismatch { local, peer }
            if local == ProtocolVersion::CURRENT && peer == NEXT_MAJOR
    ));
    eprintln!("{error}");
}

#[test]
fn client_stops_when_the_server_reports_a_mismatch() {
    let listener = TcpListener::bind(loopback()).expect("binds");
    let (_client, events, _keys) = client_to(listener.local_addr().expect("addr"));
    let (mut stream, _) = listener.accept().expect("client connects");
    let hello = receive(&mut stream, &mut Vec::new());
    assert!(
        matches!(hello, ControlMessage::Hello(hello) if hello.version == ProtocolVersion::CURRENT)
    );
    send(
        &mut stream,
        &ControlMessage::Close(Close {
            reason: CloseReason::VERSION_MISMATCH,
            version: Some(NEXT_MAJOR),
            message: None,
        }),
    );
    assert_eq!(
        closed(&events),
        CloseCause::VersionMismatch {
            local: ProtocolVersion::CURRENT,
            peer: NEXT_MAJOR,
        }
    );
}

#[test]
fn client_closes_on_a_welcome_with_another_major_version() {
    let listener = TcpListener::bind(loopback()).expect("binds");
    let (_client, events, _keys) = client_to(listener.local_addr().expect("addr"));
    let (mut stream, _) = listener.accept().expect("client connects");
    let mut buf = Vec::new();
    receive(&mut stream, &mut buf);
    send(
        &mut stream,
        &ControlMessage::Welcome(Welcome {
            version: NEXT_MAJOR,
            capabilities: capabilities(),
            server_name: None,
        }),
    );
    assert_eq!(
        receive(&mut stream, &mut buf),
        ControlMessage::Close(Close {
            reason: CloseReason::VERSION_MISMATCH,
            version: Some(ProtocolVersion::CURRENT),
            message: None,
        })
    );
    assert_eq!(
        closed(&events),
        CloseCause::VersionMismatch {
            local: ProtocolVersion::CURRENT,
            peer: NEXT_MAJOR,
        }
    );
}

#[test]
fn server_reads_the_version_of_a_hello_it_cannot_decode() {
    let (server, _keys) = server();
    let mut stream = TcpStream::connect(server.local_addr()).expect("connects");
    // A Hello with only the version field, which every major version keeps.
    let mut frame = Vec::new();
    frame.extend_from_slice(&10u32.to_le_bytes());
    frame.extend_from_slice(&1u16.to_le_bytes());
    frame.extend_from_slice(&1u16.to_le_bytes());
    frame.extend_from_slice(&4u16.to_le_bytes());
    frame.extend_from_slice(&NEXT_MAJOR.major.to_le_bytes());
    frame.extend_from_slice(&NEXT_MAJOR.minor.to_le_bytes());
    stream.write_all(&frame).expect("write");
    let reply = receive(&mut stream, &mut Vec::new());
    assert!(matches!(
        reply,
        ControlMessage::Close(Close {
            reason: CloseReason::VERSION_MISMATCH,
            ..
        })
    ));
    assert!(matches!(
        server.accept(),
        Err(Error::VersionMismatch { peer, .. }) if peer == NEXT_MAJOR
    ));
}
