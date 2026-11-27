//! The daemon's state: listener, session status, pairing and settings. The
//! D-Bus interface and the supervisor change it through [`Daemon`], which
//! announces each change on the bus.

mod launch;

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use kestrel_dbus::{
    Device, Error, OBJECT_PATH, OpenXrRuntime, PairingRequest, PairingResult, SessionState,
};
use kestrel_dbus::{SlimeVr, stream_settings, telemetry};
use kestrel_proto::control::ProtocolVersion;
use kestrel_proto::discovery::{Advertisement, Fingerprint};
use kestrel_session_link::{
    FromSession, Headset, PairingOutcome, SlimeVrState, StreamSettings, Telemetry, ToSession,
};
use kestrel_transport::{PairingCode, PublicKey, ServerKeys};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use zbus::Connection;

pub use self::launch::AppFiles;
use self::launch::Launcher;
use crate::advertise::Advertiser;
use crate::apps::Catalog;
use crate::runtime::RuntimeSwitch;
use crate::service::ServerInterface;
use crate::settings::{self, Settings};

/// How long a headset waits for its code before the session gives up on
/// it (protocol.md section 9.3).
const PAIRING_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// How long `StartPairing` waits for a running session to turn pairing on.
const PAIRING_APPLIED_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest pairing window `StartPairing` opens.
pub const MAX_PAIRING_SECONDS: u32 = 3600;

/// What the supervisor is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Start the session again once no app and no headset uses it, to apply
    /// settings it reads at start or the last headset's display. `rebind`
    /// binds the listen address again first.
    Restart { rebind: bool },
    /// Stop the session and return.
    Shutdown,
}

#[derive(Debug)]
pub struct Daemon {
    state: Mutex<State>,
    keys: ServerKeys,
    settings_path: PathBuf,
    commands: mpsc::UnboundedSender<Command>,
    connection: OnceLock<Connection>,
    advertiser: Mutex<Advertiser>,
    runtime: RuntimeSwitch,
    catalog: Arc<Mutex<Catalog>>,
    choices_path: PathBuf,
}

#[derive(Debug)]
struct State {
    address: Option<SocketAddr>,
    session: SessionState,
    headset: Option<Headset>,
    /// OpenXR apps connected to the session.
    apps: u32,
    last_error: String,
    settings: Settings,
    pairing: Option<PairingWindow>,
    /// Unique bus names of the clients that take pairing requests for as long
    /// as they are on the bus.
    request_takers: Vec<String>,
    /// Counts pairing windows, so a window's timer leaves later ones alone.
    pairing_windows: u64,
    requests: Vec<Request>,
    last_request: u64,
    /// Messages for the running session.
    to_session: Option<mpsc::UnboundedSender<ToSession>>,
    /// Calls waiting for the running session to turn pairing on.
    pairing_applied: Vec<oneshot::Sender<()>>,
    /// The `Telemetry` property.
    telemetry: HashMap<String, f64>,
    /// The `StreamSettings` property.
    stream_settings: HashMap<String, String>,
    /// The `OpenXRRuntime` property.
    openxr_runtime: OpenXrRuntime,
    /// The session's SlimeVR client and how many tracker roles apps get a
    /// pose for.
    slimevr: (SlimeVrState, u32),
    launcher: Launcher,
}

#[derive(Debug)]
struct PairingWindow {
    number: u64,
    /// Unique bus name of the caller that opened it.
    owner: Option<String>,
}

#[derive(Debug)]
struct Request {
    id: u64,
    /// The session's number for it.
    session_id: u64,
    name: Option<String>,
    address: SocketAddr,
    /// Set once a code was sent; takes the outcome.
    answer: Option<oneshot::Sender<PairingOutcome>>,
}

/// A property whose value changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Address,
    State,
    Headset,
    Apps,
    AppList,
    LastError,
    Pairing,
    PairingRequests,
    Devices,
    Settings,
    Telemetry,
    StreamSettings,
    OpenXrRuntime,
    SlimeVr,
}

/// A signal to emit after the state is unlocked.
#[derive(Debug)]
enum Signal {
    Requested(PairingRequest),
    Finished {
        id: u64,
        result: PairingResult,
        message: String,
    },
}

/// Changes and signals gathered under the lock and announced after it.
#[derive(Debug, Default)]
struct Announcements {
    changes: Vec<Change>,
    signals: Vec<Signal>,
}

impl Announcements {
    fn change(&mut self, change: Change) {
        if !self.changes.contains(&change) {
            self.changes.push(change);
        }
    }

    fn finished(&mut self, id: u64, result: PairingResult, message: impl Into<String>) {
        self.signals.push(Signal::Finished {
            id,
            result,
            message: message.into(),
        });
    }
}

