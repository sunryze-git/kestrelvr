//! The audio streams of KestrelVR (architecture.md section 10): what the PC
//! plays for the headset and what the headset's microphone captures, as
//! Opus packets of 10 ms at 48 kHz in two channels (protocol.md section
//! 5.4).
//!
//! The sending side cuts captured samples into packets and encodes them
//! with a [`Packetizer`]. The receiving side buffers the packets in a
//! [`Playout`], which decodes them in order, conceals lost ones and
//! resamples slightly so that its delay holds while the two audio clocks
//! drift apart. A [`quantum_queue`] moves samples from an audio callback to
//! the encoder's thread.
//!
//! The `pipewire` feature adds the devices: [`pipewire::VirtualSink`], the
//! "KestrelVR headset" sink apps on the PC play into,
//! [`pipewire::VirtualSource`], the "KestrelVR headset microphone" source
//! they record from, and on the headset [`pipewire::Playback`] and
//! [`pipewire::Capture`].
//!
//! On Android, the `aaudio` feature adds the headset's devices through
//! AAudio: `aaudio::Playback` and `aaudio::Capture`.

mod packetizer;
mod playout;
mod queue;
mod resample;
mod store;

#[cfg(any(all(feature = "aaudio", target_os = "android"), test))]
pub mod aaudio;
#[cfg(feature = "pipewire")]
pub mod pipewire;

pub use packetizer::{Packet, Packetizer};
pub use playout::{Playout, PlayoutMark, PlayoutStats, pull_from};
pub use queue::{Quantum, QuantumReceiver, QuantumSender, quantum_queue};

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
    #[cfg(all(feature = "aaudio", target_os = "android"))]
    #[error("AAudio failed: {0}")]
    AAudio(String),
    /// The app lacks `android.permission.RECORD_AUDIO`, which the Android
    /// client requests at run time.
    #[cfg(all(feature = "aaudio", target_os = "android"))]
    #[error(
        "cannot open the microphone: KestrelVR does not have the microphone permission; \
         allow it when the headset asks, or under the app's permissions in the headset's settings"
    )]
    MicrophonePermission,
}

/// Duration of `frames` samples per channel in nanoseconds.
fn frames_to_ns(frames: u64) -> u64 {
    frames * 1_000_000_000 / u64::from(SAMPLE_RATE)
}
