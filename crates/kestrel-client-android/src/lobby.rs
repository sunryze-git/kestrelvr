//! The lobby ([docs/lobby.md]) in the headset. It shows the PCs page and
//! the settings, saves the lobby's choices and switches the display rate.
//! It does not search for PCs or stream yet ([docs/quest.md], "Order of
//! work"), so the PCs page shows its empty state.
//!
//! [docs/lobby.md]: ../../../docs/lobby.md
//! [docs/quest.md]: ../../../docs/quest.md

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use kestrel_client::lobby::{Command, ControllerState, HeadsetInfo, Lobby, LobbyUi, Prefs};
use kestrel_client::xr::panel::{PanelOptions, QuadPose};
use kestrel_client::xr::{self, Headset, HeadsetOptions, XrSink};
use kestrel_client::{FrameSink as _, PoseSource as _, SinkError, settings};
use kestrel_proto::Hand;
use kestrel_proto::control::CodecSet;
use kestrel_proto::input::Haptics;
use kestrel_transport::ClientKeys;

use crate::activity::{Activity, Destroyed};
use crate::assets;

/// The tick when the pointer moves onto a control: short and light.
const TICK: Haptics = Haptics {
    hand: Hand::Right,
    duration_ns: 10_000_000,
    frequency_hz: 0.0,
    amplitude: 0.25,
};

/// What the lobby says when asked to connect.
const NO_STREAMING: &str = "this version of the Quest app cannot stream yet";

/// Shows the lobby until the activity is destroyed or the OpenXR runtime
/// ends the session.
pub fn run(activity: &Activity<'_>) -> anyhow::Result<()> {
    let app = activity.app();
    // Android creates the internal data directory with mode 0771, which the key store refuses,
    // so the client keeps its files in a directory the key store creates with mode 0700.
    let config_dir = app
        .internal_data_path()
        .context("the app has no internal data directory; reinstall the app")?
        .join("config");
    let keys = ClientKeys::open(&config_dir)?;
    let fonts = assets::fonts(app)?;
    // SAFETY: `vm_as_ptr` returns the process's `JavaVM`, and `activity_as_ptr` a global
    // reference to the activity that `app` keeps until it is dropped. `headset` is dropped when
    // this function returns, before `android_main` drops `app`.
    let platform = unsafe { xr::AndroidActivity::new(app.vm_as_ptr(), app.activity_as_ptr()) };
    let mut headset = Headset::new(&HeadsetOptions {
        capture: false,
        // The eye size base is the runtime's recommended size (docs/quest.md, "Eye size base").
        panels: Vec::new(),
        activity: platform,
    })
    .context("cannot start the OpenXR session")?;
    headset
        .add_panel(PanelOptions {
            size_px: LobbyUi::size_px(),
            capture: false,
        })
        .context("cannot create the lobby's panel")?;
    let info = HeadsetInfo {
        eye_base: headset.eye_base(),
        refresh_rates_millihertz: headset.refresh_rates_millihertz().to_vec(),
        runtime_name: headset.runtime_name().to_owned(),
        codecs: CodecSet::H265,
        passthrough: headset.sink.has_passthrough(),
    };
    let choices = settings::load(&config_dir).unwrap_or_else(|error| {
        tracing::warn!("{error}; the lobby starts with the PC's settings");
        kestrel_proto::control::Settings::default()
    });
    let prefs = Prefs::load(&config_dir).unwrap_or_else(|error| {
        tracing::warn!("{error}; the lobby starts with its defaults");
        Prefs::default()
    });
    let mut lobby = Lobby::new(keys, info, choices, prefs);
    let max_texture_side = headset
        .sink
        .panel_mut()
        .map_or(2048, |panel| panel.max_texture_side());
    let mut ui = LobbyUi::new(&fonts, max_texture_side, Instant::now());

    let mut logged_rate = None;
    loop {
        if activity.poll(Duration::ZERO).is_err() {
            break;
        }
        for command in lobby.take_commands() {
            execute(command, &mut lobby, &mut headset.sink, &config_dir);
        }
        match frame(activity, &mut headset, &mut lobby, &mut ui) {
            Ok(()) => {}
            Err(error) if error.is::<Destroyed>() => break,
            Err(error)
                if matches!(
                    error.downcast_ref::<xr::Error>(),
                    Some(xr::Error::SessionEnded)
                ) =>
            {
                tracing::info!("the OpenXR runtime ended the session");
                break;
            }
            Err(error) => return Err(anyhow::Error::from_boxed(error)),
        }
        if let Some(rate) = headset.sink.settled_refresh_millihertz()
            && logged_rate != Some(rate)
        {
            tracing::info!("the display refreshes at {} Hz", f64::from(rate) / 1000.0);
            logged_rate = Some(rate);
        }
    }
    tracing::info!("OpenXR frames: {}", headset.sink.counts());
    Ok(())
}

/// One frame of the lobby alone: waits for it, polling the activity's
/// events while the session is not running, runs the lobby with the
/// controllers at the predicted display time and submits its panel.
fn frame(
    activity: &Activity<'_>,
    headset: &mut Headset,
    lobby: &mut Lobby,
    ui: &mut LobbyUi,
) -> Result<(), SinkError> {
    let sink = &mut headset.sink;
    let timing = sink.wait_frame_with(|interval| Ok(activity.poll(interval)?))?;
    lobby.display_period(timing.predicted_display_period_ns);
    lobby.set_runtime_has_controllers(sink.runtime_has_controllers());

    let mut records = Vec::new();
    headset
        .poses
        .sample(timing.predicted_display_time, &mut records);
    let input = ControllerState::from_records(&records);
    let mut drawn = ui.frame(lobby, &input, Instant::now());
    if let Some(hand) = drawn.tick {
        headset.poses.haptics(&Haptics { hand, ..TICK });
    }
    sink.set_passthrough(lobby.prefs().passthrough);
    if let Some(panel) = sink.panel_mut() {
        if let Some(image) = &mut drawn.drawn {
            panel.draw(
                &mut image.textures,
                &image.primitives,
                image.pixels_per_point,
            )?;
        }
        panel.show(drawn.panel.map(|placement| QuadPose {
            pose: placement.pose,
            size_m: placement.size_m,
        }));
        panel.show_ray(drawn.ray.map(|(pose, size_m)| QuadPose { pose, size_m }));
    }
    sink.present(&timing, [None, None])?;
    Ok(())
}

/// Carries out the lobby's commands that need no PC.
fn execute(command: Command, lobby: &mut Lobby, sink: &mut XrSink, config_dir: &Path) {
    match command {
        Command::Connect { pc, .. } => {
            tracing::warn!("not connecting to {}: {NO_STREAMING}", pc.name);
            lobby.connection_failed(NO_STREAMING);
        }
        Command::Disconnect | Command::RequestSettings(_) => {}
        Command::SetRefreshRate(millihertz) => sink.set_refresh_rate(millihertz),
        Command::SaveChoices(choices) => {
            if let Err(error) = settings::save(config_dir, &choices) {
                tracing::warn!("{error}");
            }
        }
        Command::SavePrefs(prefs) => {
            if let Err(error) = prefs.save(config_dir) {
                tracing::warn!("{error}");
            }
        }
    }
}
