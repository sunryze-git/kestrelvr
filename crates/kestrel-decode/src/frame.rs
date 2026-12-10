use std::ffi::c_void;
use std::fmt;
use std::os::fd::OwnedFd;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A decoded picture and the metadata of the access unit it came from.
#[derive(Debug)]
pub struct DecodedFrame {
    /// [`AccessUnit::frame_id`](crate::AccessUnit::frame_id) of the input.
    pub frame_id: u64,
    /// [`AccessUnit::timestamp_us`](crate::AccessUnit::timestamp_us) of the
    /// input.
    pub timestamp_us: u64,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// When the backend received the access unit.
    pub decode_start: Instant,
    /// When this frame was ready for the renderer, including any wait inside
    /// the decoder and any conversion to the output layout.
    pub decode_end: Instant,
    /// Where the pixels are.
    pub storage: FrameStorage,
}

impl DecodedFrame {
    /// Time from [`decode_start`](Self::decode_start) to
    /// [`decode_end`](Self::decode_end).
    #[must_use]
    pub fn decode_time(&self) -> Duration {
        self.decode_end.saturating_duration_since(self.decode_start)
    }
}

/// Memory holding a decoded picture.
///
/// Software decoders produce [`Cpu`](Self::Cpu) planes that the renderer
/// uploads. Hardware decoders hand out buffers the GPU imports without a copy.
#[derive(Debug)]
#[non_exhaustive]
pub enum FrameStorage {
    /// NV12 planes in system memory.
    Cpu(Nv12Planes),
    /// P010 planes in system memory, from a 10-bit stream.
    CpuP010(P010Planes),
    /// Linux dmabuf, from V4L2.
    Dmabuf(Dmabuf),
    /// Android hardware buffer, from `MediaCodec`.
    HardwareBuffer(HardwareBuffer),
}

/// 8-bit 4:2:0 picture in two planes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Nv12Planes {
    /// Luma, `height` rows of `y_stride` bytes.
    pub y: Vec<u8>,
    /// Interleaved Cb and Cr, `height / 2` rows of `uv_stride` bytes.
    pub uv: Vec<u8>,
    /// Bytes per luma row.
    pub y_stride: usize,
    /// Bytes per chroma row.
    pub uv_stride: usize,
}

/// 10-bit 4:2:0 picture in two planes, laid out as `DRM_FORMAT_P010`: each
/// sample is a little-endian `u16` holding the value in its top 10 bits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct P010Planes {
    /// Luma, `height` rows of `y_stride` bytes.
    pub y: Vec<u8>,
    /// Interleaved Cb and Cr, `height / 2` rows of `uv_stride` bytes.
    pub uv: Vec<u8>,
    /// Bytes per luma row.
    pub y_stride: usize,
    /// Bytes per chroma row.
    pub uv_stride: usize,
}

/// One plane of a [`Dmabuf`].
#[derive(Debug)]
pub struct DmabufPlane {
    /// Offset of the plane in the buffer.
    pub offset: u32,
    /// Bytes per row.
    pub stride: u32,
}

/// `DRM_FORMAT_NV12`: 8-bit 4:2:0, a luma plane and an interleaved chroma plane.
pub const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");
/// `DRM_FORMAT_P010`: NV12's layout with 16-bit samples, 10 bits used.
pub const DRM_FORMAT_P010: u32 = u32::from_le_bytes(*b"P010");
/// `DRM_FORMAT_MOD_LINEAR`: rows of pixels, no tiling or compression.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Marks a V4L2 CAPTURE buffer index as released in a shared bitmask when
/// the [`Dmabuf`] holding it is dropped.
pub(crate) struct DmabufRelease {
    released: Arc<[AtomicU64]>,
    index: usize,
}

impl DmabufRelease {
    #[cfg(feature = "v4l2")]
    pub(crate) fn new(released: Arc<[AtomicU64]>, index: usize) -> Self {
        Self { released, index }
    }
}

impl Drop for DmabufRelease {
    fn drop(&mut self) {
        let word = self.index / 64;
        let bit = 1u64 << (self.index % 64);
        self.released[word].fetch_or(bit, Ordering::Release);
    }
}

/// Decoded picture in a dmabuf, importable as Vulkan external memory.
///
/// A decoder may write into the buffer again once the `Dmabuf` is dropped.
pub struct Dmabuf {
    /// Buffer file descriptor.
    pub fd: OwnedFd,
    /// DRM fourcc of the pixel layout.
    pub fourcc: u32,
    /// DRM format modifier.
    pub modifier: u64,
    /// Plane layout.
    pub planes: Vec<DmabufPlane>,
    /// Hands the buffer back to the decoder when dropped.
    pub(crate) _release: Option<DmabufRelease>,
}

impl Dmabuf {
    /// Describes a buffer that nothing writes into while the value lives.
    #[must_use]
    pub fn new(fd: OwnedFd, fourcc: u32, modifier: u64, planes: Vec<DmabufPlane>) -> Self {
        Self {
            fd,
            fourcc,
            modifier,
            planes,
            _release: None,
        }
    }
}

impl fmt::Debug for Dmabuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dmabuf")
            .field("fd", &self.fd)
            .field("fourcc", &self.fourcc)
            .field("modifier", &self.modifier)
            .field("planes", &self.planes)
            .finish_non_exhaustive()
    }
}

/// Reference to an `AHardwareBuffer`, importable as Vulkan external memory.
///
/// Dropping the value drops the release guard the backend supplied.
pub struct HardwareBuffer {
    raw: NonNull<c_void>,
    _release: Box<dyn Send>,
}

impl HardwareBuffer {
    /// Wraps an `AHardwareBuffer` pointer.
    ///
    /// # Safety
    ///
    /// `raw` must point to a live `AHardwareBuffer` that stays valid until
    /// `release` is dropped, and dropping `release` must give up the reference
    /// that keeps it alive. `AHardwareBuffer` is reference counted and usable
    /// from any thread.
    #[must_use]
    pub unsafe fn new(raw: NonNull<c_void>, release: Box<dyn Send>) -> Self {
        Self {
            raw,
            _release: release,
        }
    }

    /// A value with a dangling pointer, for tests and internal benchmarks that
    /// check only when the release guard drops.
    pub(crate) fn without_buffer(release: Box<dyn Send>) -> Self {
        Self {
            raw: NonNull::dangling(),
            _release: release,
        }
    }

    /// The `AHardwareBuffer*`.
    #[must_use]
    pub fn as_ptr(&self) -> *mut c_void {
        self.raw.as_ptr()
    }
}

// SAFETY: `HardwareBuffer::new` requires a pointer that is valid from any
// thread, and the release guard is `Send`.
unsafe impl Send for HardwareBuffer {}

impl fmt::Debug for HardwareBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HardwareBuffer").field(&self.raw).finish()
    }
}
