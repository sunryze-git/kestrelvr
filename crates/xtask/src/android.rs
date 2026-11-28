//! Builds the Quest client's APK without Gradle (docs/quest.md, "Build environment").
//!
//! `cargo-ndk` compiles `kestrel-client-android` for arm64-v8a, and the NDK's `llvm-strip`
//! removes its debug info. `aapt2` links the checked-in
//! manifest, with the workspace version, and the lobby's fonts as assets against platform 34's
//! `android.jar`, `zip` adds the
//! client library and the Khronos OpenXR loader uncompressed, `zipalign` aligns them to 16 KiB
//! pages and `apksigner` signs the APK with a debug key.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

use anyhow::{Context, Result, bail};
use clap::Parser;

use crate::{run, target_dir, workspace_root};

const PACKAGE: &str = "kestrel-client-android";
const LIBRARY: &str = "libkestrel_client_android.so";
const ABI: &str = "arm64-v8a";
const MIN_SDK: &str = "32";
const TARGET_SDK: &str = "34";
const BUILD_TOOLS: &str = "35.0.0";
/// The workspace version, which xtask shares with the client.
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEV_SHELL: &str = "nix develop .#android --command cargo xtask android-build";
/// The OpenXR loader's `libopenxr_loader.so`, which the `android` dev shell sets.
const LOADER_VAR: &str = "KESTREL_OPENXR_LOADER_ANDROID";
/// The directory with the lobby's fonts, which the `android` dev shell sets.
const FONT_DIR_VAR: &str = "KESTREL_FONT_DIR";
const FONTS: [&str; 3] = [
    "DejaVuSans.ttf",
    "DejaVuSans-Bold.ttf",
    "DejaVuSansMono.ttf",
];
/// The debug key's store, alias and password, as the Android SDK names them.
const DEBUG_KEY_ALIAS: &str = "androiddebugkey";
const DEBUG_KEY_PASSWORD: &str = "android";

#[derive(Debug, Parser)]
#[command(
    name = "cargo xtask android-build",
    about = "Builds the Quest client's APK, signed with a debug key"
)]
struct Args {
    /// Build the client library with the release profile.
    #[arg(long)]
    release: bool,
}

/// The Android SDK tools the job runs.
struct Sdk {
    aapt2: PathBuf,
    zipalign: PathBuf,
    apksigner: PathBuf,
    android_jar: PathBuf,
    strip: PathBuf,
}

impl Sdk {
    fn find() -> Result<Self> {
        let home = PathBuf::from(env_var("ANDROID_HOME")?);
        let ndk = PathBuf::from(env_var("ANDROID_NDK_ROOT")?);
        let build_tools = home.join("build-tools").join(BUILD_TOOLS);
        Ok(Self {
            strip: existing(ndk.join("toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-strip"))?,
            aapt2: existing(build_tools.join("aapt2"))?,
            zipalign: existing(build_tools.join("zipalign"))?,
            apksigner: existing(build_tools.join("apksigner"))?,
            android_jar: existing(
                home.join("platforms")
                    .join(format!("android-{TARGET_SDK}"))
                    .join("android.jar"),
            )?,
        })
    }
}

