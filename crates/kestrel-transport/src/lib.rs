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

pub use client::{
    AudioPacket, Client, ClientConfig, ClientEvent, ClientReceivers, Pair, SessionInfo,
};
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

/// How long the server waits for a new connection's first clock sync answer
/// (protocol.md section 4.8). Less than [`HANDSHAKE_TIMEOUT`], which the
/// client waits for the `Settings` that follow.
const UDP_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// FEC set bit 0 allows at most 255 shards per block (protocol.md section
/// 4.5).
const MAX_BLOCK_SHARDS: u16 = 255;

/// Largest UDP payload.
const MAX_DATAGRAM: usize = 65_507;

/// Most bytes of frame payload per media datagram, so that the datagram
/// with its header and tag fits a 1500-byte MTU. Input datagrams stay
/// within it whole.
const MAX_SHARD_PAYLOAD: usize = 1400;

/// The protocol minor version that adds `Apps` and `StartApp`
/// (protocol.md section 4.13).
const APPS_MINOR: u16 = 12;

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

#[doc(hidden)]
pub mod bench_support {
    use std::net::{SocketAddr, UdpSocket};
    use std::time::{Duration, Instant};

    use kestrel_proto::datagram::{Header, PacketHeader, ShardHeader, StreamId};
    use kestrel_proto::feedback::{LossReport, ReceiveSample};
    use zeroize::Zeroizing;

    use crate::congestion::Congestion;
    use crate::loss::LossTracker;
    use crate::parity::ParityBounds;
    use crate::reassembly::{Outcome, Reassembler};
    use crate::seal::{DatagramOpener, DatagramSealer, Direction};
    use crate::udp;

    #[derive(Debug)]
    pub struct BenchSealer(DatagramSealer);

    impl BenchSealer {
        #[must_use]
        pub fn new(key: [u8; 32]) -> Self {
            Self(DatagramSealer::new(
                Direction::ServerToClient,
                &Zeroizing::new(key),
            ))
        }

        #[must_use]
        pub fn with_start_counter(key: [u8; 32], start: u64) -> Self {
            Self(DatagramSealer::with_start_counter(
                Direction::ServerToClient,
                &Zeroizing::new(key),
                start,
            ))
        }

        /// # Panics
        ///
        /// Panics if counters are exhausted.
        pub fn seal_packet(&self, stream: StreamId, body: &[u8], buf: &mut Vec<u8>) -> u64 {
            let reserved = self.0.reserve().expect("counters available");
            let counter = reserved.counter;
            buf.clear();
            PacketHeader { stream, counter }.encode(buf);
            buf.extend_from_slice(body);
            reserved.seal(buf, usize::from(PacketHeader::LEN));
            counter
        }

        /// # Panics
        ///
        /// Panics if counters are exhausted.
        pub fn seal_media_batch(
            &self,
            stream: StreamId,
            frame_index: u32,
            shards: &[(u8, u16, u16, u16, &[u8])],
            buf: &mut Vec<u8>,
            mut on_datagram: impl FnMut(u64, &[u8]),
        ) {
            let mut batch = self
                .0
                .reserve_batch(shards.len())
                .expect("counters available");
            for &(block_index, shard_index, data_shards, parity_shards, payload) in shards {
                let slot = batch.next_slot().expect("reserved exact shard count");
                let counter = slot.counter;
                buf.clear();
                ShardHeader {
                    stream,
                    counter,
                    frame_index,
                    block_index,
                    shard_index,
                    data_shards,
                    parity_shards,
                    send_time_us: 0,
                }
                .encode(buf);
                buf.extend_from_slice(payload);
                slot.seal(buf, usize::from(ShardHeader::LEN));
                on_datagram(counter, buf);
            }
        }
    }

    #[derive(Debug)]
    pub struct BenchOpener(DatagramOpener);

    impl BenchOpener {
        #[must_use]
        pub fn new(key: [u8; 32]) -> Self {
            Self(DatagramOpener::new(
                Direction::ServerToClient,
                &Zeroizing::new(key),
            ))
        }

