//! One decoder thread per eye. It takes reassembled frames from the
//! transport, decodes them and queues them in a slot for the render loop.

use std::collections::VecDeque;
use std::num::NonZeroI64;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fmt, mem};

use kestrel_decode::{AccessUnit, Codec, DecodeError, DecodedFrame, Decoder};
use kestrel_proto::feedback::FrameTimes;
use kestrel_proto::frame::FrameMetadata;
use kestrel_transport::{Eye, ReceivedFrame, XrClock};

use crate::client::DecoderFactory;
use crate::sink::EyeFrame;
use crate::stats::{FrameOutcome, FrameRecord};

/// How often an idle worker checks whether it should stop.
const POLL: Duration = Duration::from_millis(20);

/// How often a worker with frames in the decoder checks for finished pictures
/// while waiting for the next network frame.
const DRAIN_POLL: Duration = Duration::from_micros(200);

/// Both hardware backends allow 40 ms for a frame. After a gap that long,
/// a decoder may need more input, which wakes the worker immediately.
const FAST_DRAIN_WINDOW: Duration = Duration::from_millis(40);

/// A jump in frame index larger than this is a new stream, not lost frames.
const MAX_GAP: u32 = 100_000;

/// Frames in the decoder without output before the oldest counts as
/// skipped. Hardware decoders hold a few; a decoder waiting for a keyframe
/// holds none but returns nothing either.
const MAX_PENDING: usize = 16;

/// Decoded frames of one eye not yet presented, oldest first. Frames wait
/// here until their display time.
pub(crate) type Slot = Arc<Mutex<VecDeque<EyeFrame>>>;

/// Frames a slot holds. A frame decoded into a full slot replaces the
/// oldest, which counts as superseded.
pub(crate) const SLOT_FRAMES: usize = 4;

/// What workers tell the render loop.
#[derive(Debug)]
pub(crate) enum Report {
    Record(FrameRecord),
    /// The decoder of worker `generation` failed in a way a keyframe does
    /// not fix. The worker has stopped decoding.
    Failed {
        eye: Eye,
        generation: u64,
        source: DecodeError,
    },
}

/// What a worker needs from the client.
#[derive(Clone)]
pub(crate) struct Shared {
    pub transport: Arc<kestrel_transport::Client>,
    pub clock: XrClock,
    pub decoders: DecoderFactory,
    pub reports: Sender<Report>,
}

impl Shared {
    pub fn send_frame_times(&self, times: FrameTimes) {
        if let Err(error) = self.transport.send_frame_times(times) {
            tracing::debug!("frame times not sent: {error}");
        }
    }
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared")
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

/// A running decoder thread.
#[derive(Debug)]
pub(crate) struct Worker {
    stop: Arc<AtomicBool>,
    recycle: Sender<DecodedFrame>,
    generation: u64,
    thread: JoinHandle<()>,
}

impl Worker {
    /// Starts decoding `frames` of `eye` with a new decoder for `codec`.
    /// With `first_picture_within`, a decoder that returns no picture that
    /// long after its first frame arrived counts as failed.
    pub fn spawn(
        eye: Eye,
        codec: Codec,
        first_picture_within: Option<Duration>,
        frames: Arc<Mutex<Receiver<ReceivedFrame>>>,
        slot: Slot,
        shared: Shared,
        generation: u64,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (recycle, recycled) = mpsc::channel();
        let thread = thread::Builder::new()
            .name(format!("kestrel-decode-{eye:?}").to_lowercase())
            .spawn({
                let stop = Arc::clone(&stop);
                move || {
                    let mut state = DecodeLoop {
                        eye,
                        generation,
                        shared,
                        slot,
                        pending: VecDeque::with_capacity(MAX_PENDING),
                        next_index: None,
                        last_passed: None,
                        first_frame: true,
                        first_picture_within,
                        first_frame_at: None,
                        last_frame_at: None,
                        output: Vec::with_capacity(4),
                    };
                    // Held until the thread ends; the next worker waits for it.
                    let frames = frames.lock().unwrap_or_else(PoisonError::into_inner);
                    state.run(codec, &frames, &recycled, &stop);
                }
            })?;
        Ok(Self {
            stop,
            recycle,
            generation,
            thread,
        })
    }

