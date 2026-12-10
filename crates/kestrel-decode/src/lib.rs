//! Client-side video decoding.
//!
//! A [`Decoder`] takes one encoded frame at a time and returns decoded
//! frames. Backends differ in where the pixels end up, so [`FrameStorage`]
//! names the memory a frame lives in: CPU planes from the `ffmpeg` backend,
//! dmabufs from V4L2 and `AHardwareBuffer`s from `MediaCodec`.

mod annexb;
mod frame;
#[cfg(all(feature = "v4l2", target_os = "linux"))]
mod h265_sps;
mod obu;

#[cfg(feature = "ffmpeg")]
pub mod ffmpeg;
#[cfg(any(all(feature = "mediacodec", target_os = "android"), test))]
pub mod mediacodec;
#[cfg(all(feature = "v4l2", target_os = "linux"))]
pub mod v4l2;

pub use frame::{
    DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_NV12, DRM_FORMAT_P010, DecodedFrame, Dmabuf, DmabufPlane,
    FrameStorage, HardwareBuffer, Nv12Planes, P010Planes,
};

/// Video codecs the decoders accept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// H.264, 8-bit.
    H264,
    /// H.265, 8-bit.
    H265,
    /// H.265 Main 10, decoded to P010.
    H265Main10,
    /// AV1 Main profile, 8-bit.
    Av1,
    /// AV1 Main profile, 10-bit, decoded to P010.
    Av1TenBit,
}

impl Codec {
    /// Whether pictures come out as P010.
    #[must_use]
    pub fn is_ten_bit(self) -> bool {
        matches!(self, Self::H265Main10 | Self::Av1TenBit)
    }

    /// Whether the codec is AV1, which takes OBUs instead of Annex B.
    #[must_use]
    pub fn is_av1(self) -> bool {
        matches!(self, Self::Av1 | Self::Av1TenBit)
    }
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::H265Main10 => "H.265 Main 10",
            Self::Av1 => "AV1",
            Self::Av1TenBit => "AV1 10-bit",
        })
    }
}

/// One encoded frame. For H.264 and H.265 it is an Annex B access unit with
/// parameter sets inline before a keyframe. For AV1 it is a temporal unit of
/// OBUs that carry their size fields, with a sequence header before a
/// keyframe.
#[derive(Clone, Copy, Debug)]
pub struct AccessUnit<'a> {
    /// Identifies the frame end to end; copied to the decoded frame.
    pub frame_id: u64,
    /// Server capture time in microseconds, copied to the decoded frame.
    pub timestamp_us: u64,
    /// The bytes of the whole access unit or temporal unit.
    pub data: &'a [u8],
}

/// Reports whether an access unit holds a picture the decoder can start
/// from.
///
/// For H.264 that is an IDR slice. For H.265 it is any IRAP picture: BLA,
/// IDR or CRA. For AV1 it is a sequence header followed by a shown key
/// frame.
#[must_use]
pub fn contains_keyframe(codec: Codec, data: &[u8]) -> bool {
    match codec {
        Codec::H264 => annexb::contains_h264_idr(data),
        Codec::H265 | Codec::H265Main10 => annexb::contains_h265_irap(data),
        Codec::Av1 | Codec::Av1TenBit => obu::starts_sequence(data),
    }
}

/// Decodes access units into frames.
///
/// A backend may return frames later than the call that supplied their data,
/// as hardware decoders do; [`DecodedFrame::frame_id`] ties each output to its
/// input. The `ffmpeg` backend, configured for low latency, returns one frame
/// per call.
pub trait Decoder {
    /// Decodes one access unit and appends the frames that became available to
    /// `output`.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::NeedKeyframe`] once, when the stream cannot
    /// continue until the next IDR frame. Input discarded while waiting for
    /// that IDR returns `Ok` with no output, so the caller sends one request.
    /// Returns [`DecodeError::Backend`] for failures a new IDR does not fix.
    fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError>;

    /// Drains frames still held inside the decoder and appends them to
    /// `output`. Decoding resumes at the next IDR frame.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::Backend`] if the backend fails while draining.
    fn flush(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError>;

    /// Takes frames that finished decoding since the last call without
    /// blocking and appends them to `output`.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::NeedKeyframe`] once, when a picture in flight
    /// failed and decoding must resume at the next IDR frame. Returns
    /// [`DecodeError::Backend`] for failures a new IDR does not fix.
    fn poll(&mut self, _output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        Ok(())
    }

    /// Takes back a frame the renderer has finished with, so the backend can
    /// reuse its buffers. Dropping the frame instead is always correct.
    fn recycle(&mut self, _frame: DecodedFrame) {}
}

/// A decoding failure.
#[derive(Debug, Clone, thiserror::Error)]
pub enum DecodeError {
    /// The decoder lost its reference frames or met corrupt data. Request an
    /// IDR from the server; the decoder discards input until one arrives.
    #[error("decoder needs an IDR frame (frame {frame_id}): {reason}")]
    NeedKeyframe {
        /// Id of the access unit that exposed the problem.
        frame_id: u64,
        /// What the backend reported.
        reason: String,
    },
    /// The backend failed in a way a new IDR does not fix.
    #[error("decoder backend failed: {0}")]
    Backend(String),
}

impl DecodeError {
    /// Whether the client should ask the server for an IDR frame.
    #[must_use]
    pub fn needs_keyframe(&self) -> bool {
        matches!(self, Self::NeedKeyframe { .. })
    }
}
