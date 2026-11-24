//! Cross-builds the headset binaries for the Steam Frame on an `x86_64` host.
//!
//! The binaries link against the Steam Linux Runtime 4 arm64 SDK sysroot, the tree that the
//! `steamrt4/sdk/arm64` container image is made from, so they run inside SLR4 on the Frame. Rust
//! cross-compiles and `clang` with `lld` links against the sysroot, so the host needs neither
//! the container nor arm64 emulation.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};

use crate::{run, target_dir};

const SDK_VERSION: &str = "4.0.20261110.268882";
const SYSROOT_ARCHIVE: &str = "com.valvesoftware.SteamRuntime.Sdk-arm64-steamrt4-sysroot.tar.gz";
const SYSROOT_SHA256: &str = "3062a5a92c920e37bdcba9817a2b23a25d7da3f711a3e05ecbb51da091912657";
const TARGET: &str = "aarch64-unknown-linux-gnu";
const LINKER_VAR: &str = "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER";
/// Where the sysroot keeps arm64 libraries and their pkg-config files.
const LIBRARY_DIR: &str = "usr/lib/aarch64-linux-gnu";
/// Packages and the binaries they build.
const PACKAGES: [(&str, &str); 2] = [
    ("kestrel-probe", "kestrel-probe"),
    ("kestrel-client-linux", "kestrel-client"),
];

pub fn build() -> Result<()> {
    let target_dir = target_dir();
    let mut cargo = cargo(&target_dir)?;
    // The client decodes with the Frame's V4L2 decoder. Its default FFmpeg decoder is left out,
    // since the Steam Linux Runtime has no FFmpeg.
    cargo.args([
        "build",
        "--release",
        "--no-default-features",
        "--features",
        "kestrel-client-linux/v4l2",
        "--target",
        TARGET,
    ]);
    for (package, _) in PACKAGES {
        cargo.args(["--package", package]);
    }
    run(&mut cargo)?;

    for (_, binary) in PACKAGES {
        println!(
            "{}",
            target_dir
                .join(TARGET)
                .join("release")
                .join(binary)
                .display()
        );
    }
    Ok(())
}

/// Builds the headset lobby spike (docs/spikes/headset-lobby.md) the same way
/// as the client and prints the path of its binary.
pub fn build_lobby_spike() -> Result<()> {
    let target_dir = target_dir();
    let mut cargo = cargo(&target_dir)?;
    cargo.args([
        "build",
        "--release",
        "--no-default-features",
        "--features",
        "kestrel-client-linux/v4l2,kestrel-client-linux/lobby",
        "--target",
        TARGET,
        "--package",
        "kestrel-client-linux",
        "--bin",
        "lobby-spike",
    ]);
    run(&mut cargo)?;
    println!(
        "{}",
        target_dir
            .join(TARGET)
            .join("release")
            .join("lobby-spike")
            .display()
    );
    Ok(())
}

/// Builds the unit tests of `kestrel-client` with its OpenXR renderer, whose
/// ignored tests include one that needs the Frame's decoder. Cargo prints the
/// path of the test binary.
pub fn build_tests() -> Result<()> {
    let mut cargo = cargo(&target_dir())?;
    cargo.args([
        "test",
        "--release",
        "--no-run",
        "--package",
        "kestrel-client",
        "--features",
        "openxr",
        "--lib",
        "--target",
        TARGET,
    ]);
    run(&mut cargo)
}

/// A cargo command that links against the SDK sysroot.
fn cargo(target_dir: &Path) -> Result<Command> {
    let sysroot = sysroot(target_dir)?;
    let sysroot = sysroot
        .to_str()
        .context("the sysroot path is not valid UTF-8")?;

    let link_args = [
        "--target=aarch64-linux-gnu".to_owned(),
        format!("--sysroot={sysroot}"),
        "-fuse-ld=lld".to_owned(),
        // Nixpkgs patches clang to leave out the default dynamic linker.
        "-Wl,--dynamic-linker=/lib/ld-linux-aarch64.so.1".to_owned(),
    ];
    let rustflags = link_args
        .map(|arg| format!("-Clink-arg={arg}"))
        .join("\x1f");

    let mut cargo = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cargo.env("CARGO_ENCODED_RUSTFLAGS", rustflags);
    let linker = env::var_os(LINKER_VAR).unwrap_or_else(|| "clang".into());
    cargo.env(LINKER_VAR, &linker);

    // kestrel-audio's build scripts: libopus is compiled from source, and
    // PipeWire's bindings are generated from the sysroot's headers and link
    // its libpipewire, which the Steam Linux Runtime ships.
    let compile_flags = format!("--target=aarch64-linux-gnu --sysroot={sysroot}");
    let pkg_config_dirs =
        format!("{sysroot}/{LIBRARY_DIR}/pkgconfig:{sysroot}/usr/share/pkgconfig");
    cargo
        .env("CC_aarch64_unknown_linux_gnu", &linker)
        .env("AR_aarch64_unknown_linux_gnu", "ar")
        .env("CFLAGS_aarch64_unknown_linux_gnu", &compile_flags)
        .env(
            "BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu",
            &compile_flags,
        )
        // bindgen asks this clang for its default include paths, which must
        // be the sysroot's, not those a wrapper adds.
        .env("CLANG_PATH", &linker)
        .env("PKG_CONFIG_ALLOW_CROSS_aarch64_unknown_linux_gnu", "1")
        .env("PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu", sysroot)
        .env(
            "PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu",
            &pkg_config_dirs,
        )
        // Replaces the host's search path, which the Nix shell sets.
        .env(
            "PKG_CONFIG_PATH_aarch64_unknown_linux_gnu",
            &pkg_config_dirs,
        );
    Ok(cargo)
}

/// Downloads and unpacks the pinned SDK sysroot once per target directory.
fn sysroot(target_dir: &Path) -> Result<PathBuf> {
    let parent = target_dir.join("steamrt4-sdk-arm64");
    let sysroot = parent.join(SDK_VERSION);
    if sysroot.is_dir() {
        return Ok(sysroot);
    }
    fs::create_dir_all(&parent).with_context(|| format!("cannot create {}", parent.display()))?;

    let url =
        format!("https://repo.steampowered.com/steamrt4/images/{SDK_VERSION}/{SYSROOT_ARCHIVE}");
    let archive = parent.join(format!("{SDK_VERSION}.tar.gz"));
    eprintln!("downloading the Steam Linux Runtime 4 arm64 SDK ({SDK_VERSION})");
    run(Command::new("curl")
        .args(["--fail", "--location", "--output"])
        .arg(&archive)
        .arg(&url))?;
    let checksum = sha256(&archive)?;
    if checksum != SYSROOT_SHA256 {
        fs::remove_file(&archive)?;
        bail!("{url} has SHA-256 {checksum}, expected {SYSROOT_SHA256}");
    }

    let partial = parent.join(format!("{SDK_VERSION}.partial"));
    if partial.exists() {
        fs::remove_dir_all(&partial)?;
    }
    fs::create_dir(&partial)?;
    run(Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&partial))?;
    fs::rename(&partial, &sysroot)?;
    fs::remove_file(&archive)?;
    Ok(sysroot)
}

fn sha256(path: &Path) -> Result<String> {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .context("cannot run `sha256sum`")?;
    if !output.status.success() {
        bail!(
            "`sha256sum {}` failed with {}",
            path.display(),
            output.status
        );
    }
    let stdout = String::from_utf8(output.stdout)?;
    stdout
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .context("`sha256sum` printed nothing")
}
