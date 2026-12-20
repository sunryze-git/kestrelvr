use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::sys::socket::{MsgFlags, send};

use crate::feeder::{self, Status as FeedStatus};
use crate::frame::{
    FrameReader, RECEIVE_LIMIT, REWRITE_SEND_LIMIT, SERVER21_SEND_LIMIT, write_frame,
};
use crate::rewrite::{self, DriverSetting, Handshake, Message, TrackerStatus};
use crate::socket::{INPUT_SOCKET, RPC_SOCKET, SocketDirs};
use crate::{
    BodyPart, Bone, FedDevice, Pose, Skeleton, SteamVrTrackers, Tracker, TrackerRole, v21,
};

/// How long a blocking read waits before the thread checks whether to stop.
const READ_TIMEOUT: Duration = Duration::from_millis(100);

/// How long a write may block before the connection counts as lost, so a
/// server that stops reading cannot hold up dropping the [`Client`].
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct Config {
    pub dirs: SocketDirs,
    /// How long to wait between attempts to find or reconnect to a server,
    /// and between handshakes while another driver has the client's name.
    pub retry_interval: Duration,
    /// The shortest time between two pose updates from server 21.
    pub update_interval_ms: u16,
    /// How often to ask server 21 again for tracker names, body parts and the
    /// SteamVR tracker toggles, which the user can change at any time.
    pub info_interval: Duration,
    /// How long a server without `SlimeVRInput` has to offer a handshake
    /// before the client asks for its driver setting. The rewrite offers one
    /// within milliseconds of connecting while the setting is on.
    pub handshake_wait: Duration,
    /// How long the client then waits for the answer, and after an answer
    /// that the setting is on for the offer, before it counts the server as
    /// one it cannot read.
    pub reply_wait: Duration,
}

impl Config {
    #[must_use]
    pub fn new(dirs: SocketDirs) -> Self {
        Self {
            dirs,
            retry_interval: Duration::from_secs(2),
            update_interval_ms: 1,
            info_interval: Duration::from_secs(1),
            handshake_wait: Duration::from_secs(1),
            reply_wait: Duration::from_secs(2),
        }
    }
}

/// The client's connection to SlimeVR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No directory has a `SlimeVRRpc` socket that accepts a connection.
    NoServer,
    /// A server listens on `SlimeVRRpc` without `SlimeVRInput`, but sends
    /// nothing the client can read as the rewrite.
    UnsupportedServer {
        socket: PathBuf,
    },
    /// The rewrite listens, with its driver setting off.
    DriverOff {
        socket: PathBuf,
    },
    /// The rewrite listens, but another driver named `KestrelVR` is
    /// connected to it, such as a second session's client.
    DriverTaken {
        socket: PathBuf,
    },
    Connected {
        socket: PathBuf,
        server: Server,
    },
}

/// Which SlimeVR server the client is connected to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    /// Server 21, which the client reads a data feed from and feeds on
    /// `SlimeVRInput`.
    V21,
    /// The server rewrite, which takes the client as a driver.
    Rewrite,
}

/// What the server has sent on the current connection, from which
/// [`Client::pose`] gives each role's pose.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Tracking {
    /// Not connected.
    #[default]
    None,
    Server21 {
        /// The computed trackers, by id.
        trackers: BTreeMap<u8, Tracker>,
        bones: Vec<Bone>,
        /// `None` until the server has sent its settings.
        steam_vr_trackers: Option<SteamVrTrackers>,
    },
    Rewrite {
        skeleton: Box<Skeleton>,
        /// The bones the user's bone routing sends to the driver output,
        /// `None` until the server has said.
        routed: Option<BTreeSet<BodyPart>>,
    },
}

impl Tracking {
    /// The pose available for a routed role in this snapshot.
    #[must_use]
    pub fn pose(&self, role: TrackerRole) -> Option<Pose> {
        match self {
            Tracking::None => None,
            Tracking::Server21 {
                trackers,
                steam_vr_trackers,
                ..
            } => {
                if !steam_vr_trackers.is_some_and(|toggles| toggles.enabled(role)) {
                    return None;
                }
                trackers
                    .values()
                    .filter(|tracker| tracker.body_part.and_then(TrackerRole::of) == Some(role))
                    .find_map(|tracker| {
                        Some(Pose {
                            orientation: tracker.orientation?,
                            position: tracker.position?,
                        })
                    })
            }
            Tracking::Rewrite { skeleton, routed } => routed
                .as_ref()
                .is_some_and(|routed| routed.contains(&role.bone()))
                .then(|| skeleton.get(role.bone()))
                .flatten(),
        }
    }