pub fn build(args: impl Iterator<Item = String>) -> Result<()> {
    let args =
        Args::parse_from(std::iter::once("cargo xtask android-build".to_owned()).chain(args));
    let profile = if args.release { "release" } else { "debug" };
    let sdk = Sdk::find()?;
    let loader = existing(PathBuf::from(env_var(LOADER_VAR)?))?;
    let font_dir = PathBuf::from(env_var(FONT_DIR_VAR)?);

    let out = target_dir().join("android");
    let stage = out.join(profile);
    if stage.exists() {
        fs::remove_dir_all(&stage).with_context(|| format!("cannot remove {}", stage.display()))?;
    }
    let content = stage.join("content");
    let libs = content.join("lib");
    let assets = stage.join("assets").join("fonts");
    fs::create_dir_all(&libs)?;
    fs::create_dir_all(&assets)?;

    let mut cargo = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cargo
        .args(["ndk", "-t", ABI, "-P", MIN_SDK, "-o"])
        .arg(&libs)
        .args(["build", "--package", PACKAGE]);
    if args.release {
        cargo.arg("--release");
    }
    run(&mut cargo)?;
    let abi_libs = libs.join(ABI);
    let library = abi_libs.join(LIBRARY);
    if !library.exists() {
        bail!("cargo ndk left no {LIBRARY} in {}", abi_libs.display());
    }
    // A debug build's debug info is over 150 MB. The symbols stay, so
    // panics in logcat name their functions.
    run(Command::new(&sdk.strip).arg("--strip-debug").arg(&library))?;
    copy(&loader, &abi_libs.join("libopenxr_loader.so"))?;
    for font in FONTS {
        copy(&font_dir.join(font), &assets.join(font))?;
    }

    let linked = stage.join("linked.apk");
    let mut aapt2 = Command::new(&sdk.aapt2);
    aapt2
        .arg("link")
        .arg("-o")
        .arg(&linked)
        .arg("-I")
        .arg(&sdk.android_jar)
        .arg("--manifest")
        .arg(
            workspace_root()
                .join("crates")
                .join(PACKAGE)
                .join("AndroidManifest.xml"),
        )
        .args([
            "--min-sdk-version",
            MIN_SDK,
            "--target-sdk-version",
            TARGET_SDK,
        ])
        .arg("--version-code")
        .arg(version_code(VERSION)?.to_string())
        .args(["--version-name", VERSION])
        .arg("-A")
        .arg(stage.join("assets"));
    if !args.release {
        aapt2.arg("--debug-mode");
    }
    run(&mut aapt2)?;
    // Stored, so the loader maps the libraries straight from the APK
    // (`android:extractNativeLibs="false"` in the manifest).
    run(Command::new("zip")
        .args(["-q", "-r", "-0", "-X"])
        .arg(&linked)
        .arg("lib")
        .current_dir(&content))
    .with_context(|| format!("cannot add the native libraries to the APK; run `{DEV_SHELL}`"))?;

    let aligned = stage.join("aligned.apk");
    run(Command::new(&sdk.zipalign)
        .args(["-f", "-P", "16", "4"])
        .arg(&linked)
        .arg(&aligned))?;

    let keystore = debug_keystore(&out)?;
    let apk = out.join(format!("kestrelvr-{profile}.apk"));
    run(Command::new(&sdk.apksigner)
        .args(["sign", "--ks"])
        .arg(&keystore)
        .args(["--ks-key-alias", DEBUG_KEY_ALIAS])
        .arg(format!("--ks-pass=pass:{DEBUG_KEY_PASSWORD}"))
        .arg(format!("--key-pass=pass:{DEBUG_KEY_PASSWORD}"))
        .arg("--out")
        .arg(&apk)
        .arg(&aligned))?;

    println!("{}", apk.display());
    println!("install with: adb install -r {}", apk.display());
    Ok(())
}

/// The key that signs every APK this job builds, created on first use.
/// A release key is not set up (docs/quest.md, "Open questions").
fn debug_keystore(out: &Path) -> Result<PathBuf> {
    let keystore = out.join("debug.keystore");
    if keystore.exists() {
        return Ok(keystore);
    }
    let keytool = env::var_os("JAVA_HOME").map_or_else(
        || PathBuf::from("keytool"),
        |home| Path::new(&home).join("bin").join("keytool"),
    );
    run(Command::new(keytool)
        .args(["-genkeypair", "-noprompt", "-keystore"])
        .arg(&keystore)
        .args(["-storepass", DEBUG_KEY_PASSWORD])
        .args(["-keypass", DEBUG_KEY_PASSWORD])
        .args(["-alias", DEBUG_KEY_ALIAS])
        .args(["-keyalg", "RSA", "-keysize", "2048", "-validity", "10000"])
        .args(["-dname", "CN=Android Debug,O=Android,C=US"]))
    .with_context(|| format!("cannot create the debug key; run `{DEV_SHELL}`"))?;
    Ok(keystore)
}

fn env_var(name: &str) -> Result<String> {
    env::var(name).with_context(|| format!("{name} is not set; run `{DEV_SHELL}`"))
}

fn existing(path: PathBuf) -> Result<PathBuf> {
    if !path.exists() {
        bail!("{} is missing; run `{DEV_SHELL}`", path.display());
    }
    Ok(path)
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    fs::copy(from, to)
        .with_context(|| format!("cannot copy {} to {}", from.display(), to.display()))?;
    Ok(())
}

/// The APK's `versionCode` for a workspace version: the year, month and patch as two digits
/// each, so `26.11.0` becomes 261100 and `26.11.1` becomes 261101. Android takes an update
/// only with a higher code.
fn version_code(version: &str) -> Result<u32> {
    let parts: Vec<u32> = version
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .with_context(|| format!("the workspace version {version} is not three numbers"))?;
    let [year, month, patch] = parts[..] else {
        bail!("the workspace version {version} is not three numbers");
    };
    if year > 99 || !(1..=12).contains(&month) || patch > 99 {
        bail!(
            "the workspace version {version} is not a release version such as 26.11.0 \
             (CONTRIBUTING.md, \"Releases\")"
        );
    }
    Ok(year * 10_000 + month * 100 + patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_codes_rise_with_each_release() {
        assert_eq!(version_code("26.11.0").unwrap(), 261_100);
        assert_eq!(version_code("26.11.1").unwrap(), 261_101);
        assert!(version_code("26.12.0").unwrap() > version_code("26.11.99").unwrap());
        assert!(version_code("27.1.0").unwrap() > version_code("26.12.0").unwrap());
    }

    #[test]
    fn other_versions_have_no_code() {
        for version in [
            "0.0.0",
            "26.13.0",
            "26.11",
            "26.11.0-rc1",
            "100.1.0",
            "26.11.100",
        ] {
            assert!(version_code(version).is_err(), "{version}");
        }
    }
}
