//! The dashboard's connection to `kestrel-server`. A worker thread runs zbus
//! on a tokio runtime, follows the daemon on the session bus and sends the
//! UI an [`Event`] for each change; the UI sends it [`Command`]s.
//!
//! The worker holds one connection for the dashboard's lifetime, because the
//! daemon takes pairing requests only while the client that asked for them is
//! on the bus.

use std::collections::{BTreeMap, HashMap};
use std::thread;
use std::time::Duration;

use futures_util::StreamExt;
use kestrel_dbus::{
    App, BUS_NAME, Device, Headset, OBJECT_PATH, OpenXrRuntime, PairingRequest, ServerProxy,
    SlimeVr,
};
use tokio::sync::mpsc;
use zbus::Connection;
use zbus::fdo::{DBusProxy, PropertiesProxy};
use zbus::proxy::CacheProperties;

/// How long pairing stays on when the dashboard turns it on, as for
/// `kestrel pair`.
pub const PAIRING_SECONDS: u32 = 300;

/// How long a call on the daemon may take before it counts as failed.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(25);

/// Everything the daemon shows on its D-Bus API.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub version: String,
    pub address: String,
    pub state: String,
    pub headset: Headset,
    pub apps: u32,
    /// The apps that can start, or `None` from an older server.
    pub app_list: Option<Vec<App>>,
    pub last_error: String,
    pub pairing: bool,
    /// The server passes pairing requests on for as long as the dashboard
    /// runs. An older server needs pairing turned on.
    pub takes_requests: bool,
    pub requests: Vec<PairingRequest>,
    pub devices: Vec<Device>,
    pub settings: BTreeMap<String, String>,
    pub telemetry: HashMap<String, f64>,
    pub stream_settings: HashMap<String, String>,
    pub openxr_runtime: OpenXrRuntime,
    pub slimevr: SlimeVr,
}

/// What the worker tells the UI.
#[derive(Debug, Clone)]
pub enum Event {
    /// The session bus cannot be reached, so the dashboard cannot work.
    NoBus(String),
    /// `kestrel-server` is not on the bus. The worker waits for it.
    DaemonMissing(Option<String>),
    /// `kestrel-server` is on the bus but did not answer within
    /// [`CALL_TIMEOUT`]. The worker keeps asking.
    DaemonNotAnswering,
    Snapshot(Box<Snapshot>),
    /// A pairing request ended, as the `PairingFinished` signal says.
    PairingFinished {
        id: u64,
        result: String,
        message: String,
    },
    /// A command returned, with the daemon's message if it failed.
    Done {
        command: Command,
        result: Result<(), String>,
    },
}

/// A call on the daemon's API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    StartServer,
    StartPairing,
    StopPairing,
    EnterPairingCode { id: u64, code: String },
    RejectPairingRequest(u64),
    RevokeDevice { public_key: String, name: String },
    SetSetting { key: String, value: String },
    ResetSetting(String),
    StopSession,
    StopServer,
    StartApp(String),
    AddApp { name: String, command: String },
    RemoveApp { id: String, name: String },
    SetAutostart { id: String, on: bool },
    MakeDefaultRuntime,
    RestorePreviousRuntime,
}

/// The UI's handle on the worker.
#[derive(Debug, Clone)]
pub struct Bridge {
    commands: mpsc::UnboundedSender<Command>,
}

impl Bridge {
    /// Starts the worker thread. Its events arrive on the returned
    /// receiver.
    ///
    /// # Panics
    ///
    /// Panics if the thread or its runtime cannot start.
    pub fn start() -> (Self, async_channel::Receiver<Event>) {
        let (events, receiver) = async_channel::unbounded();
        let (commands, command_receiver) = mpsc::unbounded_channel();
        thread::Builder::new()
            .name("kestrel-dashboard-dbus".into())
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a tokio runtime starts on a new thread")
                    .block_on(run(events, command_receiver));
            })
            .expect("the D-Bus thread starts");
        (Self { commands }, receiver)
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