    /// Hands a presented frame back to the decoder that made it.
    pub fn recycle(&self, frame: EyeFrame) {
        if frame.generation == self.generation {
            let _ = self.recycle.send(frame.decoded);
        }
    }

    /// Stops the thread and waits for it.
    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Err(payload) = self.thread.join() {
            panic::resume_unwind(payload);
        }
    }
}

/// What the client knows about a frame apart from its pixels.
#[derive(Clone, Copy)]
struct FrameInfo {
    frame_index: u32,
    metadata: FrameMetadata,
    times: FrameTimes,
}

struct DecodeLoop {
    eye: Eye,
    generation: u64,
    shared: Shared,
    slot: Slot,
    /// Frames inside the decoder, in decode order, which is also output
    /// order: KestrelVR streams have no B-frames.
    pending: VecDeque<FrameInfo>,
    next_index: Option<u32>,
    /// The last frame passed to the decoder, unless the decoder has failed
    /// since. A frame that is not a keyframe is decoded only if it
    /// references this one: KestrelVR streams have one reference picture.
    last_passed: Option<u32>,
    /// Whether no frame has reached this decoder yet.
    first_frame: bool,
    /// How long after its first frame the decoder must return a picture,
    /// until it has.
    first_picture_within: Option<Duration>,
    /// When the first frame went to the decoder, moved later by each pause
    /// in the stream.
    first_frame_at: Option<Instant>,
    /// When the latest frame arrived from the transport.
    last_frame_at: Option<Instant>,
    output: Vec<DecodedFrame>,
}

