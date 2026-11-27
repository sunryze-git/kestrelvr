//! The headset side: connects, reconnects after a lost link, and turns
//! datagrams into frames.

use std::io::ErrorKind;
use std::mem;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::num::NonZeroI64;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kestrel_proto::clock::ClockSync;
use kestrel_proto::control::{
    Apps, AudioSet, AuthMessage, BlendSet, Capabilities, Close, CloseReason, CodecSet,
    ControlMessage, Hello, ProtocolVersion, RecoveryRequest, SessionAccept, SessionRequest,
    SessionToken, Settings, StartApp, Welcome,
};
use kestrel_proto::datagram::{Header, StreamId};
use kestrel_proto::feedback::{
    self, AudioCapture, AudioPlayback, DisplayTiming, FeedbackRecord, FrameTimes, ReceiveSample,
};
use kestrel_proto::input::{self, Haptics, InputRecord};
use kestrel_proto::{Fov, PROTOCOL_MAJOR, PROTOCOL_MINOR, ViewSize};

use crate::clock::MinWindow;
use crate::control::{self, ControlLink, Interrupted, LinkEvent, LinkLoss, Role};
use crate::keys::{ClientKeys, PublicKey};
use crate::loss::LossTracker;
use crate::noise::{self, ConnectionKeys, Initiator, Transcript};
use crate::pairing::{ClientRun, PairingCode, RunFailure};
use crate::reassembly::{Outcome, Reassembler, ReassemblyStats, ReceivedFrame};
use crate::seal::{DatagramOpener, DatagramSealer, Direction, Dropped, Key};
use crate::time::{XrClock, monotonic_ns};
use crate::udp::{self, RecvBatch};
use crate::{
    APPS_MINOR, CloseCause, Error, Eye, HANDSHAKE_TIMEOUT, LINK_TIMEOUT, PAIRING_TIMEOUT,
    is_complete, lock, spawn,
};

/// Pause between connection attempts.
const RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// How often blocked threads check whether the client was dropped.
const POLL: Duration = Duration::from_millis(50);

/// Reassembled frames waiting for the app, per eye. A frame that finds the
/// queue full is dropped and the eye waits for a keyframe. A Wi-Fi link
/// that stalls delivers the frames it held back at once, 15 after a 170 ms
/// stall at 90 Hz, and each of them is needed to decode the next.
const FRAME_QUEUE: usize = 32;

/// Events queued for the application before new ones are dropped.
const EVENT_QUEUE: usize = 1024;

/// Audio packets waiting for the app: 640 ms. Later packets are dropped
/// while the queue is full.
const AUDIO_QUEUE: usize = 64;

/// Every this many media datagrams one gets its receive time reported, for
/// the server's congestion control. A padded 50 Mbit/s eye sends about 64
/// datagrams per frame, `hello_xr` about 6.
const SAMPLE_EVERY: u64 = 4;

/// Most receive time samples in one feedback datagram.
const MAX_SAMPLES: usize = 32;

/// Client settings. [`ClientConfig::new`] fills in defaults; change fields
/// after it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ClientConfig {
    /// The server's TCP address.
    pub server: SocketAddr,
    /// Local UDP address. Port 0 picks a free one.
    pub udp_bind: SocketAddr,
    /// UDP port named to the server, when the server reaches the local
    /// socket through another port.
    pub advertised_udp_port: Option<u16>,
    /// Supported codecs, FEC schemes and tracking features.
    pub capabilities: Capabilities,
    /// Shown in the server's device list.
    pub device_name: Option<String>,
    /// The headset runtime's vendor id, `XrSystemProperties::vendorId`.
    pub vendor_id: Option<u32>,
    /// The per-eye size to ask the server to stream.
    pub view_size: ViewSize,
    pub refresh_rates_millihertz: Vec<u32>,
    /// The rate the display refreshes at, in millihertz, until the render
    /// loop reports its display period with
    /// [`Client::send_display_timing`]. `Hello` carries the latest.
    pub display_refresh_millihertz: Option<u32>,
    /// The blend modes the headset shows besides opaque.
    pub blend: BlendSet,
    /// Each eye's field of view, left first, as `xrLocateViews` reports
    /// it.
    pub eye_fovs: Option<[Fov; 2]>,
    /// The distance between the eyes in micrometers.
    pub ipd_micrometers: Option<u32>,
    /// How long after its first shard a frame may stay incomplete. Then it
    /// is dropped and the eye's next keyframe requested.
    pub frame_deadline: Duration,
    /// How long to keep starting attempts to reach the server for the first
    /// session. The last attempt may finish later.
    pub connect_window: Duration,
    /// The same after losing the link. Matches the server's grace period by default.
    pub reconnect_window: Duration,
    pub clock: XrClock,
    /// This client's key and the servers it paired with.
    pub keys: ClientKeys,
    /// The server address as the user entered it. The server's key is
    /// stored under it. Defaults to `server` as text.
    pub server_address: String,
    /// The key of a paired server, when the client found it other than by
    /// `server_address`, such as by the fingerprint a discovered server
    /// advertises. Without it, the key stored under `server_address` is
    /// used.
    pub server_key: Option<PublicKey>,
    /// Whether to pair with the server on the first connection. The code
    /// arrives as [`ClientEvent::PairingCode`] for the user to type on the PC.
    pub pair: Pair,
    /// Settings to ask the server for at the start of each new session,
    /// such as the user's choices from an earlier run. The server's answer
    /// arrives as [`ClientEvent::Settings`].
    pub settings_request: Settings,
    /// The minor protocol version to offer, at most [`PROTOCOL_MINOR`].
    /// Each session uses the lower of this and the server's. Tests lower it
    /// to stand in for an older client.
    pub protocol_minor: u16,
}

/// When a client pairs before it authenticates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pair {
    /// Never: without a stored key [`Client::connect`] fails.
    #[default]
    Never,
    /// Unless the server proves a key the client has: the given one, the one
    /// stored for the address, or that of a paired server with the name in
    /// `Welcome`. So a paired server at a new address does not pair again.
    IfUnknown,
    /// Always, such as when the server no longer knows this client.
    Always,
}

impl ClientConfig {
    #[must_use]
    pub fn new(
        server: SocketAddr,
        capabilities: Capabilities,
        view_size: ViewSize,
        refresh_rates_millihertz: Vec<u32>,
        keys: ClientKeys,
    ) -> Self {
        let any: IpAddr = match server {
            SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        Self {
            server,
            udp_bind: SocketAddr::new(any, 0),
            advertised_udp_port: None,
            capabilities,
            device_name: None,
            vendor_id: None,
            view_size,
            refresh_rates_millihertz,
            display_refresh_millihertz: None,
            blend: BlendSet::empty(),
            eye_fovs: None,
            ipd_micrometers: None,
            frame_deadline: Duration::from_millis(100),
            connect_window: Duration::from_secs(30),
            reconnect_window: Duration::from_secs(30),
            clock: XrClock::monotonic(),
            keys,
            server_address: server.to_string(),
            server_key: None,
            pair: Pair::Never,
            settings_request: Settings::default(),
            protocol_minor: PROTOCOL_MINOR,
        }
    }
}

/// What the server agreed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub server_version: ProtocolVersion,
    pub server_name: Option<String>,
    /// What both sides support.
    pub capabilities: Capabilities,
    /// The settings in effect, every field of the lower of both protocol
    /// versions set.
    pub settings: Settings,
}