impl Daemon {
    pub fn new(
        keys: ServerKeys,
        settings_path: PathBuf,
        settings: Settings,
        commands: mpsc::UnboundedSender<Command>,
        advertiser: Advertiser,
        runtime: RuntimeSwitch,
        app_files: AppFiles,
    ) -> Self {
        Self {
            state: Mutex::new(State {
                address: None,
                session: SessionState::Idle,
                headset: None,
                apps: 0,
                last_error: String::new(),
                settings,
                pairing: None,
                request_takers: Vec::new(),
                pairing_windows: 0,
                requests: Vec::new(),
                last_request: 0,
                to_session: None,
                pairing_applied: Vec::new(),
                telemetry: HashMap::new(),
                stream_settings: HashMap::new(),
                openxr_runtime: runtime.status(),
                slimevr: (SlimeVrState::Off, 0),
                launcher: Launcher::new(app_files.choices),
            }),
            keys,
            settings_path,
            commands,
            connection: OnceLock::new(),
            advertiser: Mutex::new(advertiser),
            runtime,
            catalog: app_files.catalog,
            choices_path: app_files.choices_path,
        }
    }

    /// Announces changes on `connection` from now on.
    pub fn set_connection(&self, connection: Connection) {
        let _ = self.connection.set(connection);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.keys.public_key().fingerprint()
    }

    pub fn settings(&self) -> Settings {
        self.state().settings.clone()
    }

    pub fn address(&self) -> Option<SocketAddr> {
        self.state().address
    }

    pub fn session_state(&self) -> SessionState {
        self.state().session
    }

    pub fn headset(&self) -> kestrel_dbus::Headset {
        self.state()
            .headset
            .as_ref()
            .map_or_default(|headset| kestrel_dbus::Headset {
                name: headset.name.clone().unwrap_or_default(),
                address: headset.address.to_string(),
                public_key: headset.public_key.to_string(),
            })
    }

    pub fn apps(&self) -> u32 {
        self.state().apps
    }

    /// Whether the session runs with no app, none starting and no headset, so
    /// that it can start again without anyone noticing.
    pub fn is_session_unused(&self) -> bool {
        let state = self.state();
        state.session == SessionState::Waiting && state.apps == 0 && !state.launcher.is_starting()
    }

    pub fn last_error(&self) -> String {
        self.state().last_error.clone()
    }

    pub fn is_pairing(&self) -> bool {
        self.state().pairing.is_some()
    }

    pub fn pairing_requests(&self) -> Vec<PairingRequest> {
        self.state()
            .requests
            .iter()
            .filter(|request| request.answer.is_none())
            .map(Request::to_dbus)
            .collect()
    }

    pub fn devices(&self) -> Result<Vec<Device>, String> {
        let headsets = self.keys.headsets().map_err(|error| error.to_string())?;
        Ok(headsets
            .into_iter()
            .map(|headset| Device {
                public_key: headset.public_key.to_string(),
                name: headset.name.unwrap_or_default(),
                paired_at: headset.paired_at,
            })
            .collect())
    }

    pub fn setting_values(&self) -> HashMap<String, String> {
        self.state().settings.values()
    }

    pub fn telemetry(&self) -> HashMap<String, f64> {
        self.state().telemetry.clone()
    }

    pub fn stream_settings(&self) -> HashMap<String, String> {
        self.state().stream_settings.clone()
    }

    pub fn openxr_runtime(&self) -> OpenXrRuntime {
        self.state().openxr_runtime.clone()
    }

    pub fn slimevr(&self) -> SlimeVr {
        let (state, trackers) = self.state().slimevr;
        SlimeVr {
            state: slimevr_state(state).as_str().to_owned(),
            trackers,
        }
    }

