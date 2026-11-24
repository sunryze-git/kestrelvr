//! Build jobs that need more than one cargo invocation. Run with `cargo xtask <job>`.

mod frame;

use std::process::Command;

use anyhow::{Context, Result, bail};

const USAGE: &str = "usage: cargo xtask <job>

jobs:
  frame-build   build the Steam Frame binaries for aarch64 against the Steam Linux Runtime 4 SDK
  frame-tests   build the kestrel-client unit tests the same way, to run on a Steam Frame";

fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("frame-build") => frame::build(),
        Some("frame-tests") => frame::build_tests(),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(job) => bail!("unknown job `{job}`\n\n{USAGE}"),
        None => bail!("no job given\n\n{USAGE}"),
    }
}

fn run(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .with_context(|| format!("cannot run `{program}`"))?;
    if !status.success() {
        bail!("`{program}` failed with {status}");
    }
    Ok(())
}
