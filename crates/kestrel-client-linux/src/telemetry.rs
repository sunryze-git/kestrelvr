//! What the desktop client does with frame records, the transport's
//! reassembly counts and the display counts: per-second summaries, the
//! `--stats-json` file and the `--frames` check.

use std::fs::File;
use std::io::{LineWriter, Write};
use std::num::NonZeroI64;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use kestrel_client_core::{Client, DisplayStats, FrameOutcome, FrameRecord, Stats, Summary};
use kestrel_transport::{Eye, ReassemblyStats};
use serde::Serialize;
use serde_json::json;

/// Summaries cover this long.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct Telemetry {
    /// Line buffered, so a client that is killed leaves only whole lines.
    json: Option<LineWriter<File>>,
    /// Reusable buffer for JSON-lines formatting.
    line_buf: Vec<u8>,
    stats: Stats,
    since: Instant,
    /// Counts at the start of the current interval.
    counts_since: Counts,
    pub check: Option<FrameCheck>,
}

/// The client's running counts per eye, left first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Frames each eye reassembled or lost in the transport.
    pub reassembly: [ReassemblyStats; 2],
    /// What each eye showed at each display refresh.
    pub display: [DisplayStats; 2],
}

impl Counts {
    pub fn of(client: &Client) -> Self {
        Self {
            reassembly: client.reassembly_stats(),
            display: client.display_stats(),
        }
    }

    /// The counts in `self` that were added after `earlier`.
    fn since(&self, earlier: &Self) -> Self {
        Self {
            reassembly: [0, 1].map(|eye| {
                let (now, earlier) = (self.reassembly[eye], earlier.reassembly[eye]);
                ReassemblyStats {
                    complete: now.complete - earlier.complete,
                    recovered: now.recovered - earlier.recovered,
                    lost: now.lost - earlier.lost,
                }
            }),
            display: [0, 1].map(|eye| {
                let (now, earlier) = (self.display[eye], earlier.display[eye]);
                DisplayStats {
                    refreshes: now.refreshes - earlier.refreshes,
                    frozen: now.frozen - earlier.frozen,
                }
            }),
        }
    }

    /// The `--stats-json` line with these counts.
    fn json(&self) -> serde_json::Value {
        let reassembly = |stats: ReassemblyStats| {
            json!({
                "complete": stats.complete,
                "recovered": stats.recovered,
                "lost": stats.lost,
            })
        };
        let display = |stats: DisplayStats| {
            json!({
                "refreshes": stats.refreshes,
                "frozen": stats.frozen,
            })
        };
        let [left, right] = self.reassembly;
        let [left_display, right_display] = self.display;
        json!({
            "reassembly": { "left": reassembly(left), "right": reassembly(right) },
            "display": { "left": display(left_display), "right": display(right_display) },
        })
    }
}

/// What happened during one summary interval.
#[derive(Debug, Clone, Copy)]
pub struct Interval {
    pub frames: Summary,
    pub counts: Counts,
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
        let line_buf = if json.is_some() {
            Vec::with_capacity(256)
        } else {
            Vec::new()
        };
        Ok(Self {
            json,
            line_buf,
            stats: Stats::default(),
            since: Instant::now(),
            counts_since: Counts::default(),
            check: frames.map(FrameCheck::new),
        })
    }

    /// Incorporates finished `records` and returns whether any record arrived.
    pub fn add(&mut self, records: impl IntoIterator<Item = FrameRecord>) -> anyhow::Result<bool> {
        let mut any = false;
        for record in records {
            any = true;
            self.stats.add(&record);
            if let Some(check) = &mut self.check {
                check.add(&record);
            }
            self.write_json(&JsonRecord::from(&record))?;
        }
        Ok(any)
    }

    /// The summary of the last second, once a second has passed. Then also
    /// writes `counts`, the client's counts so far, to the stats file.
    pub fn summary_due(&mut self, counts: Counts) -> anyhow::Result<Option<Interval>> {
        let elapsed = self.since.elapsed();
        if elapsed < SUMMARY_INTERVAL {
            return Ok(None);
        }
        let interval = Interval {
            frames: self.stats.summary(elapsed),
            counts: counts.since(&self.counts_since),
        };
        self.stats = Stats::default();
        self.since = Instant::now();
        self.counts_since = counts;
        self.write_json(&counts.json())?;
        Ok(Some(interval))
    }

    /// Writes the final counts and flushes the stats file.
    pub fn flush(&mut self, counts: Counts) -> anyhow::Result<()> {
        self.write_json(&counts.json())?;
        if let Some(json) = &mut self.json {
            json.flush().context("cannot write the stats file")?;
        }
        Ok(())
    }

    fn write_json(&mut self, value: &impl Serialize) -> anyhow::Result<()> {
        if let Some(json) = &mut self.json {
            self.line_buf.clear();
            serde_json::to_writer(&mut self.line_buf, value)?;
            self.line_buf.push(b'\n');
            json.write_all(&self.line_buf)?;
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
    reference: Option<u32>,
    reference_broken: bool,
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
            reference: record.reference,
            reference_broken: record.reference_broken,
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
            reference: None,
            reference_broken: false,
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
    fn intervals_count_since_the_previous_one() {
        let path = std::env::temp_dir().join(format!(
            "kestrel-client-telemetry-{}.jsonl",
            std::process::id()
        ));
        let mut telemetry = Telemetry::new(Some(&path), None).expect("file created");
        let reassembly = |complete, recovered, lost| ReassemblyStats {
            complete,
            recovered,
            lost,
        };
        let display = |refreshes, frozen| DisplayStats { refreshes, frozen };
        let counts = |left: [u64; 5], right: [u64; 5]| Counts {
            reassembly: [left, right].map(|[a, b, c, ..]| reassembly(a, b, c)),
            display: [left, right].map(|[.., a, b]| display(a, b)),
        };
        telemetry.since -= SUMMARY_INTERVAL;
        let first = telemetry
            .summary_due(counts([80, 9, 1, 90, 2], [90, 0, 0, 90, 0]))
            .expect("written")
            .expect("due");
        assert_eq!(first.counts, counts([80, 9, 1, 90, 2], [90, 0, 0, 90, 0]));
        assert!(
            telemetry
                .summary_due(counts([81, 9, 1, 91, 2], [91, 0, 0, 91, 0]))
                .expect("written")
                .is_none()
        );
        telemetry.since -= SUMMARY_INTERVAL;
        let second = telemetry
            .summary_due(counts([160, 19, 1, 180, 3], [178, 1, 1, 180, 2]))
            .expect("written")
            .expect("due");
        assert_eq!(second.counts, counts([80, 10, 0, 90, 1], [88, 1, 1, 90, 2]));
        telemetry
            .flush(counts([170, 19, 1, 190, 3], [188, 1, 1, 190, 2]))
            .expect("flushed");

        let lines = std::fs::read_to_string(&path).expect("file read");
        std::fs::remove_file(&path).expect("file removed");
        assert_eq!(lines.lines().count(), 3);
        assert_eq!(
            lines.lines().last(),
            Some(concat!(
                r#"{"display":{"left":{"frozen":3,"refreshes":190},"#,
                r#""right":{"frozen":2,"refreshes":190}},"#,
                r#""reassembly":{"left":{"complete":170,"lost":1,"recovered":19},"#,
                r#""right":{"complete":188,"lost":1,"recovered":1}}}"#
            ))
        );
    }
}
