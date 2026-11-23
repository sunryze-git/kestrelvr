//! Runs the client without a window, for CI and loopback tests.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use kestrel_client::{Client, EyeView, FrameSink, FrameTiming, SinkError, State, Summary};
use kestrel_transport::XrClock;

use crate::pacer::Pacer;
use crate::poses::DesktopPoses;
use crate::telemetry::Telemetry;

/// With `--frames`, give up after this long without a finished frame.
const STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Presents nothing; frames count as shown at each tick.
#[derive(Debug)]
struct HeadlessSink {
    pacer: Pacer,
    clock: XrClock,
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
        _eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        Ok(self.clock.now())
    }
}

/// Streams until the session ends or, with a frame check, until it is done.
/// Prints a summary every second.
pub fn run(
    mut client: Client,
    clock: XrClock,
    mut poses: DesktopPoses,
    mut telemetry: Telemetry,
) -> anyhow::Result<()> {
    let mut sink = HeadlessSink {
        pacer: Pacer::new(90_000),
        clock,
    };
    let started = Instant::now();
    let mut last_record = Instant::now();
    let result = loop {
        if let Err(error) = client.run_frame(&mut sink, &mut poses) {
            break Err(error.into());
        }
        let records = client.take_records();
        if !records.is_empty() {
            last_record = Instant::now();
        }
        telemetry.add(&records)?;
        if let Some(summary) = telemetry.summary_due() {
            println!(
                "{}",
                summary_line(started.elapsed(), client.state(), &summary)
            );
        }
        let Some(check) = &telemetry.check else {
            continue;
        };
        if check.is_done() {
            break Ok(check.missing());
        }
        if last_record.elapsed() > STALL_TIMEOUT {
            break Err(anyhow!("no frames for {} s", STALL_TIMEOUT.as_secs()));
        }
    };
    telemetry.flush()?;
    let [left, right] = result?;
    println!("missing frames: {left} left, {right} right");
    if left + right > 0 {
        bail!("{} frames were not decoded", left + right);
    }
    Ok(())
}

fn summary_line(elapsed: Duration, state: &State, summary: &Summary) -> String {
    let state = match state {
        State::Connecting => "connecting",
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
         presented {}  superseded {}  missing {}",
        elapsed.as_secs(),
        summary.fps,
        millis(summary.decode),
        millis(summary.latency),
        millis(summary.client),
        summary.presented,
        summary.superseded,
        summary.missing
    )
}
