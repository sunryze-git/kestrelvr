//! The D-Bus API of `kestrel-server` on the session bus, as
//! [docs/server.md](../../../docs/server.md) specifies it: the bus names, the
//! types its methods and properties carry, its errors, and
//! [`ServerProxy`] for clients such as the `kestrel` CLI.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zbus::{DBusError, Type, proxy};

/// Well-known name the daemon owns on the session bus.
pub const BUS_NAME: &str = "io.github.sunryze_git.KestrelVR";

/// Path of the daemon's one object.
pub const OBJECT_PATH: &str = "/io/github/sunryze_git/KestrelVR";

/// The interface [`ServerProxy`] calls.
pub const INTERFACE: &str = "io.github.sunryze_git.KestrelVR.Server1";

/// Start the local server if it does not already own the session bus name.
///
/// # Errors
///
/// Returns the launch error or a timeout if the daemon never acquires its name.
pub async fn start_server(connection: &zbus::Connection) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(15), launch(connection))
        .await
        .map_err(|_| {
            "KestrelVR Server did not start within 15 seconds. Check the installation and try again."
                .to_owned()
        })?
}

async fn launch(connection: &zbus::Connection) -> Result<(), String> {
    let bus = zbus::fdo::DBusProxy::new(connection)
        .await
        .map_err(|e| e.to_string())?;
    let running =
        async || -> zbus::Result<bool> { Ok(bus.name_has_owner(BUS_NAME.try_into()?).await?) };
    if running().await.map_err(|e| e.to_string())? {
        return Ok(());
    }
    let mut process = None;
    if std::env::var_os("FLATPAK_ID").is_some() || !start_unit(connection).await? {
        let server = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name("kestrel-server");
        let child = tokio::process::Command::new(&server)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            // A caller collecting CLI output must see EOF when the CLI exits.
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| {
                format!(
                    "Cannot start {}: {e}. Check the KestrelVR installation.",
                    server.display()
                )
            })?;
        process = Some(child);
    }
    while !running().await.map_err(|e| e.to_string())? {
        if let Some(child) = &mut process
            && let Some(status) = child.try_wait().map_err(|e| e.to_string())?
        {
            // Another launcher may have acquired the name while this child exited.
            if running().await.map_err(|e| e.to_string())? {
                return Ok(());
            }
            return Err(format!(
                "KestrelVR Server exited during startup ({status}). Check the configuration and try again."
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if let Some(mut child) = process {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }
    Ok(())
}

async fn start_unit(connection: &zbus::Connection) -> Result<bool, String> {
    let result = connection
        .call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "StartUnit",
            &("kestrel-server.service", "replace"),
        )
        .await;
    match result {
        Ok(_) => Ok(true),
        Err(zbus::Error::FDO(error))
            if matches!(
                *error,
                zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
            ) =>
        {
            Ok(false)
        }
        Err(zbus::Error::MethodError(name, ..))
            if name.as_str() == "org.freedesktop.systemd1.NoSuchUnit" =>
        {
            Ok(false)
        }
        Err(error) => Err(format!(
            "Cannot start kestrel-server.service: {error}. Check the user service and try again."
        )),
    }
}

/// A headset paired with this PC, as the `Devices` property lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Device {
    /// X25519 public key, 64 hex digits.
    pub public_key: String,
    /// Device name from the headset's `Hello`, empty if it sent none.
    pub name: String,
    /// When it paired, RFC 3339 in UTC.
    pub paired_at: String,
}

/// A headset that asked to pair and waits for its code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PairingRequest {
    pub id: u64,
    /// Device name from the headset's `Hello`, empty if it sent none.
    pub name: String,
    /// The headset's IP address and port.
    pub address: String,
}

/// The headset the session streams to. Every field is empty when there is
/// none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Headset {
    pub name: String,
    pub address: String,
    pub public_key: String,
}

