use std::io;

use kestrel_proto::control::{CloseReason, ProtocolVersion};
use thiserror::Error;

use crate::keys::KeyStoreError;

/// Why a transport call failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("network I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("invalid transport configuration: {0}")]
    Config(&'static str),
    #[error("invalid settings: {0}")]
    Settings(&'static str),
    #[error("cannot encode the message: {0}")]
    Encode(#[from] kestrel_proto::EncodeError),
    #[error("frame payload of {len} bytes needs more than 255 FEC blocks; raise the shard size")]
    FrameTooLarge { len: usize },
    #[error("the session has ended")]
    SessionClosed,
    #[error("no UDP datagrams get through between this PC and the headset")]
    UdpBlocked,
    #[error("the headset did not agree to audio output")]
    AudioNotAgreed,
    #[error("the server has not turned the microphone on")]
    MicrophoneOff,
    #[error("every packet counter of this connection has been used")]
    CountersExhausted,
    #[error("cannot use the key store: {0}")]
    KeyStore(#[from] KeyStoreError),
    #[error("not paired with {address}; pair with it first")]
    NotPaired { address: String },
    #[error("the server has stopped accepting connections")]
    ServerStopped,
    #[error(
        "the headset speaks protocol {}.{} and this server {}.{}; update the side with the older major version",
        peer.major, peer.minor, local.major, local.minor
    )]
    VersionMismatch {
        local: ProtocolVersion,
        peer: ProtocolVersion,
    },
}

/// Why a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseCause {
    /// The peer sent `Close`.
    Peer {
        reason: CloseReason,
        detail: Option<String>,
    },
    /// The peers have different major protocol versions. The side with the
    /// older one needs an update.
    VersionMismatch {
        local: ProtocolVersion,
        peer: ProtocolVersion,
    },
    /// The link stayed lost for the whole grace period on the server, or the
    /// client could not reconnect within its reconnect window.
    LinkLost,
    /// Datagrams between this client and the server's UDP `port` are blocked
    /// in at least one direction, most likely by the PC's firewall.
    UdpBlocked { port: u16 },
    /// A headset without this session's token started a new session while
    /// this one was waiting for its client to come back.
    Replaced,
    /// Pairing failed on the client: the code did not match, or a check of
    /// the server's messages failed.
    PairingFailed(String),
    /// The server did not prove it holds the key this client paired with.
    AuthFailed,
    /// The client paired but could not store the server's key.
    KeyStore(String),
}
