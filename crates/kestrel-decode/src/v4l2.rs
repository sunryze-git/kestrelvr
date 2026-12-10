//! Stateful V4L2 memory-to-memory decoder, for the Steam Frame's Iris
//! hardware decoder.
//!
//! Bitstream goes into mmapped OUTPUT buffers. Decoded pictures come out of
//! CAPTURE buffers exported with `VIDIOC_EXPBUF` and handed to the renderer as
//! linear NV12 dmabufs, or P010 for H.265 Main 10 and AV1 10-bit and where
//! the driver picks it for a 10-bit stream.
//! The behaviour follows WiVRn's `client/decoder/v4l2/v4l2_decoder.cpp`
//! (GPL-3.0-or-later) and the kernel's stateful decoder interface
//! (`Documentation/userspace-api/media/v4l/dev-decoder.rst`).

mod device;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod fake;
mod ioctl;
#[cfg(test)]
mod tests;

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::os::fd::{AsFd as _, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use self::device::{
    CaptureFormat, Command, Dequeued, Device, DeviceError, DoneBuffer, Event, ExportedBuffer,
    PIX_FMT_AV1, PIX_FMT_H264, PIX_FMT_HEVC, PIX_FMT_NV12, PIX_FMT_P010, Queue, ReadyFlags, Wait,
};
pub use self::ioctl::DeviceInfo;
use self::ioctl::IoctlDevice;
use crate::frame::DmabufRelease;
use crate::{
    AccessUnit, Codec, DRM_FORMAT_MOD_LINEAR, DecodeError, DecodedFrame, Decoder, Dmabuf,
    DmabufPlane, FrameStorage, contains_keyframe, h265_sps,
};

/// Bitstream buffers. Decoding is synchronous, so one is in flight at a time
/// unless the decoder holds input.
const OUTPUT_BUFFERS: u32 = 4;

/// Smallest bitstream buffer requested; WiVRn uses the same floor.
const MIN_OUTPUT_BUFFER_SIZE: u32 = 4 << 20;

/// CAPTURE buffers allocated beyond the driver's minimum, for decoded frames
/// the renderer holds: `kestrel-client` keeps up to four per eye waiting for
/// their display time, one on screen and one on its way back, and its worker
/// delivers a new frame before it recycles the one that frame superseded. The
/// last two buffers are margin. While the renderer holds more, the decoder
/// waits for buffers.
const RENDERER_FRAMES: u32 = 8;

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

/// Hardware H.264, H.265 and AV1 decoder on a V4L2 memory-to-memory device.
///
/// Each [`Decoder::decode`] call waits up to 40 ms for the picture of its
/// access unit, so a decoder that outputs pictures as soon as they are
/// decoded returns one frame per call. A decoder that holds pictures back
/// until more input arrives is detected, and calls then return as soon as
/// the held picture comes out. Frames are [`FrameStorage::Dmabuf`]s with two planes
/// in one buffer and a linear modifier. A frame's buffer goes back to the
/// driver when the frame is recycled or dropped, and not before.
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

    /// Whether the device [`open`](Self::open) picks for `codec` decodes it,
    /// into P010 dmabufs for a 10-bit codec.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::Backend`] if no device takes `codec`'s input or
    /// a query fails.
    pub fn decodes(codec: Codec, options: &V4l2Options) -> Result<bool, DecodeError> {
        let mut device = IoctlDevice::open(coded_fourcc(codec), options.device.as_deref())
            .map_err(DecodeError::Backend)?;
        decodes(&mut device, codec, options)
    }
}

/// Whether `device` takes `codec`'s input and, for a 10-bit codec, offers
/// P010 on its CAPTURE queue. H.265 Main 10 must also be in the profile menu.
fn decodes<D: Device>(
    device: &mut D,
    codec: Codec,
    options: &V4l2Options,
) -> Result<bool, DecodeError> {
    let fourcc = coded_fourcc(codec);
    let accepted = device.set_output_format(
        fourcc,
        options.coded_width,
        options.coded_height,
        MIN_OUTPUT_BUFFER_SIZE,
    )?;
    if accepted != fourcc {
        return Ok(false);
    }
    if !codec.is_ten_bit() {
        return Ok(true);
    }
    let profile = codec != Codec::H265Main10 || device.lists_hevc_main_10()?;
    let p010 = device.capture_pixel_formats()?.contains(&PIX_FMT_P010);
    tracing::debug!("V4L2 {codec}: profile listed: {profile}; P010 output offered: {p010}");
    Ok(profile && p010)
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

    fn poll(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        self.machine.poll(output)
    }

    fn recycle(&mut self, frame: DecodedFrame) {
        drop(frame);
        self.machine.requeue_released();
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
        Codec::H265 | Codec::H265Main10 => PIX_FMT_HEVC,
        Codec::Av1 | Codec::Av1TenBit => PIX_FMT_AV1,
    }
}

