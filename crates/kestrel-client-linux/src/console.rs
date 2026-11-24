//! Drives the client without a window and prints a summary every second:
//! headless, and in OpenXR mode.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use kestrel_client::{Client, FrameSink, PoseSource, State};

use crate::telemetry::{Counts, Interval, Telemetry};

/// With `--frames`, give up after this long without a finished frame.
const STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// A sink that can save the eye images of its next present.
pub trait Snapshot {
    /// Saves the eye images of the next present as `left.ppm` and
    /// `right.ppm` in `dir`.
    fn snapshot_next(&mut self, dir: PathBuf);
}

/// Streams until the session ends or, with a frame check, until it is done.
/// Prints a summary every second. With `snapshot`, saves the eye images
/// shown when the check is done.
pub fn run(
    mut client: Client,
    sink: &mut (impl FrameSink + Snapshot),
    poses: &mut impl PoseSource,
    mut telemetry: Telemetry,
    mut snapshot: Option<PathBuf>,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let mut last_record = Instant::now();
    let mut code_announced = false;
    let result = loop {
        if let Err(error) = client.run_frame(sink, poses) {
            break Err(error.into());
        }
        crate::announce_pairing(client.state(), &mut code_announced);
        if matches!(client.state(), State::Pairing(_)) {
            last_record = Instant::now();
        }
        let records = client.take_records();
        if !records.is_empty() {
            last_record = Instant::now();
        }
        telemetry.add(&records)?;
        if let Some(interval) = telemetry.summary_due(Counts::of(&client))? {
            println!(
                "{}",
                summary_line(started.elapsed(), client.state(), &interval)
            );
        }
        let Some(check) = &telemetry.check else {
            continue;
        };
        if check.is_done() {
            let missing = check.missing();
            if let Some(dir) = snapshot.take() {
                sink.snapshot_next(dir);
                if let Err(error) = client.run_frame(sink, poses) {
                    break Err(error.into());
                }
            }
            break Ok(missing);
        }
        if last_record.elapsed() > STALL_TIMEOUT {
            break Err(anyhow!("no frames for {} s", STALL_TIMEOUT.as_secs()));
        }
    };
    telemetry.flush(Counts::of(&client))?;
    let [left, right] = result?;
    println!("missing frames: {left} left, {right} right");
    if left + right > 0 {
        bail!("{} frames were not decoded", left + right);
    }
    Ok(())
}

fn summary_line(elapsed: Duration, state: &State, interval: &Interval) -> String {
    let summary = &interval.frames;
    let [left, right] = interval.counts.reassembly;
    let [left_display, right_display] = interval.counts.display;
    let state = match state {
        State::Connecting => "connecting",
        State::Pairing(_) => "pairing",
        State::Streaming(_) => "streaming",
        State::Reconnecting => "reconnecting",
        State::Closed(_) => "closed",
    };
    let millis = |time: Option<Duration>| {
        time.map_or_else(
            || "-".to_owned(),
            |time| format!("{:.1} ms", time.as_secs_f64() * 1e3),
        )
    };
    format!(
        "{:>4} s  {state:<12} {:>5.1} fps  decode {:>8}  latency {:>8}  client {:>8}  \
         presented {}  superseded {}  missing {}  frozen {}/{}  broken {}/{}  complete {}/{}  \
         recovered {}/{}  lost {}/{}",
        elapsed.as_secs(),
        summary.fps,
        millis(summary.decode),
        millis(summary.latency),
        millis(summary.client),
        summary.presented,
        summary.superseded,
        summary.missing,
        left_display.frozen,
        right_display.frozen,
        left_display.broken,
        right_display.broken,
        left.complete,
        right.complete,
        left.recovered,
        right.recovered,
        left.lost,
        right.lost
    )
}
