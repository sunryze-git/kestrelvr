//! The V4L2 operations the decoder state machine needs, behind a trait so
//! tests can run it against a simulated device.

use std::fmt;
use std::os::fd::OwnedFd;
use std::time::Duration;

use nix::errno::Errno;

/// `V4L2_PIX_FMT_H264`.
pub const PIX_FMT_H264: u32 = u32::from_le_bytes(*b"H264");
/// `V4L2_PIX_FMT_HEVC`.
pub const PIX_FMT_HEVC: u32 = u32::from_le_bytes(*b"HEVC");
/// `V4L2_PIX_FMT_AV1`, a stream of OBUs.
pub const PIX_FMT_AV1: u32 = u32::from_le_bytes(*b"AV01");
/// `V4L2_PIX_FMT_NV12`, one memory plane with chroma after luma.
pub const PIX_FMT_NV12: u32 = u32::from_le_bytes(*b"NV12");
/// `V4L2_PIX_FMT_P010`, the 10-bit counterpart of NV12.
pub const PIX_FMT_P010: u32 = u32::from_le_bytes(*b"P010");

/// One of the two queues of a memory-to-memory decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Queue {
    /// Coded bitstream in.
    Output,
    /// Decoded pictures out.
    Capture,
}

/// `VIDIOC_DECODER_CMD` commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// `V4L2_DEC_CMD_STOP`: decode everything queued, then mark the last
    /// CAPTURE buffer with `V4L2_BUF_FLAG_LAST`.
    Stop,
    /// `V4L2_DEC_CMD_START`: resume after a drain.
    Start,
}

/// The CAPTURE format as `VIDIOC_G_FMT` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureFormat {
    pub fourcc: u32,
    /// Coded size, which may be larger than the visible picture.
    pub width: u32,
    pub height: u32,
    pub num_planes: u8,
    pub bytes_per_line: u32,
}

/// A CAPTURE buffer allocated by the driver and exported as a dmabuf.
#[derive(Debug)]
pub struct ExportedBuffer {
    pub fd: OwnedFd,
    pub length: usize,
}

/// A CAPTURE buffer the driver handed back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoneBuffer {
    pub index: usize,
    /// The sequence number of the OUTPUT buffer it was decoded from, carried
    /// in the V4L2 timestamp.
    pub sequence: u64,
    pub bytes_used: usize,
    /// `V4L2_BUF_FLAG_ERROR`.
    pub error: bool,
    /// `V4L2_BUF_FLAG_LAST`.
    pub last: bool,
}

/// Result of a non-blocking `VIDIOC_DQBUF` on the CAPTURE queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dequeued {
    Buffer(DoneBuffer),
    /// Nothing ready (`EAGAIN`).
    Empty,
    /// The last buffer has been dequeued (`EPIPE`); nothing comes until the
    /// CAPTURE queue restarts or decoding resumes.
    Drained,
}

/// An event from `VIDIOC_DQEVENT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// `V4L2_EVENT_SOURCE_CHANGE` with `V4L2_EVENT_SRC_CH_RESOLUTION`: the
    /// CAPTURE queue needs new buffers.
    ResolutionChange,
    /// Any other event.
    Other,
}

/// Which V4L2 queues or events `poll` reported as ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadyFlags {
    pub event: bool,
    pub output: bool,
    pub capture: bool,
}

impl ReadyFlags {
    pub const ALL: Self = Self {
        event: true,
        output: true,
        capture: true,
    };
}

/// Result of waiting on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// One or more queues or events may be ready.
    Ready(ReadyFlags),
    TimedOut,
    /// Neither queue has work in flight, so nothing will become ready.
    Idle,
}

/// A failed V4L2 call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceError {
    pub operation: &'static str,
    pub errno: Errno,
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed: {}", self.operation, self.errno.desc())
    }
}

/// Shorthand for building a [`DeviceError`] from a failing call.
pub fn fail(operation: &'static str) -> impl FnOnce(Errno) -> DeviceError {
    move |errno| DeviceError { operation, errno }
}

