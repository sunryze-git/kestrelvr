//! Stateful V4L2 memory-to-memory decoder, for the Steam Frame's Iris
//! hardware decoder.
//!
//! Bitstream goes into mmapped OUTPUT buffers. Decoded pictures come out of
//! CAPTURE buffers exported with `VIDIOC_EXPBUF` and handed to the renderer as
//! linear NV12 dmabufs, or P010 for H.265 Main 10 and AV1 10-bit and where
//! the driver picks it for a 10-bit stream.
//! See the kernel's stateful decoder interface in
//! `Documentation/userspace-api/media/v4l/dev-decoder.rst`.

mod capture;
mod device;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod fake;
mod ioctl;
mod pictures;
#[cfg(test)]
mod tests;

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use self::capture::CaptureQueue;
use self::device::{
    Command, Dequeued, Device, DeviceError, Event, PIX_FMT_AV1, PIX_FMT_H264, PIX_FMT_HEVC,
    PIX_FMT_P010, Queue, ReadyFlags, Wait,
};
pub use self::ioctl::DeviceInfo;
use self::ioctl::IoctlDevice;
use self::pictures::{Pictures, Purpose};
use crate::{AccessUnit, Codec, DecodeError, DecodedFrame, Decoder, contains_keyframe, h265_sps};

/// Bitstream buffers. Decoding is synchronous, so one is in flight at a time
/// unless the decoder holds input.
const OUTPUT_BUFFERS: u32 = 4;

/// Smallest bitstream buffer requested from the driver.
const MIN_OUTPUT_BUFFER_SIZE: u32 = 4 << 20;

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

/// A pixel format's four characters, such as `NV12`.
fn fourcc_name(fourcc: u32) -> String {
    String::from_utf8_lossy(&fourcc.to_le_bytes()).into_owned()
}

/// OUTPUT buffers carry compressed data. Their lifetime is independent of
/// the pictures the driver returns on CAPTURE.
pub(crate) struct Machine<D: Device> {
    pub(crate) device: D,
    codec: Codec,
    free_output: Vec<usize>,
    output_count: usize,
    pictures: Pictures,
    capture: Option<CaptureQueue>,
    stream_visible: Option<(u32, u32)>,
}