async fn run(events: async_channel::Sender<Event>, mut commands: mpsc::UnboundedReceiver<Command>) {
    let connection = zbus::connection::Builder::session()
        .method_timeout(CALL_TIMEOUT)
        .build()
        .await;
    let connection = match connection {
        Ok(connection) => connection,
        Err(error) => {
            let _ = events.send(Event::NoBus(error.to_string())).await;
            return;
        }
    };
    let mut startup_error = kestrel_dbus::start_server(&connection).await.err();
    loop {
        if let Err(error) = follow(&connection, &events, &mut commands, startup_error.take()).await
        {
            let _ = events.send(Event::NoBus(error.to_string())).await;
            return;
        }
        if events.is_closed() {
            return;
        }
    }
}

/// Waits for the daemon, then mirrors its properties and runs commands
/// until it leaves the bus.
async fn follow(
    connection: &Connection,
    events: &async_channel::Sender<Event>,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    startup_error: Option<String>,
) -> zbus::Result<()> {
    let bus = DBusProxy::new(connection).await?;
    let mut owners = bus
        .receive_name_owner_changed_with_args(&[(0, BUS_NAME)])
        .await?;
    if !bus.name_has_owner(BUS_NAME.try_into()?).await? {
        let _ = events.send(Event::DaemonMissing(startup_error)).await;
        loop {
            tokio::select! {
                Some(change) = owners.next() => {
                    if change.args().is_ok_and(|args| args.new_owner().is_some()) {
                        break;
                    }
                }
                Some(command) = commands.recv() => {
                    let result = if command == Command::StartServer {
                        kestrel_dbus::start_server(connection).await
                    } else {
                        Err(NOT_RUNNING.to_owned())
                    };
                    let _ = events.send(Event::Done { command, result }).await;
                }
                else => return Ok(()),
            }
        }
    }

    let server = ServerProxy::builder(connection)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let properties = PropertiesProxy::builder(connection)
        .destination(BUS_NAME)
        .path(OBJECT_PATH)
        .build()
        .await?;
    let mut changes = properties.receive_properties_changed().await?;
    let mut finished = server.receive_pairing_finished().await?;
    let mut snapshot = match read_snapshot(&server).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            if is_timeout(&error) {
                let _ = events.send(Event::DaemonNotAnswering).await;
            }
            // Otherwise the daemon left between the check and the reads.
            return Ok(());
        }
    };
    let _ = events
        .send(Event::Snapshot(Box::new(snapshot.clone())))
        .await;
    loop {
        tokio::select! {
            Some(change) = changes.next() => {
                let Ok(args) = change.args() else { continue };
                let names = args
                    .changed_properties()
                    .keys()
                    .map(ToString::to_string)
                    .chain(args.invalidated_properties().iter().map(ToString::to_string));
                for name in names {
                    if let Err(error) = update(&server, &mut snapshot, &name).await {
                        if is_timeout(&error) {
                            let _ = events.send(Event::DaemonNotAnswering).await;
                        }
                        return Ok(());
                    }
                }
                let _ = events.send(Event::Snapshot(Box::new(snapshot.clone()))).await;
            }
            Some(signal) = finished.next() => {
                if let Ok(args) = signal.args() {
                    let event = Event::PairingFinished {
                        id: args.id,
                        result: args.result.clone(),
                        message: args.message.clone(),
                    };
                    let _ = events.send(event).await;
                }
            }
            Some(change) = owners.next() => {
                if change.args().is_ok_and(|args| args.new_owner().is_none()) {
                    // Calls still running fail on their own.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let _ = events.send(Event::DaemonMissing(None)).await;
                    return Ok(());
                }
            }
            Some(command) = commands.recv() => {
                let server = server.clone();
                let events = events.clone();
                tokio::spawn(async move {
                    let result = call(&server, &command).await.map_err(|error| message(&error));
                    let _ = events.send(Event::Done { command, result }).await;
                });
            }
            else => return Ok(()),
        }
    }
}

const NOT_RUNNING: &str = "kestrel-server is not running. Run kestrel start to start it.";

/// Whether a call failed because the daemon did not answer in time.
fn is_timeout(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::InputOutput(error) if error.kind() == std::io::ErrorKind::TimedOut)
}

