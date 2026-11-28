//! AAudio devices of the Android headset: `Playback` plays what a
//! [`Playout`](crate::Playout) produces and `Capture` records the
//! microphone, both at 48 kHz in two `f32` channels like the PipeWire
//! streams of the Linux headset.
//!
//! The delay arithmetic and the sample layout build on every platform for
//! their tests. The streams build for Android with the `aaudio` feature.

#[cfg(all(feature = "aaudio", target_os = "android"))]
mod android;
mod stream_time;

#[cfg(all(feature = "aaudio", target_os = "android"))]
pub use self::android::{Capture, Playback};
#[cfg(all(feature = "aaudio", target_os = "android"))]
pub use crate::pull_from;
