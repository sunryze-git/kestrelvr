//! Frame pacing for Monado's compositor: when to commit each frame and the
//! display time to render it for, so that both eyes are decoded just before
//! the headset takes them.

use std::ops::RangeInclusive;

use kestrel_proto::feedback;
use kestrel_transport::Eye;

/// Least time between a frame's decode end and the latch it is meant for,
/// on top of the estimated pipeline time.
const MIN_MARGIN_NS: i64 = 1_000_000;

/// Most the margin grows to after late frames.
const MAX_MARGIN_NS: i64 = 10_000_000;

/// How much a late frame after an on-time one adds to the margin. A run of
/// late frames, as a Wi-Fi stall makes, counts once.
const LATE_STEP_NS: i64 = 2_000_000;

/// Each frame on time takes this share of the margin above the minimum
/// away: the extra margin halves in about 44 frames, half a second at
/// 90 Hz.
const MARGIN_DECAY_DIVISOR: i64 = 64;

/// Commit to decode end of the later eye assumed before any frame has been
/// measured.
const DEFAULT_PIPELINE_NS: i64 = 8_000_000;

/// Measured frames the pipeline estimate is taken from: two seconds at 90 Hz.
const PIPELINE_SAMPLES: usize = 180;

/// The pipeline estimate is this percentile of the measured frames. Late
/// frames above it raise the margin.
const PIPELINE_PERCENTILE: usize = 90;

/// Display timing records the latch offset is taken from: one second at
/// 90 Hz.
const LATCH_SAMPLES: usize = 90;

/// Frames whose eyes are still waiting for the other eye's feedback.
const PENDING_FRAMES: usize = 16;

/// Display periods the headset may report: 1 ms to 100 ms.
const PERIOD_RANGE_NS: RangeInclusive<i64> = feedback::DISPLAY_PERIOD_RANGE_NS;

/// Records in a row whose period shows another display rate before the
/// pacer takes it, so that one odd record during a mode switch does not
/// change what apps are told.
const RATE_CHANGE_RECORDS: u32 = 10;

/// How far a reported display time or latch may be from the server's clock.
/// A larger gap means a bad clock sync or a corrupt record.
const MAX_TIMING_SKEW_NS: i64 = 1_000_000_000;

/// The compositor never waits longer than this many periods for a commit.
const MAX_WAKE_PERIODS: i64 = 4;

/// The 90 Hz frame interval and rate, used until the session starts and
/// when the pacer fails.
const DEFAULT_PERIOD_NS: i64 = 11_111_111;
const DEFAULT_REFRESH_MILLIHERTZ: u32 = 90_000;

/// The headset's display timing in server time: a display time, the period
/// of later ones, and the latch, when the headset takes decoded frames for
/// that display time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadsetTiming {
    pub display_ns: i64,
    pub period_ns: i64,
    pub latch_ns: i64,
}

/// What the session sent for one frame, as the pacer needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentFrame {
    pub commit_ns: i64,
    /// The display time the frame was rendered for, in server time.
    pub display_ns: i64,
    pub keyframe: bool,
}

/// What the compositor does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePrediction {
    pub frame_id: i64,
    /// When to commit the frame.
    pub wake_up_ns: i64,
    /// When the headset will show the frame. Apps render for this time.
    pub display_ns: i64,
    pub period_ns: i64,
    /// The headset's display refresh rate in millihertz, as the pacer last
    /// took it.
    pub refresh_millihertz: u32,
}

/// Places frames on the headset's display grid. Until the headset reports
/// its display timing, frames follow a grid at the stream's refresh rate.
#[derive(Debug)]
pub struct FramePacer {
    stream_period_ns: i64,
    display_rate: DisplayRate,
    /// The display times frames are placed on, with the earliest recent
    /// latch.
    grid: Option<HeadsetTiming>,
    /// Sliding-window minimum of latch minus display time over recent records.
    latch_offsets: LatchMinWindow,
    /// Commit to decode end of the later eye of recent frames without a
    /// keyframe. Keyframes are larger and rare, so they would raise the
    /// estimate for every other frame.
    pipeline: PipelineWindow,
    /// Time kept between the estimated decode end and the latch.
    margin_ns: i64,
    /// Whether the last measured frame was decoded after its latch.
    last_was_late: bool,
    pending: PendingQueue,
    last_display_ns: Option<i64>,
    next_frame_id: i64,
}