/// The OpenXR runtime that apps started without `XR_RUNTIME_JSON` load, as
/// the `OpenXRRuntime` property shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct OpenXrRuntime {
    /// Whether that runtime is KestrelVR's.
    pub kestrel: bool,
    /// The runtime's name from its manifest; empty without one.
    pub name: String,
    /// The manifest the OpenXR loader reads; empty when there is none.
    pub manifest: String,
    /// The manifest `MakeDefaultRuntime` points at; empty when the daemon
    /// found none.
    pub kestrel_manifest: String,
    /// Whether `RestorePreviousRuntime` has a runtime to return to.
    pub can_restore: bool,
}

/// An app the headset can start, as the `AppList` property lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct App {
    /// What `StartApp`, `RemoveApp` and `SetAutostart` name it by.
    pub id: String,
    pub name: String,
    /// An [`AppSource`] name.
    pub source: String,
    /// Whether it starts when a headset connects and no app runs.
    pub autostart: bool,
    /// Whether it was started and has not connected to the session yet.
    pub starting: bool,
}

/// Where an app comes from, in the order `AppList` has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AppSource {
    /// A VR game installed in Steam.
    Steam,
    /// A program whose desktop entry says it is a VR app.
    Installed,
    /// A command the user added with `AddApp`.
    Added,
}

impl AppSource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steam => "steam",
            Self::Installed => "installed",
            Self::Added => "added",
        }
    }
}

impl FromStr for AppSource {
    type Err = UnknownState;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        [Self::Steam, Self::Installed, Self::Added]
            .into_iter()
            .find(|source| source.as_str() == text)
            .ok_or_else(|| UnknownState(text.to_owned()))
    }
}

/// The session's SlimeVR client, as the `SlimeVR` property shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct SlimeVr {
    /// A [`SlimeVrState`] name.
    pub state: String,
    /// The number of tracker roles apps get a pose for now.
    pub trackers: u32,
}

impl Default for SlimeVr {
    fn default() -> Self {
        Self {
            state: SlimeVrState::Off.as_str().to_owned(),
            trackers: 0,
        }
    }
}

/// Where the session's SlimeVR client stands, as the `SlimeVR` property
/// names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlimeVrState {
    /// No SlimeVR client is running.
    Off,
    /// No SlimeVR server answers.
    NoServer,
    /// A SlimeVR server answers, but sends nothing the client can read.
    UnsupportedServer,
    /// The SlimeVR server rewrite answers, with its driver setting off.
    DriverOff,
    /// The SlimeVR server rewrite answers, but another driver named
    /// `KestrelVR` is connected to it.
    DriverTaken,
    /// Connected to SlimeVR server 21 or the rewrite.
    Connected,
}

impl SlimeVrState {
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::NoServer,
        Self::UnsupportedServer,
        Self::DriverOff,
        Self::DriverTaken,
        Self::Connected,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::NoServer => "no-server",
            Self::UnsupportedServer => "unsupported-server",
            Self::DriverOff => "driver-off",
            Self::DriverTaken => "driver-taken",
            Self::Connected => "connected",
        }
    }
}

impl fmt::Display for SlimeVrState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SlimeVrState {
    type Err = UnknownState;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|state| state.as_str() == text)
            .ok_or_else(|| UnknownState(text.to_owned()))
    }
}

/// What the session is doing, as the `State` property names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// No session process runs: the daemon cannot listen, or it starts the
    /// session again.
    Idle,
    /// A session process started and is not listening yet.
    Starting,
    /// The session runs and no headset streams. Apps can run.
    Waiting,
    Streaming,
    /// The headset's link is lost and the session waits for it to resume.
    LinkLost,
}

impl SessionState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Waiting => "waiting",
            Self::Streaming => "streaming",
            Self::LinkLost => "link-lost",
        }
    }
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A state name this version does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownState(pub String);

impl FromStr for SessionState {
    type Err = UnknownState;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        [
            Self::Idle,
            Self::Starting,
            Self::Waiting,
            Self::Streaming,
            Self::LinkLost,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
        .ok_or_else(|| UnknownState(text.to_owned()))
    }
}

