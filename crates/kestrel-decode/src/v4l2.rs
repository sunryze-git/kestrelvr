//! Stateful V4L2 memory-to-memory decoder, for the Steam Frame's Iris
//! hardware decoder.
//!
//! Bitstream goes into mmapped OUTPUT buffers. Decoded pictures come out of
//! CAPTURE buffers exported with `VIDIOC_EXPBUF` and handed to the renderer as
//! linear NV12 dmabufs, or P010 when the driver picks it for a 10-bit stream.
//! The behaviour follows WiVRn's `client/decoder/v4l2/v4l2_decoder.cpp`
//! (GPL-3.0-or-later) and the kernel's stateful decoder interface
//! (`Documentation/userspace-api/media/v4l/dev-decoder.rst`).

mod device;
#[cfg(test)]
mod fake;
mod ioctl;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use self::device::{
    CaptureFormat, Command, Dequeued, Device, DeviceError, DoneBuffer, Event, PIX_FMT_H264,
    PIX_FMT_HEVC, PIX_FMT_NV12, PIX_FMT_P010, Queue, Wait,
};
pub use self::ioctl::DeviceInfo;
use self::ioctl::IoctlDevice;
use crate::{
    AccessUnit, Codec, DecodeError, DecodedFrame, Decoder, Dmabuf, DmabufPlane, FrameStorage,
    contains_keyframe,
};

/// `DRM_FORMAT_NV12`, which has the same code as `V4L2_PIX_FMT_NV12`.
pub const DRM_FORMAT_NV12: u32 = PIX_FMT_NV12;
/// `DRM_FORMAT_P010`, which has the same code as `V4L2_PIX_FMT_P010`.
pub const DRM_FORMAT_P010: u32 = PIX_FMT_P010;
/// `DRM_FORMAT_MOD_LINEAR`.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Bitstream buffers. Decoding is synchronous, so one is in flight at a time
/// unless the decoder holds input.
const OUTPUT_BUFFERS: u32 = 4;

/// Smallest bitstream buffer requested; WiVRn uses the same floor.
const MIN_OUTPUT_BUFFER_SIZE: u32 = 4 << 20;

/// Decoded frames the renderer may hold at once: the one on screen, the one
/// waiting to be presented and one in composition, plus one spare. A frame
/// the renderer neither recycles nor holds among the newest this many is
/// taken back, since dropping a frame must be safe.
const RENDERER_FRAMES: u64 = 4;

/// CAPTURE buffers the driver needs queued when it does not report
/// `V4L2_CID_MIN_BUFFERS_FOR_CAPTURE`; the Iris driver's default.
const DEFAULT_MIN_CAPTURE_BUFFERS: u32 = 4;

/// How long [`Decoder::decode`] waits for the picture of its access unit.
/// A picture that takes longer is returned by a later call.
const FRAME_WAIT: Duration = Duration::from_millis(40);

/// How long [`Decoder::flush`] waits for the decoder to drain.
const DRAIN_WAIT: Duration = Duration::from_millis(500);

/// Options for [`V4l2Decoder::open`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V4l2Options {
    /// Video node to use. `None` picks the first `/dev/video*` node that is a
    /// multi-planar memory-to-memory decoder for the codec.
    pub device: Option<PathBuf>,
    /// Expected coded size, which sizes the bitstream buffers. The decoder
    /// reads the real size from the stream.
    pub coded_width: u32,
    /// See [`coded_width`](Self::coded_width).
    pub coded_height: u32,
}

impl Default for V4l2Options {
    /// The Steam Frame's panel size, 2160x2160 per eye.
    fn default() -> Self {
        Self {
            device: None,
            coded_width: 2160,
            coded_height: 2160,
        }
    }
}

/// Hardware H.264 and H.265 decoder on a V4L2 memory-to-memory device.
///
/// Each [`Decoder::decode`] call waits up to 40 ms for the picture of its
/// access unit, so a decoder that outputs pictures as soon as they are
/// decoded returns one frame per call. A decoder that holds pictures back
/// until more input arrives is detected, and calls then return as soon as
/// the held picture comes out. Frames are [`FrameStorage::Dmabuf`]s with two planes
/// in one buffer and a linear modifier. The renderer must finish with a frame
/// before four newer frames of the same decoder are returned, whether or not
/// it calls [`Decoder::recycle`].
pub struct V4l2Decoder {
    machine: Machine<IoctlDevice>,
}

