//! Binds the listener, starts the session program when a headset connects,
//! and relays between the session and the daemon's state until it exits.

use std::io::{self, ErrorKind};
use std::net::TcpListener;
use std::os::fd::{AsFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use command_fds::{CommandFdExt, FdMapping};
use kestrel_session_link::{FromSession, LINK_FD_VAR, LISTEN_FD_VAR, decode, encode};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command as Process};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{debug, info, warn};

use crate::daemon::{Command, Daemon};

/// Descriptor numbers in the session process.
const LISTEN_FD: RawFd = 3;
const LINK_FD: RawFd = 4;

/// Wait after a failed bind, or after a session that failed to start,
/// before trying again.
const RETRY: Duration = Duration::from_secs(5);

/// How long a session may take to stop after SIGTERM before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one poll of the listener lasts.
const POLL: u16 = 500;

/// How a session run ended for the supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Normally,
    /// It failed soon after it started; wait before the next one.
    Failed,
    /// The listen address changed while it ran.
    Rebind,
    Shutdown,
}

/// Runs until [`Command::Shutdown`] or until the command channel closes.
pub async fn run(
    daemon: Arc<Daemon>,
    session: PathBuf,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    let mut listener = None;
    loop {
        let Some(bound) = &listener else {
            listener = bind(&daemon).await;
            if listener.is_none() && pause(&mut commands).await == Ended::Shutdown {
                return;
            }
            continue;
        };
        let bound = Arc::clone(bound);
        let ended = tokio::select! {
            () = connection_pending(&bound) => {
                run_session(&daemon, &session, &bound, &mut commands).await
            }
            command = commands.recv() => match command {
                Some(Command::Rebind) => Ended::Rebind,
                Some(Command::StopSession) => Ended::Normally,
                Some(Command::Shutdown) | None => Ended::Shutdown,
            },
        };
        let ended = if ended == Ended::Failed {
            pause(&mut commands).await
        } else {
            ended
        };
        match ended {
            Ended::Shutdown => return,
            Ended::Rebind => listener = None,
            Ended::Normally | Ended::Failed => {}
        }
    }
}

/// Waits [`RETRY`], or less for a command that cannot wait.
async fn pause(commands: &mut mpsc::UnboundedReceiver<Command>) -> Ended {
    let deadline = Instant::now() + RETRY;
    loop {
        tokio::select! {
            () = sleep_until(deadline) => return Ended::Normally,
            command = commands.recv() => match command {
                Some(Command::Rebind) => return Ended::Rebind,
                Some(Command::StopSession) => {}
                Some(Command::Shutdown) | None => return Ended::Shutdown,
            },
        }
    }
}

async fn bind(daemon: &Daemon) -> Option<Arc<TcpListener>> {
    let address = daemon.settings().listen();
    match TcpListener::bind(address) {
        Ok(listener) => {
            let bound = listener.local_addr().unwrap_or(address);
            info!("listening for headsets on {bound}");
            daemon.listening(Ok(bound)).await;
            Some(Arc::new(listener))
        }
        Err(error) => {
            daemon
                .listening(Err(format!("cannot listen on {address}: {error}")))
                .await;
            None
        }
    }
}

/// Returns once a headset's connection waits on `listener`. The listener
/// stays blocking, since the session accepts on the same socket.
async fn connection_pending(listener: &Arc<TcpListener>) {
    loop {
        let listener = Arc::clone(listener);
        let ready = tokio::task::spawn_blocking(move || {
            let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
            poll(&mut fds, PollTimeout::from(POLL)).map(|ready| ready > 0)
        })
        .await;
        match ready {
            Ok(Ok(true)) => return,
            Ok(Ok(false) | Err(Errno::EINTR)) => {}
            Ok(Err(error)) => {
                warn!("cannot poll the listener: {error}");
                sleep(RETRY).await;
            }
            Err(error) => {
                warn!("cannot poll the listener: {error}");
                sleep(RETRY).await;
            }
        }
    }
}

