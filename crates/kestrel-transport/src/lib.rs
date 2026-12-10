//! Network session layer of KestrelVR: the control connection and datagram
//! streams of `docs/protocol.md`, with pairing, authentication and
//! encryption, FEC, clock sync, keepalives and session resume.
//!
//! The server side is a [`Server`] that hands out one [`ServerSession`] per
//! headset. The client side is a [`Client`] that connects, and reconnects
//! after a lost link, in the background. Both report what happens through
//! channels. Only [`ServerSession::send_frame`] blocks the caller longer
//! than a socket write: it encodes the frame's parity and sends every shard.
//!
//! The types are synchronous and run named threads: a reader and a writer
//! per control connection, one datagram receiver per side, and a timer per
//! server session. Event channels are bounded and drop events when the
//! application stops draining them.
//!
//! Each side has a long-term key in a key store ([`ServerKeys`],
//! [`ClientKeys`]). A client pairs with a server once, with a code the
//! user types on the PC ([`Server::accept_pairing`], [`ClientConfig::pair`]),
//! and every connection then authenticates with those keys and seals all
//! control frames and datagrams.

mod client;
mod clock;
mod congestion;
mod control;
mod cpace;
mod error;
pub mod keys;
mod loss;
mod noise;
mod pairing;
mod parity;
mod reassembly;
mod seal;
mod server;
mod time;
mod udp;

use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use kestrel_proto::control::Settings;
use kestrel_proto::datagram::StreamId;

pub use client::{AudioPacket, Client, ClientConfig, ClientEvent, ClientReceivers, SessionInfo};
pub use clock::ClockOffset;
pub use congestion::{CongestionState, CutCauses};
pub use error::{CloseCause, Error};
pub use keys::{ClientKeys, PublicKey, ServerKeys};
pub use pairing::{
    InvalidCode, PairingCode, PairingError, PairingRequest, pair_in_terminal,
    spawn_terminal_pairing,
};
pub use reassembly::{ReassemblyStats, ReceivedFrame};
pub use server::{Incoming, Server, ServerConfig, ServerEvent, ServerSession};
pub use time::{XrClock, monotonic_ns};

/// A control frame is sent at least this often (protocol.md section 4.10).
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);

/// How long each step of a handshake may take: `Hello` to the end of
/// pairing, and from there to `SessionAccept` and the first `Settings`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the server waits for the user to enter a pairing code
/// (protocol.md section 9.3).
const PAIRING_TIMEOUT: Duration = Duration::from_secs(120);

/// Silence on the control connection, or from the peer's datagrams, for
/// this long means the link is lost (protocol.md section 4.10).
const LINK_TIMEOUT: Duration = Duration::from_secs(2);

/// FEC set bit 0 allows at most 255 shards per block (protocol.md section
/// 4.5).
const MAX_BLOCK_SHARDS: u16 = 255;

/// Largest UDP payload.
const MAX_DATAGRAM: usize = 65_507;

/// Most bytes of frame payload per media datagram, so that the datagram
/// with its header and tag fits a 1500-byte MTU. Input datagrams stay
/// within it whole.
const MAX_SHARD_PAYLOAD: usize = 1400;

/// The video stream of one eye.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Eye {
    Left,
    Right,
}

impl Eye {
    /// Both eyes, left first.
    pub const BOTH: [Self; 2] = [Self::Left, Self::Right];

    /// The datagram stream that carries this eye's video.
    #[must_use]
    pub fn stream(self) -> StreamId {
        match self {
            Self::Left => StreamId::VIDEO_LEFT,
            Self::Right => StreamId::VIDEO_RIGHT,
        }
    }

    /// The eye whose video `stream` carries, if any.
    #[must_use]
    pub fn from_stream(stream: StreamId) -> Option<Self> {
        Self::BOTH.into_iter().find(|eye| eye.stream() == stream)
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Locks `mutex`. A panic elsewhere leaves the guarded state consistent, so
/// poisoning is ignored.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `settings` sets every field, as the `Settings` after each
/// `SessionAccept` must (protocol.md section 4.8).
fn is_complete(settings: &Settings) -> bool {
    settings.codec.is_some()
        && settings.view_size.is_some()
        && settings.refresh_millihertz.is_some()
        && settings.bitrate_bps.is_some()
        && settings.bitrate_mode.is_some()
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.into()).spawn(run)
}