#[derive(Debug, Clone, Copy)]
struct PendingFrame {
    sent: SentFrame,
    decode_end_ns: [Option<i64>; 2],
}

impl PendingFrame {
    const EMPTY: Self = Self {
        sent: SentFrame {
            commit_ns: 0,
            display_ns: 0,
            keyframe: false,
        },
        decode_end_ns: [None; 2],
    };
}

/// Sliding-window minimum over the last [`LATCH_SAMPLES`] latch offsets in
/// O(1) amortized time without heap allocation.
#[derive(Debug)]
struct LatchMinWindow {
    /// `(sequence, offset_ns)` pairs in strictly increasing order of both
    /// sequence and offset, oldest at `head`.
    deque: [(u64, i64); LATCH_SAMPLES],
    head: usize,
    len: usize,
    next_seq: u64,
}

impl LatchMinWindow {
    const fn new() -> Self {
        Self {
            deque: [(0, 0); LATCH_SAMPLES],
            head: 0,
            len: 0,
            next_seq: 0,
        }
    }

    #[inline]
    fn wrap(index: usize) -> usize {
        if index >= LATCH_SAMPLES {
            index - LATCH_SAMPLES
        } else {
            index
        }
    }

    fn push(&mut self, offset_ns: i64) -> i64 {
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        if self.len > 0 && seq.wrapping_sub(self.deque[self.head].0) >= LATCH_SAMPLES as u64 {
            self.head = Self::wrap(self.head + 1);
            self.len -= 1;
        }
        while self.len > 0 {
            let tail = Self::wrap(self.head + self.len - 1);
            if self.deque[tail].1 >= offset_ns {
                self.len -= 1;
            } else {
                break;
            }
        }
        let back = Self::wrap(self.head + self.len);
        self.deque[back] = (seq, offset_ns);
        self.len += 1;
        self.deque[self.head].1
    }
}

/// Fixed-capacity sliding window of recent pipeline durations with an inline
/// sorted copy for O(1) percentile reads and a single narrow shift on updates.
#[derive(Debug)]
struct PipelineWindow {
    ring: [i64; PIPELINE_SAMPLES],
    cursor: usize,
    sorted: [i64; PIPELINE_SAMPLES],
    len: usize,
}

impl PipelineWindow {
    const fn new() -> Self {
        Self {
            ring: [0; PIPELINE_SAMPLES],
            cursor: 0,
            sorted: [0; PIPELINE_SAMPLES],
            len: 0,
        }
    }

    fn push(&mut self, time_ns: i64) {
        if self.len < PIPELINE_SAMPLES {
            self.ring[self.len] = time_ns;
            let at = self.sorted[..self.len].partition_point(|&time| time < time_ns);
            if at < self.len {
                self.sorted.copy_within(at..self.len, at + 1);
            }
            self.sorted[at] = time_ns;
            self.len += 1;
            return;
        }
        let oldest = self.ring[self.cursor];
        self.ring[self.cursor] = time_ns;
        self.cursor += 1;
        if self.cursor == PIPELINE_SAMPLES {
            self.cursor = 0;
        }
        if time_ns == oldest {
            return;
        }
        let old_idx = self.sorted.partition_point(|&time| time < oldest);
        if time_ns > oldest {
            let rel = self.sorted[old_idx + 1..].partition_point(|&time| time < time_ns);
            let new_idx = old_idx + rel;
            if new_idx > old_idx {
                self.sorted.copy_within(old_idx + 1..=new_idx, old_idx);
            }
            self.sorted[new_idx] = time_ns;
        } else {
            let new_idx = self.sorted[..old_idx].partition_point(|&time| time < time_ns);
            if new_idx < old_idx {
                self.sorted.copy_within(new_idx..old_idx, new_idx + 1);
            }
            self.sorted[new_idx] = time_ns;
        }
    }

