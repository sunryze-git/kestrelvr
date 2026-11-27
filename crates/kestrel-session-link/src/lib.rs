//! The private channel between `kestrel-server` and a session process it
//! starts ([docs/server.md](../../../docs/server.md), "Sessions").
//!
//! The daemon passes the session two descriptors: the TCP listener headsets
//! connect to, and one end of a Unix socket pair. Over the socket pair each
//! side writes one JSON object per line, [`ToSession`] from the daemon and
//! [`FromSession`] from the session. The session reports its state with
//! [`SessionLink::report`] and leaves pairing to the daemon with
//! [`SessionLink::serve_pairing`].

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader};
use std::net::{SocketAddr, TcpListener};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use kestrel_proto::control::{BitrateMode, Codec, Settings, Thousandths};
use kestrel_transport::{PairingCode, PairingError, PairingRequest, PublicKey, Server};
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::sys::socket::{self, MsgFlags, sockopt};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Names the descriptor of the TCP listener headsets connect to.
pub const LISTEN_FD_VAR: &str = "KESTREL_LISTEN_FD";

/// Names the descriptor of the session's end of the socket pair.
pub const LINK_FD_VAR: &str = "KESTREL_LINK_FD";

/// The session's transport server, shared with the pairing thread, which
/// turns pairing on and off on it.
pub type SharedServer = Arc<Mutex<Server>>;

/// How often the pairing thread checks whether pairing was turned off.
const POLL: Duration = Duration::from_millis(200);

/// How long [`SessionLink::serve_pairing`] waits for the daemon's first
/// message.
const FIRST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);

/// What the daemon tells the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ToSession {
    /// Turn pairing on or off. Turning it off turns away the open requests.
    /// The daemon's first message is always this one.
    Pairing { on: bool },
    /// The code the user entered for a request.
    Code { request: u64, code: String },
    /// Turn a request away.
    Reject { request: u64 },
    /// Turn the headset's microphone on or off for the running session.
    /// The session starts with the setting from its environment.
    Microphone { on: bool },
    /// Show `eye` in the VR View from the next frame on. The session starts
    /// with the setting from its environment.
    ViewEye { eye: ViewEye },
    /// Give apps the hand joints the headset sends with its controllers, or
    /// stop.
    /// The session starts with the setting from its environment.
    FingerTracking { on: bool },
    /// The settings the next headset streams with. The session starts with
    /// those from its environment.
    Stream(StreamDefaults),
    /// End the connection to the headset streaming now. Monado and its apps
    /// keep running.
    Disconnect,
    /// The apps the headset can start. Sent when the session starts and
    /// whenever the list, the apps being started or the last error changes.
    AppList(AppList),
}

/// The apps the daemon can start for the headset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppList {
    pub apps: Vec<App>,
    /// Why the last start failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    pub id: String,
    pub name: String,
    /// Whether it is a game in the Steam library.
    pub steam: bool,
    /// Whether the daemon started it and waits for it to connect.
    pub starting: bool,
}

/// The headset eye the VR View shows ([docs/view.md](../../../docs/view.md)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ViewEye {
    /// The left eye, the first of a frame's two.
    #[default]
    Left,
    /// The right eye.
    Right,
}

impl ViewEye {
    /// Both eyes, left first.
    pub const ALL: [Self; 2] = [Self::Left, Self::Right];

    /// `left` or `right`, as the `view-eye` setting and `KESTREL_VIEW_EYE`
    /// take it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    /// The eye called `name`, as [`name`](Self::name) gives it.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|eye| eye.name() == name)
    }

    /// The eye's index in a frame's pair of eyes: 0 for the left.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Left => 0,
            Self::Right => 1,
        }
    }
}

/// The daemon's settings for a stream, which apply from the next headset
/// on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamDefaults {
    /// Each eye's bitrate in Mbit/s, or `None` for the session's default.
    pub bitrate_mbps: Option<u32>,
    /// `off`, `light`, `medium` or `strong`, as `KESTREL_FOVEATION` takes it.
    pub foveation: String,
    /// Stream 10-bit to a headset that leaves the bit depth to the PC.
    pub ten_bit: bool,
}

