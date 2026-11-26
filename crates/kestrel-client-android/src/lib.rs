//! The KestrelVR client for Android headsets ([docs/quest.md]): a
//! `NativeActivity` through `android-activity` that starts the OpenXR
//! session, shows the lobby and streams from the PC. `cargo xtask
//! android-build` packages it into an APK. On other targets the crate is
//! empty.
//!
//! [docs/quest.md]: ../../../docs/quest.md

#![cfg(target_os = "android")]

mod activity;
mod assets;
mod audio;
mod lobby;
mod microphone;
mod permissions;

use android_activity::AndroidApp;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{Layer as _, Registry};

use crate::activity::Activity;

/// The logcat tag: `adb logcat -s kestrelvr` shows the client's logs.
const LOG_TAG: &str = "kestrelvr";

/// Runs the client until the activity is destroyed or the OpenXR runtime
/// ends the session. `android-activity` finishes the activity on return.
#[unsafe(no_mangle)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "android-activity declares `android_main` with this signature"
)]
extern "Rust" fn android_main(app: AndroidApp) {
    init_logging();
    tracing::info!(
        "{} {} starting",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION")
    );
    if let Err(error) = permissions::request_microphone(&app) {
        tracing::warn!("{error:#}");
    }
    match lobby::run(&Activity::new(&app)) {
        Ok(()) => tracing::info!("stopped"),
        Err(error) => tracing::error!("{error:#}"),
    }
}

/// Sends `tracing` events, and `log` records from `android-activity`, to
/// logcat. Panics go there too, since Android discards stderr.
fn init_logging() {
    // `android_main` runs again in the same process when the activity is
    // created again, and the subscriber from the first run stays.
    let _ = Registry::default()
        .with(
            paranoid_android::layer(LOG_TAG)
                .with_ansi(false)
                .with_filter(LevelFilter::INFO),
        )
        .try_init();
    std::panic::set_hook(Box::new(|info| tracing::error!("{info}")));
}
