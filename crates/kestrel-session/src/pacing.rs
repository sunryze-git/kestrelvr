//! Frame pacing for Monado's compositor: when to commit each frame and the
//! display time to render it for, so that both eyes are decoded just before
//! the headset takes them.

use std::collections::VecDeque;
use std::ops::RangeInclusive;

use kestrel_transport::Eye;

/// Time between a frame's decode end and the latch it is meant for, on top
/// of the estimated pipeline time.
const MARGIN_NS: i64 = 1_000_000;

/// Commit to decode end of the later eye assumed before any frame has been
/// measured.
const DEFAULT_PIPELINE_NS: i64 = 8_000_000;

/// Measured frames the pipeline estimate is taken from: two seconds at 90 Hz.
const PIPELINE_SAMPLES: usize = 180;

/// The pipeline estimate is this percentile of the measured frames.
const PIPELINE_PERCENTILE: usize = 99;

/// Display timing records the latch offset is taken from: one second at
/// 90 Hz.
const LATCH_SAMPLES: usize = 90;

/// Frames whose eyes are still waiting for the other eye's feedback.
const PENDING_FRAMES: usize = 16;

/// Display periods the headset may report: 1 ms to 100 ms.
const PERIOD_RANGE_NS: RangeInclusive<i64> = 1_000_000..=100_000_000;

/// How far a reported display time or latch may be from the server's clock.
/// A larger gap means a bad clock sync or a corrupt record.
const MAX_TIMING_SKEW_NS: i64 = 1_000_000_000;

/// The compositor never waits longer than this many periods for a commit.
const MAX_WAKE_PERIODS: i64 = 4;

/// The 90 Hz frame interval, used until the session starts and when the
/// pacer fails.
const DEFAULT_PERIOD_NS: i64 = 11_111_111;

/// The headset's display timing in server time: a display time, the period
/// of later ones, and the latch, when the headset takes decoded frames for
/// that display time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_field_names,
    reason = "every field is a time in nanoseconds"
)]
pub struct HeadsetTiming {
    pub display_ns: i64,
    pub period_ns: i64,
    pub latch_ns: i64,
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
}

/// Places frames on the headset's display grid. Until the headset reports
/// its display timing, frames follow a grid at the stream's refresh rate.
#[derive(Debug)]
pub struct FramePacer {
    stream_period_ns: i64,
    /// The display times frames are placed on, with the earliest recent
    /// latch.
    grid: Option<HeadsetTiming>,
    /// Latch minus display time of recent records, newest last.
    latch_offsets: VecDeque<i64>,
    /// Commit to decode end of the later eye of recent frames, newest last.
    pipeline: VecDeque<i64>,
    /// The same times in ascending order.
    pipeline_sorted: Vec<i64>,
    pending: VecDeque<PendingFrame>,
    last_display_ns: Option<i64>,
    next_frame_id: i64,
}

#[derive(Debug, Clone, Copy)]
struct PendingFrame {
    commit_ns: i64,
    decode_end_ns: [Option<i64>; 2],
}