/// A stateful V4L2 memory-to-memory decoder with MMAP buffers on both queues.
pub trait Device {
    /// `VIDIOC_SUBSCRIBE_EVENT` for `V4L2_EVENT_SOURCE_CHANGE`.
    fn subscribe_source_change(&mut self) -> Result<(), DeviceError>;

    /// `VIDIOC_S_FMT` on OUTPUT with the coded format, a size hint and the
    /// requested bitstream buffer size. Returns the coded format the driver
    /// chose.
    fn set_output_format(
        &mut self,
        fourcc: u32,
        width: u32,
        height: u32,
        buffer_size: u32,
    ) -> Result<u32, DeviceError>;

    /// `VIDIOC_S_CTRL` with `V4L2_CID_MPEG_VIDEO_DEC_DISPLAY_DELAY_ENABLE` and
    /// `V4L2_CID_MPEG_VIDEO_DEC_DISPLAY_DELAY` 0.
    fn set_zero_display_delay(&mut self) -> Result<(), DeviceError>;

    /// `VIDIOC_REQBUFS` on OUTPUT, then maps every buffer. Returns how many
    /// the driver allocated.
    fn request_output_buffers(&mut self, count: u32) -> Result<usize, DeviceError>;

    /// The mapped memory of an OUTPUT buffer.
    fn output_buffer(&mut self, index: usize) -> &mut [u8];

    /// `VIDIOC_QBUF` on OUTPUT, with `sequence` as the timestamp.
    fn queue_output(
        &mut self,
        index: usize,
        bytes_used: usize,
        sequence: u64,
    ) -> Result<(), DeviceError>;

    /// Non-blocking `VIDIOC_DQBUF` on OUTPUT.
    fn dequeue_output(&mut self) -> Result<Option<usize>, DeviceError>;

    /// `VIDIOC_G_FMT` on CAPTURE.
    fn capture_format(&mut self) -> Result<CaptureFormat, DeviceError>;

    /// `VIDIOC_ENUM_FMT` on CAPTURE.
    fn capture_pixel_formats(&mut self) -> Result<Vec<u32>, DeviceError>;

    /// `VIDIOC_S_FMT` on CAPTURE with a pixel format, keeping the rest.
    fn set_capture_pixel_format(&mut self, fourcc: u32) -> Result<CaptureFormat, DeviceError>;

    /// `VIDIOC_G_SELECTION` with `V4L2_SEL_TGT_COMPOSE`: the visible picture.
    fn visible_size(&mut self) -> Result<(u32, u32), DeviceError>;

    /// `V4L2_CID_MIN_BUFFERS_FOR_CAPTURE`.
    fn min_capture_buffers(&mut self) -> Result<u32, DeviceError>;

    /// Whether `VIDIOC_QUERYMENU` lists `V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN_10`
    /// in `V4L2_CID_MPEG_VIDEO_HEVC_PROFILE`, the profiles the decoder takes.
    fn lists_hevc_main_10(&mut self) -> Result<bool, DeviceError>;

    /// `VIDIOC_REQBUFS` on CAPTURE, then `VIDIOC_QUERYBUF` and
    /// `VIDIOC_EXPBUF` for every buffer.
    fn request_capture_buffers(&mut self, count: u32) -> Result<Vec<ExportedBuffer>, DeviceError>;

    /// `VIDIOC_REQBUFS` on CAPTURE with count 0.
    fn release_capture_buffers(&mut self) -> Result<(), DeviceError>;

    /// `VIDIOC_QBUF` on CAPTURE.
    fn queue_capture(&mut self, index: usize) -> Result<(), DeviceError>;

    /// Non-blocking `VIDIOC_DQBUF` on CAPTURE.
    fn dequeue_capture(&mut self) -> Result<Dequeued, DeviceError>;

    /// Non-blocking `VIDIOC_DQEVENT`.
    fn dequeue_event(&mut self) -> Result<Option<Event>, DeviceError>;

    fn stream_on(&mut self, queue: Queue) -> Result<(), DeviceError>;

    fn stream_off(&mut self, queue: Queue) -> Result<(), DeviceError>;

    fn command(&mut self, command: Command) -> Result<(), DeviceError>;

    /// Blocks until a buffer or event may be ready, or `timeout` passes.
    fn wait(&mut self, timeout: Duration) -> Result<Wait, DeviceError>;
}