impl DecodeLoop {
    fn run(
        &mut self,
        codec: Codec,
        frames: &Receiver<ReceivedFrame>,
        recycled: &Receiver<DecodedFrame>,
        stop: &AtomicBool,
    ) {
        let mut decoder = match (self.shared.decoders)(codec) {
            Ok(decoder) => decoder,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        while !stop.load(Ordering::Relaxed) {
            for frame in recycled.try_iter() {
                decoder.recycle(frame);
            }
            if !self.pending.is_empty()
                && let Err(error) = self.poll_decoder(decoder.as_mut())
            {
                self.fail(error);
                return;
            }
            if let Some(error) = self.first_picture_overdue() {
                self.fail(error);
                return;
            }
            let wait = if !self.pending.is_empty()
                && self
                    .last_frame_at
                    .is_some_and(|at| at.elapsed() < FAST_DRAIN_WINDOW)
            {
                DRAIN_POLL
            } else {
                POLL
            };
            let waited_from = Instant::now();
            let frame = match frames.recv_timeout(wait) {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Timeout) => {
                    // A lost link is not the decoder's delay. Only count a
                    // quiet interval after frames stop arriving, not the short
                    // drain polls between active frames.
                    if let Some(first_frame_at) = &mut self.first_frame_at
                        && self.last_frame_at.is_some_and(|at| at.elapsed() >= POLL)
                    {
                        *first_frame_at += waited_from.elapsed();
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            self.last_frame_at = Some(Instant::now());
            for recycled_frame in recycled.try_iter() {
                decoder.recycle(recycled_frame);
            }
            if let Err(error) = self.decode(decoder.as_mut(), &frame) {
                self.fail(error);
                return;
            }
        }
    }

    fn fail(&self, source: DecodeError) {
        self.report(Report::Failed {
            eye: self.eye,
            generation: self.generation,
            source,
        });
    }

    /// The failure of a decoder that has returned no picture within
    /// `first_picture_within` of its first frame.
    fn first_picture_overdue(&self) -> Option<DecodeError> {
        let limit = self.first_picture_within?;
        let waited = self.first_frame_at?.elapsed();
        (waited > limit).then(|| {
            DecodeError::Backend(format!(
                "no picture came out within {:.1} s of the first frame",
                limit.as_secs_f32()
            ))
        })
    }

    fn decode(
        &mut self,
        decoder: &mut dyn Decoder,
        frame: &ReceivedFrame,
    ) -> Result<(), DecodeError> {
        self.record_gap(frame.frame_index);
        let reference = frame.metadata.reference_of(frame.frame_index);
        // A new decoder's first frame must be a keyframe. The keyframe the
        // server sent at the start of the session may have gone to the
        // decoder this one replaced.
        if mem::take(&mut self.first_frame) && reference.is_some() {
            self.request_keyframe(frame.frame_index);
        }
        if reference.is_some_and(|reference| self.last_passed != Some(reference)) {
            self.hold_back(frame);
            return Ok(());
        }
        if self.pending.len() == MAX_PENDING
            && let Some(oldest) = self.pending.pop_front()
        {
            self.finish(oldest, FrameOutcome::Skipped);
        }
        let mut times = frame.frame_times();
        times.decode_start = NonZeroI64::new(self.shared.clock.now());
        self.pending.push_back(FrameInfo {
            frame_index: frame.frame_index,
            metadata: frame.metadata,
            times,
        });
        self.last_passed = Some(frame.frame_index);
        self.first_frame_at.get_or_insert_with(Instant::now);
        let unit = AccessUnit {
            frame_id: frame.frame_index.into(),
            timestamp_us: u64::try_from(frame.metadata.display_time / 1000).unwrap_or(0),
            data: frame.bitstream(),
        };
        match decoder.decode(&unit, &mut self.output) {
            Ok(()) => {}
            Err(DecodeError::NeedKeyframe { reason, .. }) => {
                self.handle_need_keyframe(frame.frame_index, &reason);
            }
            Err(error) => return Err(error),
        }
        self.deliver_output(decoder);
        Ok(())
    }

    fn poll_decoder(&mut self, decoder: &mut dyn Decoder) -> Result<(), DecodeError> {
        match decoder.poll(&mut self.output) {
            Ok(()) => {}
            Err(DecodeError::NeedKeyframe { frame_id, reason }) => {
                let frame_index = u32::try_from(frame_id)
                    .ok()
                    .or_else(|| self.pending.back().map(|info| info.frame_index))
                    .unwrap_or(0);
                self.handle_need_keyframe(frame_index, &reason);
            }
            Err(error) => return Err(error),
        }
        self.deliver_output(decoder);
        Ok(())
    }

    fn handle_need_keyframe(&mut self, frame_index: u32, reason: &str) {
        tracing::info!(
            "{:?} eye frame {} cannot be decoded ({reason}); asking for a keyframe",
            self.eye,
            frame_index
        );
        self.output.clear();
        self.last_passed = None;
        self.request_keyframe(frame_index);
        // The decoder has dropped every frame it held.
        let failed = self
            .pending
            .iter()
            .position(|info| info.frame_index == frame_index)
            .and_then(|position| self.pending.remove(position))
            .or_else(|| self.pending.pop_back());
        self.skip_pending_before(None);
        if let Some(failed) = failed {
            self.finish(failed, FrameOutcome::Undecodable);
        }
    }

    fn deliver_output(&mut self, decoder: &mut dyn Decoder) {
        if !self.output.is_empty() {
            self.first_picture_within = None;
        }
        let mut output = mem::take(&mut self.output);
        for decoded in output.drain(..) {
            if let Some(superseded) = self.deliver(decoded) {
                decoder.recycle(superseded);
            }
        }
        self.output = output;
    }

    fn request_keyframe(&self, frame_index: u32) {
        if let Err(error) = self
            .shared
            .transport
            .request_keyframe(self.eye, Some(frame_index))
        {
            tracing::debug!("keyframe request not sent: {error}");
        }
    }

    /// Records a frame whose reference the decoder does not have. The
    /// transport delivers such a frame only after the decoder failed, and a
    /// keyframe has been asked for then.
    fn hold_back(&self, frame: &ReceivedFrame) {
        let mut record = FrameRecord::new(
            self.eye,
            frame.frame_index,
            FrameOutcome::Skipped,
            &frame.metadata,
            frame.frame_times(),
        );
        record.reference_broken = true;
        self.report(Report::Record(record));
    }

    /// Records the frames the transport never delivered.
    fn record_gap(&mut self, frame_index: u32) {
        if let Some(expected) = self.next_index {
            let gap = frame_index.wrapping_sub(expected);
            if gap < MAX_GAP {
                for offset in 0..gap {
                    self.lost(expected.wrapping_add(offset));
                }
            }
        }
        self.next_index = Some(frame_index.wrapping_add(1));
    }

    fn lost(&self, frame_index: u32) {
        self.report(Report::Record(FrameRecord {
            eye: self.eye,
            frame_index,
            outcome: FrameOutcome::Lost,
            keyframe: false,
            reference: None,
            reference_broken: false,
            display_time: None,
            times: FrameTimes {
                stream: self.eye.stream(),
                frame_index,
                first_shard_received: None,
                reassembled: None,
                decode_start: None,
                decode_end: None,
                composited: None,
                displayed: None,
            },
        }));
    }

    /// Records frames before `frame_index`, or every pending frame, as
    /// dropped by the decoder.
    fn skip_pending_before(&mut self, frame_index: Option<u32>) {
        while let Some(skipped) = self
            .pending
            .pop_front_if(|front| frame_index.is_none_or(|index| front.frame_index != index))
        {
            self.finish(skipped, FrameOutcome::Skipped);
        }
    }

    /// Queues a decoded frame in the slot and returns any unpresented frame it
    /// replaced, for recycling.
    ///
    /// A full slot drops its oldest frame. Earlier due frames stay until the
    /// render loop pairs or supersedes them.
    fn deliver(&mut self, decoded: DecodedFrame) -> Option<DecodedFrame> {
        let Ok(frame_index) = u32::try_from(decoded.frame_id) else {
            return Some(decoded);
        };
        self.skip_pending_before(Some(frame_index));
        let Some(mut info) = self.pending.pop_front() else {
            tracing::warn!(
                "{:?} decoder returned unknown frame {frame_index}",
                self.eye
            );
            return Some(decoded);
        };
        // Both from one reading of the clocks, so that a preemption between
        // two readings cannot put the end before the start.
        let (now, xr_now) = (Instant::now(), self.shared.clock.now());
        info.times.decode_start = NonZeroI64::new(xr_time_at(decoded.decode_start, now, xr_now));
        info.times.decode_end = NonZeroI64::new(xr_time_at(decoded.decode_end, now, xr_now));
        let frame = EyeFrame {
            eye: self.eye,
            frame_index,
            metadata: info.metadata,
            decoded,
            times: info.times,
            generation: self.generation,
        };
        let replaced = {
            let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            let evicted = if slot.len() >= SLOT_FRAMES {
                slot.pop_front()
            } else {
                None
            };
            slot.push_back(frame);
            evicted
        };
        replaced.and_then(|frame| {
            self.finish(
                FrameInfo {
                    frame_index: frame.frame_index,
                    metadata: frame.metadata,
                    times: frame.times,
                },
                FrameOutcome::Superseded,
            );
            (frame.generation == self.generation).then_some(frame.decoded)
        })
    }

    /// Reports a frame that will not be presented to the server and the
    /// application. The transport has already reported the receive stages
    /// of skipped frames, and they have nothing to add.
    fn finish(&mut self, mut frame: FrameInfo, outcome: FrameOutcome) {
        if outcome == FrameOutcome::Skipped {
            frame.times.decode_start = None;
        } else {
            self.shared.send_frame_times(frame.times);
        }
        self.report(Report::Record(FrameRecord::new(
            self.eye,
            frame.frame_index,
            outcome,
            &frame.metadata,
            frame.times,
        )));
    }

    fn report(&self, report: Report) {
        let _ = self.shared.reports.send(report);
    }
}

/// The `XrTime` of an `Instant` before `now`, given `xr_now`, the `XrTime`
/// read with it.
fn xr_time_at(instant: Instant, now: Instant, xr_now: i64) -> i64 {
    let ago = now.saturating_duration_since(instant);
    xr_now.saturating_sub(i64::try_from(ago.as_nanos()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_against_one_clock_reading_keep_their_span() {
        let start = Instant::now();
        let end = start + Duration::from_micros(1500);
        let now = end + Duration::from_millis(3);
        let xr_now = 1_000_000_000;
        assert_eq!(xr_time_at(start, now, xr_now), xr_now - 4_500_000);
        assert_eq!(xr_time_at(end, now, xr_now), xr_now - 3_000_000);
    }
}
