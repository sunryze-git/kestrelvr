//! H.265 encoding of compositor eye images with Vulkan Video.
//!
//! An [`Encoder`] takes the RGB image of one eye, converts it to NV12 or P010 (BT.709, full
//! range) in a compute pass and encodes it as an H.265 Main or Main 10 picture with constant or
//! variable bitrate rate control. Use one encoder per eye, both on a shared [`Device`].
//!
//! The device is either the caller's, such as the one Monado's compositor runs on
//! ([`Device::from_raw`]), or one the crate creates for tests and tools ([`Device::new`]).
//! Every queue submission takes the caller's [`QueueLock`].

mod caps;
mod convert;
mod device;
mod encoder;
mod error;
mod h265;
mod limits;

pub use caps::BitDepth;
pub use device::{Device, Queue, QueueLock, REQUIRED_DEVICE_EXTENSIONS, RawDevice};
pub use encoder::{
    AlphaBand, Config, EncodedFrame, Encoder, InputImage, RateControl, RateControlMode,
    SemaphoreWait, Timing,
};
pub use error::Error;
pub use h265::FrameType;
pub use limits::Limits;
