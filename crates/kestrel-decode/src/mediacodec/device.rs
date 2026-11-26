//! The `MediaCodec` and `AImageReader` operations the decoder state machine
//! needs, behind a trait so tests can run it against a simulated codec.

use std::fmt;
use std::time::Duration;

use crate::HardwareBuffer;

/// What goes into an input buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input<'a> {
    /// An access unit, with the presentation time its picture will carry.
    AccessUnit { data: &'a [u8], pts_us: u64 },
    /// An empty buffer with `AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM`.
    EndOfStream,
}

/// Result of [`Device::queue_input`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Queued {
    /// The decoder has the input.
    Accepted,
    /// No input buffer is free.
    NoBuffer,
    /// The access unit does not fit the input buffer, which went back to the
    /// decoder empty.
    TooLarge { capacity: usize },
}

/// A dequeued output buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputBuffer {
    /// Presentation time of the input it was decoded from, in microseconds.
    pub pts_us: u64,
    /// Bytes of picture data; 0 for a buffer without a picture.
    pub size: usize,
    /// `AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM`.
    pub end_of_stream: bool,
}

/// Result of [`Device::take_output`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// An output buffer was dequeued and released.
    Released,
    /// `AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED`, with the new format as text.
    FormatChanged(String),
    /// Nothing ready within the timeout.
    Empty,
}

/// A picture acquired from the image reader.
#[derive(Debug)]
pub struct Picture {
    /// `AImage_getTimestamp`: the output buffer's presentation time in
    /// nanoseconds.
    pub timestamp_ns: i64,
    /// Visible size, from the crop rectangle.
    pub width: u32,
    pub height: u32,
    /// Returns the image to the reader when dropped.
    pub buffer: HardwareBuffer,
}

/// Result of [`Device::acquire_picture`].
#[derive(Debug)]
pub enum Acquired {
    Picture(Picture),
    /// `AMEDIA_IMGREADER_NO_BUFFER_AVAILABLE`.
    Empty,
    /// `AMEDIA_IMGREADER_MAX_IMAGES_ACQUIRED`: the renderer holds every image
    /// the reader allows.
    Full,
}

/// A failed `MediaCodec` or `AImageReader` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceError {
    pub operation: &'static str,
    pub reason: String,
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed: {}", self.operation, self.reason)
    }
}

/// A started `MediaCodec` decoder in synchronous mode, rendering into an
/// `AImageReader`.
pub trait Device {
    /// Non-blocking `AMediaCodec_dequeueInputBuffer`, then
    /// `AMediaCodec_queueInputBuffer` with `input`.
    fn queue_input(&mut self, input: Input<'_>) -> Result<Queued, DeviceError>;

    /// `AMediaCodec_dequeueOutputBuffer`, waiting up to `timeout`. A dequeued
    /// buffer is released at once (`AMediaCodec_releaseOutputBuffer`), and
    /// rendered into the image reader with its presentation time if `render`
    /// returns true for it.
    fn take_output(
        &mut self,
        timeout: Duration,
        render: &mut dyn FnMut(&OutputBuffer) -> bool,
    ) -> Result<Output, DeviceError>;

    /// `AMediaCodec_flush`: drops queued input and pending output. Decoding
    /// resumes with the next input.
    fn flush(&mut self) -> Result<(), DeviceError>;

    /// Non-blocking `AImageReader_acquireNextImage`.
    fn acquire_picture(&mut self) -> Result<Acquired, DeviceError>;
}