/// What the client reports to the app.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// Pairing started. Show the code until pairing ends; the user types
    /// it on the PC.
    PairingCode(PairingCode),
    /// Pairing succeeded and the server's key is stored.
    Paired {
        server_name: Option<String>,
    },
    /// A session started or, with `resumed`, continued after a lost link.
    /// Each eye drops frames until its next keyframe.
    Connected {
        info: SessionInfo,
        resumed: bool,
    },
    /// The server changed settings. Fields left out are unchanged.
    Settings(Settings),
    /// The apps the PC can start and whether one runs, from a server of
    /// protocol 1.12 or later. Each one replaces the last.
    Apps(Apps),
    Haptics(Haptics),
    /// The control connection went silent or closed. The client reconnects
    /// in the background.
    LinkLost,
    /// The client stopped trying. No events follow.
    Closed(CloseCause),
}

/// One packet of an audio stream (protocol.md section 5.4), in the order it
/// arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    /// One more than the previous packet's, wrapping.
    pub sequence: u32,
    /// Position of the first sample in 48 kHz sample periods, wrapping.
    pub timestamp: u32,
    /// One Opus packet of 10 ms in two channels.
    pub opus: Vec<u8>,
}

/// Where the client delivers frames, audio and events.
#[derive(Debug)]
pub struct ClientReceivers {
    pub left: Receiver<ReceivedFrame>,
    pub right: Receiver<ReceivedFrame>,
    /// Audio output packets. Only a session whose audio set has
    /// [`AudioSet::OUTPUT`](kestrel_proto::control::AudioSet::OUTPUT)
    /// sends them.
    pub audio: Receiver<AudioPacket>,
    pub events: Receiver<ClientEvent>,
}

/// The connection to one server. Dropping it ends the session and waits for
/// the background threads, up to the 2 s link timeout if the server does not
/// answer. The threads read [`ClientConfig::clock`], which may call into a
/// library that process exit unloads, such as the OpenXR runtime.
#[derive(Debug)]
pub struct Client {
    core: Arc<ClientCore>,
    wake: Sender<()>,
    local_udp: SocketAddr,
    threads: Vec<JoinHandle<()>>,
}

impl Client {
    /// Binds the UDP socket and starts connecting in the background. The
    /// session is reported as [`ClientEvent::Connected`].
    ///
    /// # Errors
    ///
    /// Fails if the key store cannot be read, no key is stored for the
    /// server and [`ClientConfig::pair`] is [`Pair::Never`], the UDP socket cannot
    /// be bound, or a thread cannot be started.
    pub fn connect(config: ClientConfig) -> Result<(Self, ClientReceivers), Error> {
        let server_key = match (config.pair, config.server_key) {
            (Pair::Never, Some(key)) => Some(key),
            (Pair::Never, None) => {
                let stored = config.keys.server_key(&config.server_address)?;
                if stored.is_none() {
                    return Err(Error::NotPaired {
                        address: config.server_address,
                    });
                }
                stored
            }
            (Pair::IfUnknown | Pair::Always, _) => None,
        };
        let udp = udp::bind(config.udp_bind)?;
        let local_udp = udp.local_addr()?;
        let (events, event_receiver) = mpsc::sync_channel(EVENT_QUEUE);
        let (left, left_receiver) = mpsc::sync_channel(FRAME_QUEUE);
        let (right, right_receiver) = mpsc::sync_channel(FRAME_QUEUE);
        let (audio, audio_receiver) = mpsc::sync_channel(AUDIO_QUEUE);
        let core = Arc::new(ClientCore {
            codecs: Mutex::new(config.capabilities.codecs),
            new_session: AtomicBool::new(false),
            settings_request: Mutex::new(config.settings_request),
            display_refresh_millihertz: AtomicU32::new(
                config.display_refresh_millihertz.unwrap_or(0),
            ),
            config,
            udp,
            local_udp_port: local_udp.port(),
            server_key: Mutex::new(server_key),
            unproven_keys: Mutex::new(Vec::new()),
            link: Mutex::new(None),
            link_version: AtomicU64::new(0),
            last_datagram_ns: AtomicU64::new(0),
            epochs: AtomicU64::new(0),
            server_clock: Mutex::new(MinWindow::new()),
            reassembly: [AtomicReassemblyStats::new(), AtomicReassemblyStats::new()],
            events,
            stopping: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            keyframe_requested: [AtomicBool::new(false), AtomicBool::new(false)],
            microphone: AtomicBool::new(false),
        });
        let (wake, woken) = mpsc::channel();
        let supervisor = spawn("kestrel-client-control", {
            let core = Arc::clone(&core);
            move || core.supervise(&woken)
        })?;
        let receiver = spawn("kestrel-client-udp", {
            let core = Arc::clone(&core);
            move || core.receive_loop(&[left, right], audio)
        })?;
        Ok((
            Self {
                core,
                wake,
                local_udp,
                threads: vec![supervisor, receiver],
            },
            ClientReceivers {
                left: left_receiver,
                right: right_receiver,
                audio: audio_receiver,
                events: event_receiver,
            },
        ))
    }

    /// The bound UDP address.
    #[must_use]
    pub fn local_udp_addr(&self) -> SocketAddr {
        self.local_udp
    }

    /// Sends the latest tracking and controller state in one datagram.
    /// Dropped while the link is lost.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped or the datagram cannot be sent.
    pub fn send_input(&self, records: &[InputRecord]) -> Result<(), Error> {
        self.core.send_datagram(StreamId::INPUT, |body| {
            records.iter().try_for_each(|record| record.encode(body))
        })
    }

    /// Reports when a frame passed the client's stages, usually
    /// [`ReceivedFrame::frame_times`] with the decode and display stages
    /// filled in. The client already reports the receive stages of every
    /// frame on its own.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped or the datagram cannot be sent.
    pub fn send_frame_times(&self, times: FrameTimes) -> Result<(), Error> {
        self.core.send_datagram(StreamId::FEEDBACK, |body| {
            FeedbackRecord::FrameTimes(times).encode(body)
        })
    }

    /// Reports the display timing of the frame the render loop is
    /// composing. Its display period also gives the display refresh rate
    /// the next `Hello` names.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped or the datagram cannot be sent.
    pub fn send_display_timing(&self, timing: DisplayTiming) -> Result<(), Error> {
        if let Some(millihertz) = feedback::refresh_millihertz(timing.predicted_display_period_ns) {
            self.core
                .display_refresh_millihertz
                .store(millihertz, Ordering::Relaxed);
        }
        self.core.send_datagram(StreamId::FEEDBACK, |body| {
            FeedbackRecord::DisplayTiming(timing).encode(body)
        })
    }