    /// Reads the active OpenXR runtime again and announces a change.
    pub async fn refresh_openxr_runtime(&self) {
        let runtime = self.runtime.status();
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            if state.openxr_runtime != runtime {
                info!(
                    "the active OpenXR runtime is {}",
                    if runtime.kestrel {
                        "KestrelVR's".to_owned()
                    } else if runtime.manifest.is_empty() {
                        "not set".to_owned()
                    } else {
                        runtime.manifest.clone()
                    }
                );
                state.openxr_runtime = runtime;
                announcements.change(Change::OpenXrRuntime);
            }
        }
        self.announce(announcements).await;
    }

    pub async fn make_default_runtime(&self) -> Result<(), Error> {
        let result = self.runtime.make_default();
        self.refresh_openxr_runtime().await;
        result
    }

    pub async fn restore_previous_runtime(&self) -> Result<(), Error> {
        let result = self.runtime.restore_previous();
        self.refresh_openxr_runtime().await;
        result
    }

    /// Opens or extends the pairing window for `seconds`. `owner` leaving
    /// the bus closes it.
    pub async fn start_pairing(
        self: &Arc<Self>,
        seconds: u32,
        owner: Option<String>,
    ) -> Result<(), Error> {
        if !(1..=MAX_PAIRING_SECONDS).contains(&seconds) {
            return Err(Error::InvalidArgument(format!(
                "Pairing stays on for 1 to {MAX_PAIRING_SECONDS} seconds, not {seconds}."
            )));
        }
        let mut announcements = Announcements::default();
        let (number, applied) = {
            let mut state = self.state();
            state.pairing_windows += 1;
            let number = state.pairing_windows;
            let mut applied = None;
            if state.pairing.is_none() {
                announcements.change(Change::Pairing);
                if state.to_session.is_some() {
                    let (sender, receiver) = oneshot::channel();
                    state.pairing_applied.push(sender);
                    applied = Some(receiver);
                }
                state.send(ToSession::Pairing { on: true });
            }
            state.pairing = Some(PairingWindow { number, owner });
            (number, applied)
        };
        info!("pairing is on for {seconds} s");
        let daemon = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(seconds.into())).await;
            let current = daemon.state().pairing.as_ref().map(|window| window.number);
            if current == Some(number) {
                info!("pairing turned off after {seconds} s");
                daemon.stop_pairing().await;
            }
        });
        self.announce(announcements).await;
        // A session that ends first, or one that does not answer, gets pairing
        // with its next start.
        if let Some(applied) = applied
            && tokio::time::timeout(PAIRING_APPLIED_TIMEOUT, applied)
                .await
                .is_err()
        {
            warn!("the session did not confirm that pairing is on");
        }
        Ok(())
    }

    /// Takes pairing requests outside a pairing window too, until `client`
    /// leaves the bus.
    pub fn accept_pairing_requests(&self, client: String) {
        let mut state = self.state();
        if !state.takes_requests() {
            info!("{client} takes pairing requests");
            state.send(ToSession::Pairing { on: true });
        }
        if !state.request_takers.contains(&client) {
            state.request_takers.push(client);
        }
    }

    /// Closes the pairing window. Unless a client still takes requests, those
    /// that have no code yet are turned away.
    pub async fn stop_pairing(&self) {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            if state.pairing.take().is_none() {
                return;
            }
            announcements.change(Change::Pairing);
            state.pairing_stopped(&mut announcements);
        }
        self.announce(announcements).await;
    }

    /// Closes the pairing window if `name` opened it and has left the bus,
    /// and stops taking requests for `name`.
    pub async fn bus_name_left(&self, name: &str) {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let before = state.request_takers.len();
            state.request_takers.retain(|client| client != name);
            if state.request_takers.len() != before {
                state.pairing_stopped(&mut announcements);
            }
        }
        self.announce(announcements).await;
        let owned = self
            .state()
            .pairing
            .as_ref()
            .is_some_and(|window| window.owner.as_deref() == Some(name));
        if owned {
            info!("the client that turned pairing on left the bus; pairing is off");
            self.stop_pairing().await;
        }
    }

    /// Runs pairing for request `id` with `code` and waits for the outcome.
    pub async fn enter_pairing_code(&self, id: u64, code: &str) -> Result<(), Error> {
        let code: PairingCode = code.parse().map_err(|_| {
            Error::InvalidCode("A pairing code is six digits, such as 483 920.".into())
        })?;
        let (answer, outcome) = oneshot::channel();
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let state = &mut *state;
            let request = state
                .requests
                .iter_mut()
                .find(|request| request.id == id && request.answer.is_none())
                .ok_or_else(|| no_such_request(id))?;
            request.answer = Some(answer);
            let message = ToSession::Code {
                request: request.session_id,
                code: code.to_string(),
            };
            state.send(message);
            announcements.change(Change::PairingRequests);
        }
        self.announce(announcements).await;
        let outcome = outcome.await.unwrap_or(PairingOutcome::Disconnected);
        result_error(&outcome)
    }

    pub async fn reject_pairing_request(&self, id: u64) -> Result<(), Error> {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let index = state
                .requests
                .iter()
                .position(|request| request.id == id && request.answer.is_none())
                .ok_or_else(|| no_such_request(id))?;
            let request = state.requests.remove(index);
            state.send(ToSession::Reject {
                request: request.session_id,
            });
            announcements.change(Change::PairingRequests);
            announcements.finished(id, PairingResult::Rejected, "The request was rejected.");
        }
        self.announce(announcements).await;
        Ok(())
    }

    /// Unpairs the headset with `public_key` and ends its session.
    pub async fn revoke_device(&self, public_key: &str) -> Result<(), Error> {
        let key: PublicKey = public_key.trim().parse().map_err(|_| {
            Error::InvalidArgument(format!(
                "{public_key:?} is not a public key; a key is 64 hex digits, as kestrel devices lists them."
            ))
        })?;
        let removed = self.keys.remove_headset(&key).map_err(|error| {
            Error::Failed(format!("Cannot change the paired headsets: {error}."))
        })?;
        if !removed {
            return Err(Error::NoSuchDevice(format!(
                "No paired headset has the key {key}. Run kestrel devices to list them."
            )));
        }
        info!("unpaired {key}");
        let streaming = self
            .state()
            .headset
            .as_ref()
            .is_some_and(|headset| headset.public_key == key);
        if streaming {
            info!("disconnecting the unpaired headset");
            self.state().send(ToSession::Disconnect);
        }
        let mut announcements = Announcements::default();
        announcements.change(Change::Devices);
        self.announce(announcements).await;
        Ok(())
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<(), Error> {
        self.change_settings(key, |settings| settings.set(key, value))
            .await
    }

    pub async fn reset_setting(&self, key: &str) -> Result<(), Error> {
        self.change_settings(key, |settings| settings.reset(key))
            .await
    }

    async fn change_settings(
        &self,
        key: &str,
        change: impl FnOnce(&mut Settings) -> Result<(), String>,
    ) -> Result<(), Error> {
        {
            let mut state = self.state();
            let mut settings = state.settings.clone();
            change(&mut settings).map_err(Error::InvalidSetting)?;
            if settings == state.settings {
                return Ok(());
            }
            settings::save(&self.settings_path, &settings)
                .map_err(|error| Error::Failed(format!("{error:#}.")))?;
            match key {
                settings::MICROPHONE => state.send(ToSession::Microphone {
                    on: settings.microphone(),
                }),
                settings::VIEW_EYE => state.send(ToSession::ViewEye {
                    eye: settings.view_eye(),
                }),
                settings::FINGER_TRACKING => state.send(ToSession::FingerTracking {
                    on: settings.finger_tracking(),
                }),
                settings::BITRATE | settings::FOVEATION | settings::TEN_BIT => {
                    state.send(ToSession::Stream(settings.stream_defaults()));
                }
                _ => {}
            }
            state.settings = settings;
        }
        info!("setting {key} changed");
        self.advertise();
        match key {
            settings::LISTEN => self.command(Command::Restart { rebind: true }),
            settings::UDP_PORT | settings::ADVERTISED_UDP_PORT | settings::NAME => {
                self.command(Command::Restart { rebind: false });
            }
            _ => {}
        }
        let mut announcements = Announcements::default();
        announcements.change(Change::Settings);
        self.announce(announcements).await;
        Ok(())
    }

    /// Ends the streaming headset's connection. The session keeps running.
    pub fn stop_session(&self) {
        self.state().send(ToSession::Disconnect);
    }

    fn command(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// The listener is bound to `address`, or cannot be bound.
    pub async fn listening(&self, address: Result<SocketAddr, String>) {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let (address, error) = match address {
                Ok(address) => (Some(address), None),
                Err(error) => (None, Some(error)),
            };
            if state.address != address {
                state.address = address;
                announcements.change(Change::Address);
            }
            if let Some(error) = error
                && error != state.last_error
            {
                state.set_error(error, &mut announcements);
            }
        }
        self.advertise();
        self.announce(announcements).await;
    }

    /// Advertises the server over mDNS while it listens and the setting
    /// allows it.
    fn advertise(&self) {
        let wanted = {
            let state = self.state();
            state
                .address
                .filter(|_| state.settings.advertise())
                .map(|address| {
                    let advertisement = Advertisement {
                        name: state.settings.name(),
                        version: ProtocolVersion::CURRENT,
                        fingerprint: self.fingerprint(),
                        udp_port: state.settings.fixed_udp_port(),
                    };
                    (advertisement, address)
                })
        };
        lock(&self.advertiser).set(wanted);
    }

    /// Withdraws the mDNS advertisement before the daemon exits.
    pub fn stop_advertising(&self) {
        lock(&self.advertiser).stop();
    }

    /// A session process started; `to_session` reaches it.
    pub async fn session_started(&self, to_session: mpsc::UnboundedSender<ToSession>) {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let _ = to_session.send(ToSession::Pairing {
                on: state.takes_requests(),
            });
            let _ = to_session.send(ToSession::Microphone {
                on: state.settings.microphone(),
            });
            let _ = to_session.send(ToSession::ViewEye {
                eye: state.settings.view_eye(),
            });
            let _ = to_session.send(ToSession::FingerTracking {
                on: state.settings.finger_tracking(),
            });
            let _ = to_session.send(state.launcher.for_session());
            state.to_session = Some(to_session);
            state.set_session(SessionState::Starting, None, &mut announcements);
        }
        self.announce(announcements).await;
    }

    /// Applies a message from the session.
    pub async fn session_message(self: &Arc<Self>, message: FromSession) {
        let mut announcements = Announcements::default();
        let mut new_request = None;
        {
            let mut state = self.state();
            match message {
                FromSession::Waiting => {
                    state.set_session(SessionState::Waiting, None, &mut announcements);
                }
                FromSession::Apps { count } => state.set_apps(count, &mut announcements),
                FromSession::StartApp { id } => {
                    let daemon = Arc::clone(self);
                    tokio::spawn(async move {
                        if let Err(error) = daemon.start_app(&id).await {
                            warn!("the headset asked for {id}: {}", error.message());
                        }
                    });
                }
                FromSession::Pairing { on } => {
                    if on {
                        for applied in std::mem::take(&mut state.pairing_applied) {
                            let _ = applied.send(());
                        }
                    }
                }
                FromSession::DisplayChanged => {
                    info!("the headset's display differs from the session's");
                    self.command(Command::Restart { rebind: false });
                }
                FromSession::Streaming { headset } => {
                    info!(
                        "streaming to {} at {}",
                        headset.name.as_deref().unwrap_or("a headset"),
                        headset.address
                    );
                    state.set_session(SessionState::Streaming, Some(headset), &mut announcements);
                    self.autostart(&mut state, &mut announcements);
                }
                FromSession::LinkLost => {
                    let headset = state.headset.take();
                    state.set_session(SessionState::LinkLost, headset, &mut announcements);
                }
                FromSession::LinkUp => {
                    let headset = state.headset.take();
                    state.set_session(SessionState::Streaming, headset, &mut announcements);
                }
                FromSession::PairingRequest {
                    request,
                    name,
                    address,
                } => {
                    new_request =
                        state.pairing_requested(request, name, address, &mut announcements);
                }
                FromSession::PairingResult { request, outcome } => {
                    state.pairing_finished(request, outcome, &mut announcements);
                }
                FromSession::Telemetry(live) => {
                    if matches!(
                        state.session,
                        SessionState::Streaming | SessionState::LinkLost
                    ) {
                        let telemetry = telemetry_values(&live);
                        if state.telemetry != telemetry {
                            state.telemetry = telemetry;
                            announcements.change(Change::Telemetry);
                        }
                    }
                }
                FromSession::Settings(settings) => {
                    if matches!(
                        state.session,
                        SessionState::Streaming | SessionState::LinkLost
                    ) {
                        let values = stream_setting_values(&settings);
                        if state.stream_settings != values {
                            let sorted: BTreeMap<_, _> = values.iter().collect();
                            info!("the stream runs with {sorted:?}");
                            state.stream_settings = values;
                            announcements.change(Change::StreamSettings);
                        }
                    }
                }
                FromSession::SlimeVr {
                    state: client,
                    trackers,
                } => state.set_slimevr(client, trackers, &mut announcements),
            }
        }
        self.announce(announcements).await;
        if let Some(id) = new_request {
            let daemon = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(PAIRING_REQUEST_TIMEOUT).await;
                daemon.expire_request(id).await;
            });
        }
    }

    /// Turns request `id` away if it still has no code: by now the headset
    /// has stopped waiting.
    async fn expire_request(&self, id: u64) {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let Some(index) = state
                .requests
                .iter()
                .position(|request| request.id == id && request.answer.is_none())
            else {
                return;
            };
            let request = state.requests.remove(index);
            state.send(ToSession::Reject {
                request: request.session_id,
            });
            announcements.change(Change::PairingRequests);
            let (result, message) = describe(&PairingOutcome::TimedOut);
            announcements.finished(id, result, message);
        }
        self.announce(announcements).await;
    }

    /// The session process ended, with `error` if it failed.
    pub async fn session_ended(&self, error: Option<String>) {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            state.to_session = None;
            state.pairing_applied.clear();
            state.set_session(SessionState::Idle, None, &mut announcements);
            state.set_apps(0, &mut announcements);
            state.forget_starts(&mut announcements);
            state.set_slimevr(SlimeVrState::Off, 0, &mut announcements);
            for request in std::mem::take(&mut state.requests) {
                announcements.change(Change::PairingRequests);
                announcements.finished(
                    request.id,
                    PairingResult::Disconnected,
                    "The session ended before pairing finished.",
                );
                if let Some(answer) = request.answer {
                    let _ = answer.send(PairingOutcome::Disconnected);
                }
            }
            if let Some(error) = error {
                state.set_error(error, &mut announcements);
            }
        }
        self.announce(announcements).await;
    }

    /// Emits the property changes and signals in `announcements`.
    async fn announce(&self, announcements: Announcements) {
        let Some(connection) = self.connection.get() else {
            return;
        };
        let Ok(interface) = connection
            .object_server()
            .interface::<_, ServerInterface>(OBJECT_PATH)
            .await
        else {
            return;
        };
        let emitter = interface.signal_emitter();
        for signal in announcements.signals {
            let sent = match signal {
                Signal::Requested(request) => {
                    ServerInterface::pairing_requested(
                        emitter,
                        request.id,
                        &request.name,
                        &request.address,
                    )
                    .await
                }
                Signal::Finished {
                    id,
                    result,
                    message,
                } => {
                    ServerInterface::pairing_finished(emitter, id, result.as_str(), &message).await
                }
            };
            if let Err(error) = sent {
                debug!("cannot emit a signal: {error}");
            }
        }
        let interface = interface.get().await;
        for change in announcements.changes {
            let sent = match change {
                Change::Address => interface.address_changed(emitter).await,
                Change::State => interface.state_changed(emitter).await,
                Change::Headset => interface.headset_changed(emitter).await,
                Change::Apps => interface.apps_changed(emitter).await,
                Change::AppList => interface.app_list_changed(emitter).await,
                Change::LastError => interface.last_error_changed(emitter).await,
                Change::Pairing => interface.pairing_changed(emitter).await,
                Change::PairingRequests => interface.pairing_requests_changed(emitter).await,
                Change::Devices => interface.devices_changed(emitter).await,
                Change::Settings => interface.settings_changed(emitter).await,
                Change::Telemetry => interface.telemetry_changed(emitter).await,
                Change::StreamSettings => interface.stream_settings_changed(emitter).await,
                Change::OpenXrRuntime => interface.open_x_r_runtime_changed(emitter).await,
                Change::SlimeVr => interface.slime_v_r_changed(emitter).await,
            };
            if let Err(error) = sent {
                debug!("cannot announce a property change: {error}");
            }
        }
    }
}