/// How an access unit is queued; see [`Pending`].
#[derive(Clone, Copy)]
struct Queued {
    discard: bool,
    restart: bool,
}

/// The decoder state machine over any [`Device`].
pub(crate) struct Machine<D: Device> {
    pub(crate) device: D,
    codec: Codec,
    free_output: Vec<usize>,
    output_count: usize,
    capture: Option<CaptureQueue>,
    /// Access units queued and not yet returned, oldest first.
    pending: VecDeque<Pending>,
    next_sequence: u64,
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
    /// The visible size of the latest H.265 sequence parameter set.
    stream_visible: Option<(u32, u32)>,
}

struct CaptureQueue {
    drm_fourcc: u32,
    width: u32,
    height: u32,
    stride: u32,
    chroma_offset: u32,
    buffers: Vec<CaptureBuffer>,
    /// Bitmask of CAPTURE buffer indices whose [`Dmabuf`] has been dropped.
    /// Replacing the queue drops this `Arc`, so frames from an old queue never
    /// requeue into the new one.
    released: Arc<[AtomicU64]>,
}

impl CaptureQueue {
    fn take_released_word(&self, word: usize) -> u64 {
        if self.released[word].load(Ordering::Relaxed) == 0 {
            return 0;
        }
        self.released[word].swap(0, Ordering::AcqRel)
    }
}

