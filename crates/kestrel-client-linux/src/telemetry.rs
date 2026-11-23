//! What the desktop client does with frame records: per-second summaries,
//! the `--stats-json` file and the `--frames` check.

use std::fs::File;
use std::io::{LineWriter, Write};
use std::num::NonZeroI64;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use kestrel_client::{FrameOutcome, FrameRecord, Stats, Summary};
use kestrel_transport::Eye;
use serde::Serialize;

/// Summaries cover this long.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct Telemetry {
    /// Line buffered, so a client that is killed leaves only whole lines.
    json: Option<LineWriter<File>>,
    stats: Stats,
    since: Instant,
    pub check: Option<FrameCheck>,
}

impl Telemetry {
    pub fn new(json: Option<&Path>, frames: Option<u32>) -> anyhow::Result<Self> {
        let json = json
            .map(|path| {
                File::create(path)
                    .map(LineWriter::new)
                    .with_context(|| format!("cannot create {}", path.display()))
            })
            .transpose()?;
        Ok(Self {
            json,
            stats: Stats::default(),
            since: Instant::now(),
            check: frames.map(FrameCheck::new),
        })
    }

    pub fn add(&mut self, records: &[FrameRecord]) -> anyhow::Result<()> {
        for record in records {
            self.stats.add(record);
            if let Some(check) = &mut self.check {
                check.add(record);
            }
            if let Some(json) = &mut self.json {
                let mut line = serde_json::to_vec(&JsonRecord::from(record))?;
                line.push(b'\n');
                json.write_all(&line)?;
            }
        }
        Ok(())
    }

    /// The summary of the last second, once a second has passed.
    pub fn summary_due(&mut self) -> Option<Summary> {
        let elapsed = self.since.elapsed();
        (elapsed >= SUMMARY_INTERVAL).then(|| {
            let summary = self.stats.summary(elapsed);
            self.stats = Stats::default();
            self.since = Instant::now();
            summary
        })
    }

    pub fn flush(&mut self) -> anyhow::Result<()> {
        if let Some(json) = &mut self.json {
            json.flush().context("cannot write the stats file")?;
        }
        Ok(())
    }
}

/// Counts the first `target` frames of each eye, from the first frame that
/// arrives, and which of them were decoded.
#[derive(Debug)]
pub struct FrameCheck {
    target: u32,
    eyes: [EyeCount; 2],
}

#[derive(Debug, Default, Clone, Copy)]
struct EyeCount {
    first: Option<u32>,
    seen: u32,
    decoded: u32,
}

impl FrameCheck {
    fn new(target: u32) -> Self {
        Self {
            target,
            eyes: [EyeCount::default(); 2],
        }
    }

    fn add(&mut self, record: &FrameRecord) {
        let count = &mut self.eyes[eye_index(record.eye)];
        let first = *count.first.get_or_insert(record.frame_index);
        if record.frame_index.wrapping_sub(first) < self.target {
            count.seen += 1;
            if record.outcome.is_decoded() {
                count.decoded += 1;
            }
        }
    }

    pub fn is_done(&self) -> bool {
        self.eyes.iter().all(|count| count.seen >= self.target)
    }

    /// Frames among the first `target` of each eye that were not decoded,
    /// left first.
    pub fn missing(&self) -> [u32; 2] {
        self.eyes
            .map(|count| self.target.saturating_sub(count.decoded))
    }
}

fn eye_index(eye: Eye) -> usize {
    match eye {
        Eye::Left => 0,
        Eye::Right => 1,
    }
}

/// One line of the `--stats-json` file. Times are `XrTime` in nanoseconds.
#[derive(Debug, Serialize)]
struct JsonRecord {
    eye: &'static str,
    frame: u32,
    outcome: &'static str,
    keyframe: bool,
    display_time: Option<i64>,
    first_shard_received: Option<i64>,
    reassembled: Option<i64>,
    decode_start: Option<i64>,
    decode_end: Option<i64>,
    composited: Option<i64>,
    displayed: Option<i64>,
}

impl From<&FrameRecord> for JsonRecord {
    fn from(record: &FrameRecord) -> Self {
        let time = |stage: Option<NonZeroI64>| stage.map(NonZeroI64::get);
        let times = &record.times;
        Self {
            eye: match record.eye {
                Eye::Left => "left",
                Eye::Right => "right",
            },
            frame: record.frame_index,
            outcome: match record.outcome {
                FrameOutcome::Presented => "presented",
                FrameOutcome::Superseded => "superseded",
                FrameOutcome::Undecodable => "undecodable",
                FrameOutcome::Skipped => "skipped",
                FrameOutcome::Lost => "lost",
            },
            keyframe: record.keyframe,
            display_time: record.display_time,
            first_shard_received: time(times.first_shard_received),
            reassembled: time(times.reassembled),
            decode_start: time(times.decode_start),
            decode_end: time(times.decode_end),
            composited: time(times.composited),
            displayed: time(times.displayed),
        }
    }
}

#[cfg(test)]
mod tests {
    use kestrel_proto::feedback::FrameTimes;

    use super::*;

    fn record(eye: Eye, frame_index: u32, outcome: FrameOutcome) -> FrameRecord {
        FrameRecord {
            eye,
            frame_index,
            outcome,
            keyframe: false,
            display_time: None,
            times: FrameTimes {
                stream: eye.stream(),
                frame_index,
                first_shard_received: None,
                reassembled: None,
                decode_start: None,
                decode_end: None,
                composited: None,
                displayed: None,
            },
        }
    }

    #[test]
    fn check_counts_frames_from_the_first_one_seen() {
        let mut check = FrameCheck::new(3);
        for (eye, index, outcome) in [
            (Eye::Left, 10, FrameOutcome::Presented),
            (Eye::Left, 11, FrameOutcome::Lost),
            (Eye::Right, 4, FrameOutcome::Superseded),
            (Eye::Right, 5, FrameOutcome::Presented),
            (Eye::Left, 12, FrameOutcome::Presented),
        ] {
            check.add(&record(eye, index, outcome));
        }
        assert!(!check.is_done());
        check.add(&record(Eye::Right, 7, FrameOutcome::Presented));
        assert!(!check.is_done(), "frame 7 is outside the first three");
        check.add(&record(Eye::Right, 6, FrameOutcome::Presented));
        assert!(check.is_done());
        assert_eq!(check.missing(), [1, 0]);
    }

    #[test]
    fn json_lines_name_the_outcome() {
        let line = serde_json::to_string(&JsonRecord::from(&record(
            Eye::Right,
            3,
            FrameOutcome::Skipped,
        )))
        .expect("serializes");
        assert!(line.starts_with(r#"{"eye":"right","frame":3,"outcome":"skipped""#));
    }
}
