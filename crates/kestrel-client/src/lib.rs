//! Platform-independent core of the headset client (architecture.md
//! section 7).
//!
//! A [`Client`] owns the transport connection and one decoder per eye, each
//! on its own thread. The platform supplies a [`FrameSink`], where decoded
//! eye images are shown, and a [`PoseSource`], where tracking comes from.
//! [`Client::run_frame`] runs one iteration of the render loop in the order
//! an OpenXR frame loop needs: wait for the next display time, take the
//! newest decoded frame of each eye, present, then sample the pose and send
//! it. Every decoded frame's stage times go back to the server as feedback
//! and to the application as [`FrameRecord`]s. [`discovery`] lists the
//! servers that advertise themselves on the local network, [`display`]
//! finds the eye size the stream is a share of, and [`settings`] keeps the
//! stream settings the user chose on the headset.

#[doc(hidden)]
pub mod bench_support;
mod client;
pub mod discovery;
pub mod display;
mod error;
#[cfg(feature = "lobby")]
pub mod lobby;
mod pose;
pub mod settings;
mod sink;
mod stats;
mod worker;
#[cfg(feature = "openxr")]
pub mod xr;

pub use client::{AudioLink, Client, DecoderFactory, MicrophoneLink, State};
pub use error::Error;
pub use pose::PoseSource;
pub use sink::{EyeFrame, EyeView, EyeViews, FrameSink, FrameTiming, PictureError, SinkError};
pub use stats::{DisplayStats, FrameOutcome, FrameRecord, Stats, Summary};
