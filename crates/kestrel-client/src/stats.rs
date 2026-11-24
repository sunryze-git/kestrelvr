use std::num::NonZeroI64;
use std::time::Duration;

use kestrel_proto::feedback::FrameTimes;
use kestrel_proto::frame::{FrameFlags, FrameMetadata};
use kestrel_transport::Eye;

/// What happened to one frame of one eye.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameOutcome {
    Presented,
    /// Decoded, but a newer frame of the same eye replaced it before the
    /// next present.
    Superseded,
    /// The decoder rejected it, and the client asked for a keyframe.
    Undecodable,
    /// The decoder dropped it while waiting for a keyframe.
    Skipped,
    /// It never reached the decoder: the transport could not reassemble it
    /// in time, or the server dropped it while the link was down.
    Lost,
}

impl FrameOutcome {
    /// Whether the frame was decoded, shown or not.
    #[must_use]
    pub fn is_decoded(self) -> bool {
        matches!(self, Self::Presented | Self::Superseded)
    }
}

/// The client stages one frame passed. Every frame index of a session gets
/// exactly one record per eye.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameRecord {
    pub eye: Eye,
    pub frame_index: u32,
    pub outcome: FrameOutcome,
    /// Whether the server marked it as a keyframe. Unknown, so `false`, for
    /// lost frames.
    pub keyframe: bool,
    /// Decoded after a frame of its eye since the last keyframe was not, so
    /// the picture can show errors from the missing reference. `false` for
    /// frames that were not decoded.
    pub reference_broken: bool,
    /// The display time the server rendered the frame for, from its
    /// metadata. `None` for lost frames.
    pub display_time: Option<i64>,
    /// Stage times as sent to the server.
    pub times: FrameTimes,
}

impl FrameRecord {
    /// The record of a frame that reached the decoder or the slot.
    pub(crate) fn new(
        eye: Eye,
        frame_index: u32,
        outcome: FrameOutcome,
        metadata: &FrameMetadata,
        reference_broken: bool,
        times: FrameTimes,
    ) -> Self {
        Self {
            eye,
            frame_index,
            outcome,
            keyframe: metadata.flags.contains(FrameFlags::KEYFRAME),
            reference_broken: reference_broken && outcome.is_decoded(),
            display_time: Some(metadata.display_time),
            times,
        }
    }

    /// Display time of the presented frame minus the display time the
    /// server rendered it for.
    #[must_use]
    pub fn latency(&self) -> Option<Duration> {
        span(self.display_time, self.times.displayed.map(NonZeroI64::get))
    }

    /// From the first shard's arrival to the display time of the presented
    /// frame.
    #[must_use]
    pub fn client_time(&self) -> Option<Duration> {
        span(
            self.times.first_shard_received.map(NonZeroI64::get),
            self.times.displayed.map(NonZeroI64::get),
        )
    }

    #[must_use]
    pub fn decode_time(&self) -> Option<Duration> {
        span(
            self.times.decode_start.map(NonZeroI64::get),
            self.times.decode_end.map(NonZeroI64::get),
        )
    }
}

fn span(from: Option<i64>, to: Option<i64>) -> Option<Duration> {
    let nanos = to?.checked_sub(from?)?;
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

/// What one eye showed at each display refresh, counted from its first
/// presented frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DisplayStats {
    /// Display refreshes, including those the render loop missed.
    pub refreshes: u64,
    /// Refreshes that showed the eye's previous frame again because no new
    /// one was due, including those the render loop missed.
    pub frozen: u64,
    /// Refreshes that showed a new frame whose
    /// [`reference_broken`](FrameRecord::reference_broken) is set.
    pub broken: u64,
}

impl DisplayStats {
    /// Refreshes that were frozen or broken: the visibly corrupted frames.
    #[must_use]
    pub fn corrupted(&self) -> u64 {
        self.frozen + self.broken
    }

    /// Counts one present that follows `missed` refreshes the render loop
    /// skipped. `new` is whether it showed a new frame and whether that
    /// frame's reference is broken; `shown_before` whether the eye had
    /// shown a frame before.
    pub(crate) fn add_present(&mut self, missed: u64, new: Option<bool>, shown_before: bool) {
        if shown_before {
            self.refreshes += missed;
            self.frozen += missed;
        }
        match new {
            Some(reference_broken) => {
                self.refreshes += 1;
                self.broken += u64::from(reference_broken);
            }
            None if shown_before => {
                self.refreshes += 1;
                self.frozen += 1;
            }
            None => {}
        }
    }
}

/// Totals over a stretch of [`FrameRecord`]s.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    presented: u32,
    superseded: u32,
    missing: u32,
    decode: Mean,
    latency: Mean,
    client: Mean,
}