/// What the session tells the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum FromSession {
    /// Listening, with no headset streaming. Sent at start and after each
    /// headset's connection ends.
    Waiting,
    /// The number of OpenXR apps connected to Monado, sent when it changes.
    Apps { count: u32 },
    /// The streaming headset's display differs from the one Monado's system
    /// was created for. A new session process takes it.
    DisplayChanged,
    /// Pairing is on or off as the daemon's last `Pairing` message said.
    Pairing { on: bool },
    /// A headset asked to pair. `request` numbers requests within the
    /// session.
    PairingRequest {
        request: u64,
        name: Option<String>,
        address: SocketAddr,
    },
    /// How a request ended, except for one the daemon rejected.
    PairingResult {
        request: u64,
        outcome: PairingOutcome,
    },
    /// A headset authenticated and the session streams to it.
    Streaming { headset: Headset },
    /// The headset's link is lost; the session waits for it to resume.
    LinkLost,
    /// The headset resumed.
    LinkUp,
    /// The stream's statistics over the last second, sent about once a
    /// second while a headset streams or its link is lost.
    Telemetry(Telemetry),
    /// The settings in effect, sent when a headset starts streaming and
    /// whenever it changes them.
    Settings(StreamSettings),
    /// The SlimeVR client's state, sent at start and whenever it changes.
    #[serde(rename = "slimevr")]
    SlimeVr {
        state: SlimeVrState,
        /// Trackers apps get a pose from now.
        trackers: u32,
    },
    /// The headset asked to start the app with `id`.
    StartApp { id: String },
}

/// The settings a stream runs with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamSettings {
    /// `h264`, `h265`, `h265-10bit`, `av1` or `av1-10bit`.
    pub codec: String,
    pub eye_width: u16,
    pub eye_height: u16,
    pub refresh_millihertz: u32,
    /// Each eye's bitrate in bit/s: fixed, or the most in adaptive mode.
    pub bitrate_bps: u64,
    /// Whether each eye's bitrate follows the congestion controller.
    pub adaptive: bool,
    /// Each eye's least bitrate in bit/s in adaptive mode.
    pub min_bitrate_bps: u64,
    /// Share of the frame interval over which a frame of the bitrate's
    /// per-frame size is sent, 0 to 1.
    pub pacing: f64,
    /// Least parity shards per data shard, 0 to 1.
    pub min_parity: f64,
    /// Most parity shards per data shard, 0 to 1.
    pub max_parity: f64,
    /// Share of each eye's width and height encoded through the foveation
    /// warp, 0 to 1; 1 is off.
    pub foveation: f64,
    /// How far the warp's full-resolution band reaches to each side of its
    /// center, as a share of the eye's width and height.
    pub fovea: f64,
    /// Whether the band follows the headset's gaze now. Otherwise it holds
    /// the fixed gaze the headset chose.
    pub eye_tracked: bool,
}

impl StreamSettings {
    /// The settings in `settings`, which sets every field.
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        let (eye_width, eye_height) = settings
            .view_size
            .map_or((0, 0), |size| (size.width, size.height));
        let ratio = |share: Option<Thousandths>| f64::from(share.unwrap_or_default().0) / 1000.0;
        Self {
            codec: match settings.codec {
                Some(Codec::H264) => "h264",
                Some(Codec::H265) | None => "h265",
                Some(Codec::H265TenBit) => "h265-10bit",
                Some(Codec::Av1) => "av1",
                Some(Codec::Av1TenBit) => "av1-10bit",
            }
            .into(),
            eye_width,
            eye_height,
            refresh_millihertz: settings.refresh_millihertz.unwrap_or_default(),
            bitrate_bps: settings.bitrate_bps.unwrap_or_default(),
            adaptive: settings.bitrate_mode == Some(BitrateMode::Adaptive),
            min_bitrate_bps: settings.min_bitrate_bps.unwrap_or_default(),
            pacing: ratio(settings.pacing),
            min_parity: ratio(settings.min_parity),
            max_parity: ratio(settings.max_parity),
            foveation: ratio(settings.foveation.or(Some(Thousandths::ONE))),
            fovea: ratio(settings.fovea),
            eye_tracked: false,
        }
    }
}