impl V4l2Decoder {
    /// Opens a decoder for `codec`.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::Backend`] if no device decodes `codec` or the
    /// device rejects the setup.
    pub fn open(codec: Codec, options: &V4l2Options) -> Result<Self, DecodeError> {
        let device = IoctlDevice::open(coded_fourcc(codec), options.device.as_deref())
            .map_err(DecodeError::Backend)?;
        let info = device.info();
        tracing::info!(
            "V4L2 {codec:?} decoder on {} ({}, {})",
            info.path.display(),
            info.driver,
            info.card
        );
        Ok(Self {
            machine: Machine::new(device, codec, options)?,
        })
    }

    /// The video node in use.
    #[must_use]
    pub fn device(&self) -> &DeviceInfo {
        self.machine.device.info()
    }
}

impl Decoder for V4l2Decoder {
    fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        self.machine.decode(unit, output)
    }

    fn flush(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        self.machine.flush(output)
    }

    fn recycle(&mut self, frame: DecodedFrame) {
        self.machine.recycle(&frame);
    }
}

impl fmt::Debug for V4l2Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("V4l2Decoder")
            .field("device", self.device())
            .field("codec", &self.machine.codec)
            .finish_non_exhaustive()
    }
}

impl From<DeviceError> for DecodeError {
    fn from(error: DeviceError) -> Self {
        Self::Backend(error.to_string())
    }
}

fn coded_fourcc(codec: Codec) -> u32 {
    match codec {
        Codec::H264 => PIX_FMT_H264,
        Codec::H265 => PIX_FMT_HEVC,
    }
}

/// The decoder state machine over any [`Device`].
struct Machine<D: Device> {
    device: D,
    codec: Codec,
    free_output: Vec<usize>,
    output_count: usize,
    capture: Option<CaptureQueue>,
    /// Access units queued and not yet returned, oldest first.
    pending: VecDeque<Pending>,
    next_sequence: u64,
    /// Frames handed out so far; orders held CAPTURE buffers by age.
    delivered: u64,
    /// Newer access units queued when the last picture came out. A decoder
    /// that holds pictures back is not waited for.
    output_delay: usize,
    awaiting_keyframe: bool,
    /// A resolution change arrived; the CAPTURE queue is rebuilt once the
    /// buffer marked last comes back.
    resolution_change: bool,
    /// The buffer marked last has come back since the last drain started.
    drained: bool,
    /// A picture went wrong since the last call; reported as
    /// [`DecodeError::NeedKeyframe`].
    failure: Option<(u64, String)>,
}

struct CaptureQueue {
    drm_fourcc: u32,
    width: u32,
    height: u32,
    stride: u32,
    chroma_offset: u32,
    buffers: Vec<CaptureBuffer>,
}

struct CaptureBuffer {
    fd: OwnedFd,
    state: BufferState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BufferState {
    Queued,
    /// Handed to the renderer as the `delivered`th frame.
    Held {
        frame_id: u64,
        delivered: u64,
    },
}

struct Pending {
    sequence: u64,
    frame_id: u64,
    timestamp_us: u64,
    started: Instant,
}

impl<D: Device> Machine<D> {
    fn new(mut device: D, codec: Codec, options: &V4l2Options) -> Result<Self, DecodeError> {
        let fourcc = coded_fourcc(codec);
        device.subscribe_source_change()?;
        let buffer_size = options
            .coded_width
            .saturating_mul(options.coded_height)
            .max(MIN_OUTPUT_BUFFER_SIZE);
        let accepted = device.set_output_format(
            fourcc,
            options.coded_width,
            options.coded_height,
            buffer_size,
        )?;
        if accepted != fourcc {
            return Err(DecodeError::Backend(format!(
                "the V4L2 device does not take {codec:?} input"
            )));
        }
        match device.set_zero_display_delay() {
            Ok(()) => tracing::info!("V4L2 decoder accepted display delay 0"),
            Err(error) => tracing::info!(
                "V4L2 decoder display delay not set ({error}); it may hold pictures back"
            ),
        }
        let output_count = device.request_output_buffers(OUTPUT_BUFFERS)?;
        if output_count == 0 {
            return Err(DecodeError::Backend(
                "the V4L2 decoder allocated no OUTPUT buffers".to_owned(),
            ));
        }
        device.stream_on(Queue::Output)?;
        Ok(Self {
            device,
            codec,
            free_output: (0..output_count).collect(),
            output_count,
            capture: None,
            pending: VecDeque::new(),
            next_sequence: 1,
            delivered: 0,
            output_delay: 0,
            awaiting_keyframe: true,
            resolution_change: false,
            drained: false,
            failure: None,
        })
    }

    fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let first_new = output.len();
        let result = self.decode_unit(unit, output);
        if matches!(result, Err(DecodeError::NeedKeyframe { .. })) {
            // The caller drops every frame in flight when it asks for an IDR.
            for frame in output.drain(first_new..).collect::<Vec<_>>() {
                self.recycle(&frame);
            }
        }
        result
    }

    fn decode_unit(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let started = Instant::now();
        let deadline = started + FRAME_WAIT;
        self.service(output)?;
        self.report_failure()?;
        if self.awaiting_keyframe {
            if !contains_keyframe(self.codec, unit.data) {
                return Ok(());
            }
            self.awaiting_keyframe = false;
        }
        if unit.data.is_empty() {
            return Err(self.recover(unit.frame_id, "empty access unit".to_owned()));
        }

        let index = self.free_output_buffer(deadline, output)?;
        let buffer = self.device.output_buffer(index);
        if unit.data.len() > buffer.len() {
            let size = buffer.len();
            self.free_output.push(index);
            return Err(DecodeError::Backend(format!(
                "access unit of {} bytes does not fit the decoder's {size}-byte input buffer",
                unit.data.len()
            )));
        }
        buffer[..unit.data.len()].copy_from_slice(unit.data);
        let sequence = self.next_sequence;
        if let Err(error) = self.device.queue_output(index, unit.data.len(), sequence) {
            self.free_output.push(index);
            return Err(error.into());
        }
        self.next_sequence += 1;
        self.pending.push_back(Pending {
            sequence,
            frame_id: unit.frame_id,
            timestamp_us: unit.timestamp_us,
            started,
        });

        while self.failure.is_none() && self.pending.len() > self.output_delay {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match self.device.wait(remaining)? {
                Wait::Ready => self.service(output)?,
                Wait::TimedOut => break,
                Wait::Idle => {
                    self.service(output)?;
                    break;
                }
            }
        }
        self.report_failure()
    }