impl State {
    fn send(&self, message: ToSession) {
        if let Some(session) = &self.to_session {
            let _ = session.send(message);
        }
    }

    fn set_session(
        &mut self,
        session: SessionState,
        headset: Option<Headset>,
        announcements: &mut Announcements,
    ) {
        if self.session != session {
            self.session = session;
            announcements.change(Change::State);
        }
        if self.headset != headset {
            self.headset = headset;
            announcements.change(Change::Headset);
        }
        let streams = matches!(session, SessionState::Streaming | SessionState::LinkLost);
        if !streams && !self.telemetry.is_empty() {
            self.telemetry.clear();
            announcements.change(Change::Telemetry);
        }
        if !streams && !self.stream_settings.is_empty() {
            self.stream_settings.clear();
            announcements.change(Change::StreamSettings);
        }
        if session == SessionState::Streaming && !self.last_error.is_empty() {
            self.last_error.clear();
            announcements.change(Change::LastError);
        }
    }

    fn set_slimevr(
        &mut self,
        client: SlimeVrState,
        trackers: u32,
        announcements: &mut Announcements,
    ) {
        if self.slimevr == (client, trackers) {
            return;
        }
        let tracker_count = match trackers {
            1 => "1 tracker".to_owned(),
            count => format!("{count} trackers"),
        };
        if self.slimevr.0 == client {
            debug!("SlimeVR gives apps {tracker_count}");
        } else {
            match client {
                SlimeVrState::Off => info!("the SlimeVR client is off"),
                SlimeVrState::NoServer => info!("no SlimeVR server found"),
                SlimeVrState::UnsupportedServer => {
                    info!("the SlimeVR server speaks a protocol KestrelVR does not support");
                }
                SlimeVrState::DriverOff => info!("the SlimeVR server's driver setting is off"),
                SlimeVrState::DriverTaken => {
                    info!("another driver named KestrelVR is connected to SlimeVR");
                }
                SlimeVrState::Connected => {
                    info!("connected to SlimeVR, which gives apps {tracker_count}");
                }
            }
        }
        self.slimevr = (client, trackers);
        announcements.change(Change::SlimeVr);
    }