struct CaptureBuffer {
    fd: OwnedFd,
    state: BufferState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BufferState {
    Queued,
    /// Handed to the renderer in a frame that has not been dropped yet.
    Held,
}

struct Pending {
    sequence: u64,
    frame_id: u64,
    timestamp_us: u64,
    started: Instant,
    /// A copy decoded only to prime the decoder; its picture is dropped.
    discard: bool,
    /// The keyframe decoding restarts from, after opening or after a lost
    /// picture.
    restart: bool,
}

impl<D: Device> Machine<D> {
    pub(crate) fn new(
        mut device: D,
        codec: Codec,
        options: &V4l2Options,
    ) -> Result<Self, DecodeError> {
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
            pending: VecDeque::with_capacity(output_count),
            next_sequence: 1,
            output_delay: 0,
            awaiting_keyframe: true,
            resolution_change: false,
            drained: false,
            failure: None,
            stream_visible: None,
        })
    }

    pub(crate) fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let first_new = output.len();
        let result = self.decode_unit(unit, output);
        if matches!(result, Err(DecodeError::NeedKeyframe { .. })) {
            // The caller drops every frame in flight when it asks for an IDR.
            output.truncate(first_new);
            self.requeue_released();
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
        let active = !self.pending.is_empty() || self.resolution_change || self.awaiting_keyframe;
        self.service_ready(
            ReadyFlags {
                event: self.capture.is_none() || active,
                output: self.free_output.len() < self.output_count,
                capture: self.capture.is_some() && active,
            },
            output,
        )?;
        self.report_failure()?;
        let restart = self.awaiting_keyframe;
        if restart {
            if !contains_keyframe(self.codec, unit.data) {
                return Ok(());
            }
            self.awaiting_keyframe = false;
        }
        if unit.data.is_empty() {
            return Err(self.recover(unit.frame_id, "empty access unit".to_owned()));
        }
        if matches!(self.codec, Codec::H265 | Codec::H265Main10)
            && let Some(size) = h265_sps::visible_size(unit.data)
        {
            self.stream_visible = Some(size);
        }
        // Iris on SteamOS 0.5.10 (kernel 7.2) sometimes corrupts the first
        // AV1 keyframe it decodes before the CAPTURE queue exists, and every
        // picture predicted from it. A second decode of that keyframe once
        // the queue runs comes out right (docs/results/frame-av1.md).
        if self.codec.is_av1() && self.capture.is_none() {
            let priming = Queued {
                discard: true,
                restart,
            };
            self.queue_and_wait(unit, started, priming, deadline, output)?;
            let started = Instant::now();
            let deadline = started + FRAME_WAIT;
            let queued = Queued {
                discard: false,
                restart,
            };
            return self.queue_and_wait(unit, started, queued, deadline, output);
        }
        let queued = Queued {
            discard: false,
            restart,
        };
        self.queue_and_wait(unit, started, queued, deadline, output)
    }

    /// Queues `unit` and waits until `deadline` for its picture.
    fn queue_and_wait(
        &mut self,
        unit: &AccessUnit<'_>,
        started: Instant,
        queued: Queued,
        deadline: Instant,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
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
            discard: queued.discard,
            restart: queued.restart,
        });

        while self.failure.is_none() && self.pending.len() > self.output_delay {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match self.device.wait(remaining)? {
                Wait::Ready(ready) => self.service_ready(ready, output)?,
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
            let mut ready = ReadyFlags::ALL;
            loop {
                self.service_ready(ready, output)?;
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
                ready = match self.device.wait(remaining)? {
                    Wait::Ready(flags) => flags,
                    Wait::Idle | Wait::TimedOut => ReadyFlags::ALL,
                };
            }
            self.device.command(Command::Start)?;
        }
        self.failure = None;
        self.pending.clear();
        self.awaiting_keyframe = true;
        Ok(())
    }

    pub(crate) fn poll(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let first_new = output.len();
        let result = self.service(output).and_then(|()| self.report_failure());
        if matches!(result, Err(DecodeError::NeedKeyframe { .. })) {
            output.truncate(first_new);
            self.requeue_released();
        }
        result
    }

    /// Requeues the CAPTURE buffers of frames dropped since the last call.
    pub(crate) fn requeue_released(&mut self) {
        if let Err(error) = self.try_requeue_released() {
            tracing::warn!("cannot return a V4L2 CAPTURE buffer: {error}");
        }
    }

    fn try_requeue_released(&mut self) -> Result<(), DecodeError> {
        let Some(words) = self.capture.as_ref().map(|capture| capture.released.len()) else {
            return Ok(());
        };
        for word in 0..words {
            let Some(mut bits) = self
                .capture
                .as_ref()
                .map(|capture| capture.take_released_word(word))
            else {
                return Ok(());
            };
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let mask = 1u64 << bit;
                bits &= !mask;
                let index = word * 64 + bit;
                let held = self.capture.as_ref().is_some_and(|capture| {
                    capture
                        .buffers
                        .get(index)
                        .is_some_and(|buffer| buffer.state == BufferState::Held)
                });
                if held && let Err(error) = self.requeue(index) {
                    if let Some(capture) = &self.capture {
                        capture.released[word].fetch_or(bits | mask, Ordering::Release);
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Takes everything the device has ready without blocking.
    fn service(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        self.service_ready(ReadyFlags::ALL, output)
    }

    /// Takes what `ready` says the device has available without blocking.
    fn service_ready(
        &mut self,
        ready: ReadyFlags,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        self.try_requeue_released()?;
        let mut check_capture = ready.capture;
        if ready.event {
            while let Some(event) = self.device.dequeue_event()? {
                if event == Event::ResolutionChange {
                    if self.capture.is_some() {
                        tracing::info!("V4L2 decoder resolution change");
                        self.resolution_change = true;
                        check_capture = true;
                    } else {
                        self.configure_capture()?;
                        check_capture = true;
                    }
                }
            }
        }
        if ready.output {
            while let Some(index) = self.device.dequeue_output()? {
                self.free_output.push(index);
            }
        }
        if check_capture {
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
            Some(pending) if !pending.discard && !done.error && done.bytes_used > 0 => {
                self.output_delay = self.pending.len();
                self.deliver(done.index, &pending, decode_end, output)?;
            }
            pending => {
                // Iris returns a picture it failed with timestamp 0, which
                // matches no input, so it is charged to the oldest input
                // still waiting. After a broken AV1 frame it fails every
                // frame up to the next keyframe this way. It may also
                // return one such picture beside a good one for the keyframe
                // decoding restarts from, which is therefore not charged.
                let failed = pending.or_else(|| {
                    let charged = self.pending.front().is_some_and(|front| !front.restart);
                    (done.error && charged)
                        .then(|| self.pending.pop_front())
                        .flatten()
                });
                // A discarded copy may come back empty and flagged.
                if let Some(pending) = failed.filter(|pending| !pending.discard) {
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
        let front = self.pending.front()?;
        if front.sequence == sequence {
            return self.pending.pop_front();
        }
        if sequence < front.sequence {
            return None;
        }
        let position = self.pending.iter().position(|p| p.sequence == sequence)?;
        for _ in 0..position {
            if let Some(skipped) = self.pending.pop_front()
                && !skipped.discard
            {
                self.fail(skipped.frame_id, "the decoder returned no picture for it");
            }
        }
        self.pending.pop_front()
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
        capture.buffers[index].state = BufferState::Held;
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
                _release: Some(DmabufRelease::new(Arc::clone(&capture.released), index)),
            }),
        });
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
        let reported = self.device.visible_size().unwrap_or_else(|error| {
            tracing::debug!("{error}; using the coded size");
            (format.width, format.height)
        });
        // Iris on SteamOS 0.5.10 reports H.265's coded size as the visible
        // one, ignoring the SPS conformance window, so the stream's own size
        // wins where it fits.
        let (width, height) = self
            .stream_visible
            .filter(|&(width, height)| width <= format.width && height <= format.height)
            .unwrap_or(reported);
        let min_buffers = self.device.min_capture_buffers().unwrap_or_else(|error| {
            tracing::debug!("{error}; assuming {DEFAULT_MIN_CAPTURE_BUFFERS}");
            DEFAULT_MIN_CAPTURE_BUFFERS
        });
        let exported = self
            .device
            .request_capture_buffers(min_buffers + RENDERER_FRAMES)?;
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
        self.capture = Some(CaptureQueue {
            // V4L2 and DRM share the codes of NV12 and P010.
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
            released,
        });
        for index in 0..count {
            self.device.queue_capture(index)?;
        }
        self.device.stream_on(Queue::Capture)?;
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

    /// The CAPTURE format. A 10-bit codec must come out as P010, which is
    /// asked for if the driver proposes another format, as Iris proposes its
    /// compressed Q10C for AV1 10-bit. For other codecs a format other than
    /// NV12 or P010 is switched to NV12, or else P010, since a driver may
    /// refuse NV12 for a 10-bit stream.
    fn capture_format(&mut self) -> Result<CaptureFormat, DecodeError> {
        let wanted: &[u32] = if self.codec.is_ten_bit() {
            &[PIX_FMT_P010]
        } else {
            &[PIX_FMT_NV12, PIX_FMT_P010]
        };
        let proposed = self.device.capture_format()?;
        if wanted.contains(&proposed.fourcc) {
            return Ok(proposed);
        }
        let offered = self.device.capture_pixel_formats()?;
        for &fourcc in wanted {
            if offered.contains(&fourcc) {
                let format = self.device.set_capture_pixel_format(fourcc)?;
                if format.fourcc == fourcc {
                    return Ok(format);
                }
            }
        }
        let names: Vec<String> = offered.iter().map(|fourcc| fourcc_name(*fourcc)).collect();
        Err(DecodeError::Backend(if self.codec.is_ten_bit() {
            let refusal = if offered.contains(&PIX_FMT_P010) {
                "did not switch to P010"
            } else {
                "offers no P010 output"
            };
            format!(
                "the V4L2 decoder gives {} pictures for {} and {refusal} (it offers {})",
                fourcc_name(proposed.fourcc),
                self.codec,
                names.join(", ")
            )
        } else {
            format!(
                "the V4L2 decoder offers {} output and accepted neither NV12 nor P010",
                names.join(", ")
            )
        }))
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
            let ready = match self.device.wait(remaining)? {
                Wait::Ready(flags) => flags,
                Wait::Idle | Wait::TimedOut => ReadyFlags::ALL,
            };
            self.service_ready(ready, output)?;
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

/// A pixel format's four characters, such as `NV12`.
fn fourcc_name(fourcc: u32) -> String {
    String::from_utf8_lossy(&fourcc.to_le_bytes()).into_owned()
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

impl<D: Device> Drop for Machine<D> {
    fn drop(&mut self) {
        for queue in [Queue::Capture, Queue::Output] {
            if let Err(error) = self.device.stream_off(queue) {
                tracing::debug!("{error}");
            }
        }
    }
}