        pub fn open<'a>(&mut self, datagram: &'a mut [u8]) -> Option<(Header, &'a [u8])> {
            self.0.open(datagram).ok()
        }
    }

    #[derive(Debug)]
    pub struct BenchReassembler {
        inner: Reassembler,
        outcomes: Vec<Outcome>,
    }

    impl BenchReassembler {
        #[must_use]
        pub fn new(deadline: Duration, server_minor: u16) -> Self {
            let mut inner = Reassembler::new(deadline);
            inner.reset(server_minor);
            Self {
                inner,
                outcomes: Vec::with_capacity(8),
            }
        }

        pub fn reset(&mut self, server_minor: u16) {
            self.inner.reset(server_minor);
            self.outcomes.clear();
        }

        pub fn push(
            &mut self,
            header: &ShardHeader,
            payload: &[u8],
            now: Instant,
            xr_now: i64,
        ) -> (usize, usize, usize) {
            self.outcomes.clear();
            self.inner
                .push(header, payload, now, || xr_now, &mut self.outcomes);
            let (mut delivered, mut dropped, mut recovery) = (0, 0, 0);
            for outcome in self.outcomes.drain(..) {
                match outcome {
                    Outcome::Delivered(_) => delivered += 1,
                    Outcome::Dropped { .. } => dropped += 1,
                    Outcome::RequestRecovery { .. } => recovery += 1,
                }
            }
            (delivered, dropped, recovery)
        }
    }

    #[derive(Debug)]
    pub struct BenchLossTracker(LossTracker);

    impl BenchLossTracker {
        #[must_use]
        pub fn new() -> Self {
            Self(LossTracker::new())
        }

        pub fn record(&mut self, counter: u64) {
            self.0.record(counter);
        }

        pub fn report(&mut self) -> Option<LossReport> {
            self.0.report()
        }
    }

    impl Default for BenchLossTracker {
        fn default() -> Self {
            Self::new()
        }
    }

    #[derive(Debug)]
    pub struct BenchCongestion(Congestion);

    impl BenchCongestion {
        #[must_use]
        pub fn new() -> Self {
            Self(Congestion::new())
        }

        pub fn sent(&mut self, counter: u64, send_us: u32, bytes: usize, burst: bool) {
            self.0.sent(counter, send_us, bytes, burst);
        }

        pub fn received(&mut self, samples: &[ReceiveSample]) {
            self.0.received(samples);
        }

        pub fn lost(&mut self, report: &LossReport, now_ns: u64) {
            self.0.lost(report, now_ns);
        }

        #[must_use]
        pub fn loss(&self, now_ns: u64) -> f64 {
            self.0.loss(now_ns)
        }

        pub fn update(&mut self, now_ns: u64, bounds: (f64, f64)) -> f64 {
            self.0.update(now_ns, bounds)
        }
    }

    impl Default for BenchCongestion {
        fn default() -> Self {
            Self::new()
        }
    }

    #[must_use]
    pub fn parity_count(least: f32, most: f32, data: u16, loss: f64) -> u16 {
        ParityBounds { least, most }.parity_count(data, loss)
    }

    /// # Panics
    ///
    /// Panics if sending fails.
    pub fn send_message_once(
        socket: &UdpSocket,
        to: SocketAddr,
        sealer: &BenchSealer,
        stream: StreamId,
        body: &[u8],
    ) {
        udp::send_message(socket, to, &sealer.0, stream, |out| {
            out.extend_from_slice(body);
            Ok(())
        })
        .expect("message sent");
    }

    /// # Panics
    ///
    /// Panics if sending fails.
    pub fn send_audio_once(
        socket: &UdpSocket,
        to: SocketAddr,
        sealer: &BenchSealer,
        stream: StreamId,
        sequence: u32,
        timestamp: u32,
        opus: &[u8],
    ) {
        udp::send_audio(socket, to, &sealer.0, stream, sequence, timestamp, opus)
            .expect("audio sent");
    }
}
