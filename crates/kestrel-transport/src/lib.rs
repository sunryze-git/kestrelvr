//! Network session layer of KestrelVR: the control connection and datagram
//! streams of `docs/protocol.md`, with FEC, clock sync, keepalives and
//! session resume.
//!
//! The server side is a [`Server`] that hands out one [`ServerSession`] per
//! headset. The client side is a [`Client`] that connects, and reconnects
//! after a lost link, in the background. Both report what happens through
//! channels and never block the caller longer than a socket write.
//!
//! Every type here is synchronous. Each side runs a few named threads:
//! a reader and a writer per control connection, one datagram receiver, and
//! on the server a timer per session. Blocking sockets with timeouts and
//! `std::sync::mpsc` channels are enough for one TCP and one UDP socket per
//! side, keep an async runtime out of the C++ bridge and the headset build,
//! and let the datagram receiver handle a shard as soon as `recvfrom`
//! returns.
//!
//! Pairing and authentication (protocol.md sections 4.6 and 4.7) are not
//! implemented: `SessionRequest` follows `Welcome` directly, and datagrams
//! are plaintext.

mod client;
mod clock;
mod control;
mod error;
mod loss;
mod reassembly;
mod server;
mod time;
mod udp;

use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use kestrel_proto::control::Settings;
use kestrel_proto::datagram::StreamId;

pub use client::{Client, ClientConfig, ClientEvent, ClientReceivers, SessionInfo};
pub use clock::ClockOffset;
pub use error::{CloseCause, Error};
pub use reassembly::ReceivedFrame;
pub use server::{Incoming, Server, ServerConfig, ServerEvent, ServerSession};
pub use time::{XrClock, monotonic_ns};

/// A control frame is sent at least this often (protocol.md section 4.10).
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);

/// Silence on the control connection, or from the client's datagrams, for
/// this long means the link is lost (protocol.md section 4.10).
const LINK_TIMEOUT: Duration = Duration::from_secs(2);

/// FEC set bit 0 allows at most 255 shards per block (protocol.md section
/// 4.5).
const MAX_BLOCK_SHARDS: u16 = 255;

/// Largest UDP payload.
const MAX_DATAGRAM: usize = 65_507;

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
