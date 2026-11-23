//! Runs the client without a window, for CI and loopback tests.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use kestrel_client::{Client, EyeView, FrameSink, FrameTiming, SinkError, State};
use kestrel_transport::XrClock;

use crate::pacer::Pacer;
use crate::poses::DesktopPoses;
use crate::snapshot;
use crate::telemetry::{Interval, Telemetry};

/// With `--frames`, give up after this long without a finished frame.
const STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Presents nothing; frames count as shown at each tick.
#[derive(Debug)]
struct HeadlessSink {
    pacer: Pacer,
    clock: XrClock,
    /// Where the next present saves the eye images.
    snapshot: Option<PathBuf>,
}

impl FrameSink for HeadlessSink {
    fn set_refresh_rate(&mut self, millihertz: u32) {
        self.pacer.set_rate(millihertz);
    }

    fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
        self.pacer.wait();
        Ok(FrameTiming {
            predicted_display_time: self.clock.now(),
        })
    }

    fn present(
        &mut self,
        _timing: &FrameTiming,
        eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        if let Some(dir) = self.snapshot.take() {
            for view in eyes.iter().flatten() {
                let path = snapshot::save(&dir, view.frame)?;
                println!("saved {}", path.display());
            }
        }
        Ok(self.clock.now())
    }
}

/// Streams until the session ends or, with a frame check, until it is done.
/// Prints a summary every second. With `snapshot`, saves the eye images
/// shown when the check is done.
pub fn run(
    mut client: Client,
    clock: XrClock,
    mut poses: DesktopPoses,
    mut telemetry: Telemetry,
    mut snapshot: Option<PathBuf>,
) -> anyhow::Result<()> {
    let mut sink = HeadlessSink {
        pacer: Pacer::new(90_000),
        clock,
        snapshot: None,
    };
    let started = Instant::now();
    let mut last_record = Instant::now();
    let mut code_announced = false;
    let result = loop {
        if let Err(error) = client.run_frame(&mut sink, &mut poses) {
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
        if let Some(interval) = telemetry.summary_due(client.reassembly_stats())? {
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
            sink.snapshot = snapshot.take();
            if sink.snapshot.is_some()
                && let Err(error) = client.run_frame(&mut sink, &mut poses)
            {
                break Err(error.into());
            }
            break Ok(missing);
        }
        if last_record.elapsed() > STALL_TIMEOUT {
            break Err(anyhow!("no frames for {} s", STALL_TIMEOUT.as_secs()));
        }
    };
    telemetry.flush(client.reassembly_stats())?;
    let [left, right] = result?;
    println!("missing frames: {left} left, {right} right");
    if left + right > 0 {
        bail!("{} frames were not decoded", left + right);
    }
    Ok(())
}

fn summary_line(elapsed: Duration, state: &State, interval: &Interval) -> String {
    let summary = &interval.frames;
    let [left, right] = interval.reassembly;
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
         presented {}  superseded {}  missing {}  complete {}/{}  recovered {}/{}  lost {}/{}",
        elapsed.as_secs(),
        summary.fps,
        millis(summary.decode),
        millis(summary.latency),
        millis(summary.client),
        summary.presented,
        summary.superseded,
        summary.missing,
        left.complete,
        right.complete,
        left.recovered,
        right.recovered,
        left.lost,
        right.lost
    )
}
