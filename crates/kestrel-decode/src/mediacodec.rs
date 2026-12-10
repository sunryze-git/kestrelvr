//! Android `MediaCodec` decoder rendering into an `AImageReader`, for the
//! Quest.
//!
//! The decoder runs in synchronous mode. Each output buffer is released to
//! the reader's surface, and the picture is acquired from the reader as an
//! `AHardwareBuffer` the renderer imports into Vulkan without a copy. This is
//! the path the Quest 3 probe measured (`docs/results/quest3-probe.md`).
//!
//! The state machine builds on every platform for its tests. The decoder
//! itself builds for Android with the `mediacodec` feature.

#[cfg(all(feature = "mediacodec", target_os = "android"))]
mod android;
#[cfg_attr(
    not(any(all(feature = "mediacodec", target_os = "android"), test)),
    allow(dead_code)
)]
mod device;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod fake;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[cfg(all(feature = "mediacodec", target_os = "android"))]
pub use self::android::{MediaCodecDecoder, MediaCodecOptions};
use self::device::{Acquired, Device, DeviceError, Input, Output, OutputBuffer, Picture, Queued};
use crate::{AccessUnit, Codec, DecodeError, DecodedFrame, FrameStorage, contains_keyframe};

/// How long [`Decoder::decode`](crate::Decoder::decode) waits for the
/// picture of its access unit. A picture that takes longer is returned by a
/// later call.
const FRAME_WAIT: Duration = Duration::from_millis(40);

/// How long [`Decoder::flush`](crate::Decoder::flush) waits for the decoder
/// to drain.
#[cfg_attr(
    not(any(all(feature = "mediacodec", target_os = "android"), test)),
    allow(dead_code)
)]
const DRAIN_WAIT: Duration = Duration::from_millis(500);

/// Longest single wait for an output buffer. A picture reaching the reader
/// does not wake a blocked dequeue, so the reader is checked at least this
/// often.
const POLL_INTERVAL: Duration = Duration::from_micros(500);

impl From<DeviceError> for DecodeError {
    fn from(error: DeviceError) -> Self {
        Self::Backend(error.to_string())
    }
}

/// The decoder state machine over any [`Device`].
pub(crate) struct Machine<D: Device> {
    pub(crate) device: D,
    codec: Codec,
    /// Presentation time of the next access unit. The decoder numbers its
    /// input itself, so frame ids skipped before a recovery frame are not
    /// missing pictures.
    next_pts_us: u64,
    awaiting_keyframe: bool,
    flight: InFlight,
}

/// Access units between the decoder's input and the reader's output.
#[derive(Debug, Default)]
struct InFlight {
    /// Queued and not yet returned, oldest first.
    pending: VecDeque<Pending>,
    /// Newer access units queued when the last picture came out. A decoder
    /// that holds pictures back is not waited for.
    output_delay: usize,
    /// The output buffer marked end of stream has come out since the last
    /// drain started.
    drained: bool,
    /// A picture went wrong since the last call; reported as
    /// [`DecodeError::NeedKeyframe`].
    failure: Option<(u64, String)>,
}

#[derive(Debug)]
struct Pending {
    pts_us: u64,
    frame_id: u64,
    timestamp_us: u64,
    started: Instant,
    /// Its output buffer was rendered into the reader, and its picture is on
    /// the way.
    rendered: bool,
}