async fn run_session(
    daemon: &Arc<Daemon>,
    session: &Path,
    listener: &TcpListener,
    commands: &mut mpsc::UnboundedReceiver<Command>,
) -> Ended {
    let started = Instant::now();
    let (mut child, session_link) = match spawn(daemon, session, listener) {
        Ok(spawned) => spawned,
        Err(error) => {
            turn_away(listener);
            let error = format!("cannot start {}: {error}", session.display());
            daemon.session_ended(Some(error)).await;
            return Ended::Failed;
        }
    };
    info!(
        "a headset is connecting; started {} (pid {})",
        session.display(),
        child.id().unwrap_or_default()
    );
    let (reader, mut writer) = session_link.into_split();
    let (to_session, mut outgoing) = mpsc::unbounded_channel();
    daemon.session_started(to_session).await;
    let mut lines = BufReader::new(reader).lines();
    let mut link_open = true;
    let mut kill_at = None;
    let mut stopping = false;
    let mut ended = Ended::Normally;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status,
            line = lines.next_line(), if link_open => match line {
                Ok(Some(line)) => match decode::<FromSession>(&line) {
                    Ok(message) => daemon.session_message(message).await,
                    Err(error) => warn!("unreadable message from the session: {error}"),
                },
                Ok(None) | Err(_) => link_open = false,
            },
            Some(message) = outgoing.recv() => {
                if let Err(error) = writer.write_all(&encode(&message)).await {
                    debug!("cannot write to the session: {error}");
                }
            }
            command = commands.recv() => match command {
                Some(Command::Rebind) => {
                    if ended == Ended::Normally {
                        ended = Ended::Rebind;
                    }
                }
                Some(Command::StopSession) => stopping |= terminate(&child, &mut kill_at),
                Some(Command::Shutdown) | None => {
                    ended = Ended::Shutdown;
                    stopping |= terminate(&child, &mut kill_at);
                }
            },
            () = sleep_until(kill_at.unwrap_or_else(Instant::now)), if kill_at.is_some() => {
                warn!("the session did not stop within {} s; killing it", STOP_TIMEOUT.as_secs());
                kill_at = None;
                let _ = child.start_kill();
            }
        }
    };
    let error = exit_error(session, status, stopping);
    let failed_early = error.is_some() && started.elapsed() < RETRY;
    if error.is_none() {
        info!("the session ended");
    }
    daemon.session_ended(error).await;
    if failed_early && ended == Ended::Normally {
        Ended::Failed
    } else {
        ended
    }
}

/// Starts `session` with the listener and one end of a new socket pair, and
/// the settings in its environment. Returns the process and the other end.
fn spawn(
    daemon: &Daemon,
    session: &Path,
    listener: &TcpListener,
) -> io::Result<(Child, tokio::net::UnixStream)> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    let settings = daemon.settings();
    let mut process = Process::new(session);
    process
        .env(LISTEN_FD_VAR, LISTEN_FD.to_string())
        .env(LINK_FD_VAR, LINK_FD.to_string())
        .env("KESTREL_NAME", settings.name())
        .env("KESTREL_UDP_PORT", settings.udp_port().to_string())
        .env(
            "KESTREL_MICROPHONE",
            crate::settings::on_off(settings.microphone()),
        )
        .env_remove("KESTREL_LISTEN")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    match settings.advertised_udp_port() {
        Some(port) => process.env("KESTREL_ADVERTISE_UDP_PORT", port.to_string()),
        None => process.env_remove("KESTREL_ADVERTISE_UDP_PORT"),
    };
    match settings.bitrate() {
        Some(mbps) => process.env("KESTREL_BITRATE", mbps.to_string()),
        None => process.env_remove("KESTREL_BITRATE"),
    };
    process.env("KESTREL_FOVEATION", settings.foveation().name());
    process.env(
        "KESTREL_TEN_BIT",
        crate::settings::on_off(settings.ten_bit()),
    );
    process
        .fd_mappings(vec![
            FdMapping {
                parent_fd: OwnedFd::from(listener.try_clone()?),
                child_fd: LISTEN_FD,
            },
            FdMapping {
                parent_fd: OwnedFd::from(theirs),
                child_fd: LINK_FD,
            },
        ])
        .map_err(|_| io::Error::other("two descriptors map to the same number"))?;
    let child = process.spawn()?;
    ours.set_nonblocking(true)?;
    Ok((child, tokio::net::UnixStream::from_std(ours)?))
}

/// Closes the connections waiting on `listener`, so headsets learn at once
/// that no session will answer.
fn turn_away(listener: &TcpListener) {
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    loop {
        match listener.accept() {
            Ok((_, peer)) => debug!("turned away {peer}: no session could start"),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = listener.set_nonblocking(false);
}

/// Sends SIGTERM and gives the session [`STOP_TIMEOUT`] to exit. Returns
/// whether the signal was sent.
fn terminate(child: &Child, kill_at: &mut Option<Instant>) -> bool {
    if kill_at.is_some() {
        return true;
    }
    let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) else {
        return false;
    };
    info!("stopping the session");
    if let Err(error) = kill(Pid::from_raw(pid), Signal::SIGTERM) {
        debug!("cannot signal the session: {error}");
        return false;
    }
    *kill_at = Some(Instant::now() + STOP_TIMEOUT);
    true
}

/// Why the session ended, or `None` if it ended normally or from the
/// SIGTERM the daemon sent (`stopped`).
fn exit_error(session: &Path, status: io::Result<ExitStatus>, stopped: bool) -> Option<String> {
    let name = session.file_name().map_or_else(
        || session.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    match status {
        Ok(status) if status.success() => None,
        Ok(status) if stopped && status.signal() == Some(Signal::SIGTERM as i32) => None,
        Ok(status) => Some(match (status.code(), status.signal()) {
            (Some(code), _) => format!("{name} exited with status {code}"),
            (None, Some(signal)) => format!("{name} was ended by signal {signal}"),
            (None, None) => format!("{name} ended: {status}"),
        }),
        Err(error) => Some(format!("cannot wait for {name}: {error}")),
    }
}
