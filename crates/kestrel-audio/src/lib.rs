//! The audio output stream of KestrelVR (architecture.md section 10): what
//! the PC plays for the headset, as Opus packets of 10 ms at 48 kHz in two
//! channels (protocol.md section 5.4).
//!
//! On the PC a [`Packetizer`] cuts captured samples into packets and
//! encodes them. On the headset a [`Playout`] buffers the packets, decodes
//! them in order, conceals lost ones and resamples slightly so that its
//! delay holds while the two audio clocks drift apart.
//!
//! The `pipewire` feature adds [`pipewire::VirtualSink`], the "KestrelVR
//! headset" sink apps on the PC play into, and [`pipewire::Playback`], the
//! headset's playback stream.

mod packetizer;
mod playout;
mod resample;
mod store;

#[cfg(feature = "pipewire")]
pub mod pipewire;

pub use packetizer::{Packet, Packetizer};
pub use playout::{Playout, PlayoutMark, PlayoutStats};

/// Sample rate of the stream and of both ends' audio.
pub const SAMPLE_RATE: u32 = 48_000;

/// Channels, interleaved left then right.
pub const CHANNELS: usize = 2;

/// Samples per channel in one packet: 10 ms.
pub const PACKET_FRAMES: usize = 480;

/// Timestamp step from one packet to the next.
const PACKET_STEP: u32 = 480;
const _: () = assert!(PACKET_STEP as usize == PACKET_FRAMES);

/// Samples of all channels in one packet.
const PACKET_SAMPLES: usize = PACKET_FRAMES * CHANNELS;

/// Why audio failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("Opus failed: {0}")]
    Opus(#[from] opus::Error),
    #[cfg(feature = "pipewire")]
    #[error("PipeWire failed: {0}")]
    PipeWire(String),
}

/// Duration of `frames` samples per channel in nanoseconds.
fn frames_to_ns(frames: u64) -> u64 {
    frames * 1_000_000_000 / u64::from(SAMPLE_RATE)
}