    #[inline]
    fn percentile(&self) -> Option<i64> {
        (self.len > 0).then(|| self.sorted[(self.len - 1) * PIPELINE_PERCENTILE / 100])
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    fn as_sorted(&self) -> &[i64] {
        &self.sorted[..self.len]
    }
}

/// Frames waiting for their second eye's decode feedback, oldest first.
#[derive(Debug)]
struct PendingQueue {
    frames: [PendingFrame; PENDING_FRAMES],
    len: usize,
}

impl PendingQueue {
    const fn new() -> Self {
        Self {
            frames: [PendingFrame::EMPTY; PENDING_FRAMES],
            len: 0,
        }
    }

    /// Finds the entry for `commit_ns` (searching newest first, where the
    /// pairing eye usually sits) or appends a new entry, evicting the oldest
    /// when full.
    fn find_or_insert(&mut self, sent: SentFrame) -> usize {
        for index in (0..self.len).rev() {
            if self.frames[index].sent.commit_ns == sent.commit_ns {
                return index;
            }
        }
        if self.len == PENDING_FRAMES {
            self.frames.copy_within(1..PENDING_FRAMES, 0);
            self.len -= 1;
        }
        let index = self.len;
        self.frames[index] = PendingFrame {
            sent,
            decode_end_ns: [None; 2],
        };
        self.len += 1;
        index
    }