/// Keys of the `StreamSettings` property: the settings the stream runs
/// with, each as text. The headset can change them during the stream. The
/// property is empty while no headset streams.
pub mod stream_settings {
    /// `h264`, `h265`, `h265-10bit`, `av1` or `av1-10bit`.
    pub const CODEC: &str = "codec";
    /// Each eye's size in pixels, as `2160x2160`.
    pub const EYE_SIZE: &str = "eye-size";
    /// Display refresh rate in Hz.
    pub const REFRESH_RATE: &str = "refresh-rate";
    /// Each eye's bitrate in Mbit/s: fixed, or the most in adaptive mode.
    pub const BITRATE: &str = "bitrate";
    /// `adaptive` or `fixed`.
    pub const BITRATE_MODE: &str = "bitrate-mode";
    /// Each eye's least bitrate in Mbit/s in adaptive mode.
    pub const MIN_BITRATE: &str = "min-bitrate";
    /// Share of the frame interval over which a frame of the bitrate's
    /// per-frame size is sent, 0 to 1.
    pub const PACING: &str = "pacing";
    /// Least parity shards per data shard, 0 to 1.
    pub const MIN_PARITY: &str = "min-parity";
    /// Most parity shards per data shard, 0 to 1.
    pub const MAX_PARITY: &str = "max-parity";
    /// Share of each eye's width and height encoded through the foveation
    /// warp, 0 to 1; 1 is off.
    pub const FOVEATION: &str = "foveation";
    /// How far the warp's full-resolution band reaches to each side of its
    /// center, as a share of the eye's width and height.
    pub const FOVEA: &str = "fovea";
    /// [`EYE_TRACKED`] or [`FIXED`]: whether the band follows the
    /// headset's gaze now or holds the fixed gaze the headset chose.
    pub const FOVEATION_CENTER: &str = "foveation-center";
    pub const EYE_TRACKED: &str = "eye-tracked";

    pub const ADAPTIVE: &str = "adaptive";
    pub const FIXED: &str = "fixed";
}

/// Keys of the `Telemetry` property, each a number. A key is missing when
/// the last second had no sample for it, and the property is empty while
/// no headset streams.
pub mod telemetry {
    /// Frames sent per second, per eye.
    pub const FRAME_RATE: &str = "frame-rate";
    /// Video sent for both eyes in Mbit/s, before headers and parity.
    pub const VIDEO_MBPS: &str = "video-mbps";
    /// Each eye's encoder bitrate in Mbit/s.
    pub const ENCODER_MBPS: &str = "encoder-mbps";
    /// The send rate the congestion controller allows in Mbit/s, headers
    /// and parity included.
    pub const SEND_RATE_MBPS: &str = "send-rate-mbps";
    /// The rate the headset received in Mbit/s.
    pub const RECEIVED_MBPS: &str = "received-mbps";
    /// Share of datagrams lost over the last second, in percent.
    pub const LOSS_PERCENT: &str = "loss-percent";
    /// Parity shards per data shard.
    pub const PARITY: &str = "parity";
    /// Times the congestion controller lowered the send rate since the
    /// headset connected.
    pub const RATE_DECREASES: &str = "rate-decreases";
    /// Recovery requests from the headset since the stream started.
    pub const RECOVERY_REQUESTS: &str = "recovery-requests";
    /// Frames sent to recover from a loss since the stream started.
    pub const RECOVERY_FRAMES: &str = "recovery-frames";
    /// Keyframes sent for both eyes since the stream started.
    pub const KEYFRAMES: &str = "keyframes";

    /// The stages whose latency the session measures, in frame order, with
    /// audio and the microphone last. Each has a `-p50-ms` and a `-p99-ms`
    /// key.
    pub const STAGES: [&str; 11] = [
        "commit-to-encode",
        "encode",
        "gpu-encode",
        "send",
        "commit-to-sent",
        "commit-to-received",
        "decode",
        "commit-to-decoded",
        "commit-to-presented",
        "audio",
        "microphone",
    ];