    /// Reports when the headset plays a sample of the audio output stream.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped or the datagram cannot be sent.
    pub fn send_audio_playback(&self, playback: AudioPlayback) -> Result<(), Error> {
        self.core.send_datagram(StreamId::FEEDBACK, |body| {
            FeedbackRecord::AudioPlayback(playback).encode(body)
        })
    }

    /// Whether the server wants the microphone now. Capture only while it
    /// does (protocol.md section 4.9).
    #[must_use]
    pub fn microphone_on(&self) -> bool {
        self.core.microphone.load(Ordering::Relaxed)
    }

    /// Sends one packet of the microphone stream: 10 ms of Opus in two
    /// channels at 48 kHz (protocol.md section 5.4). Dropped while the link
    /// is lost.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped, the server has not turned the
    /// microphone on, or the datagram cannot be sent.
    pub fn send_microphone(&self, sequence: u32, timestamp: u32, opus: &[u8]) -> Result<(), Error> {
        if !self.microphone_on() {
            return Err(Error::MicrophoneOff);
        }
        self.core
            .send_audio(StreamId::MICROPHONE, sequence, timestamp, opus)
    }

    /// Reports when the headset captured a sample of the microphone stream.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped or the datagram cannot be sent.
    pub fn send_audio_capture(&self, capture: AudioCapture) -> Result<(), Error> {
        self.core.send_datagram(StreamId::FEEDBACK, |body| {
            FeedbackRecord::AudioCapture(capture).encode(body)
        })
    }

    /// Asks for a keyframe on `eye`, for example after a decoder error, and
    /// drops the eye's frames until it arrives. The client asks for
    /// recovery on its own when a frame cannot be reassembled.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped.
    pub fn request_keyframe(&self, eye: Eye, frame_index: Option<u32>) -> Result<(), Error> {
        self.core.keyframe_requested[eye.index()].store(true, Ordering::Relaxed);
        self.core
            .send_control(ControlMessage::RecoveryRequest(RecoveryRequest {
                stream: eye.stream(),
                frame_index,
                reference: None,
            }))
    }

    /// Asks the server to change settings, and asks for them again at the
    /// start of each new session. The answer arrives as
    /// [`ClientEvent::Settings`] and may differ from the request. Fields
    /// the server's protocol version lacks are left out
    /// ([`SessionInfo::server_version`]). While the link is down, the
    /// request waits for the next session.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped.
    pub fn request_settings(&self, settings: Settings) -> Result<(), Error> {
        let core = &self.core;
        if core.closed.load(Ordering::Relaxed) {
            return Err(Error::SessionClosed);
        }
        let mut wanted = lock(&core.settings_request);
        *wanted = wanted.merged(settings);
        if let Some(active) = &*core.link() {
            let sent = settings.for_minor(active.minor);
            if !sent.is_empty() {
                active.control.send(ControlMessage::SettingsRequest(sent));
            }
        }
        Ok(())
    }

    /// Asks the server to start the app with `id` from the last
    /// [`ClientEvent::Apps`]. The answer is the next `Apps`. Nothing is
    /// sent while the link is down or to a server older than protocol 1.12.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped.
    pub fn start_app(&self, id: &str) -> Result<(), Error> {
        let core = &self.core;
        if core.closed.load(Ordering::Relaxed) {
            return Err(Error::SessionClosed);
        }
        if let Some(active) = &*core.link()
            && active.minor >= APPS_MINOR
        {
            active
                .control
                .send(ControlMessage::StartApp(StartApp { id: id.to_owned() }));
        }
        Ok(())
    }

    /// Leaves the current session to the server's grace period and starts
    /// a new one that offers `codecs` and asks for `settings` from then on,
    /// as a headset that takes over from one that lost its link. The
    /// connection closes without `Close`, so the server keeps the old
    /// session until the new one replaces it. The app gets
    /// [`ClientEvent::LinkLost`], then [`ClientEvent::Connected`] for the
    /// new session.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped.
    pub fn start_new_session(&self, codecs: CodecSet, settings: Settings) -> Result<(), Error> {
        let core = &self.core;
        if core.closed.load(Ordering::Relaxed) {
            return Err(Error::SessionClosed);
        }
        *lock(&core.codecs) = codecs;
        {
            let mut wanted = lock(&core.settings_request);
            *wanted = wanted.merged(settings);
        }
        core.new_session.store(true, Ordering::Relaxed);
        let _ = self.wake.send(());
        Ok(())
    }

    /// Converts headset `XrTime` to server monotonic time, or `None` before
    /// the first clock query of this connection.
    ///
    /// Clock sync (protocol.md section 8) gives the client only the server's
    /// send time of each query, so the result trails the server clock by the
    /// smallest server-to-client delay, about half the round trip on a
    /// symmetric link. The server's own estimate,
    /// [`ServerSession::clock_offset`](crate::ServerSession::clock_offset),
    /// does not have this error.
    #[must_use]
    pub fn to_server_ns(&self, xr_time: i64) -> Option<u64> {
        lock(&self.core.server_clock)
            .best()
            .map(|ahead| xr_time.wrapping_sub(ahead).cast_unsigned())
    }

    /// What became of each eye's frames in reassembly so far, left first.
    #[must_use]
    pub fn reassembly_stats(&self) -> [ReassemblyStats; 2] {
        [
            self.core.reassembly[0].load(),
            self.core.reassembly[1].load(),
        ]
    }

