//! What the desktop client does with frame records and the transport's
//! reassembly counts: per-second summaries, the `--stats-json` file and the
//! `--frames` check.

use std::fs::File;
use std::io::{LineWriter, Write};
use std::num::NonZeroI64;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use kestrel_client::{FrameOutcome, FrameRecord, Stats, Summary};
use kestrel_transport::{Eye, ReassemblyStats};
use serde::Serialize;
use serde_json::json;

/// Summaries cover this long.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct Telemetry {
    /// Line buffered, so a client that is killed leaves only whole lines.
    json: Option<LineWriter<File>>,
    stats: Stats,
    since: Instant,
    /// Reassembly counts at the start of the current interval.
    reassembly_since: [ReassemblyStats; 2],
    pub check: Option<FrameCheck>,
}

/// What happened during one summary interval.
#[derive(Debug, Clone, Copy)]
pub struct Interval {
    pub frames: Summary,
    /// Frames each eye reassembled or lost in the transport, left first.
    pub reassembly: [ReassemblyStats; 2],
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
            reassembly_since: [ReassemblyStats::default(); 2],
            check: frames.map(FrameCheck::new),
        })
    }

    pub fn add(&mut self, records: &[FrameRecord]) -> anyhow::Result<()> {
        for record in records {
            self.stats.add(record);
            if let Some(check) = &mut self.check {
                check.add(record);
            }
            self.write_json(&JsonRecord::from(record))?;
        }
        Ok(())
    }

    /// The summary of the last second, once a second has passed. Then also
    /// writes `reassembly`, the transport's counts so far, to the stats
    /// file.
    pub fn summary_due(
        &mut self,
        reassembly: [ReassemblyStats; 2],
    ) -> anyhow::Result<Option<Interval>> {
        let elapsed = self.since.elapsed();
        if elapsed < SUMMARY_INTERVAL {
            return Ok(None);
        }
        let interval = Interval {
            frames: self.stats.summary(elapsed),
            reassembly: [0, 1].map(|eye| since(reassembly[eye], self.reassembly_since[eye])),
        };
        self.stats = Stats::default();
        self.since = Instant::now();
        self.reassembly_since = reassembly;
        self.write_json(&reassembly_json(reassembly))?;
        Ok(Some(interval))
    }

    /// Writes the transport's final counts and flushes the stats file.
    pub fn flush(&mut self, reassembly: [ReassemblyStats; 2]) -> anyhow::Result<()> {
        self.write_json(&reassembly_json(reassembly))?;
        if let Some(json) = &mut self.json {
            json.flush().context("cannot write the stats file")?;
        }
        Ok(())
    }

    fn write_json(&mut self, value: &impl Serialize) -> anyhow::Result<()> {
        if let Some(json) = &mut self.json {
            let mut line = serde_json::to_vec(value)?;
            line.push(b'\n');
            json.write_all(&line)?;
        }
        Ok(())
    }
}

/// The counts in `now` that were added after `earlier`.
fn since(now: ReassemblyStats, earlier: ReassemblyStats) -> ReassemblyStats {
    ReassemblyStats {
        complete: now.complete - earlier.complete,
        recovered: now.recovered - earlier.recovered,
        lost: now.lost - earlier.lost,
    }
}

/// The `--stats-json` line with the transport's counts.
fn reassembly_json([left, right]: [ReassemblyStats; 2]) -> serde_json::Value {
    let counts = |stats: ReassemblyStats| {
        json!({
            "complete": stats.complete,
            "recovered": stats.recovered,
            "lost": stats.lost,
        })
    };
    json!({ "reassembly": { "left": counts(left), "right": counts(right) } })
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

    #[test]
    fn intervals_count_reassembly_since_the_previous_one() {
        let path = std::env::temp_dir().join(format!(
            "kestrel-client-telemetry-{}.jsonl",
            std::process::id()
        ));
        let mut telemetry = Telemetry::new(Some(&path), None).expect("file created");
        let counts = |complete, recovered, lost| ReassemblyStats {
            complete,
            recovered,
            lost,
        };
        telemetry.since -= SUMMARY_INTERVAL;
        let first = telemetry
            .summary_due([counts(80, 9, 1), counts(90, 0, 0)])
            .expect("written")
            .expect("due");
        assert_eq!(first.reassembly, [counts(80, 9, 1), counts(90, 0, 0)]);
        assert!(
            telemetry
                .summary_due([counts(81, 9, 1), counts(91, 0, 0)])
                .expect("written")
                .is_none()
        );
        telemetry.since -= SUMMARY_INTERVAL;
        let second = telemetry
            .summary_due([counts(160, 19, 1), counts(178, 1, 1)])
            .expect("written")
            .expect("due");
        assert_eq!(second.reassembly, [counts(80, 10, 0), counts(88, 1, 1)]);
        telemetry
            .flush([counts(170, 19, 1), counts(188, 1, 1)])
            .expect("flushed");

        let lines = std::fs::read_to_string(&path).expect("file read");
        std::fs::remove_file(&path).expect("file removed");
        assert_eq!(lines.lines().count(), 3);
        assert_eq!(
            lines.lines().last(),
            Some(concat!(
                r#"{"reassembly":{"left":{"complete":170,"lost":1,"recovered":19},"#,
                r#""right":{"complete":188,"lost":1,"recovered":1}}}"#
            ))
        );
    }
}