impl<D: Device> Machine<D> {
    pub(crate) fn new(device: D, codec: Codec) -> Self {
        Self {
            device,
            codec,
            next_pts_us: 1,
            awaiting_keyframe: true,
            flight: InFlight::default(),
        }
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

        let pts_us = self.next_pts_us;
        let input = Input::AccessUnit {
            data: unit.data,
            pts_us,
        };
        if let Queued::TooLarge { capacity } = self.queue(input, deadline, FRAME_WAIT, output)? {
            return Err(DecodeError::Backend(format!(
                "access unit of {} bytes does not fit the decoder's {capacity}-byte input buffer",
                unit.data.len()
            )));
        }
        self.next_pts_us += 1;
        self.flight.pending.push_back(Pending {
            pts_us,
            frame_id: unit.frame_id,
            timestamp_us: unit.timestamp_us,
            started,
            rendered: false,
        });

        loop {
            self.take_pictures(output)?;
            let flight = &self.flight;
            if flight.failure.is_some() || flight.pending.len() <= flight.output_delay {
                break;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            self.take_outputs(remaining.min(POLL_INTERVAL))?;
        }
        self.report_failure()
    }

    #[cfg_attr(
        not(any(all(feature = "mediacodec", target_os = "android"), test)),
        allow(dead_code)
    )]
    fn flush(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        if !self.flight.pending.is_empty() {
            self.drain(output)?;
        }
        self.device.flush()?;
        self.flight = InFlight::default();
        self.awaiting_keyframe = true;
        Ok(())
    }

    pub(crate) fn poll(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        if self.flight.pending.is_empty() {
            return Ok(());
        }
        let first_new = output.len();
        let result = self.service(output).and_then(|()| self.report_failure());
        if matches!(result, Err(DecodeError::NeedKeyframe { .. })) {
            output.truncate(first_new);
        }
        result
    }

    /// Queues the end of the stream and returns every picture before it.
    #[cfg_attr(
        not(any(all(feature = "mediacodec", target_os = "android"), test)),
        allow(dead_code)
    )]
    fn drain(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        let deadline = Instant::now() + DRAIN_WAIT;
        self.flight.drained = false;
        self.queue(Input::EndOfStream, deadline, DRAIN_WAIT, output)?;
        loop {
            self.take_pictures(output)?;
            let awaiting_pictures = self.flight.pending.iter().any(|pending| pending.rendered);
            if self.flight.drained && !awaiting_pictures {
                return Ok(());
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero());
            let Some(remaining) = remaining else {
                if self.flight.drained {
                    #[cfg(any(feature = "mediacodec", feature = "v4l2", test))]
                    tracing::debug!("MediaCodec pictures did not reach the image reader");
                    return Ok(());
                }
                return Err(DecodeError::Backend(format!(
                    "the MediaCodec decoder did not drain within {} ms",
                    DRAIN_WAIT.as_millis()
                )));
            };
            self.take_outputs(remaining.min(POLL_INTERVAL))?;
        }
    }

    /// Queues `input`, waiting up to `wait`, until `deadline`, for the decoder
    /// to free an input buffer.
    fn queue(
        &mut self,
        input: Input<'_>,
        deadline: Instant,
        wait: Duration,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<Queued, DecodeError> {
        loop {
            let queued = self.device.queue_input(input)?;
            if queued != Queued::NoBuffer {
                return Ok(queued);
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero());
            let Some(remaining) = remaining else {
                return Err(DecodeError::Backend(format!(
                    "the MediaCodec decoder kept all its input buffers for {} ms",
                    wait.as_millis()
                )));
            };
            self.take_outputs(remaining.min(POLL_INTERVAL))?;
            self.take_pictures(output)?;
        }
    }

    /// Takes everything the decoder and reader have ready without blocking.
    fn service(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        self.take_outputs(Duration::ZERO)?;
        self.take_pictures(output)
    }

    /// Releases every ready output buffer, waiting up to `timeout` for the
    /// first.
    fn take_outputs(&mut self, timeout: Duration) -> Result<(), DecodeError> {
        let mut timeout = timeout;
        loop {
            let flight = &mut self.flight;
            match self
                .device
                .take_output(timeout, &mut |buffer| flight.render(buffer))?
            {
                Output::Released => {}
                Output::FormatChanged(format) => {
                    #[cfg(any(feature = "mediacodec", feature = "v4l2", test))]
                    tracing::info!("MediaCodec output format: {format}");
                    #[cfg(not(any(feature = "mediacodec", feature = "v4l2", test)))]
                    let _ = format;
                }
                Output::Empty => return Ok(()),
            }
            timeout = Duration::ZERO;
        }
    }

    /// Takes every picture the reader has ready, while the renderer leaves
    /// images to take.
    fn take_pictures(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        loop {
            match self.device.acquire_picture()? {
                Acquired::Picture(picture) => self.flight.deliver(picture, output),
                Acquired::Empty | Acquired::Full => return Ok(()),
            }
        }
    }

    fn report_failure(&mut self) -> Result<(), DecodeError> {
        match self.flight.failure.take() {
            Some((frame_id, reason)) => Err(self.recover(frame_id, reason)),
            None => Ok(()),
        }
    }

    /// Forgets the input in flight and waits for the next keyframe. Pictures
    /// of that input still coming out of the decoder go back unseen.
    fn recover(&mut self, frame_id: u64, reason: String) -> DecodeError {
        self.flight.pending.clear();
        self.awaiting_keyframe = true;
        DecodeError::NeedKeyframe { frame_id, reason }
    }
}

impl InFlight {
    /// Whether an output buffer holds the picture of a pending access unit,
    /// and so goes to the reader.
    fn render(&mut self, buffer: &OutputBuffer) -> bool {
        if buffer.end_of_stream {
            self.drained = true;
        }
        let Some(pending) = self
            .pending
            .iter_mut()
            .find(|pending| !pending.rendered && pending.pts_us == buffer.pts_us)
        else {
            return false;
        };
        if buffer.size == 0 {
            let frame_id = pending.frame_id;
            self.pending
                .retain(|pending| pending.pts_us != buffer.pts_us);
            self.fail(frame_id, "the decoder returned an empty picture");
            return false;
        }
        pending.rendered = true;
        // Entries before it got no picture, which breaks the reference chain.
        let missing = self
            .pending
            .iter()
            .find(|pending| !pending.rendered && pending.pts_us < buffer.pts_us)
            .map(|pending| pending.frame_id);
        if let Some(frame_id) = missing {
            self.pending
                .retain(|pending| pending.rendered || pending.pts_us > buffer.pts_us);
            self.fail(frame_id, "the decoder returned no picture for it");
        }
        true
    }

    /// Appends a picture to `output` as the frame of its access unit. A
    /// picture of input discarded after a failure goes back to the reader.
    fn deliver(&mut self, picture: Picture, output: &mut Vec<DecodedFrame>) {
        let decode_end = Instant::now();
        // A rendered picture carries its output buffer's presentation time
        // in nanoseconds.
        let pts_us = u64::try_from(picture.timestamp_ns / 1000).ok();
        let Some(position) = self
            .pending
            .iter()
            .position(|pending| pending.rendered && Some(pending.pts_us) == pts_us)
        else {
            return;
        };
        // The reader hands out pictures in the order they were rendered, so
        // one rendered earlier and not acquired was lost.
        if position > 0 {
            let frame_id = self.pending[0].frame_id;
            self.fail(frame_id, "the picture did not reach the image reader");
        }
        let Some(pending) = self.pending.drain(..=position).next_back() else {
            return;
        };
        self.output_delay = self.pending.len();
        output.push(DecodedFrame {
            frame_id: pending.frame_id,
            timestamp_us: pending.timestamp_us,
            width: picture.width,
            height: picture.height,
            decode_start: pending.started,
            decode_end,
            storage: FrameStorage::HardwareBuffer(picture.buffer),
        });
    }

    fn fail(&mut self, frame_id: u64, reason: &str) {
        if self.failure.is_none() {
            self.failure = Some((frame_id, reason.to_owned()));
        }
    }
}