    /// Ends the session and tells the server.
    pub fn close(self) {
        drop(self);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.core.stopping.store(true, Ordering::Relaxed);
        if let Some(active) = &*self.core.link() {
            active
                .control
                .close(CloseReason::NORMAL, Some("the headset ended the session"));
        }
        let _ = self.wake.send(());
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[derive(Debug)]
struct AtomicReassemblyStats {
    complete: AtomicU64,
    recovered: AtomicU64,
    lost: AtomicU64,
}

impl AtomicReassemblyStats {
    fn new() -> Self {
        Self {
            complete: AtomicU64::new(0),
            recovered: AtomicU64::new(0),
            lost: AtomicU64::new(0),
        }
    }

    fn load(&self) -> ReassemblyStats {
        ReassemblyStats {
            complete: self.complete.load(Ordering::Relaxed),
            recovered: self.recovered.load(Ordering::Relaxed),
            lost: self.lost.load(Ordering::Relaxed),
        }
    }

    fn store(&self, stats: ReassemblyStats) {
        self.complete.store(stats.complete, Ordering::Relaxed);
        self.recovered.store(stats.recovered, Ordering::Relaxed);
        self.lost.store(stats.lost, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct ClientCore {
    config: ClientConfig,
    udp: UdpSocket,
    local_udp_port: u16,
    /// The server's key. `None` until the server proved a stored key or
    /// pairing has run, if [`ClientConfig::pair`] allows pairing.
    server_key: Mutex<Option<PublicKey>>,
    /// Stored keys this server did not prove.
    unproven_keys: Mutex<Vec<PublicKey>>,
    link: Mutex<Option<ActiveLink>>,
    /// Incremented under `link` whenever `link` changes, so the UDP receive
    /// thread only locks `link` on connect, resume, or disconnect.
    link_version: AtomicU64,
    /// When the current connection last authenticated a datagram.
    last_datagram_ns: AtomicU64,
    /// Counts `SessionAccept`s, so the datagram receiver knows when to start
    /// over.
    epochs: AtomicU64,
    /// Smallest `XrTime` minus server time seen in clock queries.
    server_clock: Mutex<MinWindow<i64, i64>>,
    /// The datagram receiver's counts, kept current by its thread.
    reassembly: [AtomicReassemblyStats; 2],
    events: SyncSender<ClientEvent>,
    stopping: AtomicBool,
    closed: AtomicBool,
    /// Set per eye when the app asks for a keyframe, until the datagram
    /// receiver has seen it.
    keyframe_requested: [AtomicBool; 2],
    /// The microphone is agreed and the server's settings turn it on.
    microphone: AtomicBool,
    /// The codecs `Hello` offers.
    codecs: Mutex<CodecSet>,
    /// [`Client::start_new_session`] was called and the current session
    /// has not been left yet.
    new_session: AtomicBool,
    /// What to ask for at the start of each new session.
    settings_request: Mutex<Settings>,
    /// The display refresh rate for `Hello`, in millihertz; 0 if unknown.
    display_refresh_millihertz: AtomicU32,
}

#[derive(Debug)]
struct ActiveLink {
    control: ControlLink,
    server_udp: SocketAddr,
    epoch: u64,
    sealer: Arc<DatagramSealer>,
    /// The first datagram key of the server's direction.
    datagram_s2c: Key,
    /// The minor version both sides use.
    minor: u16,
}

/// A connection that exchanged `Hello` and `Welcome`.
struct Greeted {
    link: ControlLink,
    link_events: Receiver<LinkEvent>,
    welcome: Welcome,
    transcript: Transcript,
    /// When the handshake has to be done, pairing aside.
    deadline: Instant,
}

/// A connection that reached `SessionAccept`.
struct Established {
    link: ControlLink,
    link_events: Receiver<LinkEvent>,
    keys: ConnectionKeys,
    welcome: Welcome,
    accept: SessionAccept,
}

enum Attempt {
    /// Try again until the window for it ends; the cause is reported if it
    /// does.
    Retry(Option<CloseCause>),
    Fatal(CloseCause),
}

impl Attempt {
    /// Whether the server does not hold the key the client expected, or does
    /// not know the client.
    fn is_auth_failure(&self) -> bool {
        match self {
            Self::Fatal(CloseCause::AuthFailed) => true,
            Self::Fatal(CloseCause::Peer { reason, .. }) => *reason == CloseReason::AUTH_FAILED,
            _ => false,
        }
    }
}

enum SessionEnd {
    /// The client tries to resume. The cause is reported if it cannot.
    Lost(CloseCause),
    Closed(CloseCause),
}

impl ClientCore {
    fn link(&self) -> MutexGuard<'_, Option<ActiveLink>> {
        lock(&self.link)
    }

    fn replace_link(&self, next: Option<ActiveLink>) -> Option<ActiveLink> {
        let mut guard = self.link();
        let prev = mem::replace(&mut *guard, next);
        self.link_version.fetch_add(1, Ordering::Release);
        prev
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    /// The minor protocol version this client offers.
    fn minor(&self) -> u16 {
        self.config.protocol_minor.min(PROTOCOL_MINOR)
    }

    /// The `Hello` that opens each connection.
    fn hello(&self) -> Hello {
        let config = &self.config;
        let request = *lock(&self.settings_request);
        Hello {
            version: ProtocolVersion {
                major: PROTOCOL_MAJOR,
                minor: self.minor(),
            },
            capabilities: Capabilities {
                codecs: *lock(&self.codecs),
                ..config.capabilities
            },
            device_name: config.device_name.clone(),
            view_size: config.view_size,
            refresh_rates_millihertz: config.refresh_rates_millihertz.clone(),
            vendor_id: config.vendor_id,
            display_refresh_millihertz: Some(
                self.display_refresh_millihertz.load(Ordering::Relaxed),
            )
            .filter(|millihertz| *millihertz != 0),
            foveation: request.foveation,
            codec: request.codec,
            blend: if self.minor() >= 8 {
                config.blend
            } else {
                BlendSet::empty()
            },
            eye_fovs: config.eye_fovs,
            ipd_micrometers: config.ipd_micrometers,
        }
        .for_minor(self.minor())
    }

    fn send_event(&self, event: ClientEvent) {
        if let Err(TrySendError::Full(event)) = self.events.try_send(event) {
            tracing::debug!("event queue full, dropped {event:?}");
        }
    }

    fn send_control(&self, message: ControlMessage) -> Result<(), Error> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::SessionClosed);
        }
        if let Some(active) = &*self.link() {
            active.control.send(message);
        }
        Ok(())
    }

    fn send_datagram(
        &self,
        stream: StreamId,
        write_body: impl FnOnce(&mut Vec<u8>) -> Result<(), kestrel_proto::EncodeError>,
    ) -> Result<(), Error> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::SessionClosed);
        }
        let Some((to, sealer)) = self
            .link()
            .as_ref()
            .map(|active| (active.server_udp, Arc::clone(&active.sealer)))
        else {
            return Ok(());
        };
        udp::send_message(&self.udp, to, &sealer, stream, write_body)
    }

    fn send_audio(
        &self,
        stream: StreamId,
        sequence: u32,
        timestamp: u32,
        opus: &[u8],
    ) -> Result<(), Error> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(Error::SessionClosed);
        }
        let Some((to, sealer)) = self
            .link()
            .as_ref()
            .map(|active| (active.server_udp, Arc::clone(&active.sealer)))
        else {
            return Ok(());
        };
        udp::send_audio(&self.udp, to, &sealer, stream, sequence, timestamp, opus)
    }

    /// Whether the session is to be left for a new one, which
    /// [`supervise`](Self::supervise) starts without a resume token.
    fn leaves_for_a_new_session(&self) -> bool {
        let leaves = self.new_session.load(Ordering::Relaxed);
        if leaves {
            tracing::info!("leaving the session to start a new one");
        }
        leaves
    }

    /// Follows the microphone field of the server's settings.
    fn apply_microphone(&self, agreed: bool, setting: Option<bool>) {
        if let Some(on) = setting {
            self.microphone.store(agreed && on, Ordering::Relaxed);
        }
    }

    /// Connects, serves the session and reconnects after a lost link until
    /// the window for it runs out or the server ends the session.
    fn supervise(&self, woken: &Receiver<()>) {
        let mut token = None;
        let mut trying_since = Instant::now();
        let mut failure = CloseCause::LinkLost;
        let mut has_streamed = false;
        let cause = loop {
            if self.stopping() {
                break None;
            }
            if self.new_session.swap(false, Ordering::Relaxed) {
                token = None;
            }
            let served = self.establish(token).and_then(|established| {
                token = Some(established.accept.token);
                self.serve(established)
            });
            match served {
                Ok(SessionEnd::Lost(cause)) => {
                    if !self.stopping() {
                        self.send_event(ClientEvent::LinkLost);
                    }
                    has_streamed = true;
                    trying_since = Instant::now();
                    failure = cause;
                }
                // Datagrams that never got through need the user. Ones that
                // did may be back with the Wi-Fi link.
                Err(Attempt::Retry(Some(cause @ CloseCause::UdpBlocked { .. })))
                    if !has_streamed =>
                {
                    break Some(cause);
                }
                Ok(SessionEnd::Closed(cause)) | Err(Attempt::Fatal(cause)) => break Some(cause),
                Err(Attempt::Retry(cause)) => {
                    if let Some(cause) = cause {
                        failure = cause;
                    }
                    let window = if has_streamed {
                        self.config.reconnect_window
                    } else {
                        self.config.connect_window
                    };
                    if trying_since.elapsed() >= window {
                        break Some(failure);
                    }
                    let _ = woken.recv_timeout(RETRY_INTERVAL);
                }
            }
        };
        self.closed.store(true, Ordering::Relaxed);
        if let Some(cause) = cause
            && !self.stopping()
        {
            self.send_event(ClientEvent::Closed(cause));
        }
    }

    /// Runs one connection from TCP connect to `SessionAccept`, pairing
    /// first if the client has no key for the server.
    fn establish(&self, token: Option<SessionToken>) -> Result<Established, Attempt> {
        let config = &self.config;
        let Greeted {
            link,
            link_events,
            welcome,
            transcript,
            mut deadline,
        } = self.greet()?;
        let known_key = *lock(&self.server_key);
        let expected_key = if known_key.is_none() {
            self.expected_key(welcome.server_name.as_deref())?
        } else {
            None
        };
        let (server_key, paired) = if let Some(key) = known_key.or(expected_key) {
            (key, false)
        } else {
            let key = self.pair(&link, &link_events, &transcript)?;
            deadline = Instant::now() + HANDSHAKE_TIMEOUT;
            (key, true)
        };
        let (initiator, init) = Initiator::start(config.keys.secret(), &server_key, &transcript);
        link.send(ControlMessage::AuthInit(AuthMessage { noise: init }));
        let authenticated = match self.next_message(&link_events, deadline) {
            Ok(ControlMessage::AuthResponse(response)) => {
                initiator.finish(&response.noise).map_err(|_| {
                    link.close(
                        CloseReason::AUTH_FAILED,
                        Some("the PC did not prove it holds the key this headset paired with"),
                    );
                    Attempt::Fatal(CloseCause::AuthFailed)
                })
            }
            other => {
                let attempt = refused(&link, other);
                Err(if paired {
                    Attempt::Fatal(pairing_lost(attempt))
                } else {
                    attempt
                })
            }
        };
        let keys = match authenticated {
            Ok(keys) => keys,
            Err(attempt) if expected_key.is_some() && attempt.is_auth_failure() => {
                tracing::info!("{} did not prove a stored key", config.server);
                lock(&self.unproven_keys).push(server_key);
                drop((link, link_events));
                // Each round rules out one stored key, then the client pairs.
                return self.establish(token);
            }
            Err(attempt) => return Err(attempt),
        };
        link.seal(&keys);
        if expected_key.is_some() {
            *lock(&self.server_key) = Some(server_key);
            // The next connection to this address finds the key there.
            if let Err(error) = config.keys.add_server(
                &config.server_address,
                welcome.server_name.as_deref(),
                server_key,
            ) {
                tracing::warn!("the PC's new address is not stored: {error}");
            }
        }
        if paired {
            self.store_server_key(server_key, welcome.server_name.as_deref())
                .inspect_err(|_| {
                    link.close(
                        CloseReason::NORMAL,
                        Some("the headset cannot store the PC's key"),
                    );
                })?;
        }
        link.send(ControlMessage::SessionRequest(SessionRequest {
            udp_port: config.advertised_udp_port.unwrap_or(self.local_udp_port),
            resume: token,
        }));
        let accept = match self.next_message(&link_events, deadline) {
            Ok(ControlMessage::SessionAccept(accept)) => accept,
            other => return Err(refused(&link, other)),
        };
        Ok(Established {
            link,
            link_events,
            keys,
            welcome,
            accept,
        })
    }

    /// Connects over TCP and exchanges `Hello` and `Welcome`.
    fn greet(&self) -> Result<Greeted, Attempt> {
        let config = &self.config;
        let stream = TcpStream::connect_timeout(&config.server, LINK_TIMEOUT).map_err(|error| {
            tracing::debug!("cannot reach {}: {error}", config.server);
            Attempt::Retry(None)
        })?;
        let (link, link_events) = ControlLink::open(stream, Role::Client).map_err(|error| {
            tracing::warn!("cannot start a control connection: {error}");
            Attempt::Retry(None)
        })?;
        let hello = ControlMessage::Hello(self.hello());
        let mut hello_frame = Vec::new();
        hello.encode(&mut hello_frame).map_err(|error| {
            tracing::warn!("cannot encode Hello: {error}");
            Attempt::Fatal(CloseCause::LinkLost)
        })?;
        link.send(hello);
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let (welcome, welcome_frame) = match self.next_event(&link_events, deadline) {
            Ok((ControlMessage::Welcome(welcome), Some(frame)))
                if welcome.version.major == PROTOCOL_MAJOR =>
            {
                (welcome, frame)
            }
            Ok((ControlMessage::Welcome(Welcome { version, .. }), _))
            | Err(Interrupted::Lost(LinkLoss::ForeignVersion(version))) => {
                link.close(CloseReason::VERSION_MISMATCH, None);
                return Err(Attempt::Fatal(CloseCause::VersionMismatch {
                    local: ProtocolVersion::CURRENT,
                    peer: version,
                }));
            }
            other => return Err(refused(&link, other.map(|(message, _)| message))),
        };
        let transcript = noise::transcript(&hello_frame, &welcome_frame);
        Ok(Greeted {
            link,
            link_events,
            welcome,
            transcript,
            deadline,
        })
    }

    /// With [`Pair::IfUnknown`], the next key to expect of a server that
    /// calls itself `name`, or `None` once it proved none of them.
    fn expected_key(&self, name: Option<&str>) -> Result<Option<PublicKey>, Attempt> {
        let config = &self.config;
        if config.pair != Pair::IfUnknown {
            return Ok(None);
        }
        let servers = config.keys.servers().map_err(|error| {
            tracing::error!("{error}");
            Attempt::Fatal(CloseCause::KeyStore(error.to_string()))
        })?;
        let at_address = servers
            .iter()
            .rev()
            .filter(|server| server.was_at(&config.server_address));
        let named = servers
            .iter()
            .rev()
            .filter(|server| name.is_some() && server.name.as_deref() == name);
        let unproven = lock(&self.unproven_keys);
        Ok(config
            .server_key
            .into_iter()
            .chain(at_address.chain(named).map(|server| server.public_key))
            .find(|key| !unproven.contains(key)))
    }

    /// Runs pairing with a new code and returns the server's key. Any
    /// failure is final: a new run needs the user to start pairing again
    /// (protocol.md section 9.3).
    fn pair(
        &self,
        link: &ControlLink,
        link_events: &Receiver<LinkEvent>,
        transcript: &Transcript,
    ) -> Result<PublicKey, Attempt> {
        let failed = |failure: RunFailure| {
            tracing::info!("pairing failed: {failure}");
            link.close(CloseReason::PAIRING_FAILED, Some(&failure.to_string()));
            Attempt::Fatal(CloseCause::PairingFailed(failure.to_string()))
        };
        let code = PairingCode::random().map_err(|error| {
            Attempt::Fatal(CloseCause::PairingFailed(format!(
                "cannot generate a code: {error}"
            )))
        })?;
        let (mut run, start) = ClientRun::start(&code, transcript).map_err(|error| {
            Attempt::Fatal(CloseCause::PairingFailed(format!(
                "cannot generate a key share: {error}"
            )))
        })?;
        self.send_event(ClientEvent::PairingCode(code));
        link.send(ControlMessage::PairStart(start));
        let deadline = Instant::now() + PAIRING_TIMEOUT + HANDSHAKE_TIMEOUT;
        let response = match self.next_message(link_events, deadline) {
            Ok(ControlMessage::PairResponse(response)) => response,
            other => return Err(Attempt::Fatal(pairing_lost(refused(link, other)))),
        };
        let finish = run
            .finish(&response, &self.config.keys.public_key())
            .map_err(failed)?;
        link.send(ControlMessage::PairFinish(finish));
        let complete = match self.next_message(link_events, Instant::now() + HANDSHAKE_TIMEOUT) {
            Ok(ControlMessage::PairComplete(complete)) => complete,
            other => return Err(Attempt::Fatal(pairing_lost(refused(link, other)))),
        };
        run.complete(&complete).map_err(failed)
    }

    /// Stores the key of a server this client just paired with, once
    /// `AuthResponse` has verified (protocol.md section 9.3).
    fn store_server_key(&self, key: PublicKey, name: Option<&str>) -> Result<(), Attempt> {
        self.config
            .keys
            .add_server(&self.config.server_address, name, key)
            .map_err(|error| {
                tracing::error!("{error}");
                Attempt::Fatal(CloseCause::KeyStore(error.to_string()))
            })?;
        *lock(&self.server_key) = Some(key);
        self.send_event(ClientEvent::Paired {
            server_name: name.map(str::to_owned),
        });
        Ok(())
    }

    /// [`control::next_message`] that gives up early when the client is
    /// dropped.
    fn next_message(
        &self,
        link_events: &Receiver<LinkEvent>,
        deadline: Instant,
    ) -> Result<ControlMessage, Interrupted> {
        self.next_event(link_events, deadline)
            .map(|(message, _)| message)
    }

    /// [`control::next_event`] that gives up early when the client is
    /// dropped.
    fn next_event(
        &self,
        link_events: &Receiver<LinkEvent>,
        deadline: Instant,
    ) -> Result<(ControlMessage, Option<Vec<u8>>), Interrupted> {
        loop {
            let slice = deadline.min(Instant::now() + POLL);
            match control::next_event(link_events, slice) {
                Err(Interrupted::Timeout) if !self.stopping() && Instant::now() < deadline => {}
                result => return result,
            }
        }
    }

    /// Publishes the connection, so that the server's clock queries are
    /// answered while it checks UDP before the first `Settings`, and handles control messages until the link
    /// is lost or the session ends.
    fn serve(&self, established: Established) -> Result<SessionEnd, Attempt> {
        let Established {
            link,
            link_events,
            keys,
            welcome,
            accept,
        } = established;
        let server_udp = SocketAddr::new(link.peer().ip(), accept.udp_port);
        lock(&self.server_clock).clear();
        self.last_datagram_ns
            .store(monotonic_ns(), Ordering::Relaxed);
        let epoch = self.epochs.fetch_add(1, Ordering::Relaxed) + 1;
        self.replace_link(Some(ActiveLink {
            control: link,
            server_udp,
            epoch,
            sealer: Arc::new(DatagramSealer::new(
                Direction::ClientToServer,
                &keys.datagram_c2s,
            )),
            datagram_s2c: keys.datagram_s2c.clone(),
            minor: welcome.version.minor.min(self.minor()),
        }));
        let settings = self.first_settings(&link_events, accept.udp_port)?;
        let microphone_agreed = welcome.capabilities.audio.contains(AudioSet::MICROPHONE);
        self.microphone.store(
            microphone_agreed && settings.microphone == Some(true),
            Ordering::Relaxed,
        );
        let minor = welcome.version.minor.min(self.minor());
        self.send_event(ClientEvent::Connected {
            info: SessionInfo {
                server_version: welcome.version,
                server_name: welcome.server_name,
                capabilities: welcome.capabilities,
                settings,
            },
            resumed: accept.resumed,
        });
        if !accept.resumed {
            let wanted = lock(&self.settings_request).for_minor(minor);
            if let Some(active) = &*self.link()
                && !wanted.is_empty()
            {
                active.control.send(ControlMessage::SettingsRequest(wanted));
            }
        }
        let end = loop {
            if self.leaves_for_a_new_session() {
                break SessionEnd::Lost(CloseCause::LinkLost);
            }
            let event = match link_events.recv_timeout(POLL) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => {
                    let silent_since = self.last_datagram_ns.load(Ordering::Relaxed);
                    if Duration::from_nanos(monotonic_ns().saturating_sub(silent_since))
                        > LINK_TIMEOUT
                    {
                        tracing::info!("no datagrams from the server for {LINK_TIMEOUT:?}");
                        break SessionEnd::Lost(CloseCause::LinkLost);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => LinkEvent::Lost(LinkLoss::Closed),
            };
            if let Some(end) = self.apply_link_event(event, microphone_agreed, minor) {
                break end;
            }
        };
        self.microphone.store(false, Ordering::Relaxed);
        self.replace_link(None);
        Ok(end)
    }

    /// Waits for the `Settings` that make a connection usable, or takes the
    /// link down again.
    fn first_settings(
        &self,
        link_events: &Receiver<LinkEvent>,
        udp_port: u16,
    ) -> Result<Settings, Attempt> {
        let received = self.next_message(link_events, Instant::now() + HANDSHAKE_TIMEOUT);
        if let Ok(ControlMessage::Settings(settings)) = &received
            && is_complete(settings)
        {
            return Ok(*settings);
        }
        let active = self
            .replace_link(None)
            .expect("only serve and first_settings clear the link");
        Err(match received {
            Ok(ControlMessage::Close(close)) if close.reason == CloseReason::UDP_BLOCKED => {
                Attempt::Retry(Some(CloseCause::UdpBlocked { port: udp_port }))
            }
            other => refused(&active.control, other),
        })
    }

    /// Handles one event of a running session's control link, and returns
    /// how the session ends if it does.
    fn apply_link_event(
        &self,
        event: LinkEvent,
        microphone_agreed: bool,
        minor: u16,
    ) -> Option<SessionEnd> {
        match event {
            LinkEvent::Message(ControlMessage::Heartbeat) => None,
            LinkEvent::Message(ControlMessage::Settings(settings)) => {
                self.apply_microphone(microphone_agreed, settings.microphone);
                self.send_event(ClientEvent::Settings(settings));
                None
            }
            LinkEvent::Message(ControlMessage::Apps(apps)) if minor >= APPS_MINOR => {
                self.send_event(ClientEvent::Apps(apps));
                None
            }
            LinkEvent::Message(ControlMessage::Close(close)) => Some(close_end(close)),
            LinkEvent::Message(message) | LinkEvent::Greeting(message, _) => {
                tracing::warn!("unexpected control message from the server: {message:?}");
                if let Some(active) = &*self.link() {
                    active.control.close(
                        CloseReason::PROTOCOL_ERROR,
                        Some("unexpected message during the session"),
                    );
                }
                Some(SessionEnd::Lost(CloseCause::LinkLost))
            }
            LinkEvent::Lost(loss) => {
                tracing::info!("control link lost: {loss:?}");
                Some(SessionEnd::Lost(CloseCause::LinkLost))
            }
        }
    }

    /// Answers clock queries, rebuilds frames and sends feedback until the
    /// client is dropped.
    fn receive_loop(
        &self,
        frames: &[SyncSender<ReceivedFrame>; 2],
        audio: SyncSender<AudioPacket>,
    ) {
        let mut receiver = DatagramReceiver {
            core: self,
            audio,
            reassembler: Reassembler::new(self.config.frame_deadline),
            loss: LossTracker::new(),
            samples: Vec::with_capacity(MAX_SAMPLES),
            media_received: 0,
            epoch: 0,
            link_version: 0,
            cached_link: None,
            opener: None,
            outcomes: Vec::with_capacity(8),
            pending_outcomes: Vec::with_capacity(8),
        };
        let mut batch = RecvBatch::new(32);
        let mut read_timeout = None;
        let mut published_stats = [ReassemblyStats::default(); 2];
        while !self.stopping() {
            let until_deadline = if receiver.reassembler.has_pending() {
                let now = Instant::now();
                receiver
                    .reassembler
                    .next_deadline()
                    .map_or(POLL, |deadline| deadline.saturating_duration_since(now))
            } else {
                POLL
            };
            // Whole milliseconds, so the timeout rarely changes during a
            // burst of shards and costs no extra system call per datagram.
            let timeout = Some(Duration::from_millis(
                u64::try_from(until_deadline.as_millis())
                    .unwrap_or(u64::MAX)
                    .clamp(1, u64::try_from(POLL.as_millis()).unwrap_or(u64::MAX)),
            ));
            if timeout != read_timeout && self.udp.set_read_timeout(timeout).is_ok() {
                read_timeout = timeout;
            }
            match batch.recv(&self.udp) {
                Ok(count) if count > 0 => {
                    let now_ns = monotonic_ns();
                    let now = Instant::now();
                    #[allow(clippy::cast_possible_truncation)]
                    let received_us = (now_ns / 1000) as u32;
                    receiver.sync_link();
                    let mut authenticated = false;
                    batch.for_each(|datagram, from| {
                        if receiver.receive(datagram, from, now, now_ns, received_us) {
                            authenticated = true;
                        }
                        if !receiver.outcomes.is_empty() {
                            receiver.handle_outcomes(frames, now);
                        }
                    });
                    if authenticated {
                        self.last_datagram_ns.store(now_ns, Ordering::Relaxed);
                    }
                    if receiver.reassembler.has_pending() {
                        receiver.reassembler.expire(now, &mut receiver.outcomes);
                        if !receiver.outcomes.is_empty() {
                            receiver.handle_outcomes(frames, now);
                        }
                    }
                }
                Ok(_) => {}
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    receiver.sync_link();
                    if receiver.reassembler.has_pending() {
                        let now = Instant::now();
                        receiver.reassembler.expire(now, &mut receiver.outcomes);
                        if !receiver.outcomes.is_empty() {
                            receiver.handle_outcomes(frames, now);
                        }
                    }
                }
                Err(error) => tracing::debug!("datagram receive failed: {error}"),
            }
            let stats = receiver.reassembler.stats();
            if stats != published_stats {
                published_stats = stats;
                self.reassembly[0].store(stats[0]);
                self.reassembly[1].store(stats[1]);
            }
        }
    }
}

