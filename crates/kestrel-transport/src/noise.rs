//! The Noise IK handshake of every connection and the keys derived from it
//! (protocol.md sections 9.2 and 9.4).

use hkdf::Hkdf;
use kestrel_proto::control::AuthPayload;
use sha2::{Digest, Sha256};
use snow::{Builder, HandshakeState};
use zeroize::Zeroizing;

use crate::keys::{PublicKey, SecretKey};
use crate::seal::Key;

const PROTOCOL_NAME: &str = "Noise_IK_25519_ChaChaPoly_SHA256";

/// Largest handshake message: an ephemeral key, an encrypted static key and
/// a payload that fills a control field.
const MAX_MESSAGE: usize = 65_535;

/// `th`, the hash of the `Hello` and `Welcome` frames as they were sent.
pub(crate) type Transcript = [u8; 32];

pub(crate) fn transcript(hello_frame: &[u8], welcome_frame: &[u8]) -> Transcript {
    Sha256::new()
        .chain_update(hello_frame)
        .chain_update(welcome_frame)
        .finalize()
        .into()
}

/// The four keys of one connection.
#[derive(Debug)]
pub(crate) struct ConnectionKeys {
    pub(crate) control_c2s: Key,
    pub(crate) control_s2c: Key,
    pub(crate) datagram_c2s: Key,
    pub(crate) datagram_s2c: Key,
}

impl ConnectionKeys {
    fn derive(state: &mut HandshakeState) -> Self {
        let (k1, k2) = state.dangerously_get_raw_split();
        let ikm = Zeroizing::new([k1, k2].concat());
        let hkdf = Hkdf::<Sha256>::new(Some(state.get_handshake_hash()), &ikm);
        let key = |label: &str| {
            let mut key = Zeroizing::new([0; 32]);
            hkdf.expand(label.as_bytes(), &mut *key)
                .expect("32 bytes is a valid HKDF-SHA256 length");
            key
        };
        Self {
            control_c2s: key("KestrelVR 1 control c2s"),
            control_s2c: key("KestrelVR 1 control s2c"),
            datagram_c2s: key("KestrelVR 1 datagram c2s"),
            datagram_s2c: key("KestrelVR 1 datagram s2c"),
        }
    }
}

/// The handshake failed: a message did not decrypt or its payload was
/// malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HandshakeFailed;

fn builder<'a>(secret: &'a SecretKey, transcript: &'a Transcript) -> Builder<'a> {
    let params = PROTOCOL_NAME.parse().expect("the protocol name is valid");
    Builder::new(params)
        .local_private_key(secret.bytes())
        .and_then(|builder| builder.prologue(transcript))
        .expect("keys and prologue are set once")
}

fn write(state: &mut HandshakeState) -> Vec<u8> {
    let mut payload = Vec::new();
    AuthPayload.encode(&mut payload);
    let mut message = vec![0; MAX_MESSAGE];
    let len = state
        .write_message(&payload, &mut message)
        .expect("the handshake is at a write step with a small payload");
    message.truncate(len);
    message
}

fn read(state: &mut HandshakeState, message: &[u8]) -> Result<(), HandshakeFailed> {
    let mut payload = vec![0; message.len()];
    let len = state
        .read_message(message, &mut payload)
        .map_err(|_| HandshakeFailed)?;
    AuthPayload::decode(&payload[..len]).map_err(|_| HandshakeFailed)?;
    Ok(())
}

/// The client's side, between `AuthInit` and `AuthResponse`.
pub(crate) struct Initiator(HandshakeState);

impl Initiator {
    /// Starts the handshake with the server's key and returns message 1.
    pub(crate) fn start(
        secret: &SecretKey,
        server: &PublicKey,
        transcript: &Transcript,
    ) -> (Self, Vec<u8>) {
        let mut state = builder(secret, transcript)
            .remote_public_key(&server.0)
            .and_then(Builder::build_initiator)
            .expect("an IK initiator has every key it needs");
        let message = write(&mut state);
        (Self(state), message)
    }

    /// Reads message 2 and derives the connection keys.
    pub(crate) fn finish(mut self, message: &[u8]) -> Result<ConnectionKeys, HandshakeFailed> {
        read(&mut self.0, message)?;
        Ok(ConnectionKeys::derive(&mut self.0))
    }
}

/// The server's side after reading message 1.
pub(crate) struct Responder {
    state: HandshakeState,
    client: PublicKey,
}