    fn set_error(&mut self, error: String, announcements: &mut Announcements) {
        warn!("{error}");
        self.last_error = error;
        announcements.change(Change::LastError);
    }

    /// Whether a headset can ask to pair now.
    fn takes_requests(&self) -> bool {
        self.pairing.is_some() || !self.request_takers.is_empty()
    }

    /// Turns pairing off in the session and turns away the requests that have
    /// no code yet, unless requests are still taken.
    fn pairing_stopped(&mut self, announcements: &mut Announcements) {
        if self.takes_requests() {
            return;
        }
        self.send(ToSession::Pairing { on: false });
        self.requests.retain(|request| {
            if request.answer.is_some() {
                return true;
            }
            announcements.change(Change::PairingRequests);
            announcements.finished(
                request.id,
                PairingResult::Cancelled,
                "Pairing was turned off.",
            );
            false
        });
    }

    /// Adds a request and returns its id, or turns it away while pairing
    /// is off.
    fn pairing_requested(
        &mut self,
        session_id: u64,
        name: Option<String>,
        address: SocketAddr,
        announcements: &mut Announcements,
    ) -> Option<u64> {
        if !self.takes_requests() {
            self.send(ToSession::Reject {
                request: session_id,
            });
            return None;
        }
        self.last_request += 1;
        let request = Request {
            id: self.last_request,
            session_id,
            name,
            address,
            answer: None,
        };
        info!(
            "pairing request {} from {} at {}",
            request.id,
            request.name.as_deref().unwrap_or("a headset"),
            request.address
        );
        announcements
            .signals
            .push(Signal::Requested(request.to_dbus()));
        announcements.change(Change::PairingRequests);
        let id = request.id;
        self.requests.push(request);
        Some(id)
    }