    /// The key of the median latency of `stage`.
    #[must_use]
    pub fn p50_key(stage: &str) -> String {
        format!("{stage}-p50-ms")
    }

    /// The key of the 99th percentile latency of `stage`.
    #[must_use]
    pub fn p99_key(stage: &str) -> String {
        format!("{stage}-p99-ms")
    }
}

/// How a pairing request ended, as `PairingFinished` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingResult {
    Paired,
    /// The code did not match the headset's.
    WrongCode,
    /// No code was entered within 2 minutes.
    TimedOut,
    /// The headset or its session went away.
    Disconnected,
    /// `RejectPairingRequest` turned it away.
    Rejected,
    /// Pairing turned off before a code was entered.
    Cancelled,
    Failed,
}

impl PairingResult {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paired => "paired",
            Self::WrongCode => "wrong-code",
            Self::TimedOut => "timed-out",
            Self::Disconnected => "disconnected",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

/// Errors the daemon's methods return. Each carries a message for the user.
#[derive(Debug, DBusError, PartialEq)]
#[zbus(prefix = "io.github.sunryze_git.KestrelVR.Error")]
pub enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// The code is not six digits.
    InvalidCode(String),
    /// No open pairing request has this id.
    NoSuchRequest(String),
    /// The code did not match; the headset has to start pairing again.
    WrongCode(String),
    TimedOut(String),
    Disconnected(String),
    PairingFailed(String),
    /// No paired headset has this key.
    NoSuchDevice(String),
    /// Unknown setting, or a value it does not take.
    InvalidSetting(String),
    InvalidArgument(String),
    /// No app has this id, or none that can be removed.
    NoSuchApp(String),
    /// No earlier OpenXR runtime is saved, or the runtime changed since.
    NothingToRestore(String),
    Failed(String),
}

impl Error {
    /// The message for the user, without the error name.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::ZBus(error) => error.to_string(),
            Self::InvalidCode(message)
            | Self::NoSuchRequest(message)
            | Self::WrongCode(message)
            | Self::TimedOut(message)
            | Self::Disconnected(message)
            | Self::PairingFailed(message)
            | Self::NoSuchDevice(message)
            | Self::InvalidSetting(message)
            | Self::InvalidArgument(message)
            | Self::NoSuchApp(message)
            | Self::NothingToRestore(message)
            | Self::Failed(message) => message.clone(),
        }
    }
}

#[proxy(
    interface = "io.github.sunryze_git.KestrelVR.Server1",
    default_service = "io.github.sunryze_git.KestrelVR",
    default_path = "/io/github/sunryze_git/KestrelVR"
)]
pub trait Server {
    /// Turns pairing on for `seconds`, until a headset pairs, or until the
    /// caller leaves the bus, whichever comes first.
    fn start_pairing(&self, seconds: u32) -> Result<(), Error>;

    /// Takes pairing requests until the caller leaves the bus, without
    /// opening a pairing window. An older server lacks this method.
    fn accept_pairing_requests(&self) -> Result<(), Error>;

    /// Turns pairing off. The open requests are turned away unless a client
    /// called [`accept_pairing_requests`](Self::accept_pairing_requests).
    fn stop_pairing(&self) -> Result<(), Error>;

    /// Runs pairing for request `id` with the code the user typed and
    /// returns once the headset's key is stored.
    fn enter_pairing_code(&self, id: u64, code: &str) -> Result<(), Error>;

    fn reject_pairing_request(&self, id: u64) -> Result<(), Error>;

    /// Unpairs the headset with `public_key`, and disconnects it if it
    /// streams.
    fn revoke_device(&self, public_key: &str) -> Result<(), Error>;

    fn set_setting(&self, key: &str, value: &str) -> Result<(), Error>;

    fn reset_setting(&self, key: &str) -> Result<(), Error>;

