//! Build jobs that need more than one cargo invocation. Run with `cargo xtask <job>`.

mod android;
mod frame;
mod loopback;
mod release;
mod report;

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

const USAGE: &str = "usage: cargo xtask <job>

jobs:
  android-build build the Quest client's APK, signed with a debug key, inside
                `nix develop .#android`; `--release` builds the library with the release profile
  frame-build   build the Steam Frame binaries for aarch64 against the Steam Linux Runtime 4 SDK
  frame-tests   build the kestrel-client unit tests the same way, to run on a Steam Frame
  loopback      stream on this machine through kestrel-netsim profiles and summarize what the
                client showed; `cargo xtask loopback --help` lists its options
  release VERSION
                date the Unreleased section of CHANGELOG.md as VERSION (such as 26.11),
                set the workspace version, commit and tag
  release-notes VERSION
                print VERSION's section of CHANGELOG.md";

fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("android-build") => android::build(env::args().skip(2)),
        Some("frame-build") => frame::build(),
        Some("frame-tests") => frame::build_tests(),
        Some("loopback") => loopback::measure(env::args().skip(2)),
        Some("release") => release::release(env::args().nth(2).as_deref()),
        Some("release-notes") => release::release_notes(env::args().nth(2).as_deref()),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(job) => bail!("unknown job `{job}`\n\n{USAGE}"),
        None => bail!("no job given\n\n{USAGE}"),
    }
}

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("xtask lives in crates/xtask under the workspace root")
}

fn target_dir() -> PathBuf {
    env::var_os("CARGO_TARGET_DIR").map_or_else(|| workspace_root().join("target"), PathBuf::from)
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
