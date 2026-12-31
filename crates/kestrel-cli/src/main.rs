//! `kestrel`: the command line client of `kestrel-server`. Every command is
//! one or a few calls on the daemon's D-Bus API (docs/server.md).

mod doctor;
mod output;
mod pair;
mod view;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use futures_util::StreamExt;
use kestrel_dbus::{BUS_NAME, Device, OBJECT_PATH, ServerProxy};
use zbus::Connection;
use zbus::fdo::PropertiesProxy;
use zbus::proxy::CacheProperties;

#[derive(Debug, Parser)]
#[command(
    name = "kestrel",
    version,
    about = "Control kestrel-server: pair headsets, list them, see the session and change settings",
    after_help = "Exit status: 0 on success, 1 when the command failed or a doctor check failed, \
                  2 for a usage error, 3 when kestrel-server cannot be reached."
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(flatten)]
    Server(ServerCommand),
    /// Check that this PC can stream: GPU encode, firewall, mDNS, PipeWire
    /// and the OpenXR and OpenVR runtimes. Changes nothing.
    Doctor {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Read the VR View, the session's PipeWire video node of what the
    /// headset shows.
    View {
        #[command(subcommand)]
        action: ViewCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ViewCommand {
    /// Save the next frame of the VR View as a PNG. Waits up to 5 seconds
    /// for a VR app to send one.
    Snapshot {
        /// The PNG file to write.
        path: PathBuf,
    },
}

/// The commands that call `kestrel-server`.
#[derive(Debug, Subcommand)]
enum ServerCommand {
    /// Start the local KestrelVR server.
    Start,
    /// Stop the KestrelVR server. The headset disconnects, and running VR
    /// apps lose their session.
    Stop,
    /// Show the session, the listening address, pairing and the stream's
    /// statistics.
    Status {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Print the status again each time it changes, about once a second
        /// while a headset streams. With --json, one line per change.
        #[arg(long)]
        watch: bool,
    },
    /// Turn pairing on and enter the code a headset shows. The code is read
    /// from standard input.
    Pair {
        /// Seconds to wait for a headset.
        #[arg(long, default_value_t = 300, value_name = "SECONDS")]
        timeout: u32,
        #[command(subcommand)]
        action: Option<PairCommand>,
    },
    /// List paired headsets, or unpair one.
    Devices {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<DevicesCommand>,
    },
    /// List the VR apps the headset can start, or start, add or remove one,
    /// or choose which start when a headset connects.
    Apps {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<AppsCommand>,
    },
    /// Read or change settings. Changes apply to the next session.
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },
    /// Disconnect the streaming headset. The session and its apps keep
    /// running, and the headset can connect again.
    Disconnect,
    /// Show whether KestrelVR is the default OpenXR runtime, or change it.
    Runtime {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<RuntimeCommand>,
    },
}

#[derive(Debug, Subcommand)]
enum AppsCommand {
    /// Start an app on this PC.
    Start {
        /// The app's id, as kestrel apps lists it.
        id: String,
    },
    /// Add an app that the headset can start.
    Add {
        /// The name the headset shows.
        name: String,
        /// The command that starts it, run with /bin/sh -c and with
        /// `XR_RUNTIME_JSON` set to KestrelVR's runtime.
        command: String,
    },
    /// Remove an app that kestrel apps add added.
    Remove {
        /// The app's id, as kestrel apps lists it.
        id: String,
    },
    /// Turn an app's autostart on or off. Autostart apps start when a
    /// headset connects and no app runs.
    Autostart {
        /// The app's id, as kestrel apps lists it.
        id: String,
        state: Switch,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
enum RuntimeCommand {
    /// Make KestrelVR the default OpenXR runtime. The runtime it replaces
    /// is kept for restore.
    MakeDefault,
    /// Return to the OpenXR runtime that make-default replaced.
    Restore,
}

#[derive(Debug, Subcommand)]
enum PairCommand {
    /// Turn pairing off and turn away the requests waiting for a code.
    Stop,
    /// Turn away one pairing request.
    Reject {
        /// The request's number, as kestrel status lists it.
        id: u64,
    },
}

#[derive(Debug, Subcommand)]
enum DevicesCommand {
    /// Unpair a headset and end its session if it is streaming.
    Revoke {
        /// The headset's name, its key, or the first 8 or more digits of its
        /// key.
        device: String,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print every setting, or the value of one.
    Get {
        key: Option<String>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Change a setting.
    Set { key: String, value: String },
    /// Return a setting to its default.
    Reset { key: String },
}

const NOT_RUNNING: &str = "kestrel-server is not running. Run kestrel start to start it.";

/// How long the server may take to stop. It gives the session 10 s.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

/// Moves the cursor home and clears the terminal.
const CLEAR_SCREEN: &str = "\x1b[H\x1b[2J";

/// Why a command failed, with the message for the user.
#[derive(Debug)]
pub enum Failure {
    /// The bus or the daemon cannot be reached.
    Unreachable(String),
    Failed(String),
}

impl Failure {
    fn exit_code(&self) -> u8 {
        match self {
            Self::Failed(_) => 1,
            Self::Unreachable(_) => 3,
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::Unreachable(message) | Self::Failed(message) => message,
        }
    }
}

impl From<kestrel_dbus::Error> for Failure {
    fn from(error: kestrel_dbus::Error) -> Self {
        let kestrel_dbus::Error::ZBus(error) = error else {
            return Self::Failed(error.message());
        };
        match zbus::fdo::Error::from(error) {
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) => {
                Self::Unreachable(NOT_RUNNING.into())
            }
            error => Self::Failed(format!("The call to kestrel-server failed: {error}")),
        }
    }
}

impl From<zbus::Error> for Failure {
    fn from(error: zbus::Error) -> Self {
        kestrel_dbus::Error::from(error).into()
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse();
    let result = match args.command {
        Command::Server(command) => run(command).await,
        Command::Doctor { json } => doctor::run(json).await,
        Command::View {
            action: ViewCommand::Snapshot { path },
        } => view::snapshot(&path).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("kestrel: {}", failure.message());
            ExitCode::from(failure.exit_code())
        }
    }
}

async fn run(command: ServerCommand) -> Result<(), Failure> {
    let connection = Connection::session().await.map_err(|error| {
        Failure::Unreachable(format!("Cannot connect to the session bus: {error}"))
    })?;
    if matches!(command, ServerCommand::Start) {
        return kestrel_dbus::start_server(&connection)
            .await
            .map_err(Failure::Unreachable);
    }
    let caching = if matches!(command, ServerCommand::Pair { .. }) {
        CacheProperties::Lazily
    } else {
        CacheProperties::No
    };
    let server = ServerProxy::builder(&connection)
        .cache_properties(caching)
        .build()
        .await?;
    match command {
        ServerCommand::Start => unreachable!(),
        ServerCommand::Stop => stop(&server).await?,
        ServerCommand::Status { json, watch: false } => {
            print!("{}", output::status(&read_status(&server).await?, json));
        }
        ServerCommand::Status { json, watch: true } => {
            watch_status(&connection, &server, json).await?;
        }
        ServerCommand::Pair {
            timeout,
            action: None,
        } => pair::run(&server, timeout).await?,
        ServerCommand::Pair {
            action: Some(PairCommand::Stop),
            ..
        } => server.stop_pairing().await?,
        ServerCommand::Pair {
            action: Some(PairCommand::Reject { id }),
            ..
        } => server.reject_pairing_request(id).await?,
        ServerCommand::Devices { json, action: None } => {
            let devices = server.devices().await?;
            print!(
                "{}",
                if json {
                    output::devices_json(&devices)
                } else {
                    output::devices_text(&devices)
                }
            );
        }
        ServerCommand::Devices {
            action: Some(DevicesCommand::Revoke { device }),
            ..
        } => {
            let devices = server.devices().await?;
            let found = find_device(&devices, &device)?;
            server.revoke_device(&found.public_key).await?;
            println!("Unpaired {}.", output::device_name(&found.name));
        }
        ServerCommand::Apps { json, action } => apps(&server, json, action).await?,
        ServerCommand::Config { action } => config(&server, action).await?,
        ServerCommand::Disconnect => server.stop_session().await?,
        ServerCommand::Runtime { json, action: None } => {
            print!("{}", output::runtime(&server.openxr_runtime().await?, json));
        }
        ServerCommand::Runtime {
            action: Some(RuntimeCommand::MakeDefault),
            ..
        } => {
            server.make_default_runtime().await?;
            println!("KestrelVR is the default OpenXR runtime.");
        }
        ServerCommand::Runtime {
            action: Some(RuntimeCommand::Restore),
            ..
        } => {
            server.restore_previous_runtime().await?;
            let runtime = server.openxr_runtime().await?;
            println!(
                "The default OpenXR runtime is {} again.",
                output::runtime_name(&runtime)
            );
        }
    }
    Ok(())
}

/// Stops the server and returns once it has left the bus, so that
/// `kestrel start` can follow.
async fn stop(server: &ServerProxy<'_>) -> Result<(), Failure> {
    let mut owners = server.inner().receive_owner_changed().await?;
    server.stop_server().await?;
    let stopped = async {
        while let Some(owner) = owners.next().await {
            if owner.is_none() {
                break;
            }
        }
    };
    tokio::time::timeout(STOP_TIMEOUT, stopped)
        .await
        .map_err(|_| {
            Failure::Failed(format!(
                "kestrel-server did not stop within {} seconds. Check it with kestrel status.",
                STOP_TIMEOUT.as_secs()
            ))
        })
}

async fn apps(
    server: &ServerProxy<'_>,
    json: bool,
    action: Option<AppsCommand>,
) -> Result<(), Failure> {
    match action {
        None => print!("{}", output::apps(&server.app_list().await?, json)),
        Some(AppsCommand::Start { id }) => {
            server.start_app(&id).await?;
            println!("Starting {}.", app_name(server, &id).await?);
        }
        Some(AppsCommand::Add { name, command }) => {
            let id = server.add_app(&name, &command).await?;
            println!("Added {} as {id}.", name.trim());
        }
        Some(AppsCommand::Remove { id }) => {
            let name = app_name(server, &id).await?;
            server.remove_app(&id).await?;
            println!("Removed {name}.");
        }
        Some(AppsCommand::Autostart { id, state }) => {
            server.set_autostart(&id, state == Switch::On).await?;
            let name = app_name(server, &id).await?;
            match state {
                Switch::On => println!("{name} starts when a headset connects and no app runs."),
                Switch::Off => println!("{name} no longer starts by itself."),
            }
        }
    }
    Ok(())
}

/// The name of the app with `id`, or the id if there is none.
async fn app_name(server: &ServerProxy<'_>, id: &str) -> Result<String, Failure> {
    let apps = server.app_list().await?;
    Ok(apps
        .into_iter()
        .find(|app| app.id == id)
        .map_or_else(|| id.to_owned(), |app| app.name))
}

async fn read_status(server: &ServerProxy<'_>) -> Result<output::Status, Failure> {
    let settings = server.settings().await?;
    let on = |key: &str| settings.get(key).is_some_and(|value| value == "on");
    Ok(output::Status {
        version: server.version().await?,
        address: server.address().await?,
        fingerprint: server.fingerprint().await?,
        state: server.state().await?,
        headset: server.headset().await?,
        apps: server.apps().await?,
        last_error: server.last_error().await?,
        pairing: server.pairing().await?,
        pairing_requests: server.pairing_requests().await?,
        paired_devices: server.devices().await?.len(),
        microphone: on("microphone"),
        slimevr_enabled: !settings.contains_key("slimevr") || on("slimevr"),
        slimevr: server.slimevr().await?,
        telemetry: server.telemetry().await?,
        stream_settings: server.stream_settings().await?,
    })
}

/// Prints the status each time a property changes, until the daemon leaves
/// the bus.
async fn watch_status(
    connection: &Connection,
    server: &ServerProxy<'_>,
    json: bool,
) -> Result<(), Failure> {
    let properties = PropertiesProxy::builder(connection)
        .destination(BUS_NAME)
        .path(OBJECT_PATH)
        .build()
        .await?;
    let mut changes = properties.receive_properties_changed().await?;
    let mut owners = server.inner().receive_owner_changed().await?;
    let redraw = !json && std::io::stdout().is_terminal();
    let mut first = true;
    loop {
        let status = read_status(server).await?;
        let mut text = String::new();
        if redraw {
            text.push_str(CLEAR_SCREEN);
        } else if !json && !first {
            text.push('\n');
        }
        text.push_str(&output::status(&status, json));
        print!("{text}");
        let _ = std::io::stdout().flush();
        first = false;
        tokio::select! {
            Some(_) = changes.next() => {}
            Some(owner) = owners.next() => {
                if owner.is_none() {
                    return Err(Failure::Unreachable(NOT_RUNNING.into()));
                }
            }
            else => return Err(Failure::Unreachable(NOT_RUNNING.into())),
        }
    }
}

async fn config(server: &ServerProxy<'_>, action: ConfigCommand) -> Result<(), Failure> {
    match action {
        ConfigCommand::Get { key: None, json } => {
            let settings = server.settings().await?;
            print!(
                "{}",
                if json {
                    output::settings_json(&settings)
                } else {
                    output::settings_text(&settings)
                }
            );
        }
        ConfigCommand::Get {
            key: Some(key),
            json,
        } => {
            let mut settings = server.settings().await?;
            let Some(value) = settings.remove(&key) else {
                let mut keys: Vec<_> = settings.into_keys().collect();
                keys.sort();
                return Err(Failure::Failed(format!(
                    "There is no setting {key:?}. The settings are {}.",
                    keys.join(", ")
                )));
            };
            if json {
                println!("{}", serde_json::Value::String(value));
            } else {
                println!("{value}");
            }
        }
        ConfigCommand::Set { key, value } => server.set_setting(&key, &value).await?,
        ConfigCommand::Reset { key } => server.reset_setting(&key).await?,
    }
    Ok(())
}

/// The paired headset `query` names: by full key, by name, or by a key
/// prefix of at least 8 digits.
fn find_device(devices: &[Device], query: &str) -> Result<Device, Failure> {
    let query = query.trim();
    if let Some(device) = devices
        .iter()
        .find(|device| device.public_key.eq_ignore_ascii_case(query))
    {
        return Ok(device.clone());
    }
    let mut named = devices.iter().filter(|device| device.name == query);
    match (named.next(), named.next()) {
        (Some(device), None) => return Ok(device.clone()),
        (Some(_), Some(_)) => {
            return Err(Failure::Failed(format!(
                "Several paired headsets are named {query:?}. Revoke one by its key, as \
                 kestrel devices lists it."
            )));
        }
        (None, _) => {}
    }
    let prefix = query.to_ascii_lowercase();
    if prefix.len() >= 8 {
        let mut matching = devices
            .iter()
            .filter(|device| device.public_key.starts_with(&prefix));
        if let (Some(device), None) = (matching.next(), matching.next()) {
            return Ok(device.clone());
        }
    }
    Err(Failure::Failed(format!(
        "No paired headset matches {query:?}. Run kestrel devices to list them."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(key_digit: char, name: &str) -> Device {
        Device {
            public_key: key_digit.to_string().repeat(64),
            name: name.into(),
            paired_at: "2026-11-23T10:00:00Z".into(),
        }
    }

    #[test]
    fn devices_are_found_by_key_name_or_prefix() {
        let devices = [device('a', "Steam Frame"), device('b', "Quest")];
        let found = |query: &str| find_device(&devices, query).map(|device| device.name);
        assert_eq!(found(&"B".repeat(64)).unwrap(), "Quest");
        assert_eq!(found("Steam Frame").unwrap(), "Steam Frame");
        assert_eq!(found("aaaaaaaa").unwrap(), "Steam Frame");
        assert!(found("aaaa").is_err());
        assert!(found("Pico").is_err());
        let twins = [device('a', "Frame"), device('b', "Frame")];
        let error = find_device(&twins, "Frame").unwrap_err();
        assert!(error.message().contains("Several"), "{error:?}");
    }
}