/// Averages of a [`Stats`] stretch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Summary {
    /// Presented frames per eye per second.
    pub fps: f64,
    pub presented: u32,
    pub superseded: u32,
    /// Lost, skipped and undecodable frames.
    pub missing: u32,
    pub decode: Option<Duration>,
    /// See [`FrameRecord::latency`].
    pub latency: Option<Duration>,
    /// See [`FrameRecord::client_time`].
    pub client: Option<Duration>,
}

impl Stats {
    pub fn add(&mut self, record: &FrameRecord) {
        match record.outcome {
            FrameOutcome::Presented => {
                self.presented += 1;
                self.latency.add(record.latency());
                self.client.add(record.client_time());
            }
            FrameOutcome::Superseded => self.superseded += 1,
            FrameOutcome::Undecodable | FrameOutcome::Skipped | FrameOutcome::Lost => {
                self.missing += 1;
            }
        }
        if record.outcome.is_decoded() {
            self.decode.add(record.decode_time());
        }
    }

    /// Averages over the records added during `elapsed`.
    #[must_use]
    pub fn summary(&self, elapsed: Duration) -> Summary {
        let seconds = elapsed.as_secs_f64();
        Summary {
            fps: if seconds > 0.0 {
                f64::from(self.presented) / 2.0 / seconds
            } else {
                0.0
            },
            presented: self.presented,
            superseded: self.superseded,
            missing: self.missing,
            decode: self.decode.get(),
            latency: self.latency.get(),
            client: self.client.get(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Mean {
    total: Duration,
    count: u32,
}

impl Mean {
    fn add(&mut self, sample: Option<Duration>) {
        if let Some(sample) = sample {
            self.total += sample;
            self.count += 1;
        }
    }

    fn get(self) -> Option<Duration> {
        (self.count > 0).then(|| self.total / self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(outcome: FrameOutcome, display_time: i64, stages: [i64; 6]) -> FrameRecord {
        let [first, reassembled, start, end, composited, displayed] = stages.map(NonZeroI64::new);
        FrameRecord {
            eye: Eye::Left,
            frame_index: 7,
            outcome,
            keyframe: false,
            reference_broken: false,
            display_time: Some(display_time),
            times: FrameTimes {
                stream: Eye::Left.stream(),
                frame_index: 7,
                first_shard_received: first,
                reassembled,
                decode_start: start,
                decode_end: end,
                composited,
                displayed,
            },
        }
    }

    #[test]
    fn averages_presented_frames_per_eye() {
        let mut stats = Stats::default();
        for _ in 0..90 {
            stats.add(&record(
                FrameOutcome::Presented,
                1_000,
                [2_000, 3_000, 3_000, 5_000, 6_000, 11_000],
            ));
        }
        stats.add(&record(
            FrameOutcome::Superseded,
            1_000,
            [2_000, 3_000, 3_000, 9_000, 0, 0],
        ));
        stats.add(&record(FrameOutcome::Lost, 0, [0; 6]));

        let summary = stats.summary(Duration::from_millis(500));
        assert!((summary.fps - 90.0).abs() < 1e-9, "{}", summary.fps);
        assert_eq!(
            (summary.presented, summary.superseded, summary.missing),
            (90, 1, 1)
        );
        assert_eq!(summary.decode, Some(Duration::from_nanos(2_043)));
        assert_eq!(summary.latency, Some(Duration::from_nanos(10_000)));
        assert_eq!(summary.client, Some(Duration::from_nanos(9_000)));
    }

    #[test]
    fn refreshes_before_the_first_frame_are_not_counted() {
        let mut display = DisplayStats::default();
        display.add_present(3, None, false);
        assert_eq!(display, DisplayStats::default());
        display.add_present(2, Some(false), false);
        assert_eq!(
            display,
            DisplayStats {
                refreshes: 1,
                frozen: 0,
                broken: 0
            }
        );
    }

    #[test]
    fn missed_and_repeated_refreshes_are_frozen() {
        let mut display = DisplayStats::default();
        display.add_present(0, Some(false), false);
        display.add_present(0, None, true);
        display.add_present(2, Some(false), true);
        display.add_present(0, Some(true), true);
        assert_eq!(
            display,
            DisplayStats {
                refreshes: 6,
                frozen: 3,
                broken: 1
            }
        );
        assert_eq!(display.corrupted(), 4);
    }

    #[test]
    fn missing_stages_give_no_times() {
        let summary = Stats::default().summary(Duration::ZERO);
        assert_eq!(summary.fps, 0.0);
        assert_eq!(summary.decode, None);
        assert_eq!(summary.latency, None);
    }
}
