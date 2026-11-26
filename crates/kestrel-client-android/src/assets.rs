//! Files the APK carries in `assets/`, which `cargo xtask android-build`
//! puts there.

use std::ffi::CString;
use std::io::Read as _;

use android_activity::AndroidApp;
use anyhow::Context as _;
use kestrel_client::lobby::Fonts;

/// The lobby's fonts, from `assets/fonts/`. As assets, they are not needed
/// to compile the library, so the Android check in CI builds without them.
pub fn fonts(app: &AndroidApp) -> anyhow::Result<Fonts> {
    Ok(Fonts::from_bytes(
        read(app, "fonts/DejaVuSans.ttf")?,
        read(app, "fonts/DejaVuSans-Bold.ttf")?,
        read(app, "fonts/DejaVuSansMono.ttf")?,
    ))
}

fn read(app: &AndroidApp, path: &str) -> anyhow::Result<Vec<u8>> {
    let name =
        CString::new(path).with_context(|| format!("the asset path {path} contains a NUL byte"))?;
    let mut asset = app
        .asset_manager()
        .open(&name)
        .with_context(|| format!("the APK has no asset {path}; reinstall the app"))?;
    let mut bytes = Vec::new();
    asset
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read the asset {path}"))?;
    Ok(bytes)
}