    fn pairing_finished(
        &mut self,
        session_id: u64,
        outcome: PairingOutcome,
        announcements: &mut Announcements,
    ) {
        let Some(index) = self
            .requests
            .iter()
            .position(|request| request.session_id == session_id)
        else {
            return;
        };
        let request = self.requests.remove(index);
        let (result, message) = describe(&outcome);
        info!("pairing request {}: {}", request.id, result.as_str());
        announcements.finished(request.id, result, message);
        if request.answer.is_none() {
            announcements.change(Change::PairingRequests);
        }
        if outcome == PairingOutcome::Paired {
            announcements.change(Change::Devices);
            if self.pairing.take().is_some() {
                announcements.change(Change::Pairing);
                self.pairing_stopped(announcements);
            }
        }
        if let Some(answer) = request.answer {
            let _ = answer.send(outcome);
        }
    }
}

impl Request {
    fn to_dbus(&self) -> PairingRequest {
        PairingRequest {
            id: self.id,
            name: self.name.clone().unwrap_or_default(),
            address: self.address.to_string(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn no_such_request(id: u64) -> Error {
    Error::NoSuchRequest(format!(
        "No pairing request {id} is waiting for a code. Run kestrel pair to see new requests."
    ))
}

/// The `Telemetry` property for statistics from the session.
#[expect(
    clippy::cast_precision_loss,
    reason = "counts stay far below 2^52 within a session"
)]
fn telemetry_values(live: &Telemetry) -> HashMap<String, f64> {
    let count = |count: u64| Some(count as f64);
    let values = [
        (telemetry::FRAME_RATE, Some(live.frame_rate)),
        (telemetry::VIDEO_MBPS, Some(live.video_mbps)),
        (telemetry::ENCODER_MBPS, live.encoder_mbps),
        (telemetry::SEND_RATE_MBPS, live.send_rate_mbps),
        (telemetry::RECEIVED_MBPS, live.received_mbps),
        (telemetry::LOSS_PERCENT, live.loss_percent),
        (telemetry::PARITY, Some(live.parity)),
        (telemetry::RATE_DECREASES, count(live.rate_decreases)),
        (telemetry::RECOVERY_REQUESTS, count(live.recovery_requests)),
        (telemetry::RECOVERY_FRAMES, count(live.recovery_frames)),
        (telemetry::KEYFRAMES, count(live.keyframes)),
    ];
    let latencies = live.latency.iter().flat_map(|stage| {
        let name = stage.stage.name();
        [
            (telemetry::p50_key(name), stage.p50_ms),
            (telemetry::p99_key(name), stage.p99_ms),
        ]
    });
    values
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?)))
        .chain(latencies)
        .collect()
}

