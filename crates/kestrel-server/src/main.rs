//! `kestrel-server`: the KestrelVR daemon. It listens for headsets, keeps
//! `kestrel-session` running for them, and serves pairing, paired devices,
//! settings and session status on the session bus (docs/server.md).

mod advertise;
mod apps;
mod daemon;
mod runtime;
mod service;
mod settings;
mod supervisor;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use clap::Parser;
use futures_util::StreamExt;
use kestrel_dbus::{BUS_NAME, OBJECT_PATH};
use kestrel_transport::{ServerKeys, keys};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use zbus::Connection;
use zbus::fdo::{RequestNameFlags, RequestNameReply};

use crate::advertise::Advertiser;
use crate::apps::{Catalog, Choices};
use crate::daemon::{AppFiles, Command, Daemon};
use crate::runtime::RuntimeSwitch;
use crate::service::ServerInterface;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "KestrelVR daemon: starts kestrel-session for headsets and serves the D-Bus API"
)]
struct Args {
    /// The program to start for each headset. Defaults to kestrel-session
    /// next to this program, else kestrel-session on PATH.
    #[arg(long, env = "KESTREL_SESSION", value_name = "PATH")]
    session: Option<PathBuf>,
    /// UDP port for the mDNS advertisement. Only tests use another port
    /// than 5353, since headsets look on 5353.
    #[arg(
        long,
        env = "KESTREL_MDNS_PORT",
        value_name = "PORT",
        default_value_t = 5353
    )]
    mdns_port: u16,
    /// KestrelVR's OpenXR runtime manifest, which kestrel runtime
    /// make-default selects. Defaults to the dev build's manifest next to
    /// the session program, else an installed one in the XDG data
    /// directories.
    #[arg(long, env = "KESTREL_RUNTIME_MANIFEST", value_name = "PATH")]
    runtime_manifest: Option<PathBuf>,
}

/// How often the daemon reads the active OpenXR runtime again, to notice
/// changes made by other programs.
const RUNTIME_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// How often the daemon looks for apps again, to notice those installed or
/// removed.
const APPS_POLL_INTERVAL: Duration = Duration::from_secs(10);

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    let args = Args::parse();
    let session = args.session.unwrap_or_else(default_session);

    let dir = keys::default_dir()?;
    let keys = ServerKeys::open(&dir)?;
    let settings_path = dir.join("settings.json");
    let settings = settings::load(&settings_path)?;
    let choices_path = dir.join("apps.json");
    let app_files = AppFiles {
        catalog: Arc::new(Mutex::new(Catalog::from_env())),
        choices: Choices::load(&choices_path)?,
        choices_path,
    };
    let (commands, receiver) = mpsc::unbounded_channel();
    let daemon = Arc::new(Daemon::new(
        keys,
        settings_path,
        settings,
        commands.clone(),
        Advertiser::new(args.mdns_port),
        RuntimeSwitch::new(&dir, args.runtime_manifest, &session),
        app_files,
    ));

    let connection = zbus::connection::Builder::session()
        .serve_at(OBJECT_PATH, ServerInterface::new(Arc::clone(&daemon)))
        .build()
        .await
        .context("cannot connect to the session bus")?;
    let already_running =
        || format!("cannot own {BUS_NAME} on the session bus; is kestrel-server already running?");
    let reply = connection
        .request_name_with_flags(BUS_NAME, RequestNameFlags::DO_NOT_QUEUE)
        .await
        .with_context(already_running)?;
    if reply != RequestNameReply::PrimaryOwner {
        bail!(already_running());
    }
    daemon.set_connection(connection.clone());
    // Before the session starts, so a headset that connects at once finds
    // its autostart apps.
    daemon.refresh_apps().await;
    tokio::spawn(close_pairing_of_departed_clients(
        connection.clone(),
        Arc::clone(&daemon),
    ));
    tokio::spawn(follow_openxr_runtime(Arc::clone(&daemon)));
    tokio::spawn(follow_apps(Arc::clone(&daemon)));
    info!("serving {BUS_NAME}; sessions run {}", session.display());

    let mut supervisor = tokio::spawn(supervisor::run(Arc::clone(&daemon), session, receiver));
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
        _ = &mut supervisor => {
            daemon.stop_advertising();
            return Ok(());
        }
    }
    info!("stopping");
    let _ = commands.send(Command::Shutdown);
    supervisor.await?;
    daemon.stop_advertising();
    Ok(())
}

fn default_session() -> PathBuf {
    std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("kestrel-session"))
        .filter(|path| path.exists())
        .unwrap_or_else(|| "kestrel-session".into())
}

async fn follow_openxr_runtime(daemon: Arc<Daemon>) {
    let mut interval = tokio::time::interval(RUNTIME_POLL_INTERVAL);
    loop {
        interval.tick().await;
        daemon.refresh_openxr_runtime().await;
    }
}

async fn follow_apps(daemon: Arc<Daemon>) {
    let mut interval = tokio::time::interval(APPS_POLL_INTERVAL);
    loop {
        interval.tick().await;
        daemon.refresh_apps().await;
    }
}

/// Closes the pairing window when the client that opened it leaves the bus,
/// for example a `kestrel pair` stopped with Ctrl+C, and stops taking requests
/// for a dashboard that closed.
async fn close_pairing_of_departed_clients(connection: Connection, daemon: Arc<Daemon>) {
    let changes = async {
        let bus = zbus::fdo::DBusProxy::new(&connection).await?;
        bus.receive_name_owner_changed().await
    };
    let mut changes = match changes.await {
        Ok(changes) => changes,
        Err(error) => {
            warn!("pairing will not end when its client leaves the bus: {error}");
            return;
        }
    };
    while let Some(change) = changes.next().await {
        let Ok(args) = change.args() else { continue };
        if args.new_owner().is_none() {
            daemon.bus_name_left(args.name()).await;
        }
    }
}