impl Responder {
    /// Reads message 1, which reveals the client's static key.
    pub(crate) fn read(
        secret: &SecretKey,
        transcript: &Transcript,
        message: &[u8],
    ) -> Result<Self, HandshakeFailed> {
        let mut state = builder(secret, transcript)
            .build_responder()
            .expect("an IK responder has every key it needs");
        read(&mut state, message)?;
        let client = state
            .get_remote_static()
            .and_then(|key| key.try_into().ok())
            .map(PublicKey)
            .ok_or(HandshakeFailed)?;
        Ok(Self { state, client })
    }

    pub(crate) fn client(&self) -> PublicKey {
        self.client
    }

    /// Writes message 2 and derives the connection keys.
    pub(crate) fn accept(mut self) -> (Vec<u8>, ConnectionKeys) {
        let message = write(&mut self.state);
        (message, ConnectionKeys::derive(&mut self.state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handshake(
        client: &SecretKey,
        server: &SecretKey,
        transcript: &Transcript,
    ) -> (ConnectionKeys, ConnectionKeys) {
        let (initiator, init) = Initiator::start(client, &server.public_key(), transcript);
        let responder = Responder::read(server, transcript, &init).unwrap();
        assert_eq!(responder.client(), client.public_key());
        let (response, server_keys) = responder.accept();
        (initiator.finish(&response).unwrap(), server_keys)
    }

    fn all(keys: &ConnectionKeys) -> [&[u8; 32]; 4] {
        [
            &keys.control_c2s,
            &keys.control_s2c,
            &keys.datagram_c2s,
            &keys.datagram_s2c,
        ]
    }

    #[test]
    fn messages_have_the_specified_sizes() {
        let (client, server) = (
            SecretKey::generate().unwrap(),
            SecretKey::generate().unwrap(),
        );
        let (initiator, init) = Initiator::start(&client, &server.public_key(), &[0; 32]);
        assert_eq!(init.len(), 96);
        let (response, _) = Responder::read(&server, &[0; 32], &init).unwrap().accept();
        assert_eq!(response.len(), 48);
        initiator.finish(&response).unwrap();
    }

    #[test]
    fn both_sides_derive_the_same_four_distinct_keys() {
        let (client, server) = (
            SecretKey::generate().unwrap(),
            SecretKey::generate().unwrap(),
        );
        let (at_client, at_server) = handshake(&client, &server, &[1; 32]);
        assert_eq!(all(&at_client), all(&at_server));
        let keys = all(&at_client);
        for (i, a) in keys.iter().enumerate() {
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn every_connection_gets_new_keys() {
        // A resumed session repeats Hello and Welcome, so the transcript and
        // the static keys are the same; the ephemeral keys still differ.
        let (client, server) = (
            SecretKey::generate().unwrap(),
            SecretKey::generate().unwrap(),
        );
        let (first, _) = handshake(&client, &server, &[2; 32]);
        let (second, _) = handshake(&client, &server, &[2; 32]);
        for a in all(&first) {
            for b in all(&second) {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn wrong_server_key_or_transcript_fails() {
        let (client, server, other) = (
            SecretKey::generate().unwrap(),
            SecretKey::generate().unwrap(),
            SecretKey::generate().unwrap(),
        );
        let (_, init) = Initiator::start(&client, &other.public_key(), &[3; 32]);
        assert!(Responder::read(&server, &[3; 32], &init).is_err());
        let (initiator, init) = Initiator::start(&client, &server.public_key(), &[3; 32]);
        assert!(Responder::read(&server, &[4; 32], &init).is_err());
        let (response, _) = Responder::read(&server, &[3; 32], &init).unwrap().accept();
        let mut tampered = response.clone();
        tampered[40] ^= 1;
        assert!(initiator.finish(&tampered).is_err());
    }

    #[test]
    fn impostor_server_fails_at_the_client() {
        let (client, server, impostor) = (
            SecretKey::generate().unwrap(),
            SecretKey::generate().unwrap(),
            SecretKey::generate().unwrap(),
        );
        let (initiator, init) = Initiator::start(&client, &server.public_key(), &[5; 32]);
        // The impostor cannot read message 1, so it answers with a fresh
        // handshake of its own.
        let (_, own_init) = Initiator::start(&client, &impostor.public_key(), &[5; 32]);
        let (response, _) = Responder::read(&impostor, &[5; 32], &own_init)
            .unwrap()
            .accept();
        assert!(Responder::read(&impostor, &[5; 32], &init).is_err());
        assert!(initiator.finish(&response).is_err());
    }
}