    fn remove(&mut self, index: usize) {
        if index + 1 < self.len {
            self.frames.copy_within(index + 1..self.len, index);
        }
        self.len -= 1;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.len
    }
}

impl FramePacer {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            stream_period_ns: DEFAULT_PERIOD_NS,
            display_rate: DisplayRate::new(DEFAULT_REFRESH_MILLIHERTZ),
            grid: None,
            latch_offsets: LatchMinWindow::new(),
            pipeline: PipelineWindow::new(),
            margin_ns: MIN_MARGIN_NS,
            last_was_late: false,
            pending: PendingQueue::new(),
            last_display_ns: None,
            next_frame_id: 0,
        }
    }

    /// Paces at `refresh_millihertz` until the headset reports its display
    /// timing, and takes it as the headset's display rate.
    pub fn set_stream_rate(&mut self, refresh_millihertz: u32) {
        self.stream_period_ns = 1_000_000_000_000 / i64::from(refresh_millihertz.max(1));
        self.display_rate = DisplayRate::new(refresh_millihertz);
    }

    /// Takes the headset's latest display timing, ignoring records that
    /// cannot be right at `now_ns`. Returns the headset's new display rate
    /// in millihertz when the record makes the pacer take one.
    pub fn set_headset_timing(&mut self, timing: HeadsetTiming, now_ns: i64) -> Option<u32> {
        let near_now = |time_ns: i64| time_ns.abs_diff(now_ns) <= MAX_TIMING_SKEW_NS.unsigned_abs();
        if !PERIOD_RANGE_NS.contains(&timing.period_ns)
            || !near_now(timing.display_ns)
            || !near_now(timing.latch_ns)
        {
            return None;
        }
        // The earliest latch seen recently, so that a late wake-up of the
        // headset's render loop does not move the deadline.
        let latch_offset_ns = self.latch_offsets.push(timing.latch_ns - timing.display_ns);
        self.grid = Some(HeadsetTiming {
            latch_ns: timing.display_ns + latch_offset_ns,
            ..timing
        });
        self.display_rate.observe(timing.period_ns)
    }

    /// Records when the client finished decoding `eye` of `sent`. Once both
    /// eyes are in, the later one gives the frame's pipeline time, and
    /// whether it was decoded before its latch adjusts the margin.
    pub fn record_decoded(&mut self, eye: Eye, sent: SentFrame, decode_end_ns: i64) {
        let index = self.pending.find_or_insert(sent);
        let frame = &mut self.pending.frames[index];
        frame.sent.keyframe |= sent.keyframe;
        frame.decode_end_ns[eye as usize] = Some(decode_end_ns);
        if let [Some(left), Some(right)] = frame.decode_end_ns {
            let sent = frame.sent;
            self.pending.remove(index);
            if !sent.keyframe {
                let decoded_ns = left.max(right);
                self.pipeline.push(decoded_ns - sent.commit_ns);
                if let Some(grid) = self.grid {
                    let latch_ns = sent.display_ns + grid.latch_ns - grid.display_ns;
                    self.adjust_margin(decoded_ns > latch_ns);
                }
            }
        }
    }

    /// Raises the margin when a frame misses its latch after one that did
    /// not, and lets it decay back towards the minimum while frames are on
    /// time.
    fn adjust_margin(&mut self, late: bool) {
        if late && !self.last_was_late {
            self.margin_ns = (self.margin_ns + LATE_STEP_NS).min(MAX_MARGIN_NS);
        } else if !late {
            self.margin_ns -= (self.margin_ns - MIN_MARGIN_NS) / MARGIN_DECAY_DIVISOR;
        }
        self.last_was_late = late;
    }

    /// Time from commit to the latch the frame is meant for. Frames that
    /// arrive earlier wait in the client until their display time.
    fn lead_ns(&self) -> i64 {
        self.pipeline.percentile().unwrap_or(DEFAULT_PIPELINE_NS) + self.margin_ns
    }

    /// The next frame after `now_ns`: the first display time of the grid
    /// whose latch leaves enough time to commit, encode, send and decode a
    /// frame, and that follows the previous prediction by at least half a
    /// period.
    pub fn predict(&mut self, now_ns: i64) -> FramePrediction {
        let grid = *self.grid.get_or_insert(HeadsetTiming {
            display_ns: now_ns,
            period_ns: self.stream_period_ns,
            latch_ns: now_ns,
        });
        let latch_offset_ns = grid.latch_ns - grid.display_ns;
        let lead_ns = self.lead_ns();
        let mut earliest_ns = now_ns + lead_ns - latch_offset_ns;
        if let Some(last) = self.last_display_ns {
            earliest_ns = earliest_ns.max(last + grid.period_ns / 2 + 1);
        }
        let display_ns = grid.first_at_or_after(earliest_ns);
        self.last_display_ns = Some(display_ns);
        self.next_frame_id += 1;
        FramePrediction {
            frame_id: self.next_frame_id,
            wake_up_ns: (display_ns + latch_offset_ns - lead_ns)
                .clamp(now_ns, now_ns + MAX_WAKE_PERIODS * grid.period_ns),
            display_ns,
            period_ns: grid.period_ns,
            refresh_millihertz: self.display_rate.millihertz,
        }
    }
}

/// A frame committed one 90 Hz period from `now_ns`, for when the pacer
/// cannot answer.
#[must_use]
pub fn unpaced(now_ns: i64) -> FramePrediction {
    let wake_up_ns = now_ns + DEFAULT_PERIOD_NS;
    FramePrediction {
        frame_id: 0,
        wake_up_ns,
        display_ns: wake_up_ns + DEFAULT_PIPELINE_NS + MIN_MARGIN_NS,
        period_ns: DEFAULT_PERIOD_NS,
        refresh_millihertz: DEFAULT_REFRESH_MILLIHERTZ,
    }
}

/// The headset's display refresh rate, which follows the display period of
/// its records once another rate has held for [`RATE_CHANGE_RECORDS`].
#[derive(Debug, Clone, Copy)]
struct DisplayRate {
    millihertz: u32,
    /// Another rate the latest records showed, and in how many records in
    /// a row.
    other: Option<(u32, u32)>,
}

impl DisplayRate {
    const fn new(millihertz: u32) -> Self {
        Self {
            millihertz,
            other: None,
        }
    }

    /// Notes one record's display period. Returns the new rate when it
    /// changes.
    fn observe(&mut self, period_ns: i64) -> Option<u32> {
        let rate = feedback::refresh_millihertz(period_ns)?;
        let same = feedback::same_refresh_rate;
        if same(rate, self.millihertz) {
            self.other = None;
            return None;
        }
        let records = match self.other {
            Some((other, records)) if same(rate, other) => records + 1,
            _ => 1,
        };
        if records < RATE_CHANGE_RECORDS {
            self.other = Some((rate, records));
            return None;
        }
        *self = Self::new(rate);
        Some(rate)
    }
}