impl FramePacer {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            stream_period_ns: DEFAULT_PERIOD_NS,
            grid: None,
            latch_offsets: VecDeque::new(),
            pipeline: VecDeque::new(),
            pipeline_sorted: Vec::new(),
            pending: VecDeque::new(),
            last_display_ns: None,
            next_frame_id: 0,
        }
    }

    /// Paces at `refresh_millihertz` until the headset reports its display
    /// timing.
    pub fn set_stream_rate(&mut self, refresh_millihertz: u32) {
        self.stream_period_ns = 1_000_000_000_000 / i64::from(refresh_millihertz.max(1));
    }

    /// Takes the headset's latest display timing, ignoring records that
    /// cannot be right at `now_ns`.
    pub fn set_headset_timing(&mut self, timing: HeadsetTiming, now_ns: i64) {
        let near_now = |time_ns: i64| time_ns.abs_diff(now_ns) <= MAX_TIMING_SKEW_NS.unsigned_abs();
        if !PERIOD_RANGE_NS.contains(&timing.period_ns)
            || !near_now(timing.display_ns)
            || !near_now(timing.latch_ns)
        {
            return;
        }
        if self.latch_offsets.len() == LATCH_SAMPLES {
            self.latch_offsets.pop_front();
        }
        self.latch_offsets
            .push_back(timing.latch_ns - timing.display_ns);
        // The earliest latch seen recently, so that a late wake-up of the
        // headset's render loop does not move the deadline.
        let latch_offset_ns = self.latch_offsets.iter().copied().min().unwrap_or(0);
        self.grid = Some(HeadsetTiming {
            latch_ns: timing.display_ns + latch_offset_ns,
            ..timing
        });
    }

    /// Records when the client finished decoding `eye` of the frame
    /// committed at `commit_ns`. Once both eyes are in, the later one gives
    /// the frame's pipeline time.
    pub fn record_decoded(&mut self, eye: Eye, commit_ns: i64, decode_end_ns: i64) {
        let index = self
            .pending
            .iter()
            .position(|frame| frame.commit_ns == commit_ns)
            .unwrap_or_else(|| {
                if self.pending.len() == PENDING_FRAMES {
                    self.pending.pop_front();
                }
                self.pending.push_back(PendingFrame {
                    commit_ns,
                    decode_end_ns: [None; 2],
                });
                self.pending.len() - 1
            });
        let frame = &mut self.pending[index];
        frame.decode_end_ns[eye as usize] = Some(decode_end_ns);
        if let [Some(left), Some(right)] = frame.decode_end_ns {
            self.pending.remove(index);
            if self.pipeline.len() == PIPELINE_SAMPLES
                && let Some(oldest) = self.pipeline.pop_front()
            {
                let at = self.pipeline_sorted.partition_point(|&time| time < oldest);
                self.pipeline_sorted.remove(at);
            }
            let time_ns = left.max(right) - commit_ns;
            self.pipeline.push_back(time_ns);
            let at = self.pipeline_sorted.partition_point(|&time| time < time_ns);
            self.pipeline_sorted.insert(at, time_ns);
        }
    }

    /// Time from commit to the latch the frame is meant for. Frames that
    /// arrive earlier wait in the client until their display time.
    fn lead_ns(&self) -> i64 {
        let sorted = &self.pipeline_sorted;
        if sorted.is_empty() {
            return DEFAULT_PIPELINE_NS + MARGIN_NS;
        }
        sorted[(sorted.len() - 1) * PIPELINE_PERCENTILE / 100] + MARGIN_NS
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
        display_ns: wake_up_ns + DEFAULT_PIPELINE_NS + MARGIN_NS,
        period_ns: DEFAULT_PERIOD_NS,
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

    fn measure(pacer: &mut FramePacer, pipeline_ns: [i64; 2], frames: i64) {
        for frame in 0..frames {
            let commit_ns = frame * PERIOD;
            pacer.record_decoded(Eye::Left, commit_ns, commit_ns + pipeline_ns[0]);
            pacer.record_decoded(Eye::Right, commit_ns, commit_ns + pipeline_ns[1]);
        }
    }

    #[test]
    fn follows_the_stream_rate_until_the_headset_reports() {
        let mut pacer = FramePacer::new();
        pacer.set_stream_rate(72_000);
        let first = pacer.predict(1_000 * MS);
        assert_eq!(first.period_ns, 13_888_888);
        assert_eq!(
            first.wake_up_ns,
            first.display_ns - DEFAULT_PIPELINE_NS - MARGIN_NS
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
    fn the_estimate_covers_slow_frames() {
        let mut pacer = FramePacer::new();
        measure(&mut pacer, [4 * MS, 5 * MS], 170);
        measure(&mut pacer, [4 * MS, 7 * MS], 10);
        assert_eq!(pacer.lead_ns(), 7 * MS + MARGIN_NS);
        // Slow frames leave the window.
        measure(&mut pacer, [4 * MS, 5 * MS], 180);
        assert_eq!(pacer.lead_ns(), 5 * MS + MARGIN_NS);
    }

    #[test]
    fn frames_with_one_eye_missing_are_not_measured() {
        let mut pacer = FramePacer::new();
        for frame in 0..20 {
            pacer.record_decoded(Eye::Left, frame * PERIOD, frame * PERIOD + 2 * MS);
        }
        assert_eq!(pacer.lead_ns(), DEFAULT_PIPELINE_NS + MARGIN_NS);
        assert_eq!(pacer.pending.len(), PENDING_FRAMES);
        pacer.record_decoded(Eye::Right, 19 * PERIOD, 19 * PERIOD + 3 * MS);
        assert_eq!(pacer.lead_ns(), 3 * MS + MARGIN_NS);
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
            pacer.record_decoded(Eye::Left, commit_ns, commit_ns + pipeline_ns * MS);
            pacer.record_decoded(Eye::Right, commit_ns, commit_ns + pipeline_ns * MS);
        }
        assert_eq!(pacer.pipeline_sorted, [MS, 3 * MS, 5 * MS, 9 * MS]);
        assert_eq!(pacer.lead_ns(), 5 * MS + MARGIN_NS);
    }
}