    /// Disconnects the streaming headset. The session and its apps keep
    /// running.
    fn stop_session(&self) -> Result<(), Error>;
    fn stop_server(&self) -> Result<(), Error>;

    /// Starts the app with `id`. Does nothing while it is starting.
    fn start_app(&self, id: &str) -> Result<(), Error>;

    /// Adds an app that runs `command` with `/bin/sh -c`, and returns its
    /// id.
    fn add_app(&self, name: &str, command: &str) -> Result<String, Error>;

    /// Removes an app that `AddApp` added.
    fn remove_app(&self, id: &str) -> Result<(), Error>;

    /// Sets whether the app with `id` starts when a headset connects and no
    /// app runs.
    fn set_autostart(&self, id: &str, on: bool) -> Result<(), Error>;

    /// Points the user's active OpenXR runtime at KestrelVR's manifest and
    /// keeps the one it replaces.
    fn make_default_runtime(&self) -> Result<(), Error>;

    /// Returns the user's active OpenXR runtime to the one
    /// `MakeDefaultRuntime` replaced.
    fn restore_previous_runtime(&self) -> Result<(), Error>;

    #[zbus(property)]
    fn version(&self) -> zbus::Result<String>;

    /// The fingerprint of this PC's key that the mDNS advertisement
    /// carries, 32 hex digits.
    #[zbus(property)]
    fn fingerprint(&self) -> zbus::Result<String>;

    /// The TCP address headsets connect to, empty while the daemon cannot
    /// listen.
    #[zbus(property)]
    fn address(&self) -> zbus::Result<String>;

    /// A [`SessionState`] name.
    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn headset(&self) -> zbus::Result<Headset>;

    /// The number of OpenXR apps connected to the session.
    #[zbus(property)]
    fn apps(&self) -> zbus::Result<u32>;

    /// The apps the headset can start.
    #[zbus(property)]
    fn app_list(&self) -> zbus::Result<Vec<App>>;

    /// Why the last session or listener failed, empty if it did not.
    #[zbus(property)]
    fn last_error(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn pairing(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn pairing_requests(&self) -> zbus::Result<Vec<PairingRequest>>;

    #[zbus(property)]
    fn devices(&self) -> zbus::Result<Vec<Device>>;

    /// Every setting with its current value.
    #[zbus(property)]
    fn settings(&self) -> zbus::Result<std::collections::HashMap<String, String>>;

    /// The stream's statistics over the last second, updated about once a
    /// second. The keys are in [`telemetry`].
    #[zbus(property)]
    fn telemetry(&self) -> zbus::Result<std::collections::HashMap<String, f64>>;

    /// The settings the stream runs with. The keys are in
    /// [`stream_settings`].
    #[zbus(property)]
    fn stream_settings(&self) -> zbus::Result<std::collections::HashMap<String, String>>;

    #[zbus(property, name = "OpenXRRuntime")]
    fn openxr_runtime(&self) -> zbus::Result<OpenXrRuntime>;

    /// The session's SlimeVR client and the trackers apps get from it.
    /// Its state is `off` while no session runs.
    #[zbus(property, name = "SlimeVR")]
    fn slimevr(&self) -> zbus::Result<SlimeVr>;

    #[zbus(signal)]
    fn pairing_requested(&self, id: u64, name: String, address: String) -> zbus::Result<()>;

    /// `result` is a [`PairingResult`] name.
    #[zbus(signal)]
    fn pairing_finished(&self, id: u64, result: String, message: String) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slimevr_states_read_back_from_their_names() {
        for state in [
            "off",
            "no-server",
            "unsupported-server",
            "driver-off",
            "driver-taken",
            "connected",
        ] {
            assert_eq!(state.parse::<SlimeVrState>().unwrap().as_str(), state);
        }
        assert_eq!(
            "rewrite".parse::<SlimeVrState>(),
            Err(UnknownState("rewrite".into()))
        );
        assert_eq!(SlimeVr::default().state, "off");
    }
}