/// Asks the daemon to pass pairing requests on and reads its properties.
async fn read_snapshot(server: &ServerProxy<'_>) -> zbus::Result<Snapshot> {
    Ok(Snapshot {
        version: server.version().await?,
        address: server.address().await?,
        state: server.state().await?,
        headset: server.headset().await?,
        apps: server.apps().await?,
        app_list: read_app_list(server).await?,
        last_error: server.last_error().await?,
        pairing: server.pairing().await?,
        takes_requests: server.accept_pairing_requests().await.is_ok(),
        requests: server.pairing_requests().await?,
        devices: server.devices().await?,
        settings: server.settings().await?.into_iter().collect(),
        telemetry: server.telemetry().await?,
        stream_settings: server.stream_settings().await?,
        openxr_runtime: server.openxr_runtime().await?,
        slimevr: server.slimevr().await?,
    })
}

/// Reads the apps, or `None` from a server without them.
async fn read_app_list(server: &ServerProxy<'_>) -> zbus::Result<Option<Vec<App>>> {
    match server.app_list().await {
        Ok(apps) => Ok(Some(apps)),
        Err(error) if is_timeout(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

/// Reads property `name` into `snapshot`.
async fn update(server: &ServerProxy<'_>, snapshot: &mut Snapshot, name: &str) -> zbus::Result<()> {
    match name {
        "Address" => snapshot.address = server.address().await?,
        "State" => snapshot.state = server.state().await?,
        "Headset" => snapshot.headset = server.headset().await?,
        "Apps" => snapshot.apps = server.apps().await?,
        "AppList" => snapshot.app_list = read_app_list(server).await?,
        "LastError" => snapshot.last_error = server.last_error().await?,
        "Pairing" => snapshot.pairing = server.pairing().await?,
        "PairingRequests" => snapshot.requests = server.pairing_requests().await?,
        "Devices" => snapshot.devices = server.devices().await?,
        "Settings" => snapshot.settings = server.settings().await?.into_iter().collect(),
        "Telemetry" => snapshot.telemetry = server.telemetry().await?,
        "StreamSettings" => snapshot.stream_settings = server.stream_settings().await?,
        "OpenXRRuntime" => snapshot.openxr_runtime = server.openxr_runtime().await?,
        "SlimeVR" => snapshot.slimevr = server.slimevr().await?,
        _ => {}
    }
    Ok(())
}

async fn call(server: &ServerProxy<'_>, command: &Command) -> Result<(), kestrel_dbus::Error> {
    match command {
        Command::StartServer => Ok(()),
        Command::StartPairing => server.start_pairing(PAIRING_SECONDS).await,
        Command::StopPairing => server.stop_pairing().await,
        Command::EnterPairingCode { id, code } => server.enter_pairing_code(*id, code).await,
        Command::RejectPairingRequest(id) => server.reject_pairing_request(*id).await,
        Command::RevokeDevice { public_key, .. } => server.revoke_device(public_key).await,
        Command::SetSetting { key, value } => server.set_setting(key, value).await,
        Command::ResetSetting(key) => server.reset_setting(key).await,
        Command::StopSession => server.stop_session().await,
        Command::StopServer => server.stop_server().await,
        Command::StartApp(id) => server.start_app(id).await,
        Command::AddApp { name, command } => server.add_app(name, command).await.map(drop),
        Command::RemoveApp { id, .. } => server.remove_app(id).await,
        Command::SetAutostart { id, on } => server.set_autostart(id, *on).await,
        Command::MakeDefaultRuntime => server.make_default_runtime().await,
        Command::RestorePreviousRuntime => server.restore_previous_runtime().await,
    }
}

/// The message for the user: the daemon's own, or what failed on the bus.
fn message(error: &kestrel_dbus::Error) -> String {
    let kestrel_dbus::Error::ZBus(error) = error else {
        return error.message();
    };
    if is_timeout(error) {
        return format!(
            "KestrelVR Server did not answer within {} seconds. Try again.",
            CALL_TIMEOUT.as_secs()
        );
    }
    match zbus::fdo::Error::from(error.clone()) {
        zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) => {
            NOT_RUNNING.to_owned()
        }
        error => format!("The call to kestrel-server failed: {error}"),
    }
}