impl Default for FramePacer {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadsetTiming {
    fn first_at_or_after(&self, time_ns: i64) -> i64 {
        let periods = (time_ns - self.display_ns).div_euclid(self.period_ns);
        let display_ns = self.display_ns + periods * self.period_ns;
        if display_ns < time_ns {
            display_ns + self.period_ns
        } else {
            display_ns
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: i64 = 11_111_111;
    const MS: i64 = 1_000_000;

    impl HeadsetTiming {
        fn with_period(self, period_ns: i64) -> Self {
            Self { period_ns, ..self }
        }
    }

    fn headset(display_ns: i64, latch_ns: i64) -> HeadsetTiming {
        HeadsetTiming {
            display_ns,
            period_ns: PERIOD,
            latch_ns,
        }
    }

    /// A frame committed at `commit_ns` and rendered for 20 ms later.
    fn sent(commit_ns: i64) -> SentFrame {
        SentFrame {
            commit_ns,
            display_ns: commit_ns + 20 * MS,
            keyframe: false,
        }
    }

    fn measure(pacer: &mut FramePacer, pipeline_ns: [i64; 2], frames: i64) {
        for frame in 0..frames {
            let commit_ns = frame * PERIOD;
            pacer.record_decoded(Eye::Left, sent(commit_ns), commit_ns + pipeline_ns[0]);
            pacer.record_decoded(Eye::Right, sent(commit_ns), commit_ns + pipeline_ns[1]);
        }
    }

    /// Records a frame whose later eye is decoded `late_ns` after the latch
    /// of the display time it was rendered for.
    fn decode_relative_to_latch(pacer: &mut FramePacer, commit_ns: i64, late_ns: i64) {
        let frame = sent(commit_ns);
        let grid = pacer.grid.expect("headset timing");
        let latch_ns = frame.display_ns + grid.latch_ns - grid.display_ns;
        pacer.record_decoded(Eye::Left, frame, latch_ns - 2 * MS);
        pacer.record_decoded(Eye::Right, frame, latch_ns + late_ns);
    }

    #[test]
    fn follows_the_stream_rate_until_the_headset_reports() {
        let mut pacer = FramePacer::new();
        pacer.set_stream_rate(72_000);
        let first = pacer.predict(1_000 * MS);
        assert_eq!(first.period_ns, 13_888_888);
        assert_eq!(
            first.wake_up_ns,
            first.display_ns - DEFAULT_PIPELINE_NS - MIN_MARGIN_NS
        );
        assert!(first.wake_up_ns >= 1_000 * MS);
        let second = pacer.predict(first.wake_up_ns + 3 * MS);
        assert_eq!(second.display_ns - first.display_ns, 13_888_888);
        assert_eq!(second.frame_id, first.frame_id + 1);
    }

    #[test]
    fn commits_so_the_later_eye_is_decoded_a_margin_before_the_latch() {
        let mut pacer = FramePacer::new();
        measure(&mut pacer, [4 * MS, 6 * MS], 100);
        // The headset shows at 500 ms and latches 2 ms before.
        pacer.set_headset_timing(headset(500 * MS, 498 * MS), 490 * MS);
        let next = pacer.predict(490 * MS);
        assert_eq!(next.display_ns, 500 * MS);
        assert_eq!(next.wake_up_ns, 491 * MS);
        assert_eq!(next.period_ns, PERIOD);
    }

    #[test]
    fn the_estimate_covers_all_but_the_slowest_tenth() {
        let mut pacer = FramePacer::new();
        measure(&mut pacer, [4 * MS, 5 * MS], 165);
        measure(&mut pacer, [4 * MS, 9 * MS], 15);
        assert_eq!(pacer.lead_ns(), 5 * MS + MIN_MARGIN_NS);
        measure(&mut pacer, [4 * MS, 7 * MS], 20);
        assert_eq!(pacer.lead_ns(), 7 * MS + MIN_MARGIN_NS);
        // Slow frames leave the window.
        measure(&mut pacer, [4 * MS, 5 * MS], 180);
        assert_eq!(pacer.lead_ns(), 5 * MS + MIN_MARGIN_NS);
    }

    #[test]
    fn keyframes_are_not_measured() {
        let mut pacer = FramePacer::new();
        measure(&mut pacer, [4 * MS, 5 * MS], 10);
        let keyframe = SentFrame {
            keyframe: true,
            ..sent(10 * PERIOD)
        };
        // One eye's keyframe makes the whole frame a keyframe.
        pacer.record_decoded(Eye::Left, sent(10 * PERIOD), 10 * PERIOD + 30 * MS);
        pacer.record_decoded(Eye::Right, keyframe, 10 * PERIOD + 30 * MS);
        assert_eq!(pacer.pipeline.len(), 10);
        assert_eq!(pacer.lead_ns(), 5 * MS + MIN_MARGIN_NS);
    }

    #[test]
    fn a_run_of_late_frames_raises_the_margin_once_and_it_decays() {
        let mut pacer = FramePacer::new();
        pacer.set_headset_timing(headset(0, -2 * MS), 0);
        decode_relative_to_latch(&mut pacer, 0, 3 * MS);
        assert_eq!(pacer.margin_ns, MIN_MARGIN_NS + LATE_STEP_NS);
        for frame in 1..5 {
            decode_relative_to_latch(&mut pacer, frame * PERIOD, 3 * MS);
        }
        assert_eq!(pacer.margin_ns, MIN_MARGIN_NS + LATE_STEP_NS);
        // A frame decoded right at the latch is on time.
        decode_relative_to_latch(&mut pacer, 5 * PERIOD, 0);
        assert!(pacer.margin_ns < MIN_MARGIN_NS + LATE_STEP_NS);
        decode_relative_to_latch(&mut pacer, 6 * PERIOD, MS);
        assert!(pacer.margin_ns > MIN_MARGIN_NS + LATE_STEP_NS);
        for frame in 7..507 {
            decode_relative_to_latch(&mut pacer, frame * PERIOD, -MS);
        }
        assert!(pacer.margin_ns < MIN_MARGIN_NS + MS / 100);
        assert!(pacer.margin_ns >= MIN_MARGIN_NS);
    }

    #[test]
    fn the_margin_stops_growing_at_its_maximum() {
        let mut pacer = FramePacer::new();
        pacer.set_headset_timing(headset(0, 0), 0);
        for frame in 0..40 {
            let late_ns = if frame % 2 == 0 { MS } else { -MS };
            decode_relative_to_latch(&mut pacer, frame * PERIOD, late_ns);
        }
        assert_eq!(
            pacer.margin_ns,
            MAX_MARGIN_NS - (MAX_MARGIN_NS - MIN_MARGIN_NS) / 64
        );
    }

    #[test]
    fn frames_with_one_eye_missing_are_not_measured() {
        let mut pacer = FramePacer::new();
        for frame in 0..20 {
            pacer.record_decoded(Eye::Left, sent(frame * PERIOD), frame * PERIOD + 2 * MS);
        }
        assert_eq!(pacer.lead_ns(), DEFAULT_PIPELINE_NS + MIN_MARGIN_NS);
        assert_eq!(pacer.pending.len(), PENDING_FRAMES);
        pacer.record_decoded(Eye::Right, sent(19 * PERIOD), 19 * PERIOD + 3 * MS);
        assert_eq!(pacer.lead_ns(), 3 * MS + MIN_MARGIN_NS);
    }

    #[test]
    fn a_late_latch_does_not_move_the_deadline() {
        let mut pacer = FramePacer::new();
        pacer.set_headset_timing(headset(100 * MS, 100 * MS), 100 * MS);
        pacer.set_headset_timing(
            headset(100 * MS + PERIOD, 100 * MS + PERIOD + 3 * MS),
            100 * MS + PERIOD,
        );
        let next = pacer.predict(100 * MS + PERIOD);
        assert_eq!(next.wake_up_ns, next.display_ns - pacer.lead_ns());
    }

    #[test]
    fn predictions_advance_by_whole_periods() {
        let mut pacer = FramePacer::new();
        measure(&mut pacer, [3 * MS, 5 * MS], 10);
        pacer.set_headset_timing(headset(0, 0), 0);
        let mut now_ns = 0;
        let mut last: Option<FramePrediction> = None;
        for _ in 0..50 {
            let next = pacer.predict(now_ns);
            assert!(next.wake_up_ns >= now_ns);
            assert_eq!(next.display_ns.rem_euclid(PERIOD), 0);
            if let Some(last) = last {
                assert_eq!(next.display_ns - last.display_ns, PERIOD);
            }
            // The compositor wakes on time and commits, which takes 3 ms.
            now_ns = next.wake_up_ns + 3 * MS;
            last = Some(next);
        }
    }

    #[test]
    fn a_late_compositor_skips_to_the_next_display_time() {
        let mut pacer = FramePacer::new();
        pacer.set_headset_timing(headset(0, 0), 0);
        let first = pacer.predict(0);
        let second = pacer.predict(first.wake_up_ns + PERIOD + MS);
        assert_eq!(second.display_ns - first.display_ns, 2 * PERIOD);
        assert!(second.wake_up_ns >= first.wake_up_ns + PERIOD + MS);
    }

    #[test]
    fn records_that_cannot_be_right_are_ignored() {
        let now_ns = 5_000 * MS;
        let rejected = |timing: HeadsetTiming| {
            let mut pacer = FramePacer::new();
            pacer.set_headset_timing(timing, now_ns);
            pacer.grid.is_none()
        };
        let valid = headset(now_ns, now_ns - 2 * MS);
        assert!(!rejected(valid));
        for period_ns in [0, -PERIOD, 999_999, 100_000_001, i64::MAX] {
            assert!(
                rejected(HeadsetTiming { period_ns, ..valid }),
                "{period_ns}"
            );
        }
        for display_ns in [
            now_ns - 2_000 * MS,
            now_ns + 3_600_000 * MS,
            i64::MIN,
            i64::MAX,
        ] {
            assert!(
                rejected(HeadsetTiming {
                    display_ns,
                    ..valid
                }),
                "{display_ns}"
            );
        }
        for latch_ns in [now_ns - 2_000 * MS, now_ns + 2_000 * MS, i64::MIN, i64::MAX] {
            assert!(rejected(HeadsetTiming { latch_ns, ..valid }), "{latch_ns}");
        }
    }

    /// Feeds `records` display timing records with `period_ns` and returns
    /// what the last one returned.
    fn report_period(pacer: &mut FramePacer, period_ns: i64, records: u32) -> Option<u32> {
        let mut changed = None;
        for _ in 0..records {
            changed = pacer
                .set_headset_timing(headset(100 * MS, 100 * MS).with_period(period_ns), 100 * MS);
        }
        changed
    }

    #[test]
    fn the_display_rate_follows_another_rate_after_ten_records() {
        let mut pacer = FramePacer::new();
        pacer.set_stream_rate(90_000);
        assert_eq!(pacer.predict(100 * MS).refresh_millihertz, 90_000);
        assert_eq!(report_period(&mut pacer, 8_333_333, 9), None);
        assert_eq!(pacer.predict(100 * MS).refresh_millihertz, 90_000);
        assert_eq!(report_period(&mut pacer, 8_333_333, 1), Some(120_000));
        assert_eq!(pacer.predict(100 * MS).refresh_millihertz, 120_000);
        assert_eq!(report_period(&mut pacer, 8_333_333, 20), None);
    }

    #[test]
    fn a_record_of_the_current_rate_restarts_the_count() {
        let mut pacer = FramePacer::new();
        pacer.set_stream_rate(90_000);
        assert_eq!(report_period(&mut pacer, 8_333_333, 9), None);
        assert_eq!(report_period(&mut pacer, PERIOD, 1), None);
        assert_eq!(report_period(&mut pacer, 8_333_333, 9), None);
        assert_eq!(report_period(&mut pacer, 13_888_889, 9), None);
        assert_eq!(pacer.predict(100 * MS).refresh_millihertz, 90_000);
    }

    #[test]
    fn periods_within_half_a_hertz_are_the_same_rate() {
        let mut pacer = FramePacer::new();
        pacer.set_stream_rate(90_000);
        // 90.4 Hz.
        assert_eq!(report_period(&mut pacer, 11_061_947, 30), None);
        assert_eq!(pacer.predict(100 * MS).refresh_millihertz, 90_000);
    }

    #[test]
    fn a_rejected_record_keeps_the_previous_grid() {
        let mut pacer = FramePacer::new();
        pacer.set_headset_timing(headset(100 * MS, 100 * MS), 100 * MS);
        let grid = pacer.grid;
        pacer.set_headset_timing(headset(100 * MS, 100 * MS).with_period(0), 100 * MS);
        assert_eq!(pacer.grid, grid);
    }

    #[test]
    fn the_wake_up_stays_within_a_few_periods_of_now() {
        let mut pacer = FramePacer::new();
        // A latch a second before its display time, the most a record may claim.
        pacer.set_headset_timing(headset(1_000 * MS, 0), 1_000 * MS);
        for step in 0..10 {
            let now_ns = 1_000 * MS + step * PERIOD;
            let next = pacer.predict(now_ns);
            assert!(next.wake_up_ns >= now_ns);
            assert!(next.wake_up_ns <= now_ns + MAX_WAKE_PERIODS * PERIOD);
        }
    }

    #[test]
    fn the_lead_follows_the_sorted_window() {
        let mut pacer = FramePacer::new();
        for (frame, pipeline_ns) in (0..).zip([5, 1, 9, 3]) {
            let commit_ns = frame * PERIOD;
            pacer.record_decoded(Eye::Left, sent(commit_ns), commit_ns + pipeline_ns * MS);
            pacer.record_decoded(Eye::Right, sent(commit_ns), commit_ns + pipeline_ns * MS);
        }
        assert_eq!(pacer.pipeline.as_sorted(), [MS, 3 * MS, 5 * MS, 9 * MS]);
        assert_eq!(pacer.lead_ns(), 5 * MS + MIN_MARGIN_NS);
    }

    #[test]
    fn latch_min_window_matches_sliding_minimum() {
        use std::collections::VecDeque;

        let mut fast = LatchMinWindow::new();
        let mut reference = VecDeque::new();
        let mut state = 0x1234_5678_9abc_def0_u64;
        for step in 0..2000 {
            let value = match step {
                0..200 => step,
                200..400 => 400 - step,
                400..550 => 42,
                _ => {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    (state >> 48).cast_signed() - 32_768
                }
            };
            if reference.len() == LATCH_SAMPLES {
                reference.pop_front();
            }
            reference.push_back(value);
            let expected = reference.iter().copied().min().expect("non-empty");
            assert_eq!(fast.push(value), expected, "step {step}");
        }
    }

    #[test]
    fn pipeline_window_matches_sorted_sliding_window() {
        use std::collections::VecDeque;

        let mut fast = PipelineWindow::new();
        let mut reference = VecDeque::new();
        let mut state = 0xfedc_ba98_7654_3210_u64;
        for step in 0..1000 {
            let value = match step % 5 {
                0 => 5 * MS,
                1 => MS,
                _ => {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    ((state >> 40) % 20).cast_signed() * MS
                }
            };
            if reference.len() == PIPELINE_SAMPLES {
                reference.pop_front();
            }
            reference.push_back(value);
            fast.push(value);
            let mut expected: Vec<i64> = reference.iter().copied().collect();
            expected.sort_unstable();
            assert_eq!(fast.as_sorted(), expected.as_slice(), "step {step}");
            assert_eq!(
                fast.percentile(),
                Some(expected[(expected.len() - 1) * PIPELINE_PERCENTILE / 100])
            );
        }
    }
}