    fn flush(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        if self.capture.is_none() {
            // Nothing decoded yet: restarting OUTPUT drops the queued input.
            self.device.stream_off(Queue::Output)?;
            self.device.stream_on(Queue::Output)?;
            self.free_output = (0..self.output_count).collect();
        } else {
            self.device.command(Command::Stop)?;
            self.drained = false;
            let deadline = Instant::now() + DRAIN_WAIT;
            loop {
                self.service(output)?;
                if self.drained {
                    break;
                }
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|remaining| !remaining.is_zero())
                    .ok_or_else(|| {
                        DecodeError::Backend(format!(
                            "the V4L2 decoder did not drain within {} ms",
                            DRAIN_WAIT.as_millis()
                        ))
                    })?;
                self.device.wait(remaining)?;
            }
            self.device.command(Command::Start)?;
        }
        self.failure = None;
        self.pending.clear();
        self.awaiting_keyframe = true;
        Ok(())
    }

    fn recycle(&mut self, frame: &DecodedFrame) {
        if !matches!(frame.storage, FrameStorage::Dmabuf(_)) {
            return;
        }
        // The newest match, should a frame id repeat after a flush.
        let Some(index) = self.capture.as_ref().and_then(|capture| {
            (0..capture.buffers.len())
                .filter_map(|index| match capture.buffers[index].state {
                    BufferState::Held {
                        frame_id,
                        delivered,
                    } if frame_id == frame.frame_id => Some((delivered, index)),
                    _ => None,
                })
                .max()
                .map(|(_, index)| index)
        }) else {
            // From a CAPTURE queue that has since been rebuilt, or already
            // taken back.
            return;
        };
        if let Err(error) = self.requeue(index) {
            tracing::warn!("cannot return a V4L2 CAPTURE buffer: {error}");
        }
    }

    /// Takes everything the device has ready without blocking.
    fn service(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        while let Some(event) = self.device.dequeue_event()? {
            if event == Event::ResolutionChange {
                if self.capture.is_some() {
                    tracing::info!("V4L2 decoder resolution change");
                    self.resolution_change = true;
                } else {
                    self.configure_capture()?;
                }
            }
        }
        while let Some(index) = self.device.dequeue_output()? {
            self.free_output.push(index);
        }
        while self.capture.is_some() {
            match self.device.dequeue_capture()? {
                Dequeued::Buffer(done) => self.take_capture(done, output)?,
                Dequeued::Empty => break,
                Dequeued::Drained => {
                    self.on_last()?;
                    break;
                }
            }
        }
        Ok(())
    }

    fn take_capture(
        &mut self,
        done: DoneBuffer,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let decode_end = Instant::now();
        let Some(capture) = &self.capture else {
            return Ok(());
        };
        if done.index >= capture.buffers.len() {
            return Err(DecodeError::Backend(format!(
                "the V4L2 decoder returned CAPTURE buffer {} of {}",
                done.index,
                capture.buffers.len()
            )));
        }
        match self.take_pending(done.sequence) {
            Some(pending) if !done.error && done.bytes_used > 0 => {
                self.output_delay = self.pending.len();
                self.deliver(done.index, &pending, decode_end, output)?;
            }
            pending => {
                if let Some(pending) = pending {
                    let reason = if done.error {
                        "the decoder flagged the picture as corrupt"
                    } else {
                        "the decoder returned an empty picture"
                    };
                    self.fail(pending.frame_id, reason);
                }
                // A buffer marked last before a resolution change is freed
                // with the rest of the queue instead.
                if !(done.last && self.resolution_change) {
                    self.requeue(done.index)?;
                }
            }
        }
        if done.last {
            self.on_last()?;
        }
        Ok(())
    }

    /// Removes the pending entry for `sequence`. Entries before it got no
    /// picture, which breaks the reference chain.
    fn take_pending(&mut self, sequence: u64) -> Option<Pending> {
        if !self.pending.iter().any(|p| p.sequence == sequence) {
            return None;
        }
        while let Some(front) = self.pending.pop_front() {
            if front.sequence == sequence {
                return Some(front);
            }
            self.fail(front.frame_id, "the decoder returned no picture for it");
        }
        None
    }

    fn deliver(
        &mut self,
        index: usize,
        pending: &Pending,
        decode_end: Instant,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let Some(capture) = &mut self.capture else {
            return Ok(());
        };
        let fd = capture.buffers[index].fd.try_clone().map_err(|error| {
            DecodeError::Backend(format!("cannot duplicate a dmabuf descriptor: {error}"))
        })?;
        self.delivered += 1;
        capture.buffers[index].state = BufferState::Held {
            frame_id: pending.frame_id,
            delivered: self.delivered,
        };
        output.push(DecodedFrame {
            frame_id: pending.frame_id,
            timestamp_us: pending.timestamp_us,
            width: capture.width,
            height: capture.height,
            decode_start: pending.started,
            decode_end,
            storage: FrameStorage::Dmabuf(Dmabuf {
                fd,
                fourcc: capture.drm_fourcc,
                modifier: DRM_FORMAT_MOD_LINEAR,
                planes: vec![
                    DmabufPlane {
                        offset: 0,
                        stride: capture.stride,
                    },
                    DmabufPlane {
                        offset: capture.chroma_offset,
                        stride: capture.stride,
                    },
                ],
            }),
        });
        let stale: Vec<usize> = capture
            .buffers
            .iter()
            .enumerate()
            .filter(|(_, buffer)| {
                matches!(buffer.state, BufferState::Held { delivered, .. }
                    if delivered + RENDERER_FRAMES <= self.delivered)
            })
            .map(|(index, _)| index)
            .collect();
        for index in stale {
            self.requeue(index)?;
        }
        Ok(())
    }

    fn requeue(&mut self, index: usize) -> Result<(), DecodeError> {
        self.device.queue_capture(index)?;
        if let Some(capture) = &mut self.capture {
            capture.buffers[index].state = BufferState::Queued;
        }
        Ok(())
    }

    fn on_last(&mut self) -> Result<(), DecodeError> {
        self.drained = true;
        if self.resolution_change {
            self.resolution_change = false;
            self.device.stream_off(Queue::Capture)?;
            // Frames the renderer still holds keep their dmabufs alive; the
            // driver orphans the buffers instead of freeing them.
            self.capture = None;
            self.device.release_capture_buffers()?;
            self.configure_capture()?;
        }
        Ok(())
    }

    /// Sets up the CAPTURE queue for the stream the decoder has just parsed.
    fn configure_capture(&mut self) -> Result<(), DecodeError> {
        let format = self.capture_format()?;
        if format.num_planes != 1 || format.bytes_per_line == 0 {
            return Err(DecodeError::Backend(format!(
                "the V4L2 decoder reports {} memory planes and a {}-byte stride; \
                 one plane with a stride is needed",
                format.num_planes, format.bytes_per_line
            )));
        }
        let (width, height) = self.device.visible_size().unwrap_or_else(|error| {
            tracing::debug!("{error}; using the coded size");
            (format.width, format.height)
        });
        let min_buffers = self.device.min_capture_buffers().unwrap_or_else(|error| {
            tracing::debug!("{error}; assuming {DEFAULT_MIN_CAPTURE_BUFFERS}");
            DEFAULT_MIN_CAPTURE_BUFFERS
        });
        #[expect(clippy::cast_possible_truncation, reason = "RENDERER_FRAMES is 4")]
        let exported = self
            .device
            .request_capture_buffers(min_buffers + RENDERER_FRAMES as u32)?;
        if exported.is_empty() {
            return Err(DecodeError::Backend(
                "the V4L2 decoder allocated no CAPTURE buffers".to_owned(),
            ));
        }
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
        self.capture = Some(CaptureQueue {
            drm_fourcc: format.fourcc,
            width,
            height,
            stride,
            chroma_offset,
            buffers: exported
                .into_iter()
                .map(|buffer| CaptureBuffer {
                    fd: buffer.fd,
                    state: BufferState::Queued,
                })
                .collect(),
        });
        for index in 0..count {
            self.device.queue_capture(index)?;
        }
        self.device.stream_on(Queue::Capture)?;
        self.drained = false;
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
        Ok(())
    }

    /// The CAPTURE format, switched to NV12 if the driver proposed something
    /// other than NV12 or P010.
    fn capture_format(&mut self) -> Result<CaptureFormat, DecodeError> {
        let format = self.device.capture_format()?;
        if matches!(format.fourcc, PIX_FMT_NV12 | PIX_FMT_P010) {
            return Ok(format);
        }
        let offered = self.device.capture_pixel_formats()?;
        if !offered.contains(&PIX_FMT_NV12) {
            let names: Vec<String> = offered
                .iter()
                .map(|fourcc| String::from_utf8_lossy(&fourcc.to_le_bytes()).into_owned())
                .collect();
            return Err(DecodeError::Backend(format!(
                "the V4L2 decoder offers {} output, not NV12 or P010",
                names.join(", ")
            )));
        }
        let format = self.device.set_capture_pixel_format(PIX_FMT_NV12)?;
        if format.fourcc == PIX_FMT_NV12 {
            Ok(format)
        } else {
            Err(DecodeError::Backend(
                "the V4L2 decoder did not accept NV12 output".to_owned(),
            ))
        }
    }

    /// Returns a free OUTPUT buffer, waiting until `deadline` for the device
    /// to give one back.
    fn free_output_buffer(
        &mut self,
        deadline: Instant,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<usize, DecodeError> {
        loop {
            if let Some(index) = self.free_output.pop() {
                return Ok(index);
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero());
            let Some(remaining) = remaining else {
                return Err(DecodeError::Backend(format!(
                    "the V4L2 decoder kept all {} input buffers for {} ms",
                    self.output_count,
                    FRAME_WAIT.as_millis()
                )));
            };
            self.device.wait(remaining)?;
            self.service(output)?;
        }
    }

    fn fail(&mut self, frame_id: u64, reason: &str) {
        if self.failure.is_none() {
            self.failure = Some((frame_id, reason.to_owned()));
        }
    }

    fn report_failure(&mut self) -> Result<(), DecodeError> {
        match self.failure.take() {
            Some((frame_id, reason)) => Err(self.recover(frame_id, reason)),
            None => Ok(()),
        }
    }

    /// Forgets the input in flight and waits for the next keyframe. Pictures
    /// of that input still coming out of the decoder are requeued unseen.
    fn recover(&mut self, frame_id: u64, reason: String) -> DecodeError {
        self.pending.clear();
        self.awaiting_keyframe = true;
        DecodeError::NeedKeyframe { frame_id, reason }
    }
}

impl<D: Device> Drop for Machine<D> {
    fn drop(&mut self) {
        for queue in [Queue::Capture, Queue::Output] {
            if let Err(error) = self.device.stream_off(queue) {
                tracing::debug!("{error}");
            }
        }
    }
}
