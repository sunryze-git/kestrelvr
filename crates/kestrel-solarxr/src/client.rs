use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::sys::socket::{MsgFlags, send};

use crate::feeder::{self, Status as FeedStatus};
use crate::frame::{FrameReader, RECEIVE_LIMIT, SERVER21_SEND_LIMIT, write_frame};
use crate::socket::{INPUT_SOCKET, RPC_SOCKET, SocketDirs};
use crate::{Bone, FedDevice, Pose, SteamVrTrackers, Tracker, TrackerRole, v21};

/// How long a blocking read waits before the thread checks whether to stop.
const READ_TIMEOUT: Duration = Duration::from_millis(100);

/// How long a write may block before the connection counts as lost, so a
/// server that stops reading cannot hold up dropping the [`Client`].
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct Config {
    pub dirs: SocketDirs,
    /// How long to wait between attempts to find or reconnect to a server.
    pub retry_interval: Duration,
    /// The shortest time between two pose updates from the server.
    pub update_interval_ms: u16,
    /// How often to ask again for tracker names, body parts and the SteamVR
    /// tracker toggles, which the user can change at any time.
    pub info_interval: Duration,
}

impl Config {
    #[must_use]
    pub fn new(dirs: SocketDirs) -> Self {
        Self {
            dirs,
            retry_interval: Duration::from_secs(2),
            update_interval_ms: 1,
            info_interval: Duration::from_secs(1),
        }
    }
}

/// The client's connection to SlimeVR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No directory has a `SlimeVRRpc` socket that accepts a connection.
    NoServer,
    /// A server listens on `SlimeVRRpc` but has no `SlimeVRInput`, which
    /// means the rewrite, whose schema the client does not speak yet.
    UnsupportedServer { socket: PathBuf },
    /// Connected to server 21.
    Connected { socket: PathBuf },
}

/// The client's state at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub status: Status,
    /// The trackers of the current connection, ordered by id.
    pub trackers: Vec<Tracker>,
    pub bones: Vec<Bone>,
    /// `None` until the server has sent its settings.
    pub steam_vr_trackers: Option<SteamVrTrackers>,
    /// When the last pose update arrived.
    pub updated_at: Option<Instant>,
}

#[derive(Debug)]
struct State {
    status: Status,
    trackers: BTreeMap<u8, Tracker>,
    bones: Vec<Bone>,
    steam_vr_trackers: Option<SteamVrTrackers>,
    updated_at: Option<Instant>,
    /// The latest pose of each fed device, `None` while it is not tracked,
    /// with a count that goes up on each [`Client::feed`].
    fed: [(Option<Pose>, u64); 3],
}

impl State {
    fn disconnect(&mut self, status: Status) {
        self.status = status;
        self.trackers.clear();
        self.bones.clear();
        self.steam_vr_trackers = None;
        self.updated_at = None;
    }

    fn apply(&mut self, bundle: v21::Bundle, now: Instant) {
        if let Some(toggles) = bundle.settings {
            self.steam_vr_trackers = Some(toggles);
        }
        for update in bundle.updates {
            for tracker in update.trackers {
                let entry = self.trackers.entry(tracker.id).or_insert_with(|| Tracker {
                    id: tracker.id,
                    body_part: None,
                    name: String::new(),
                    orientation: None,
                    position: None,
                    angular_velocity: None,
                });
                if let Some(info) = tracker.info {
                    entry.body_part = info.body_part;
                    entry.name = info.name;
                }
                if tracker.rotation.is_some() {
                    entry.orientation = tracker.rotation;
                    entry.position = tracker.position;
                    entry.angular_velocity = tracker.angular_velocity;
                    self.updated_at = Some(now);
                }
            }
            if !update.bones.is_empty() {
                self.bones = update.bones;
                self.updated_at = Some(now);
            }
        }
    }
}