struct CachedLink {
    server_udp: SocketAddr,
    sealer: Arc<DatagramSealer>,
}

/// State of the datagram receiver thread.
struct DatagramReceiver<'a> {
    core: &'a ClientCore,
    audio: SyncSender<AudioPacket>,
    reassembler: Reassembler,
    loss: LossTracker,
    samples: Vec<ReceiveSample>,
    media_received: u64,
    epoch: u64,
    link_version: u64,
    cached_link: Option<CachedLink>,
    /// Opens the current connection's datagrams.
    opener: Option<DatagramOpener>,
    outcomes: Vec<Outcome>,
    pending_outcomes: Vec<Outcome>,
}

impl DatagramReceiver<'_> {
    fn sync_link(&mut self) {
        let version = self.core.link_version.load(Ordering::Acquire);
        if version != self.link_version {
            self.refresh_link();
        }
    }

    #[cold]
    fn refresh_link(&mut self) {
        let guard = self.core.link();
        let version = self.core.link_version.load(Ordering::Acquire);
        self.link_version = version;
        let Some(active) = guard.as_ref() else {
            self.cached_link = None;
            return;
        };
        let new_link =
            (active.epoch != self.epoch).then(|| (active.datagram_s2c.clone(), active.minor));
        let epoch = active.epoch;
        self.cached_link = Some(CachedLink {
            server_udp: active.server_udp,
            sealer: Arc::clone(&active.sealer),
        });
        drop(guard);
        if let Some((key, minor)) = new_link {
            self.epoch = epoch;
            self.opener = Some(DatagramOpener::new(Direction::ServerToClient, &key));
            self.reassembler.reset(minor);
            self.loss = LossTracker::new();
            self.samples.clear();
        }
    }

    fn receive(
        &mut self,
        datagram: &mut [u8],
        from: SocketAddr,
        now: Instant,
        now_ns: u64,
        received_us: u32,
    ) -> bool {
        let Some(link) = self.cached_link.as_ref() else {
            return false;
        };
        let server_udp = link.server_udp;
        if from.ip() != server_udp.ip() {
            return false;
        }
        let Some(datagrams) = self.opener.as_mut() else {
            return false;
        };
        let (header, payload) = match datagrams.open(datagram) {
            Ok(authenticated) => authenticated,
            Err(Dropped::TooManyFailures) => {
                tracing::warn!("too many datagrams from the server failed to decrypt");
                if let Some(active) = &*self.core.link() {
                    active.control.close(
                        CloseReason::PROTOCOL_ERROR,
                        Some("too many datagrams failed to decrypt"),
                    );
                }
                return false;
            }
            Err(dropped) => {
                tracing::trace!("dropped a datagram from the server: {dropped:?}");
                return false;
            }
        };
        match header {
            Header::Media(header) => {
                if let Some(eye) = Eye::from_stream(header.stream)
                    && self.core.keyframe_requested[eye.index()].swap(false, Ordering::Relaxed)
                {
                    self.reassembler.keyframe_requested(eye, now);
                }
                self.loss.record(header.counter);
                self.media_received += 1;
                if self.media_received.is_multiple_of(SAMPLE_EVERY)
                    && self.samples.len() < MAX_SAMPLES
                {
                    self.samples.push(ReceiveSample {
                        counter: header.counter,
                        time_us: received_us,
                    });
                }
                let clock = &self.core.config.clock;
                self.reassembler
                    .push(&header, payload, now, || clock.now(), &mut self.outcomes);
            }
            Header::Audio(header) => {
                self.loss.record(header.counter);
                if header.stream == StreamId::AUDIO_OUTPUT {
                    let packet = AudioPacket {
                        sequence: header.sequence,
                        timestamp: header.timestamp,
                        opus: payload.to_vec(),
                    };
                    if let Err(TrySendError::Full(packet)) = self.audio.try_send(packet) {
                        tracing::debug!("audio packet {} not taken by the app", packet.sequence);
                    }
                }
            }
            Header::Message(header) => {
                self.loss.record(header.counter);
                match header.stream {
                    StreamId::CLOCK_SYNC => {
                        let received = self.core.config.clock.now();
                        self.answer_clock_query(payload, received, now_ns);
                    }
                    StreamId::INPUT => {
                        for record in input::decode(payload).map_while(Result::ok) {
                            if let InputRecord::Haptics(haptics) = record {
                                self.core.send_event(ClientEvent::Haptics(haptics));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        true
    }

    fn answer_clock_query(&self, payload: &[u8], received: i64, now_ns: u64) {
        let Ok(ClockSync::Query { server_send_ns }) = ClockSync::decode(payload) else {
            return;
        };
        let response = ClockSync::Response {
            server_send_ns,
            client_receive: received,
            client_send: self.core.config.clock.now(),
        };
        let Some(link) = self.cached_link.as_ref() else {
            return;
        };
        let sent = udp::send_message(
            &self.core.udp,
            link.server_udp,
            &link.sealer,
            StreamId::CLOCK_SYNC,
            |body| {
                response.encode(body);
                Ok(())
            },
        );
        if let Err(error) = sent {
            tracing::debug!("clock sync answer not sent: {error}");
        }
        if let Ok(ahead) = i64::try_from(i128::from(received) - i128::from(server_send_ns)) {
            lock(&self.core.server_clock).push(now_ns, ahead, ahead);
        }
    }

    fn handle_outcomes(&mut self, frames: &[SyncSender<ReceivedFrame>; 2], now: Instant) {
        while !self.outcomes.is_empty() {
            let mut batch = mem::take(&mut self.pending_outcomes);
            mem::swap(&mut self.outcomes, &mut batch);
            for outcome in batch.drain(..) {
                match outcome {
                    Outcome::Delivered(frame) => {
                        let (eye, times) = (frame.eye, frame.frame_times());
                        if let Err(TrySendError::Full(frame)) = frames[eye.index()].try_send(frame)
                        {
                            tracing::debug!("frame {} not taken by the app", frame.frame_index);
                            self.reassembler.not_taken(
                                eye,
                                frame.frame_index,
                                frame.metadata.reference_of(frame.frame_index),
                                now,
                                &mut self.outcomes,
                            );
                        }
                        self.send_feedback(times);
                    }
                    Outcome::Dropped {
                        eye,
                        frame_index,
                        first_shard_received,
                    } => self.send_feedback(FrameTimes {
                        stream: eye.stream(),
                        frame_index,
                        first_shard_received: NonZeroI64::new(first_shard_received),
                        reassembled: None,
                        decode_start: None,
                        decode_end: None,
                        composited: None,
                        displayed: None,
                    }),
                    Outcome::RequestRecovery {
                        eye,
                        frame_index,
                        reference,
                    } => {
                        let _ = self.core.send_control(ControlMessage::RecoveryRequest(
                            RecoveryRequest {
                                stream: eye.stream(),
                                frame_index: Some(frame_index),
                                reference,
                            },
                        ));
                    }
                }
            }
            self.pending_outcomes = batch;
        }
    }

    /// Sends the per-frame feedback datagram of protocol.md section 7.
    fn send_feedback(&mut self, times: FrameTimes) {
        if self.core.closed.load(Ordering::Relaxed) {
            return;
        }
        let Some(link) = self.cached_link.as_ref() else {
            return;
        };
        let to = link.server_udp;
        let sealer = Arc::clone(&link.sealer);
        let loss = self.loss.report();
        let samples = &mut self.samples;
        let sent = udp::send_message(&self.core.udp, to, &sealer, StreamId::FEEDBACK, |body| {
            if let Some(loss) = loss {
                FeedbackRecord::Loss(loss).encode(body)?;
            }
            if !samples.is_empty() {
                let record = FeedbackRecord::ReceiveTimes(mem::take(samples));
                let encoded = record.encode(body);
                if let FeedbackRecord::ReceiveTimes(mut taken) = record {
                    taken.clear();
                    *samples = taken;
                }
                encoded?;
            }
            FeedbackRecord::FrameTimes(times).encode(body)
        });
        if let Err(error) = sent {
            tracing::debug!("feedback not sent: {error}");
        }
    }
}

/// What a `Close` from the server means for the session. Any reason but
/// `NORMAL` ends only the connection, and the client tries to resume.
fn close_end(close: Close) -> SessionEnd {
    tracing::info!("server closed the link: {close:?}");
    let reason = close.reason;
    let cause = CloseCause::Peer {
        reason,
        detail: close.message,
    };
    match reason {
        CloseReason::NORMAL => SessionEnd::Closed(cause),
        CloseReason::STOPPED => SessionEnd::Lost(cause),
        _ => SessionEnd::Lost(CloseCause::LinkLost),
    }
}

/// What a handshake that did not get the message it waited for means.
fn refused(link: &ControlLink, received: Result<ControlMessage, Interrupted>) -> Attempt {
    match received {
        Ok(ControlMessage::Close(close)) => match (close.reason, close.version) {
            (CloseReason::VERSION_MISMATCH, Some(peer)) => {
                Attempt::Fatal(CloseCause::VersionMismatch {
                    local: ProtocolVersion::CURRENT,
                    peer,
                })
            }
            (CloseReason::BUSY | CloseReason::STOPPED, _) => {
                Attempt::Retry(Some(CloseCause::Peer {
                    reason: close.reason,
                    detail: close.message,
                }))
            }
            (reason, _) => Attempt::Fatal(CloseCause::Peer {
                reason,
                detail: close.message,
            }),
        },
        Ok(message) => {
            tracing::warn!("unexpected control message in the handshake: {message:?}");
            link.close(
                CloseReason::PROTOCOL_ERROR,
                Some("unexpected message during the handshake"),
            );
            Attempt::Retry(None)
        }
        Err(interrupted) => {
            tracing::debug!("handshake ended: {interrupted:?}");
            Attempt::Retry(None)
        }
    }
}

/// What ends a pairing run that did not get the message it waited for.
/// Pairing never retries on its own, so every outcome is final.
fn pairing_lost(attempt: Attempt) -> CloseCause {
    match attempt {
        Attempt::Fatal(cause) | Attempt::Retry(Some(cause)) => cause,
        Attempt::Retry(None) => {
            CloseCause::PairingFailed("the connection was lost during pairing".into())
        }
    }
}