/// The `StreamSettings` property for the settings from the session.
#[expect(
    clippy::cast_precision_loss,
    reason = "bitrates stay far below 2^52 bit/s"
)]
fn stream_setting_values(settings: &StreamSettings) -> HashMap<String, String> {
    let mbps = |bps: u64| decimal(bps as f64 / 1_000_000.0);
    [
        (stream_settings::CODEC, settings.codec.clone()),
        (
            stream_settings::EYE_SIZE,
            format!("{}x{}", settings.eye_width, settings.eye_height),
        ),
        (
            stream_settings::REFRESH_RATE,
            decimal(f64::from(settings.refresh_millihertz) / 1000.0),
        ),
        (stream_settings::BITRATE, mbps(settings.bitrate_bps)),
        (
            stream_settings::BITRATE_MODE,
            if settings.adaptive {
                stream_settings::ADAPTIVE
            } else {
                stream_settings::FIXED
            }
            .to_owned(),
        ),
        (stream_settings::MIN_BITRATE, mbps(settings.min_bitrate_bps)),
        (stream_settings::PACING, decimal(settings.pacing)),
        (stream_settings::MIN_PARITY, decimal(settings.min_parity)),
        (stream_settings::MAX_PARITY, decimal(settings.max_parity)),
        (stream_settings::FOVEATION, decimal(settings.foveation)),
        (stream_settings::FOVEA, decimal(settings.fovea)),
        (
            stream_settings::FOVEATION_CENTER,
            if settings.eye_tracked {
                stream_settings::EYE_TRACKED
            } else {
                stream_settings::FIXED
            }
            .to_owned(),
        ),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect()
}

/// The `SlimeVR` property's name for the session's state.
fn slimevr_state(state: SlimeVrState) -> kestrel_dbus::SlimeVrState {
    match state {
        SlimeVrState::Off => kestrel_dbus::SlimeVrState::Off,
        SlimeVrState::NoServer => kestrel_dbus::SlimeVrState::NoServer,
        SlimeVrState::UnsupportedServer => kestrel_dbus::SlimeVrState::UnsupportedServer,
        SlimeVrState::DriverOff => kestrel_dbus::SlimeVrState::DriverOff,
        SlimeVrState::DriverTaken => kestrel_dbus::SlimeVrState::DriverTaken,
        SlimeVrState::Connected => kestrel_dbus::SlimeVrState::Connected,
    }
}

/// `value` with at most three decimals and no trailing zeros.
fn decimal(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The `PairingFinished` result and message for `outcome`.
fn describe(outcome: &PairingOutcome) -> (PairingResult, String) {
    match outcome {
        PairingOutcome::Paired => (PairingResult::Paired, "Paired.".into()),
        PairingOutcome::WrongCode => (
            PairingResult::WrongCode,
            "The code did not match. Start pairing again on the headset to get a new code.".into(),
        ),
        PairingOutcome::TimedOut => (
            PairingResult::TimedOut,
            "No code was entered within 2 minutes. Start pairing again on the headset.".into(),
        ),
        PairingOutcome::Disconnected => (
            PairingResult::Disconnected,
            "The headset disconnected before pairing finished.".into(),
        ),
        PairingOutcome::Failed { detail } => {
            (PairingResult::Failed, format!("Pairing failed: {detail}."))
        }
    }
}

fn result_error(outcome: &PairingOutcome) -> Result<(), Error> {
    let (result, message) = describe(outcome);
    Err(match result {
        PairingResult::Paired => return Ok(()),
        PairingResult::WrongCode => Error::WrongCode(message),
        PairingResult::TimedOut => Error::TimedOut(message),
        PairingResult::Disconnected => Error::Disconnected(message),
        _ => Error::PairingFailed(message),
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use kestrel_session_link::{Stage, StageLatency, ViewEye};

    use super::*;
    use crate::apps::Choices;

    #[test]
    fn stream_settings_are_shown_in_the_units_of_kestrel_session() {
        let values = stream_setting_values(&StreamSettings {
            codec: "h265".into(),
            eye_width: 2160,
            eye_height: 2160,
            refresh_millihertz: 89_996,
            bitrate_bps: 50_000_000,
            adaptive: true,
            min_bitrate_bps: 12_500_000,
            pacing: 0.25,
            min_parity: 0.1,
            max_parity: 0.3,
            foveation: 0.8,
            fovea: 0.15,
            eye_tracked: true,
        });
        let value = |key: &str| values[key].as_str();
        assert_eq!(value(stream_settings::EYE_SIZE), "2160x2160");
        assert_eq!(value(stream_settings::REFRESH_RATE), "89.996");
        assert_eq!(value(stream_settings::BITRATE), "50");
        assert_eq!(value(stream_settings::BITRATE_MODE), "adaptive");
        assert_eq!(value(stream_settings::MIN_BITRATE), "12.5");
        assert_eq!(value(stream_settings::PACING), "0.25");
        assert_eq!(value(stream_settings::MIN_PARITY), "0.1");
        assert_eq!(value(stream_settings::MAX_PARITY), "0.3");
        assert_eq!(value(stream_settings::FOVEATION), "0.8");
        assert_eq!(value(stream_settings::FOVEA), "0.15");
        assert_eq!(value(stream_settings::FOVEATION_CENTER), "eye-tracked");
        assert_eq!(decimal(0.0), "0");
    }

    #[test]
    fn telemetry_keys_leave_out_what_was_not_measured() {
        let live = Telemetry {
            frame_rate: 89.9,
            received_mbps: Some(41.5),
            keyframes: 4,
            latency: vec![StageLatency {
                stage: Stage::CommitToPresented,
                p50_ms: 9.5,
                p99_ms: 14.0,
            }],
            ..Telemetry::default()
        };
        let values = telemetry_values(&live);
        assert_eq!(values["frame-rate"], 89.9);
        assert_eq!(values["received-mbps"], 41.5);
        assert_eq!(values["keyframes"], 4.0);
        assert_eq!(values["commit-to-presented-p50-ms"], 9.5);
        assert_eq!(values["commit-to-presented-p99-ms"], 14.0);
        assert!(!values.contains_key("encoder-mbps"));
        assert!(!values.contains_key("decode-p50-ms"));
        assert_eq!(values.len(), 11 - 3 + 2);
    }

    #[test]
    fn every_session_stage_is_a_documented_api_stage() {
        let stages = [
            Stage::CommitToEncode,
            Stage::Encode,
            Stage::GpuEncode,
            Stage::Send,
            Stage::CommitToSent,
            Stage::CommitToReceived,
            Stage::Decode,
            Stage::CommitToDecoded,
            Stage::CommitToPresented,
            Stage::Audio,
            Stage::Microphone,
        ];
        let names: Vec<&str> = stages.into_iter().map(Stage::name).collect();
        assert_eq!(names, telemetry::STAGES);
    }

    #[tokio::test]
    async fn session_started_gets_the_settings_set_after_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ServerKeys::open(dir.path()).unwrap();
        let (commands, _commands) = mpsc::unbounded_channel();
        let daemon = Daemon::new(
            keys,
            dir.path().join("settings.json"),
            Settings::default(),
            commands,
            // The advertise setting is off, so nothing binds this port.
            Advertiser::new(0),
            RuntimeSwitch::new(dir.path(), None, Path::new("kestrel-session")),
            AppFiles {
                catalog: Arc::new(Mutex::new(Catalog::from_env())),
                choices_path: dir.path().join("apps.json"),
                choices: Choices::default(),
            },
        );
        daemon
            .set_setting(settings::MICROPHONE, "on")
            .await
            .unwrap();
        daemon
            .set_setting(settings::VIEW_EYE, "right")
            .await
            .unwrap();
        daemon
            .set_setting(settings::FINGER_TRACKING, "on")
            .await
            .unwrap();

        let (to_session, mut messages) = mpsc::unbounded_channel();
        daemon.session_started(to_session).await;
        assert_eq!(messages.try_recv(), Ok(ToSession::Pairing { on: false }));
        assert_eq!(messages.try_recv(), Ok(ToSession::Microphone { on: true }));
        assert_eq!(
            messages.try_recv(),
            Ok(ToSession::ViewEye {
                eye: ViewEye::Right
            })
        );
        assert_eq!(
            messages.try_recv(),
            Ok(ToSession::FingerTracking { on: true })
        );
    }
}
