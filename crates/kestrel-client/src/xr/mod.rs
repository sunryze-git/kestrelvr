//! Presentation and tracking through OpenXR (architecture.md section 7).
//!
//! [`Headset`] creates the OpenXR instance and a Vulkan session on the
//! runtime's GPU. Its [`XrSink`] paces the render loop with `xrWaitFrame`,
//! draws each eye's decoded picture into that eye's swapchain and submits a
//! projection layer with the pose and field of view the server rendered the
//! frame for, so the runtime reprojects it to the latest head pose. Its
//! [`XrPoses`] locates the head and controllers for the server, with the
//! joints of the hands holding the controllers where the runtime tracks
//! hands from them.

#[cfg(any(target_os = "android", all(test, target_os = "linux")))]
mod external_format;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod foreign;
mod gpu;
mod hands;
#[cfg(target_os = "android")]
mod hardware_buffer;
mod headset;
#[cfg(target_os = "linux")]
mod import;
mod input;
mod memory;
#[cfg(feature = "lobby")]
pub mod panel;
mod picture;
mod renderer;
mod sink;

use ash::vk;
use openxr as xr;

#[cfg(target_os = "android")]
pub use headset::AndroidActivity;
pub use headset::{Headset, HeadsetOptions};
pub use input::XrPoses;
pub use picture::PictureMemory;
pub use sink::{EyeImage, FrameCounts, XrSink};

/// The library `openxr`'s `Entry::load` opens.
#[cfg(target_os = "android")]
const LOADER_LIBRARY: &str = "libopenxr_loader.so";
#[cfg(not(target_os = "android"))]
const LOADER_LIBRARY: &str = "libopenxr_loader.so.1";

#[cfg(target_os = "android")]
const LOADER_ADVICE: &str = "reinstall the app, which ships the loader";
#[cfg(not(target_os = "android"))]
const LOADER_ADVICE: &str = "on the Steam Frame, start the client inside Steam Linux Runtime 4";

/// Why the OpenXR session could not start or continue.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("cannot load the OpenXR loader ({LOADER_LIBRARY}): {0}; {LOADER_ADVICE}")]
    Loader(String),
    #[error(
        "the OpenXR loader found no runtime; start the headset's runtime, or name its manifest \
         in XR_RUNTIME_JSON"
    )]
    NoRuntime,
    #[error("the OpenXR runtime does not support {0}, which the client needs")]
    MissingExtension(&'static str),
    #[error("{call} failed: {result}")]
    OpenXr {
        call: &'static str,
        result: xr::sys::Result,
    },
    #[error("{call} failed: {result}")]
    Vulkan {
        call: &'static str,
        result: vk::Result,
    },
    /// The runtime, GPU or a frame lacks something the client needs.
    #[error("{0}")]
    Unsupported(String),
    /// A decoded picture could not be imported or sampled.
    #[error("cannot draw a decoded picture: {0}")]
    Picture(Box<Error>),
    /// The runtime asked the client to exit, or lost the session.
    #[error("the OpenXR runtime ended the session")]
    SessionEnded,
}

/// The runtime's current `XrTime`. The instance has
/// `XR_KHR_convert_timespec_time`, whose conversion only fails for an invalid
/// instance; `CLOCK_MONOTONIC`, Monado's `XrTime`, stands in then.
fn now(instance: &xr::Instance) -> i64 {
    instance.now().map_or_else(
        |_| kestrel_transport::monotonic_ns().cast_signed(),
        xr::Time::as_nanos,
    )
}

/// Attaches the failing call's name to an OpenXR or Vulkan result.
trait Call<T> {
    fn call(self, call: &'static str) -> Result<T, Error>;
}

impl<T> Call<T> for Result<T, xr::sys::Result> {
    fn call(self, call: &'static str) -> Result<T, Error> {
        self.map_err(|result| Error::OpenXr { call, result })
    }
}

impl<T> Call<T> for Result<T, vk::Result> {
    fn call(self, call: &'static str) -> Result<T, Error> {
        self.map_err(|result| Error::Vulkan { call, result })
    }
}