#[derive(PartialEq, Eq)]
enum Progress {
    Streaming,
    Drained,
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
            pictures: Pictures::new(output_count),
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
        self.finish_batch(first_new, output, result)
    }

    fn decode_unit(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let mut started = Instant::now();
        self.service(self.ready_queues(), output)?;
        self.pictures.check()?;

        let purpose = if self.pictures.awaiting_keyframe() {
            if !contains_keyframe(self.codec, unit.data) {
                return Ok(());
            }
            Purpose::Restart
        } else {
            Purpose::Picture
        };
        if unit.data.is_empty() {
            return Err(DecodeError::NeedKeyframe {
                frame_id: unit.frame_id,
                reason: "empty access unit".to_owned(),
            });
        }
        if matches!(self.codec, Codec::H265 | Codec::H265Main10)
            && let Some(size) = h265_sps::visible_size(unit.data)
        {
            self.stream_visible = Some(size);
        }

        // Iris can corrupt the first AV1 keyframe before CAPTURE starts
        // and every picture predicted from it (docs/results/frame-av1.md).
        if self.codec.is_av1() && self.capture.is_none() {
            self.submit(unit, Purpose::Prime, started, output)?;
            started = Instant::now();
        }
        self.submit(unit, purpose, started, output)
    }

    fn submit(
        &mut self,
        unit: &AccessUnit<'_>,
        purpose: Purpose,
        started: Instant,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let deadline = started + FRAME_WAIT;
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
        let sequence = self.pictures.next_sequence();
        if let Err(error) = self.device.queue_output(index, unit.data.len(), sequence) {
            self.free_output.push(index);
            return Err(error.into());
        }
        self.pictures.queued(unit, purpose, started);

        while self.pictures.should_wait() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match self.device.wait(remaining)? {
                Wait::Ready(ready) => {
                    self.service(ready, output)?;
                }
                Wait::TimedOut => break,
                Wait::Idle => {
                    self.service(ReadyFlags::ALL, output)?;
                    break;
                }
            }
        }
        self.pictures.check()
    }

    pub(crate) fn poll(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        if self.pictures.pending() == 0 {
            return Ok(());
        }
        let first_new = output.len();
        self.service(ReadyFlags::ALL, output)?;
        let result = self.pictures.check();
        self.finish_batch(first_new, output, result)
    }

    fn finish_batch(
        &mut self,
        first_new: usize,
        output: &mut Vec<DecodedFrame>,
        result: Result<(), DecodeError>,
    ) -> Result<(), DecodeError> {
        if matches!(result, Err(DecodeError::NeedKeyframe { .. })) {
            self.pictures.reset();
            output.truncate(first_new);
            self.requeue_released();
        }
        result
    }

    fn flush(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        if self.capture.is_none() {
            // Nothing decoded yet: restarting OUTPUT drops the queued input.
            self.device.stream_off(Queue::Output)?;
            self.device.stream_on(Queue::Output)?;
            self.free_output = (0..self.output_count).collect();
        } else {
            self.device.command(Command::Stop)?;
            let deadline = Instant::now() + DRAIN_WAIT;
            let mut ready = ReadyFlags::ALL;
            loop {
                if self.service(ready, output)? == Progress::Drained {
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
        self.pictures.reset();
        Ok(())
    }

    pub(crate) fn requeue_released(&mut self) {
        if let Some(queue) = &self.capture
            && let Err(error) = queue.recycle(&mut self.device)
        {
            tracing::warn!("cannot return a V4L2 CAPTURE buffer: {error}");
        }
    }

    fn ready_queues(&self) -> ReadyFlags {
        ReadyFlags {
            event: self.capture.as_ref().is_none_or(|queue| queue.retiring)
                || self.pictures.pending() != 0
                || self.pictures.awaiting_keyframe(),
            output: self.free_output.len() < self.output_count,
            capture: self.capture.is_some(),
        }
    }

    /// Service events before CAPTURE so LAST is interpreted against the
    /// format change it belongs to, even if both arrive in the same poll.
    fn service(
        &mut self,
        mut ready: ReadyFlags,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<Progress, DecodeError> {
        if let Some(queue) = &self.capture {
            queue.recycle(&mut self.device)?;
        }
        if ready.event {
            while let Some(event) = self.device.dequeue_event()? {
                if event == Event::ResolutionChange {
                    self.source_changed()?;
                    ready.capture = true;
                }
            }
        }
        if ready.output {
            while let Some(index) = self.device.dequeue_output()? {
                self.free_output.push(index);
            }
        }
        if ready.capture {
            return self.receive_pictures(output);
        }
        Ok(Progress::Streaming)
    }

    fn source_changed(&mut self) -> Result<(), DecodeError> {
        if let Some(queue) = &mut self.capture {
            tracing::info!("V4L2 decoder resolution change");
            queue.retiring = true;
        } else {
            self.start_capture()?;
        }
        Ok(())
    }

    fn start_capture(&mut self) -> Result<(), DecodeError> {
        self.capture = Some(CaptureQueue::start(
            &mut self.device,
            self.codec,
            self.stream_visible,
        )?);
        Ok(())
    }

    fn receive_pictures(
        &mut self,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<Progress, DecodeError> {
        let mut progress = Progress::Streaming;
        while let Some(queue) = &self.capture {
            match self.device.dequeue_capture()? {
                Dequeued::Empty => break,
                Dequeued::Drained => {}
                Dequeued::Buffer(done) => {
                    let end = Instant::now();
                    queue.check_index(done.index)?;
                    if let Some(picture) = self.pictures.complete(done) {
                        output.push(queue.frame(done.index, &picture, end)?);
                    } else if !(done.last && queue.retiring) {
                        self.device.queue_capture(done.index)?;
                    }
                    if !done.last {
                        continue;
                    }
                }
            }
            progress = Progress::Drained;
            let Some(queue) = self.capture.take_if(|queue| queue.retiring) else {
                break;
            };
            queue.retire(&mut self.device)?;
            self.start_capture()?;
        }
        Ok(progress)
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
            self.service(ready, output)?;
            self.pictures.check()?;
        }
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
