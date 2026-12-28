//! A CAPTURE allocation and the dmabufs exported from it.

use std::collections::HashSet;
use std::os::fd::{AsFd as _, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use super::device::{CaptureFormat, Device, ExportedBuffer, PIX_FMT_NV12, PIX_FMT_P010, Queue};
use super::fourcc_name;
use super::pictures::Pending;
use crate::frame::DmabufRelease;
use crate::{
    Codec, DRM_FORMAT_MOD_LINEAR, DecodeError, DecodedFrame, Dmabuf, DmabufPlane, FrameStorage,
};

/// Four frames waiting for display, one on screen, one being recycled,
/// one replacement arriving before its predecessor is returned, and one spare.
pub(super) const RENDERER_FRAMES: u32 = 8;

/// CAPTURE buffers the driver needs queued when it does not report
/// `V4L2_CID_MIN_BUFFERS_FOR_CAPTURE`; the Iris driver's default.
const DEFAULT_MIN_CAPTURE_BUFFERS: u32 = 4;

pub(super) struct CaptureQueue {
    drm_fourcc: u32,
    width: u32,
    height: u32,
    stride: u32,
    chroma_offset: u32,
    buffers: Vec<OwnedFd>,
    // Each allocation has its own mask. Dropping an old frame after a
    // resolution change cannot release a buffer in the new queue.
    released: Arc<[AtomicU64]>,
    /// A source change takes effect only after LAST on this queue.
    pub(super) retiring: bool,
}

impl CaptureQueue {
    pub(super) fn start(
        device: &mut impl Device,
        codec: Codec,
        stream_visible: Option<(u32, u32)>,
    ) -> Result<Self, DecodeError> {
        let format = capture_format(device, codec)?;
        if format.num_planes != 1 || format.bytes_per_line == 0 {
            return Err(DecodeError::Backend(format!(
                "the V4L2 decoder reports {} memory planes and a {}-byte stride; \
                 one plane with a stride is needed",
                format.num_planes, format.bytes_per_line
            )));
        }
        let reported = device.visible_size().unwrap_or_else(|error| {
            tracing::debug!("{error}; using the coded size");
            (format.width, format.height)
        });
        // Iris on SteamOS 0.5.10 reports H.265's coded size as the visible
        // one, ignoring the SPS conformance window, so the stream's own size
        // wins where it fits.
        let (width, height) = stream_visible
            .filter(|&(width, height)| width <= format.width && height <= format.height)
            .unwrap_or(reported);
        let min_buffers = device.min_capture_buffers().unwrap_or_else(|error| {
            tracing::debug!("{error}; assuming {DEFAULT_MIN_CAPTURE_BUFFERS}");
            DEFAULT_MIN_CAPTURE_BUFFERS
        });
        let exported = device.request_capture_buffers(min_buffers + RENDERER_FRAMES)?;
        if exported.is_empty() {
            return Err(DecodeError::Backend(
                "the V4L2 decoder allocated no CAPTURE buffers".to_owned(),
            ));
        }
        ensure_distinct_inodes(&exported)?;
        let stride = format.bytes_per_line;
        let chroma_offset = stride.checked_mul(format.height);
        let needed = chroma_offset
            .and_then(|offset| offset.checked_add(stride.checked_mul(format.height.div_ceil(2))?));
        let (Some(chroma_offset), Some(needed)) = (chroma_offset, needed) else {
            return Err(DecodeError::Backend(format!(
                "the V4L2 decoder reports an impossible {}x{} layout",
                format.width, format.height
            )));
        };
        if let Some(short) = exported
            .iter()
            .find(|buffer| buffer.length < needed as usize)
        {
            return Err(DecodeError::Backend(format!(
                "V4L2 CAPTURE buffers hold {} bytes; {}x{} at stride {stride} needs {needed}",
                short.length, format.width, format.height
            )));
        }
        let count = exported.len();
        let released: Arc<[AtomicU64]> =
            (0..count.div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
        for index in 0..count {
            device.queue_capture(index)?;
        }
        device.stream_on(Queue::Capture)?;
        tracing::info!(
            "V4L2 decoder output: {width}x{height} {}, coded {}x{}, stride {stride}, {count} buffers",
            if format.fourcc == PIX_FMT_P010 {
                "P010"
            } else {
                "NV12"
            },
            format.width,
            format.height,
        );
        Ok(Self {
            // V4L2 and DRM share the codes of NV12 and P010.
            drm_fourcc: format.fourcc,
            width,
            height,
            stride,
            chroma_offset,
            buffers: exported.into_iter().map(|buffer| buffer.fd).collect(),
            released,
            retiring: false,
        })
    }

    pub(super) fn retire(self, device: &mut impl Device) -> Result<(), DecodeError> {
        device.stream_off(Queue::Capture)?;
        drop(self);
        device.release_capture_buffers()?;
        Ok(())
    }

    pub(super) fn check_index(&self, index: usize) -> Result<(), DecodeError> {
        if index >= self.buffers.len() {
            return Err(DecodeError::Backend(format!(
                "the V4L2 decoder returned CAPTURE buffer {index} of {}",
                self.buffers.len()
            )));
        }
        Ok(())
    }

    pub(super) fn frame(
        &self,
        index: usize,
        pending: &Pending,
        decode_end: Instant,
    ) -> Result<DecodedFrame, DecodeError> {
        let fd = self.buffers[index].try_clone().map_err(|error| {
            DecodeError::Backend(format!("cannot duplicate a dmabuf descriptor: {error}"))
        })?;
        Ok(DecodedFrame {
            frame_id: pending.frame_id,
            timestamp_us: pending.timestamp_us,
            width: self.width,
            height: self.height,
            decode_start: pending.started,
            decode_end,
            storage: FrameStorage::Dmabuf(Dmabuf {
                fd,
                fourcc: self.drm_fourcc,
                modifier: DRM_FORMAT_MOD_LINEAR,
                planes: vec![
                    DmabufPlane {
                        offset: 0,
                        stride: self.stride,
                    },
                    DmabufPlane {
                        offset: self.chroma_offset,
                        stride: self.stride,
                    },
                ],
                _release: Some(DmabufRelease::new(Arc::clone(&self.released), index)),
            }),
        })
    }

    pub(super) fn recycle(&self, device: &mut impl Device) -> Result<(), DecodeError> {
        for (word, released) in self.released.iter().enumerate() {
            if released.load(Ordering::Relaxed) == 0 {
                continue;
            }
            let mut bits = released.swap(0, Ordering::AcqRel);
            while bits != 0 {
                let index = word * 64 + bits.trailing_zeros() as usize;
                if let Err(error) = device.queue_capture(index) {
                    // Retry this buffer and the unprocessed bits on the next call.
                    released.fetch_or(bits, Ordering::Release);
                    return Err(error.into());
                }
                bits &= bits - 1;
            }
        }
        Ok(())
    }
}

/// The CAPTURE format. A 10-bit codec must come out as P010, which is
/// asked for if the driver proposes another format, as Iris proposes its
/// compressed Q10C for AV1 10-bit. For other codecs a format other than
/// NV12 or P010 is switched to NV12, or else P010, since a driver may
/// refuse NV12 for a 10-bit stream.
fn capture_format(device: &mut impl Device, codec: Codec) -> Result<CaptureFormat, DecodeError> {
    let wanted: &[u32] = if codec.is_ten_bit() {
        &[PIX_FMT_P010]
    } else {
        &[PIX_FMT_NV12, PIX_FMT_P010]
    };
    let proposed = device.capture_format()?;
    if wanted.contains(&proposed.fourcc) {
        return Ok(proposed);
    }
    let offered = device.capture_pixel_formats()?;
    for &fourcc in wanted {
        if offered.contains(&fourcc) {
            let format = device.set_capture_pixel_format(fourcc)?;
            if format.fourcc == fourcc {
                return Ok(format);
            }
        }
    }
    let names: Vec<String> = offered.iter().map(|fourcc| fourcc_name(*fourcc)).collect();
    Err(DecodeError::Backend(if codec.is_ten_bit() {
        let refusal = if offered.contains(&PIX_FMT_P010) {
            "did not switch to P010"
        } else {
            "offers no P010 output"
        };
        format!(
            "the V4L2 decoder gives {} pictures for {} and {refusal} (it offers {})",
            fourcc_name(proposed.fourcc),
            codec,
            names.join(", ")
        )
    } else {
        format!(
            "the V4L2 decoder offers {} output and accepted neither NV12 nor P010",
            names.join(", ")
        )
    }))
}

/// `kestrel-client` tells dmabufs apart by inode, which a kernel that gives
/// them all one inode would make every frame look like the first.
fn ensure_distinct_inodes(buffers: &[ExportedBuffer]) -> Result<(), DecodeError> {
    let mut seen = HashSet::new();
    for buffer in buffers {
        let stat = nix::sys::stat::fstat(buffer.fd.as_fd()).map_err(|error| {
            DecodeError::Backend(format!("cannot stat a V4L2 CAPTURE dmabuf: {error}"))
        })?;
        if !seen.insert((stat.st_dev, stat.st_ino)) {
            return Err(DecodeError::Backend(
                "the kernel gives two V4L2 CAPTURE dmabufs the same inode, so frames cannot be \
                 told apart by buffer; use a kernel that numbers each dmabuf"
                    .to_owned(),
            ));
        }
    }
    Ok(())
}