/// A SolarXR client on its own thread. Dropping it stops the thread.
#[derive(Debug)]
pub struct Client {
    state: Arc<Mutex<State>>,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Client {
    /// Starts the client thread.
    ///
    /// # Errors
    ///
    /// Fails if the thread cannot be spawned.
    pub fn start(config: Config) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(State {
            status: Status::NoServer,
            trackers: BTreeMap::new(),
            bones: Vec::new(),
            steam_vr_trackers: None,
            updated_at: None,
            fed: [(None, 0); 3],
        }));
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new().name("solarxr".into()).spawn({
            let state = Arc::clone(&state);
            move || run(&config, &state, &stopped)
        })?;
        Ok(Self {
            state,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let state = lock(&self.state);
        Snapshot {
            status: state.status.clone(),
            trackers: state.trackers.values().cloned().collect(),
            bones: state.bones.clone(),
            steam_vr_trackers: state.steam_vr_trackers,
            updated_at: state.updated_at,
        }
    }

    /// The latest pose of the computed tracker that has `role`, while the
    /// client is connected and the user has turned on the role's SteamVR
    /// tracker toggle. Of two trackers with the role, the one with the lower
    /// id and a pose counts. Cheap enough to call for every frame.
    #[must_use]
    pub fn pose(&self, role: TrackerRole) -> Option<Pose> {
        let state = lock(&self.state);
        if !matches!(state.status, Status::Connected { .. })
            || !state
                .steam_vr_trackers
                .is_some_and(|toggles| toggles.enabled(role))
        {
            return None;
        }
        state
            .trackers
            .values()
            .filter(|tracker| tracker.body_part.and_then(TrackerRole::of) == Some(role))
            .find_map(|tracker| {
                Some(Pose {
                    orientation: tracker.orientation?,
                    position: tracker.position?,
                })
            })
    }

    /// Gives the client the latest pose of `device`, or `None` while it is
    /// not tracked. The client sends SlimeVR each new pose once.
    pub fn feed(&self, device: FedDevice, pose: Option<Pose>) {
        let fed = &mut lock(&self.state).fed[device as usize];
        *fed = (pose, fed.1 + 1);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the SolarXR client thread panicked");
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the [`Client`] was dropped.
fn should_stop(stopped: &Receiver<()>) -> bool {
    matches!(stopped.try_recv(), Err(TryRecvError::Disconnected))
}

fn run(config: &Config, state: &Mutex<State>, stopped: &Receiver<()>) {
    loop {
        let status = match find_server(&config.dirs) {
            Found::Server21 { socket, rpc, input } => {
                tracing::info!(socket = %socket.display(), "connected to SlimeVR server 21");
                lock(state).status = Status::Connected {
                    socket: socket.clone(),
                };
                match serve21(config, state, stopped, &rpc, input) {
                    Ok(()) => return,
                    Err(error) => tracing::warn!(%error, "lost the SlimeVR server"),
                }
                Status::NoServer
            }
            Found::Unsupported { socket } => Status::UnsupportedServer { socket },
            Found::Nothing => Status::NoServer,
        };
        {
            let mut state = lock(state);
            if state.status != status
                && let Status::UnsupportedServer { socket } = &status
            {
                tracing::warn!(
                    socket = %socket.display(),
                    "SlimeVR server has no {INPUT_SOCKET} socket; only server 21 is supported"
                );
            }
            state.disconnect(status);
        }
        match stopped.recv_timeout(config.retry_interval) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

enum Found {
    Server21 {
        socket: PathBuf,
        rpc: UnixStream,
        input: UnixStream,
    },
    Unsupported {
        socket: PathBuf,
    },
    Nothing,
}

/// Finds the first directory with a `SlimeVRRpc` that accepts a connection,
/// and tells server 21 from the rewrite by its `SlimeVRInput`. Server 21
/// leaves its socket files behind when it crashes, so only a connection
/// counts.
fn find_server(dirs: &SocketDirs) -> Found {
    for dir in dirs.candidates() {
        let socket = dir.join(RPC_SOCKET);
        let Ok(rpc) = UnixStream::connect(&socket) else {
            continue;
        };
        return match UnixStream::connect(dir.join(INPUT_SOCKET)) {
            Ok(input) => Found::Server21 { socket, rpc, input },
            Err(_) => Found::Unsupported { socket },
        };
    }
    Found::Nothing
}

/// Writes to a socket without raising `SIGPIPE` when the peer has gone, since
/// the session's C++ `main` keeps the default action, which ends the process.
struct NoSignal<'a>(&'a UnixStream);

impl Write for NoSignal<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        send(self.0.as_raw_fd(), buf, MsgFlags::MSG_NOSIGNAL).map_err(io::Error::from)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serves one server 21 connection until it fails, or until the client is
/// dropped, which returns `Ok`.
fn serve21(
    config: &Config,
    state: &Mutex<State>,
    stopped: &Receiver<()>,
    rpc: &UnixStream,
    input: UnixStream,
) -> io::Result<()> {
    rpc.set_read_timeout(Some(READ_TIMEOUT))?;
    rpc.set_write_timeout(Some(WRITE_TIMEOUT))?;
    input.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let send21 = |message: &[u8]| write_frame(&mut NoSignal(rpc), message, SERVER21_SEND_LIMIT);
    send21(&v21::start_data_feed(config.update_interval_ms))?;
    send21(&v21::poll_info_and_settings())?;
    let mut polled_at = Instant::now();
    let mut feeder = Feeder::new(input)?;
    let mut frames = FrameReader::new(rpc, RECEIVE_LIMIT);
    loop {
        if should_stop(stopped) {
            return Ok(());
        }
        match frames.read_frame() {
            Ok(Some(frame)) => match v21::decode(frame) {
                Ok(bundle) => lock(state).apply(bundle, Instant::now()),
                Err(error) => tracing::debug!(%error, "skipped a malformed SolarXR bundle"),
            },
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SlimeVR closed the connection",
                ));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
        if polled_at.elapsed() >= config.info_interval {
            send21(&v21::poll_info_and_settings())?;
            polled_at = Instant::now();
        }
        let fed = lock(state).fed;
        feeder.send(fed)?;
    }
}

/// Sends the fed devices' poses to server 21 on `SlimeVRInput`.
struct Feeder {
    input: UnixStream,
    /// The count of each device's last pose sent, and the status sent last.
    sent: [(u64, Option<FeedStatus>); 3],
    /// Reads and drops whatever the server sends on `SlimeVRInput`, so its
    /// writes never block, until the socket closes.
    drain: Option<JoinHandle<()>>,
}

impl Feeder {
    fn new(input: UnixStream) -> io::Result<Self> {
        let mut drain_side = input.try_clone()?;
        let drain = thread::Builder::new()
            .name("solarxr-input".into())
            .spawn(move || {
                let mut buf = [0; 1024];
                while drain_side.read(&mut buf).is_ok_and(|read| read > 0) {}
            })?;
        let feeder = Self {
            input,
            sent: [(0, None); 3],
            drain: Some(drain),
        };
        for device in FedDevice::ALL {
            feeder.write(&feeder::tracker_added(device))?;
        }
        Ok(feeder)
    }

    fn write(&self, message: &[u8]) -> io::Result<()> {
        write_frame(&mut NoSignal(&self.input), message, SERVER21_SEND_LIMIT)
    }

    fn send(&mut self, fed: [(Option<Pose>, u64); 3]) -> io::Result<()> {
        for (device, (pose, count)) in FedDevice::ALL.into_iter().zip(fed) {
            let (sent_count, sent_status) = self.sent[device as usize];
            if sent_count == count {
                continue;
            }
            let status = match pose {
                Some(pose) => {
                    self.write(&feeder::position(device, pose))?;
                    FeedStatus::Ok
                }
                None => FeedStatus::Disconnected,
            };
            if sent_status != Some(status) {
                self.write(&feeder::tracker_status(device, status))?;
            }
            self.sent[device as usize] = (count, Some(status));
        }
        Ok(())
    }
}

impl Drop for Feeder {
    fn drop(&mut self) {
        let _ = self.input.shutdown(std::net::Shutdown::Both);
        if let Some(drain) = self.drain.take() {
            let _ = drain.join();
        }
    }
}

#[cfg(test)]
mod tests;