    /// Roles SlimeVR exposes to apps, independent of whether a pose is valid yet.
    /// None means that the server has not supplied its routing information.
    #[must_use]
    pub fn roles(&self) -> Option<Vec<TrackerRole>> {
        let roles = TrackerRole::ALL.into_iter();
        match self {
            Self::Server21 {
                trackers,
                steam_vr_trackers: Some(toggles),
                ..
            } => Some(
                roles
                    .filter(|&role| {
                        toggles.enabled(role)
                            && trackers.values().any(|tracker| {
                                tracker.body_part.and_then(TrackerRole::of) == Some(role)
                            })
                    })
                    .collect(),
            ),
            Self::Rewrite {
                routed: Some(routed),
                ..
            } => Some(roles.filter(|role| routed.contains(&role.bone())).collect()),
            _ => None,
        }
    }
}

/// The client's state at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub status: Status,
    pub tracking: Tracking,
    /// When the last pose update arrived.
    pub updated_at: Option<Instant>,
}

#[derive(Debug)]
struct State {
    initial_roles: Option<Sender<Vec<TrackerRole>>>,
    status: Status,
    tracking: Tracking,
    updated_at: Option<Instant>,
    /// The latest pose of each fed device, `None` while it is not tracked,
    /// with a count that goes up on each [`Client::feed`].
    fed: [(Option<Pose>, u64); 3],
}

impl State {
    fn publish_initial_roles(&mut self) {
        if self.initial_roles.is_none() {
            return;
        }
        let roles = if matches!(self.status, Status::Connected { .. }) {
            let Some(roles) = self.tracking.roles() else {
                return;
            };
            // Server 21 can split computed tracker metadata across updates.
            if let Tracking::Server21 {
                steam_vr_trackers: Some(toggles),
                ..
            } = &self.tracking
                && TrackerRole::ALL
                    .iter()
                    .any(|&role| toggles.enabled(role) && !roles.contains(&role))
            {
                return;
            }
            roles
        } else {
            Vec::new()
        };
        if let Some(sender) = self.initial_roles.take() {
            let _ = sender.send(roles);
        }
    }

    fn disconnect(&mut self, status: Status) {
        self.status = status;
        self.tracking = Tracking::None;
        self.updated_at = None;
        self.publish_initial_roles();
    }