/// The stream's statistics over about one second. Latencies are in
/// milliseconds and rates in Mbit/s; `None` means the window had no
/// samples.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Telemetry {
    /// Frames sent per second, per eye.
    pub frame_rate: f64,
    /// Video sent for both eyes, before headers and parity.
    pub video_mbps: f64,
    /// Each eye's encoder bitrate, averaged over the window's frames.
    pub encoder_mbps: Option<f64>,
    /// The send rate the congestion controller allows, headers and parity
    /// included.
    pub send_rate_mbps: Option<f64>,
    /// The rate the headset received over the last 0.5 s.
    pub received_mbps: Option<f64>,
    /// Share of the session's datagrams lost over the last second.
    pub loss_percent: Option<f64>,
    /// Parity shards per data shard for a frame of the bitrate's size.
    pub parity: f64,
    /// Times the congestion controller lowered the send rate, since the
    /// headset connected.
    pub rate_decreases: u64,
    /// Recovery requests from the headset since the stream started.
    pub recovery_requests: u64,
    /// Frames sent that reference an older frame than the one before
    /// them, to recover from a loss, since the stream started.
    pub recovery_frames: u64,
    /// Keyframes sent since the stream started, both eyes.
    pub keyframes: u64,
    pub latency: Vec<StageLatency>,
}

/// p50 and p99 of one stage, in milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageLatency {
    pub stage: Stage,
    pub p50_ms: f64,
    pub p99_ms: f64,
}

/// A stage of the frame path whose time the session measures
/// ([docs/session.md](../../../docs/session.md), "Telemetry").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    CommitToEncode,
    Encode,
    GpuEncode,
    Send,
    CommitToSent,
    CommitToReceived,
    Decode,
    CommitToDecoded,
    CommitToPresented,
    Audio,
    Microphone,
}

impl Stage {
    /// The name in JSON and on the D-Bus API.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::CommitToEncode => "commit-to-encode",
            Self::Encode => "encode",
            Self::GpuEncode => "gpu-encode",
            Self::Send => "send",
            Self::CommitToSent => "commit-to-sent",
            Self::CommitToReceived => "commit-to-received",
            Self::Decode => "decode",
            Self::CommitToDecoded => "commit-to-decoded",
            Self::CommitToPresented => "commit-to-presented",
            Self::Audio => "audio",
            Self::Microphone => "microphone",
        }
    }
}

/// Where the session's SlimeVR client stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SlimeVrState {
    /// The SlimeVR client is not running.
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

/// How a pairing request ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "kebab-case")]
pub enum PairingOutcome {
    Paired,
    WrongCode,
    TimedOut,
    Disconnected,
    Failed { detail: String },
}

impl From<Result<(), PairingError>> for PairingOutcome {
    fn from(result: Result<(), PairingError>) -> Self {
        match result {
            Ok(()) => Self::Paired,
            Err(PairingError::WrongCode) => Self::WrongCode,
            Err(PairingError::TimedOut) => Self::TimedOut,
            Err(PairingError::Disconnected) => Self::Disconnected,
            Err(error) => Self::Failed {
                detail: error.to_string(),
            },
        }
    }
}

/// The headset a session streams to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Headset {
    /// The device name from its `Hello`.
    pub name: Option<String>,
    pub address: SocketAddr,
    pub public_key: PublicKey,
}

/// A message as one line of JSON.
///
/// # Panics
///
/// Panics if `message` does not serialize to JSON, which only a map with
/// non-string keys causes.
#[must_use]
pub fn encode(message: &impl Serialize) -> Vec<u8> {
    let mut line = serde_json::to_vec(message)
        .expect("link messages hold no maps with non-string keys, so they serialize");
    line.push(b'\n');
    line
}

/// Reads a message from one line, without its line feed.
///
/// # Errors
///
/// Fails if the line is not a message of type `T`.
pub fn decode<T: DeserializeOwned>(line: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(line)
}

