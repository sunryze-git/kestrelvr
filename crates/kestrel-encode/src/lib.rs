//! H.265 and AV1 encoding of compositor eye images with Vulkan Video.
//!
//! An [`Encoder`] takes the RGB image of one eye, converts it to NV12 or P010 (BT.709, full
//! range) in a compute pass and encodes it as an H.265 Main or Main 10 picture or an AV1 Main
//! frame with constant or variable bitrate rate control. Use one encoder per eye, both on a
//! shared [`Device`].
//!
//! The device is either the caller's, such as the one Monado's compositor runs on
//! ([`Device::from_raw`]), or one the crate creates for tests and tools ([`Device::new`]).
//! Every queue submission takes the caller's [`QueueLock`].
//!
//! A [`ViewScaler`] scales a crop of an eye image into host memory as `BGRx` rows for the VR
//! View.

mod av1;
mod caps;
mod convert;
mod device;
mod encoder;
mod error;
mod h265;
mod limits;
mod qp_ramp;
mod view;
mod zeroed;

pub use caps::{BitDepth, Codec};
pub use device::{
    AV1_DEVICE_EXTENSION, Device, QUANTIZATION_MAP_DEVICE_EXTENSION, Queue, QueueLock,
    REQUIRED_DEVICE_EXTENSIONS, RawDevice, encodes_av1, takes_quantization_maps,
};
pub use encoder::{
    AlphaBand, Config, EncodedFrame, Encoder, FrameType, InputImage, RateControl, RateControlMode,
    SemaphoreWait, Timing,
};
pub use error::Error;
pub use limits::Limits;
pub use qp_ramp::QpRamp;
pub use view::{ViewBuffer, ViewCrop, ViewScaler, ViewSource};

#[doc(hidden)]
pub mod bench_support {
    use crate::{QpRamp, av1, h265};

    pub fn append_h265_without_filler(stream: &[u8], out: &mut Vec<u8>) {
        h265::append_without_filler(stream, out);
    }

    pub fn append_av1_without_padding(stream: &[u8], out: &mut Vec<u8>) {
        av1::append_without_padding(stream, out);
    }

    pub fn write_qp_ramp_row(
        ramp: &QpRamp,
        row: &mut [i16],
        block_row: u32,
        block: (u32, u32),
        picture: (u32, u32),
        most: i16,
    ) {
        ramp.write_row(row, block_row, block, picture, most);
    }
}