    fn apply(&mut self, bundle: v21::Bundle, now: Instant) {
        let Tracking::Server21 {
            trackers,
            bones,
            steam_vr_trackers,
        } = &mut self.tracking
        else {
            return;
        };
        let mut discovery_changed = bundle.settings.is_some();
        if let Some(toggles) = bundle.settings {
            *steam_vr_trackers = Some(toggles);
        }
        for update in bundle.updates {
            for tracker in update.trackers {
                let entry = trackers.entry(tracker.id).or_insert_with(|| Tracker {
                    id: tracker.id,
                    body_part: None,
                    name: String::new(),
                    orientation: None,
                    position: None,
                    angular_velocity: None,
                });
                if let Some(info) = tracker.info {
                    discovery_changed = true;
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
                *bones = update.bones;
                self.updated_at = Some(now);
            }
        }
        if discovery_changed {
            self.publish_initial_roles();
        }
    }

    /// The rewrite's skeleton and routing, empty unless the client is
    /// connected to the rewrite.
    fn rewrite(&mut self) -> Option<(&mut Box<Skeleton>, &mut Option<BTreeSet<BodyPart>>)> {
        match &mut self.tracking {
            Tracking::Rewrite { skeleton, routed } => Some((skeleton, routed)),
            _ => None,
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
        Self::spawn(config, None)
    }

    /// Wait for the first socket search and, if connected, the initial role list.
    /// A silent server cannot hold up device creation beyond `timeout`.
    /// The same client keeps running after a timeout or an empty search.
    ///
    /// # Errors
    ///
    /// Fails if the client thread cannot start.
    pub fn start_with_roles(
        config: Config,
        timeout: Duration,
    ) -> io::Result<(Self, Vec<TrackerRole>)> {
        let (sender, receiver) = mpsc::channel();
        let client = Self::spawn(config, Some(sender))?;
        let roles = receiver.recv_timeout(timeout).unwrap_or_else(|_| {
            // A toggle alone is insufficient. Keep only confirmed roles at the deadline.
            let mut state = lock(&client.state);
            state.initial_roles = None;
            if matches!(state.status, Status::Connected { .. }) {
                state.tracking.roles().unwrap_or_default()
            } else {
                Vec::new()
            }
        });
        Ok((client, roles))
    }

    fn spawn(config: Config, initial_roles: Option<Sender<Vec<TrackerRole>>>) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(State {
            initial_roles,
            status: Status::NoServer,
            tracking: Tracking::None,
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
            tracking: state.tracking.clone(),
            updated_at: state.updated_at,
        }
    }

    /// The latest pose for `role` while the client is connected and the user
    /// gives apps the role's tracker. Cheap enough to call for every frame.
    ///
    /// From server 21 it is the computed tracker with the role's body part,
    /// while the role's SteamVR tracker toggle is on. Of two such trackers,
    /// the one with the lower id and a pose counts. From the rewrite it is
    /// the role's [bone](TrackerRole::bone), while bone routing sends that
    /// bone to the driver output.
    #[must_use]
    pub fn pose(&self, role: TrackerRole) -> Option<Pose> {
        let state = lock(&self.state);
        if !matches!(state.status, Status::Connected { .. }) {
            return None;
        }
        state.tracking.pose(role)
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

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "SlimeVR closed the connection",
    )
}

fn run(config: &Config, state: &Mutex<State>, stopped: &Receiver<()>) {
    loop {
        let status = match find_server(&config.dirs) {
            Found::Server21 { socket, rpc, input } => {
                tracing::info!(socket = %socket.display(), "connected to SlimeVR server 21");
                {
                    let mut state = lock(state);
                    state.status = Status::Connected {
                        socket: socket.clone(),
                        server: Server::V21,
                    };
                    state.tracking = Tracking::Server21 {
                        trackers: BTreeMap::new(),
                        bones: Vec::new(),
                        steam_vr_trackers: None,
                    };
                }
                match serve21(config, state, stopped, &rpc, input) {
                    Ok(()) => return,
                    Err(error) => tracing::warn!(%error, "lost the SlimeVR server"),
                }
                Status::NoServer
            }
            Found::Rewrite { socket, rpc } => {
                lock(state).tracking = Tracking::Rewrite {
                    skeleton: Box::default(),
                    routed: None,
                };
                match serve_rewrite(config, state, stopped, &socket, &rpc) {
                    Ok(Ended::Stopped) => return,
                    Ok(Ended::Unsupported) => Status::UnsupportedServer { socket },
                    Err(error) => {
                        tracing::warn!(%error, "lost the SlimeVR server");
                        Status::NoServer
                    }
                }
            }
            Found::Nothing => Status::NoServer,
        };
        {
            let mut state = lock(state);
            if state.status != status
                && let Status::UnsupportedServer { socket } = &status
            {
                tracing::warn!(
                    socket = %socket.display(),
                    "the SlimeVR server speaks a protocol KestrelVR does not support"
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
    /// A server with `SlimeVRRpc` alone, which the client takes for the
    /// rewrite.
    Rewrite {
        socket: PathBuf,
        rpc: UnixStream,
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
            Err(_) => Found::Rewrite { socket, rpc },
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
            Ok(None) => return Err(closed()),
            Err(error) if is_timeout(&error) => {}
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

/// How serving a rewrite connection ended without an error.
enum Ended {
    /// The client was dropped.
    Stopped,
    /// The server said nothing the client can read as the rewrite.
    Unsupported,
}

/// Serves one rewrite connection until it fails, until the server turns out
/// to be one the client cannot read, or until the client is dropped.
fn serve_rewrite(
    config: &Config,
    state: &Mutex<State>,
    stopped: &Receiver<()>,
    socket: &Path,
    rpc: &UnixStream,
) -> io::Result<Ended> {
    rpc.set_read_timeout(Some(READ_TIMEOUT))?;
    rpc.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut driver = Driver {
        socket: socket.to_owned(),
        rpc,
        retry_interval: config.retry_interval,
        next_tx_id: 1,
        handshake_retry_at: None,
        adding: [None; 3],
        tracker_ids: [None; 3],
        sent: [(None, None); 3],
    };
    let mut frames = FrameReader::new(rpc, RECEIVE_LIMIT);
    let tx_id = driver.tx_id();
    let setting = rewrite::await_driver_setting(
        &mut frames,
        |message| driver.send(message),
        tx_id,
        (config.handshake_wait, config.reply_wait),
        || should_stop(stopped),
    )?;
    match setting {
        None => return Ok(Ended::Stopped),
        Some(DriverSetting::Unknown) => return Ok(Ended::Unsupported),
        Some(DriverSetting::Off) => driver.lose_handshake(
            state,
            Status::DriverOff {
                socket: socket.to_owned(),
            },
        ),
        Some(DriverSetting::On) => driver.offer_handshake()?,
    }
    loop {
        if should_stop(stopped) {
            return Ok(Ended::Stopped);
        }
        match frames.read_frame() {
            Ok(Some(frame)) => match rewrite::decode(frame) {
                Ok(messages) => {
                    for message in messages {
                        driver.receive(state, message)?;
                    }
                }
                Err(error) => tracing::debug!(%error, "skipped a malformed SolarXR bundle"),
            },
            Ok(None) => return Err(closed()),
            Err(error) if is_timeout(&error) => {}
            Err(error) => return Err(error),
        }
        if driver
            .handshake_retry_at
            .is_some_and(|retry_at| Instant::now() >= retry_at)
        {
            driver.handshake_retry_at = None;
            let tx_id = driver.tx_id();
            driver.send(&rewrite::handshake_request(tx_id))?;
        }
        let fed = lock(state).fed;
        driver.feed(fed)?;
    }
}

/// The client's side of the rewrite's driver protocol on one connection.
struct Driver<'a> {
    socket: PathBuf,
    rpc: &'a UnixStream,
    retry_interval: Duration,
    next_tx_id: u32,
    /// When to shake hands again, set while another driver has the client's
    /// name. The rewrite sends nothing more after rejecting a duplicate.
    handshake_retry_at: Option<Instant>,
    /// The `tx_id` of each device's `AddTrackerRequest` until its answer.
    adding: [Option<u32>; 3],
    /// Each device's tracker id in the rewrite. The client sends nothing for
    /// a device until it has one.
    tracker_ids: [Option<u16>; 3],
    /// The count of each device's last pose sent, and the status sent last,
    /// `None` for a tracker whose state the rewrite has yet to hear.
    sent: [(Option<u64>, Option<TrackerStatus>); 3],
}

impl Driver<'_> {
    fn tx_id(&mut self) -> u32 {
        let tx_id = self.next_tx_id;
        self.next_tx_id = self.next_tx_id.wrapping_add(1).max(1);
        tx_id
    }

    fn send(&self, message: &[u8]) -> io::Result<()> {
        write_frame(&mut NoSignal(self.rpc), message, REWRITE_SEND_LIMIT)
    }

    /// Answers `HandshakeAvailable`, and asks for the bone routing, which
    /// the rewrite sends unasked only when it changes.
    fn offer_handshake(&mut self) -> io::Result<()> {
        self.handshake_retry_at = None;
        let tx_id = self.tx_id();
        self.send(&rewrite::handshake_request(tx_id))?;
        let tx_id = self.tx_id();
        self.send(&rewrite::bone_routing_settings_request(tx_id))
    }

    /// Forgets the trackers and the skeleton of a handshake the rewrite no
    /// longer accepts. The rewrite marks the trackers `DISCONNECTED` itself.
    fn lose_handshake(&mut self, state: &Mutex<State>, status: Status) {
        self.adding = [None; 3];
        self.tracker_ids = [None; 3];
        let mut state = lock(state);
        if let Some((skeleton, _)) = state.rewrite() {
            **skeleton = Skeleton::default();
        }
        if state.status != status {
            match &status {
                Status::DriverOff { .. } => tracing::warn!(
                    socket = %self.socket.display(),
                    "the SlimeVR server's driver setting is off"
                ),
                Status::DriverTaken { .. } => tracing::warn!(
                    socket = %self.socket.display(),
                    "another driver named {} is connected to SlimeVR; trying again every {:?}",
                    rewrite::DRIVER_NAME,
                    self.retry_interval
                ),
                _ => {}
            }
            state.status = status;
        }
        state.publish_initial_roles();
    }

    fn receive(&mut self, state: &Mutex<State>, message: Message) -> io::Result<()> {
        match message {
            Message::HandshakeAvailable => self.offer_handshake()?,
            Message::HandshakeResponse(Handshake::Accepted) => {
                tracing::info!(
                    socket = %self.socket.display(),
                    "connected to the SlimeVR server rewrite as driver {}",
                    rewrite::DRIVER_NAME
                );
                {
                    let mut state = lock(state);
                    state.status = Status::Connected {
                        socket: self.socket.clone(),
                        server: Server::Rewrite,
                    };
                    state.publish_initial_roles();
                }
                self.tracker_ids = [None; 3];
                for device in FedDevice::ALL {
                    let tx_id = self.tx_id();
                    self.adding[device as usize] = Some(tx_id);
                    self.send(&rewrite::add_tracker_request(tx_id, device))?;
                }
            }
            Message::HandshakeResponse(Handshake::Disabled) => self.lose_handshake(
                state,
                Status::DriverOff {
                    socket: self.socket.clone(),
                },
            ),
            Message::HandshakeResponse(rejection @ (Handshake::Duplicate | Handshake::Unnamed)) => {
                if rejection == Handshake::Unnamed {
                    tracing::error!(
                        "the SlimeVR server refused the driver name {} as empty",
                        rewrite::DRIVER_NAME
                    );
                }
                self.lose_handshake(
                    state,
                    Status::DriverTaken {
                        socket: self.socket.clone(),
                    },
                );
                self.handshake_retry_at = Some(Instant::now() + self.retry_interval);
            }
            Message::AddTrackerResponse {
                reply_to,
                tracker_id,
            } => {
                let Some(device) = FedDevice::ALL
                    .into_iter()
                    .find(|&device| reply_to.is_some() && self.adding[device as usize] == reply_to)
                else {
                    return Ok(());
                };
                self.adding[device as usize] = None;
                if let Some(id) = tracker_id {
                    tracing::debug!(?device, id, "SlimeVR added a tracker");
                    self.tracker_ids[device as usize] = Some(id);
                    self.sent[device as usize] = (None, None);
                } else {
                    tracing::warn!(
                        serial = device.serial(),
                        "SlimeVR refused to add a tracker, so it gets no poses for it"
                    );
                }
            }
            Message::SkeletonUpdate(update) => {
                let mut state = lock(state);
                if matches!(state.status, Status::Connected { .. })
                    && let Some((skeleton, _)) = state.rewrite()
                {
                    *skeleton = update;
                    state.updated_at = Some(Instant::now());
                }
            }
            Message::BoneRoutingSettingsResponse(update) => {
                let mut state = lock(state);
                if let Some((_, routed)) = state.rewrite() {
                    *routed = Some(update);
                }
                // Routing can arrive before the handshake is accepted.
                if matches!(state.status, Status::Connected { .. }) {
                    state.publish_initial_roles();
                }
            }
            Message::DriverSettingsResponse { .. } => {}
        }
        Ok(())
    }

    /// Sends each device the rewrite has a tracker for its new pose, and its
    /// status when that changes.
    fn feed(&mut self, fed: [(Option<Pose>, u64); 3]) -> io::Result<()> {
        for (device, (pose, count)) in FedDevice::ALL.into_iter().zip(fed) {
            let Some(tracker_id) = self.tracker_ids[device as usize] else {
                continue;
            };
            let (sent_count, sent_status) = self.sent[device as usize];
            if sent_count == Some(count) {
                continue;
            }
            let status = match pose {
                Some(pose) => {
                    self.send(&rewrite::encode_update_tracker_position(tracker_id, pose))?;
                    TrackerStatus::Ok
                }
                None => TrackerStatus::Disconnected,
            };
            if sent_status != Some(status) {
                self.send(&rewrite::encode_update_tracker_status(tracker_id, status))?;
            }
            self.sent[device as usize] = (Some(count), Some(status));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