/// Why the descriptors from the daemon cannot be used.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LinkError {
    #[error("{var} must be a descriptor number above 2, not {value:?}")]
    BadVariable { var: &'static str, value: String },
    #[error("{LISTEN_FD_VAR} and {LINK_FD_VAR} name the same descriptor")]
    SameDescriptor,
    #[error("descriptor {fd} from {var} is not open")]
    NotOpen { var: &'static str, fd: RawFd },
    #[error("descriptor {fd} from {LISTEN_FD_VAR} is not a listening TCP socket")]
    NotListener { fd: RawFd },
    #[error("the descriptors from kestrel-server were already taken")]
    Taken,
    #[error("cannot use the descriptors from kestrel-server: {0}")]
    Io(#[from] io::Error),
}

static TAKEN: AtomicBool = AtomicBool::new(false);

/// [`SessionLink::view_eye`]'s stored values: before the daemon chooses an
/// eye, and for each eye.
const NO_VIEW_EYE: u8 = 0;
const LEFT_VIEW_EYE: u8 = 1;
const RIGHT_VIEW_EYE: u8 = 2;

/// The session's side of the socket pair.
#[derive(Debug)]
pub struct SessionLink {
    socket: UnixStream,
    /// Keeps lines from different threads whole.
    writing: Mutex<()>,
    /// The daemon's last word on the microphone.
    microphone: Mutex<Option<bool>>,
    /// The daemon's last word on the VR View's eye, as [`NO_VIEW_EYE`],
    /// [`LEFT_VIEW_EYE`] or [`RIGHT_VIEW_EYE`]. An atomic, since the
    /// session reads it for every frame.
    view_eye: AtomicU8,
    /// The daemon's last word on finger tracking.
    finger_tracking: Mutex<Option<bool>>,
    /// The daemon's last word on the stream's settings.
    stream: Mutex<Option<StreamDefaults>>,
    /// The daemon asked to end the headset's connection.
    disconnect: AtomicBool,
    /// The apps the daemon sent last.
    app_list: Mutex<Option<Arc<AppList>>>,
}

impl SessionLink {
    /// Takes the listener and the socket pair end that `kestrel-server`
    /// passed in [`LISTEN_FD_VAR`] and [`LINK_FD_VAR`]. Returns `None` if
    /// the process was not started by `kestrel-server`.
    ///
    /// # Errors
    ///
    /// Fails if a variable does not name a suitable open descriptor. Once a
    /// call gets past the variable checks, every later call fails with
    /// [`LinkError::Taken`], because a failed call may already have closed
    /// the descriptors.
    pub fn from_env() -> Result<Option<(TcpListener, Arc<Self>)>, LinkError> {
        let var = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        let (Some(listen), Some(link)) = (var(LISTEN_FD_VAR), var(LINK_FD_VAR)) else {
            return Ok(None);
        };
        let listen = descriptor_number(LISTEN_FD_VAR, &listen)?;
        let link = descriptor_number(LINK_FD_VAR, &link)?;
        if listen == link {
            return Err(LinkError::SameDescriptor);
        }
        if TAKEN.swap(true, Ordering::AcqRel) {
            return Err(LinkError::Taken);
        }
        let listener = take_descriptor(LISTEN_FD_VAR, listen)?;
        let link = take_descriptor(LINK_FD_VAR, link)?;
        if !socket::getsockopt(&listener, sockopt::AcceptConn).unwrap_or(false) {
            return Err(LinkError::NotListener { fd: listen });
        }
        let listener = TcpListener::from(listener);
        if listener.local_addr().is_err() {
            return Err(LinkError::NotListener { fd: listen });
        }
        Ok(Some((listener, Self::new(UnixStream::from(link)))))
    }

    /// A link over `socket`.
    #[must_use]
    pub fn new(socket: UnixStream) -> Arc<Self> {
        Arc::new(Self {
            socket,
            writing: Mutex::new(()),
            microphone: Mutex::new(None),
            view_eye: AtomicU8::new(NO_VIEW_EYE),
            finger_tracking: Mutex::new(None),
            stream: Mutex::new(None),
            disconnect: AtomicBool::new(false),
            app_list: Mutex::new(None),
        })
    }

    /// Whether the daemon last turned the microphone on or off, or `None`
    /// if it has not since the session started. The pairing thread
    /// ([`serve_pairing`](Self::serve_pairing)) reads the daemon's messages.
    #[must_use]
    pub fn microphone(&self) -> Option<bool> {
        *lock(&self.microphone)
    }

    /// The eye the daemon last chose for the VR View, or `None` if it has
    /// not since the session started.
    #[must_use]
    pub fn view_eye(&self) -> Option<ViewEye> {
        match self.view_eye.load(Ordering::Relaxed) {
            LEFT_VIEW_EYE => Some(ViewEye::Left),
            RIGHT_VIEW_EYE => Some(ViewEye::Right),
            _ => None,
        }
    }

    /// Whether the daemon last turned finger tracking on or off, or `None`
    /// if it has not since the session started.
    #[must_use]
    pub fn finger_tracking(&self) -> Option<bool> {
        *lock(&self.finger_tracking)
    }

    /// The settings the daemon last sent for the next headset, or `None` if
    /// it has sent none since the session started.
    #[must_use]
    pub fn stream_defaults(&self) -> Option<StreamDefaults> {
        lock(&self.stream).clone()
    }

    /// Whether the daemon asked to end the headset's connection since the
    /// last call.
    pub fn take_disconnect(&self) -> bool {
        self.disconnect.swap(false, Ordering::Relaxed)
    }

    /// The apps the daemon sent last, or `None` if it has sent none since
    /// the session started. Each list the daemon sends is a new `Arc`.
    #[must_use]
    pub fn app_list(&self) -> Option<Arc<AppList>> {
        lock(&self.app_list).clone()
    }

    /// Tells the daemon `message`. A daemon that went away is logged, not
    /// an error: the session keeps streaming without it.
    pub fn report(&self, message: &FromSession) {
        let line = encode(message);
        let _writing = lock(&self.writing);
        if let Err(error) = send_all(&self.socket, &line) {
            tracing::debug!("cannot report to kestrel-server: {error}");
        }
    }

    /// Starts a thread that turns pairing on `server` on and off as the
    /// daemon says, passes each request to the daemon and enters the codes
    /// it sends. Pairing turns off when the daemon closes the link.
    ///
    /// The daemon's first message, which says whether pairing is on, is
    /// applied before this returns, so that a headset that connects at once
    /// finds pairing as the daemon has it.
    ///
    /// # Errors
    ///
    /// Fails if the thread cannot start.
    pub fn serve_pairing(self: &Arc<Self>, server: SharedServer) -> io::Result<()> {
        let mut reader = BufReader::new(self.socket.try_clone()?);
        let mut pairing = Pairing {
            link: Arc::clone(self),
            server,
            pending: Arc::default(),
            last_request: Arc::default(),
            forwarder: None,
        };
        reader
            .get_ref()
            .set_read_timeout(Some(FIRST_MESSAGE_TIMEOUT))?;
        let mut first = String::new();
        match reader.read_line(&mut first) {
            Ok(_) => pairing.apply_line(first.trim_end()),
            Err(error) => tracing::warn!("no first message from kestrel-server: {error}"),
        }
        reader.get_ref().set_read_timeout(None)?;
        thread::Builder::new()
            .name("kestrel-link".into())
            .spawn(move || pairing.run(reader))
            .map(drop)
    }
}

fn descriptor_number(var: &'static str, value: &str) -> Result<RawFd, LinkError> {
    value
        .parse()
        .ok()
        .filter(|fd| *fd > 2)
        .ok_or_else(|| LinkError::BadVariable {
            var,
            value: value.to_owned(),
        })
}

/// Owns descriptor `fd` and keeps it from programs the process starts.
fn take_descriptor(var: &'static str, fd: RawFd) -> Result<OwnedFd, LinkError> {
    // SAFETY: F_GETFD only reads the descriptor's flags.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return Err(LinkError::NotOpen { var, fd });
    }
    // SAFETY: the descriptor is open, kestrel-server passed it to this
    // process for this use alone, and TAKEN lets only one call own it.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    fcntl(owned.as_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(io::Error::from)?;
    Ok(owned)
}

/// Writes all of `bytes`. `MSG_NOSIGNAL` keeps a closed peer from raising
/// SIGPIPE, which the C++ `main` of kestrel-session does not ignore.
fn send_all(socket: &UnixStream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match socket::send(socket.as_raw_fd(), bytes, MsgFlags::MSG_NOSIGNAL) {
            Ok(sent) => bytes = &bytes[sent..],
            Err(nix::errno::Errno::EINTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Pending = Arc<Mutex<HashMap<u64, PairingRequest>>>;

/// The session's half of pairing, run on the link thread.
struct Pairing {
    link: Arc<SessionLink>,
    server: SharedServer,
    /// Requests the daemon has not answered yet.
    pending: Pending,
    last_request: Arc<AtomicU64>,
    /// Passes requests to the daemon while pairing is on.
    forwarder: Option<Forwarder>,
}

struct Forwarder {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Pairing {
    fn run(mut self, reader: BufReader<UnixStream>) {
        for line in reader.lines() {
            let Ok(line) = line else { break };
            self.apply_line(&line);
        }
        tracing::info!("kestrel-server closed the link; pairing is off");
        self.set_pairing(false);
    }

    fn apply_line(&mut self, line: &str) {
        match decode(line) {
            Ok(message) => self.apply(message),
            Err(error) => tracing::warn!("unreadable message from kestrel-server: {error}"),
        }
    }

    fn apply(&mut self, message: ToSession) {
        match message {
            ToSession::Pairing { on } => {
                self.set_pairing(on);
                self.link.report(&FromSession::Pairing { on });
            }
            ToSession::Code { request, code } => self.enter_code(request, &code),
            ToSession::Reject { request } => {
                lock(&self.pending).remove(&request);
            }
            ToSession::Microphone { on } => *lock(&self.link.microphone) = Some(on),
            ToSession::ViewEye { eye } => {
                let stored = match eye {
                    ViewEye::Left => LEFT_VIEW_EYE,
                    ViewEye::Right => RIGHT_VIEW_EYE,
                };
                self.link.view_eye.store(stored, Ordering::Relaxed);
            }
            ToSession::FingerTracking { on } => *lock(&self.link.finger_tracking) = Some(on),
            ToSession::Stream(defaults) => *lock(&self.link.stream) = Some(defaults),
            ToSession::Disconnect => self.link.disconnect.store(true, Ordering::Relaxed),
            ToSession::AppList(apps) => *lock(&self.link.app_list) = Some(Arc::new(apps)),
        }
    }

    fn set_pairing(&mut self, on: bool) {
        if on && self.forwarder.is_none() {
            let requests = lock(&self.server).accept_pairing();
            let stop = Arc::new(AtomicBool::new(false));
            let spawned = thread::Builder::new()
                .name("kestrel-link-pairing".into())
                .spawn({
                    let stop = Arc::clone(&stop);
                    let link = Arc::clone(&self.link);
                    let pending = Arc::clone(&self.pending);
                    let last_request = Arc::clone(&self.last_request);
                    move || forward(&requests, &stop, &link, &pending, &last_request)
                });
            match spawned {
                Ok(thread) => self.forwarder = Some(Forwarder { stop, thread }),
                Err(error) => tracing::warn!("pairing stays off: {error}"),
            }
        } else if !on && let Some(forwarder) = self.forwarder.take() {
            forwarder.stop.store(true, Ordering::Relaxed);
            let _ = forwarder.thread.join();
            lock(&self.pending).clear();
        }
    }

    fn enter_code(&self, request: u64, code: &str) {
        let report = |outcome| {
            self.link
                .report(&FromSession::PairingResult { request, outcome });
        };
        let Some(pending) = lock(&self.pending).remove(&request) else {
            return report(PairingOutcome::Disconnected);
        };
        let Ok(code) = code.parse::<PairingCode>() else {
            return report(PairingOutcome::Failed {
                detail: "the code is not six digits".into(),
            });
        };
        let link = Arc::clone(&self.link);
        let spawned = thread::Builder::new()
            .name("kestrel-link-code".into())
            .spawn(move || {
                let outcome = pending.enter_code(code).into();
                link.report(&FromSession::PairingResult { request, outcome });
            });
        if let Err(error) = spawned {
            report(PairingOutcome::Failed {
                detail: error.to_string(),
            });
        }
    }
}

/// Passes each request on `requests` to the daemon until `stop` is set, and
/// tells it when a headset gives up before its code is entered.
/// Returning drops `requests`, which turns pairing off on the server.
fn forward(
    requests: &Receiver<PairingRequest>,
    stop: &AtomicBool,
    link: &SessionLink,
    pending: &Mutex<HashMap<u64, PairingRequest>>,
    last_request: &AtomicU64,
) {
    while !stop.load(Ordering::Relaxed) {
        lock(pending).retain(|&id, request| {
            let Some(error) = request.ended() else {
                return true;
            };
            link.report(&FromSession::PairingResult {
                request: id,
                outcome: Err(error).into(),
            });
            false
        });
        match requests.recv_timeout(POLL) {
            Ok(request) => {
                let id = last_request.fetch_add(1, Ordering::Relaxed) + 1;
                let message = FromSession::PairingRequest {
                    request: id,
                    name: request.device_name().map(str::to_owned),
                    address: request.peer_addr(),
                };
                lock(pending).insert(id, request);
                link.report(&message);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod tests;
