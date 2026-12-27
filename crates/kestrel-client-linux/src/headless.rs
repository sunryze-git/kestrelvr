//! Runs the client without a window, for CI and loopback tests.

use std::path::PathBuf;

use kestrel_client_core::{Client, EyeView, FrameSink, FrameTiming, SinkError};
use kestrel_transport::XrClock;

use crate::console::{self, Snapshot};
use crate::pacer::Pacer;
use crate::poses::DesktopPoses;
use crate::snapshot;
use crate::telemetry::Telemetry;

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
        Ok(FrameTiming {
            predicted_display_time: self.pacer.wait(),
            predicted_display_period_ns: self.pacer.interval_ns(),
        })
    }

    fn present(
        &mut self,
        _timing: &FrameTiming,
        eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        if let Some(dir) = self.snapshot.take() {
            for view in eyes.iter().flatten() {
                let path = snapshot::save(&dir, view.frame, view.alpha)?;
                println!("saved {}", path.display());
                if let Some(alpha) = view.alpha {
                    let path = snapshot::save_alpha(&dir, view.frame, alpha)?;
                    println!("saved {}", path.display());
                }
            }
        }
        Ok(self.clock.now())
    }
}

impl Snapshot for HeadlessSink {
    fn snapshot_next(&mut self, dir: PathBuf) {
        self.snapshot = Some(dir);
    }
}

/// Streams until the session ends or, with a frame check, until it is done.
pub fn run(
    client: Client,
    clock: XrClock,
    mut poses: DesktopPoses,
    telemetry: Telemetry,
    snapshot: Option<PathBuf>,
) -> anyhow::Result<()> {
    let mut sink = HeadlessSink {
        pacer: Pacer::new(clock.clone(), 90_000),
        clock,
        snapshot: None,
    };
    console::run(client, &mut sink, &mut poses, telemetry, snapshot)
}
