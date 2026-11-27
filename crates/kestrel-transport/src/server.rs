//! The PC side: accepts headsets, keeps their sessions through link loss and
//! sends them video.

use std::cell::RefCell;
use std::io::{self, ErrorKind};
use std::mem;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{
    self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError,
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kestrel_fec::ReusableEncoder;
use kestrel_proto::clock::ClockSync;
use kestrel_proto::control::{
    Apps, AudioSet, AuthMessage, BitrateMode, Capabilities, CloseReason, ControlMessage, FecSet,
    GazeOffset, Hello, PairStart, ProtocolVersion, SessionAccept, SessionRequest, SessionToken,
    Settings, StartApp, Thousandths, Welcome,
};
use kestrel_proto::datagram::{Header, ShardHeader, StreamId, TAG_LEN};
use kestrel_proto::feedback::{self, FeedbackRecord};
use kestrel_proto::frame::{Foveation, FrameFlags, FrameMetadata, FramePayload};
use kestrel_proto::input::{self, Haptics, InputRecord};
use kestrel_proto::{Fov, PROTOCOL_MAJOR, PROTOCOL_MINOR, Pose};

use crate::client::AudioPacket;
use crate::clock::{self, ClockOffset, MinWindow};
use crate::congestion::{Congestion, CongestionState};
use crate::control::{self, ControlLink, Interrupted, LinkEvent, LinkLoss, Role};
use crate::keys::{PublicKey, ServerKeys};
use crate::noise::{self, ConnectionKeys, Responder, Transcript};
use crate::pairing::{PairingCode, PairingError, PairingRequest, RunFailure, ServerRun};
use crate::parity::ParityBounds;
use crate::seal::{DatagramOpener, DatagramSealer, Direction, Dropped};
use crate::time::{self, monotonic_ns};
use crate::udp::{self, RecvBatch, SEND_BATCH_SIZE};
use crate::{
    APPS_MINOR, CloseCause, Error, Eye, HANDSHAKE_TIMEOUT, LINK_TIMEOUT, MAX_BLOCK_SHARDS,
    MAX_SHARD_PAYLOAD, PAIRING_TIMEOUT, UDP_CHECK_TIMEOUT, is_complete, lock, spawn,
};

/// Events queued for the application before new ones are dropped.
const EVENT_QUEUE: usize = 1024;

/// Handshakes running at once; further connections are closed unanswered.
const MAX_HANDSHAKES: usize = 4;

const POLL: Duration = Duration::from_millis(100);

/// The minor version from which a client waits for the UDP check before
/// `Settings` (protocol.md section 4.8).
const UDP_CHECK_SINCE_MINOR: u16 = 11;

/// How often the server sends clock queries during the UDP check. The
/// client can miss the first ones, which may overtake `SessionAccept`.
const UDP_CHECK_QUERY_INTERVAL: Duration = Duration::from_millis(20);

/// The least bitrate a client may ask for.
const LEAST_REQUESTED_BITRATE_BPS: u64 = 1_000_000;

/// Server settings. [`ServerConfig::new`] fills in defaults; change fields
/// after it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ServerConfig {
    /// TCP address to listen on. The UDP socket binds the same IP.
    pub listen: SocketAddr,
    /// UDP port to bind, or 0 for any free port.
    pub udp_port: u16,
    /// UDP port named to clients, when they reach the server's UDP socket
    /// through another port, for example through port forwarding.
    pub advertised_udp_port: Option<u16>,
    /// Shown in the headset's server list.
    pub name: Option<String>,
    /// Supported codecs, FEC schemes and tracking features. Each session
    /// uses the intersection with its client's.
    pub capabilities: Capabilities,
    /// Bytes of frame payload per datagram. Even, and at most 1400 so that a
    /// datagram fits a 1500-byte MTU.
    pub shard_payload: usize,
    /// Least parity shards per data shard, from 0.0 to 1.0. Between this
    /// and [`max_parity_ratio`](Self::max_parity_ratio) the parity follows
    /// the loss the client reports; equal values fix it. This and the
    /// fields up to [`min_bitrate_bps`](Self::min_bitrate_bps) are what
    /// each session starts with, rounded to thousandths. A client can
    /// change them during the session
    /// ([`ServerSession::answer_settings_request`]).
    pub min_parity_ratio: f32,
    /// Most parity shards per data shard, from `min_parity_ratio` to 1.0.
    pub max_parity_ratio: f32,
    /// Share of the frame interval, from 0.0 to 1.0, over which a frame of
    /// the bitrate's per-frame size is sent. A smaller frame takes a
    /// proportionally shorter time, a larger one the same time. 0.0 sends
    /// each frame at once.
    pub pacing: f32,
    /// Least bitrate of each eye in adaptive bitrate mode, in bit/s. The
    /// settings' bitrate is the most.
    pub min_bitrate_bps: u64,
    /// How long a session waits for its client to come back after the link
    /// is lost.
    pub grace_period: Duration,
    /// The PC's key and its paired headsets.
    pub keys: ServerKeys,
    /// What a headset that asks to pair is told while pairing is off.
    pub pairing_off_detail: String,
    /// The minor protocol version to offer, at most
    /// [`PROTOCOL_MINOR`](kestrel_proto::PROTOCOL_MINOR). Each session uses
    /// the lower of this and its client's. Tests lower it to stand in for
    /// an older server.
    pub protocol_minor: u16,
}

impl ServerConfig {
    #[must_use]
    pub fn new(listen: SocketAddr, capabilities: Capabilities, keys: ServerKeys) -> Self {
        Self {
            listen,
            udp_port: 0,
            advertised_udp_port: None,
            name: None,
            capabilities,
            shard_payload: 1200,
            min_parity_ratio: 0.1,
            max_parity_ratio: 0.1,
            pacing: 0.25,
            min_bitrate_bps: 10_000_000,
            grace_period: Duration::from_secs(30),
            keys,
            pairing_off_detail: "Pairing is off on this PC.".into(),
            protocol_minor: PROTOCOL_MINOR,
        }
    }

    fn fec(&self) -> Result<kestrel_fec::Config, Error> {
        if !(0.0..=1.0).contains(&self.min_parity_ratio)
            || !(self.min_parity_ratio..=1.0).contains(&self.max_parity_ratio)
        {
            return Err(Error::Config(
                "parity ratios must be within 0.0 and 1.0, the least first",
            ));
        }
        if !(0.0..=1.0).contains(&self.pacing) {
            return Err(Error::Config("pacing must be within 0.0 and 1.0"));
        }
        if self.min_bitrate_bps == 0 {
            return Err(Error::Config("the least bitrate must be above 0"));
        }
        let smallest_frame = FramePayload {
            block_count: 1,
            metadata: FrameMetadata {
                display_time: 0,
                view_pose: Pose::default(),
                fov: Fov::default(),
                flags: FrameFlags::empty(),
                reference: Some(0),
                foveation: Some(Foveation::IDENTITY),
            },
            bitstream: &[],
        };
        // The first shard holds the frame prefix and metadata (protocol.md
        // section 5.3).
        if !(smallest_frame.encoded_len()..=MAX_SHARD_PAYLOAD).contains(&self.shard_payload) {
            return Err(Error::Config(
                "shard payload must be within 112 and 1400 bytes",
            ));
        }
        if self.protocol_minor > PROTOCOL_MINOR {
            return Err(Error::Config(
                "the protocol minor version must be at most this build's",
            ));
        }
        fec_config(self.shard_payload, self.max_parity_ratio)
            .map_err(|_| Error::Config("shard payload must be even"))
    }
}

/// FEC blocks of `shard_payload`-byte shards with room for `max_parity`
/// parity shards per data shard.
fn fec_config(
    shard_payload: usize,
    max_parity: f32,
) -> Result<kestrel_fec::Config, kestrel_fec::ConfigError> {
    // Keeps k + ceil(k * ratio) below MAX_BLOCK_SHARDS, with one shard to
    // spare for rounding.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let max_data_shards = (f32::from(MAX_BLOCK_SHARDS - 1) / (1.0 + max_parity)).floor() as u16;
    kestrel_fec::Config::new(shard_payload, max_data_shards)
}

/// Listens for headsets. Dropping it ends every session.
#[derive(Debug)]
pub struct Server {
    core: Arc<ServerCore>,
    incoming: Receiver<Result<Incoming, Error>>,
    tcp_addr: SocketAddr,
    threads: Vec<JoinHandle<()>>,
}

impl Server {
    /// Binds the TCP listener and the UDP socket and starts accepting.
    ///
    /// # Errors
    ///
    /// Fails if the configuration is invalid or a socket cannot be bound.
    pub fn bind(config: ServerConfig) -> Result<Self, Error> {
        let listener = TcpListener::bind(config.listen)?;
        Self::from_listener(listener, config)
    }

    /// Like [`bind`](Self::bind), but accepts headsets on `listener`, which
    /// must be in blocking mode, instead of binding
    /// [`ServerConfig::listen`]. The UDP socket binds the listener's IP.
    ///
    /// # Errors
    ///
    /// Fails if the configuration is invalid or the UDP socket cannot be
    /// bound.
    pub fn from_listener(listener: TcpListener, config: ServerConfig) -> Result<Self, Error> {
        let fec = config.fec()?;
        let tcp_addr = listener.local_addr()?;
        let udp = udp::bind(SocketAddr::new(tcp_addr.ip(), config.udp_port))?;
        udp.set_read_timeout(Some(POLL))?;
        let core = Arc::new(ServerCore {
            config,
            fec,
            udp_port: udp.local_addr()?.port(),
            udp,
            slot: Mutex::new(Slot::Empty),
            ended: Mutex::new(None),
            stopping: AtomicBool::new(false),
            handshakes: AtomicUsize::new(0),
            pairing: Mutex::new(None),
            pairing_busy: AtomicBool::new(false),
        });
        let (sender, incoming) = mpsc::channel();
        let threads = vec![
            spawn("kestrel-server-accept", {
                let core = Arc::clone(&core);
                move || accept_loop(&listener, &core, &sender)
            })?,
            spawn("kestrel-server-udp", {
                let core = Arc::clone(&core);
                move || receive_loop(&core)
            })?,
        ];
        Ok(Self {
            core,
            incoming,
            tcp_addr,
            threads,
        })
    }

    /// The TCP address headsets connect to.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.tcp_addr
    }

    /// The bound UDP address.
    #[must_use]
    pub fn udp_addr(&self) -> SocketAddr {
        SocketAddr::new(self.tcp_addr.ip(), self.core.udp_port)
    }

    /// Waits for a headset that asks for a new session. Headsets that resume
    /// a session rejoin it without passing through here, and a headset that
    /// connects while a session is streaming is turned away as busy.
    ///
    /// # Errors
    ///
    /// Returns [`Error::VersionMismatch`] for a headset with another major
    /// version, which has been turned away; call `accept` again for the next
    /// headset. Returns [`Error::ServerStopped`] if the listener failed.
    pub fn accept(&self) -> Result<Incoming, Error> {
        self.incoming.recv().map_err(|_| Error::ServerStopped)?
    }

    /// Turns pairing on until the returned receiver is dropped. Each headset
    /// that asks to pair arrives there as a [`PairingRequest`], one at a
    /// time. While pairing is off, headsets that ask are told
    /// [`ServerConfig::pairing_off_detail`].
    #[must_use]
    pub fn accept_pairing(&self) -> Receiver<PairingRequest> {
        let (requests, receiver) = mpsc::channel();
        *lock(&self.core.pairing) = Some(requests);
        receiver
    }

    /// Like [`accept`](Self::accept), but returns `Ok(None)` if no headset
    /// arrives within `timeout`.
    ///
    /// # Errors
    ///
    /// As [`accept`](Self::accept).
    pub fn accept_timeout(&self, timeout: Duration) -> Result<Option<Incoming>, Error> {
        match self.incoming.recv_timeout(timeout) {
            Ok(incoming) => incoming.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Error::ServerStopped),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.core.stopping.store(true, Ordering::Relaxed);
        let wake = match self.tcp_addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
            ip => ip,
        };
        let _ = TcpStream::connect_timeout(&SocketAddr::new(wake, self.tcp_addr.port()), POLL);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        let active = match &*self.core.slot() {
            Slot::Active(session) => Some(Arc::clone(session)),
            _ => None,
        };
        if let Some(session) = active {
            session.end(
                None,
                Some((CloseReason::STOPPED, "the server is shutting down")),
            );
        }
    }
}

/// A headset that authenticated and asked for a new session. Dropping it
/// tells the headset that the server is stopping, so it tries again.
/// [`decline`](Self::decline) turns it away for good.
#[derive(Debug)]
pub struct Incoming {
    core: Arc<ServerCore>,
    link: Option<(ControlLink, Receiver<LinkEvent>)>,
    keys: ConnectionKeys,
    client_key: PublicKey,
    hello: Hello,
    capabilities: Capabilities,
    peer: SocketAddr,
    client_udp: SocketAddr,
    max_bitrate_bps: Option<u64>,
}

impl Incoming {
    /// Lets the client ask for a bitrate up to `max_bitrate_bps`, where that
    /// is above the bitrate of the settings the session starts with.
    #[must_use]
    pub fn with_max_bitrate(mut self, max_bitrate_bps: u64) -> Self {
        self.max_bitrate_bps = Some(max_bitrate_bps);
        self
    }

    /// The headset's `Hello`: its capabilities, name, view size, refresh
    /// rates and eye views, without the fields this server's minor version
    /// lacks.
    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// What both sides support.
    #[must_use]
    pub fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    /// The headset's control connection address.
    #[must_use]
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer
    }

    /// The headset's static key, which it proved it holds.
    #[must_use]
    pub fn client_key(&self) -> PublicKey {
        self.client_key
    }

    /// Starts the session with `settings`, which must set the fields of
    /// protocol 1.0 and name a codec from
    /// [`capabilities`](Self::capabilities). The microphone field is set
    /// only, and should be, when the audio set has [`AudioSet::MICROPHONE`].
    /// The least bitrate, pacing and parity default to the
    /// [`ServerConfig`]'s. The settings' bitrate is the most a client may
    /// ask for, unless [`with_max_bitrate`](Self::with_max_bitrate) raised
    /// it. Returns the session and the channel of its events, which
    /// disconnects after the session ends.
    ///
    /// With a client of protocol 1.11 or later, blocks until a datagram has
    /// crossed UDP both ways, for up to 3 s.
    ///
    /// # Errors
    ///
    /// Fails on incomplete or unsupported settings, which turns the headset
    /// away, if a thread cannot be started, with [`Error::UdpBlocked`] if no
    /// datagram gets through, or with [`Error::SessionClosed`] if the headset
    /// leaves meanwhile.
    pub fn accept(
        self,
        settings: Settings,
    ) -> Result<(ServerSession, Receiver<ServerEvent>), Error> {
        match self.first_settings(settings) {
            Ok(settings) => self.start(settings),
            Err(error) => {
                self.decline(&error.to_string());
                Err(error)
            }
        }
    }

    /// Turns the headset away for the reason `detail`, which it shows the
    /// user.
    pub fn decline(mut self, detail: &str) {
        self.turn_away(CloseReason::NORMAL, detail);
    }

    fn turn_away(&mut self, reason: CloseReason, detail: &str) {
        if let Some((link, _)) = self.link.take() {
            link.close(reason, Some(detail));
            let mut slot = self.core.slot();
            if matches!(*slot, Slot::Pending) {
                *slot = Slot::Empty;
            }
        }
    }

    /// `settings` with the [`ServerConfig`]'s defaults, if a session can
    /// start with them.
    fn first_settings(&self, settings: Settings) -> Result<Settings, Error> {
        check_settings(&settings, &self.capabilities)?;
        if !is_complete(&settings) {
            return Err(Error::Settings("the first settings must set every field"));
        }
        let config = &self.core.config;
        let mut settings = Settings {
            min_bitrate_bps: Some(config.min_bitrate_bps),
            pacing: Some(Thousandths::from_ratio(config.pacing)),
            min_parity: Some(Thousandths::from_ratio(config.min_parity_ratio)),
            max_parity: Some(Thousandths::from_ratio(config.max_parity_ratio)),
            ..Settings::default()
        }
        .merged(settings);
        check_order(&Settings {
            min_bitrate_bps: None,
            ..settings
        })?;
        // A bitrate below the configured least lowers the least.
        put_in_order(
            (&mut settings.min_bitrate_bps, false),
            (&mut settings.bitrate_bps, false),
        );
        Ok(settings)
    }

    fn start(
        mut self,
        settings: Settings,
    ) -> Result<(ServerSession, Receiver<ServerEvent>), Error> {
        let start_bitrate_bps = settings
            .bitrate_bps
            .unwrap_or(self.core.config.min_bitrate_bps);
        let max_bitrate_bps = self
            .max_bitrate_bps
            .map_or(start_bitrate_bps, |most| most.max(start_bitrate_bps));
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(|error| Error::Io(io::Error::other(error)))?;
        let Some((link, link_events)) = self.link.take() else {
            return Err(Error::SessionClosed);
        };
        let (events, receiver) = mpsc::sync_channel(EVENT_QUEUE);
        let session = Arc::new(SessionCore {
            server: Arc::clone(&self.core),
            token: SessionToken(token),
            minor: self
                .hello
                .version
                .minor
                .min(self.core.config.protocol_minor),
            hello: self.hello.clone(),
            capabilities: self.capabilities,
            client_key: self.client_key,
            events,
            state: Mutex::new(LinkState::Lost {
                since: Instant::now(),
                udp_blocked: false,
            }),
            link_changed: Condvar::new(),
            opener: Mutex::new(None),
            frame_indexes: [AtomicU32::new(0), AtomicU32::new(0)],
            clock: Mutex::new(MinWindow::new()),
            last_datagram_ns: AtomicU64::new(0),
            settings: Mutex::new(settings),
            start_bitrate_bps,
            apps: Mutex::new(None),
            max_bitrate_bps,
            generations: AtomicU64::new(0),
            congestion: Mutex::new(Congestion::new()),
        });
        let generation = session
            .connect(link, &self.keys, self.client_udp, false)
            .ok_or(Error::SessionClosed)?;
        *self.core.slot() = Slot::Active(Arc::clone(&session));
        spawn("kestrel-session-timer", {
            let session = Arc::clone(&session);
            move || session.run_timer()
        })?;
        spawn("kestrel-session-control", {
            let session = Arc::clone(&session);
            move || session.dispatch(&link_events, generation)
        })?;
        session.wait_until_ready()?;
        Ok((ServerSession { core: session }, receiver))
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        self.turn_away(CloseReason::STOPPED, "the server is shutting down");
    }
}

/// What a session reports to the server.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "events are few per frame, and hand joints are the only large input"
)]
pub enum ServerEvent {
    Input(InputRecord),
    Feedback(FeedbackRecord),
    /// The client could not decode a frame of `eye` and drops that eye's
    /// frames until a keyframe or, if `reference` is set, a frame that
    /// references `reference` alone (protocol.md section 4.11).
    RecoveryRequested {
        eye: Eye,
        /// The first frame the client could not decode.
        frame_index: Option<u32>,
        /// The last frame the client passed to its decoder.
        reference: Option<u32>,
    },
    /// A packet of the microphone stream, in the order it arrived. Only a
    /// session whose audio set has [`AudioSet::MICROPHONE`] and whose
    /// settings turn the microphone on passes them.
    Microphone(AudioPacket),
    /// The user changed a setting on the headset. Answer with
    /// [`ServerSession::send_settings`].
    SettingsRequested(Settings),
    /// The user chose an app on the headset, by its id in the last
    /// [`ServerSession::send_apps`].
    StartAppRequested(String),
    /// No control frame, or no datagram from the client, for 2 s. Frames
    /// are dropped until the client resumes or the grace period ends.
    LinkLost,
    /// The client came back within the grace period. Make the next frame of
    /// each eye a keyframe.
    Resumed,
    /// The session ended. No events follow.
    Closed(CloseCause),
}

/// One headset's session. Dropping it tells the headset that the server is
/// stopping, so it tries to reconnect. [`end`](Self::end) ends it for good.
#[derive(Debug)]
pub struct ServerSession {
    core: Arc<SessionCore>,
}

impl ServerSession {
    /// The headset's `Hello`.
    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.core.hello
    }

    /// What both sides support.
    #[must_use]
    pub fn capabilities(&self) -> Capabilities {
        self.core.capabilities
    }

    /// The protocol minor version of the session: the lower of the
    /// client's and the server's.
    #[must_use]
    pub fn protocol_minor(&self) -> u16 {
        self.core.minor
    }

    /// Sends one eye's encoded frame and returns its frame index, which
    /// feedback and recovery requests refer to. The frame is split into
    /// shards with parity as configured. The metadata's reference is left
    /// out for a client older than protocol 1.2, and its foveation for one
    /// older than 1.6. While the link is lost the frame is dropped.
    ///
    /// # Errors
    ///
    /// Fails if the session has ended, the frame needs more than 255 FEC
    /// blocks, or the socket rejects a datagram.
    pub fn send_frame(
        &self,
        eye: Eye,
        metadata: &FrameMetadata,
        bitstream: &[u8],
    ) -> Result<u32, Error> {
        let session = &self.core;
        let server = &session.server;
        let frame_index = session.frame_indexes[eye.index()].fetch_add(1, Ordering::Relaxed);
        let Some((to, sealer)) = session.client_udp()? else {
            return Ok(frame_index);
        };
        let mut payload = FramePayload {
            block_count: 0,
            metadata: *metadata,
            bitstream,
        };
        if session.minor < 2 {
            payload.metadata.reference = None;
        }
        if session.minor < 6 {
            payload.metadata.foveation = None;
        }
        let model = session.rate_model();
        let len = payload.encoded_len();
        payload.block_count =
            u8::try_from(model.fec.block_count(len)).map_err(|_| Error::FrameTooLarge { len })?;
        with_send_scratch(|scratch| {
            scratch.frame_bytes.clear();
            scratch.frame_bytes.reserve(len);
            payload.encode(&mut scratch.frame_bytes)?;
            let shards = encoder_for(&mut scratch.encoder, model.fec)
                .encode_with(&scratch.frame_bytes, |data| model.parity_count(data))
                .map_err(|_| Error::FrameTooLarge { len })?;
            // Keyframes and recovery frames are larger than the frames around
            // them, so the queue they build says nothing about the path.
            let burst = metadata.reference_of(frame_index) != Some(frame_index.wrapping_sub(1));
            let mut pacer = Pacer::new(model.spread(len), shards.len());
            let datagram_len = usize::from(ShardHeader::LEN) + server.fec.shard_payload() + TAG_LEN;
            let mut first_error = None;
            let mut pending = shards.iter();
            let mut pos = 0usize;
            while pos < shards.len() {
                let (end, now_ns) = pacer.wait_and_batch(pos);
                let batch_len = end - pos;
                // Reserve counters after pacing so concurrent senders (e.g.
                // the other eye, audio, clock sync) do not get ahead of
                // unsent shards and trigger phantom gaps in LossTracker.
                let mut reserved = sealer
                    .reserve_batch(batch_len)
                    .map_err(|_| Error::CountersExhausted)?;
                scratch.batch_bytes.clear();
                scratch.batch_bytes.reserve(batch_len * datagram_len);
                scratch.batch_ranges.clear();
                scratch.sent_records.clear();
                let send_time_us = time::monotonic_us_from_ns(now_ns);
                for shard in pending.by_ref().take(batch_len) {
                    let Some(slot) = reserved.next_slot() else {
                        return Err(Error::CountersExhausted);
                    };
                    let counter = slot.counter;
                    let start = scratch.batch_bytes.len();
                    ShardHeader {
                        stream: eye.stream(),
                        counter,
                        frame_index,
                        block_index: shard.meta.block,
                        shard_index: shard.meta.index,
                        data_shards: shard.meta.data_count,
                        parity_shards: shard.meta.parity_count,
                        send_time_us,
                    }
                    .encode(&mut scratch.batch_bytes);
                    scratch.batch_bytes.extend_from_slice(shard.payload);
                    slot.seal_at(
                        &mut scratch.batch_bytes,
                        start,
                        usize::from(ShardHeader::LEN),
                    );
                    let finish = scratch.batch_bytes.len();
                    scratch.batch_ranges.push((start, finish));
                    scratch
                        .sent_records
                        .push((counter, send_time_us, finish - start));
                }
                lock(&session.congestion).sent_batch(&scratch.sent_records, burst);
                if let Err(error) =
                    udp::send_batch(&server.udp, to, &scratch.batch_bytes, &scratch.batch_ranges)
                {
                    first_error.get_or_insert(error);
                }
                pos = end;
            }
            if scratch.frame_bytes.capacity() > MAX_RETAINED_FRAME_BYTES {
                scratch.frame_bytes.clear();
                scratch.frame_bytes.shrink_to(MAX_RETAINED_FRAME_BYTES);
            }
            match first_error {
                Some(error) => Err(error.into()),
                None => Ok(frame_index),
            }
        })
    }

    /// The bitrate each eye's encoder should use now, in bit/s: the
    /// settings' bitrate in fixed mode, or in adaptive mode the congestion
    /// controller's send rate less headers and parity, shared by both eyes,
    /// within [`ServerConfig::min_bitrate_bps`] and the settings' bitrate.
    #[must_use]
    pub fn video_bitrate(&self) -> u64 {
        self.core.rate_model().video_bps
    }

    /// The congestion controller's state, or `None` before the client's
    /// first feedback.
    #[must_use]
    pub fn congestion(&self) -> Option<CongestionState> {
        lock(&self.core.congestion).state(monotonic_ns())
    }

    /// Parity shards per data shard for a frame of the bitrate's per-frame
    /// size, at the loss measured now.
    #[must_use]
    pub fn parity_ratio(&self) -> f32 {
        let model = self.core.rate_model();
        #[allow(clippy::cast_possible_truncation)]
        let ratio = model.parity_ratio(model.video_bps) as f32;
        ratio
    }

    /// Sends haptics records on the input stream. Dropped while the link is
    /// lost.
    ///
    /// # Errors
    ///
    /// Fails if the session has ended or the datagram cannot be sent.
    pub fn send_haptics(&self, haptics: &[Haptics]) -> Result<(), Error> {
        let session = &self.core;
        let Some((to, sealer)) = session.client_udp()? else {
            return Ok(());
        };
        udp::send_message(&session.server.udp, to, &sealer, StreamId::INPUT, |body| {
            haptics
                .iter()
                .try_for_each(|haptics| InputRecord::Haptics(*haptics).encode(body))
        })
    }

    /// Sends one packet of the audio output stream: 10 ms of Opus in two
    /// channels at 48 kHz (protocol.md section 5.4). Dropped while the link
    /// is lost.
    ///
    /// # Errors
    ///
    /// Fails if the session has ended, the client did not agree to audio
    /// output, or the datagram cannot be sent.
    pub fn send_audio(&self, sequence: u32, timestamp: u32, opus: &[u8]) -> Result<(), Error> {
        let session = &self.core;
        if !session.capabilities.audio.contains(AudioSet::OUTPUT) {
            return Err(Error::AudioNotAgreed);
        }
        let Some((to, sealer)) = session.client_udp()? else {
            return Ok(());
        };
        udp::send_audio(
            &session.server.udp,
            to,
            &sealer,
            StreamId::AUDIO_OUTPUT,
            sequence,
            timestamp,
            opus,
        )
    }

    /// Tells the client which settings are now in effect. Fields left out
    /// are unchanged. A client of an older protocol version gets only the
    /// fields its version has.
    ///
    /// # Errors
    ///
    /// Fails if the codec is not in the session's codec set, the microphone
    /// is set without being agreed, a share is above one, a least value
    /// would be above its most, or the session has ended.
    pub fn send_settings(&self, settings: Settings) -> Result<(), Error> {
        let session = &self.core;
        check_settings(&settings, &session.capabilities)?;
        let state = session.state();
        let mut current = lock(&session.settings);
        let next = current.merged(settings);
        check_order(&next)?;
        let sent = settings.for_minor(session.minor);
        match &*state {
            LinkState::Closed => return Err(Error::SessionClosed),
            LinkState::Connected {
                link, ready: true, ..
            } if !sent.is_empty() => {
                link.send(ControlMessage::Settings(sent));
            }
            LinkState::Connected { .. } | LinkState::Lost { .. } => {}
        }
        *current = next;
        Ok(())
    }

    /// Answers a client's [`ServerEvent::SettingsRequested`] as protocol.md
    /// section 4.9 says: applies the bitrate, bitrate mode, least bitrate,
    /// pacing and parity bounds the request names, held within their ranges
    /// and in order, and keeps the codec, eye size, refresh rate and
    /// microphone. Bitrates are held between 1 Mbit/s and the bitrate the
    /// session was accepted with. Sends the client every setting and
    /// returns them.
    ///
    /// # Errors
    ///
    /// Fails if the session has ended.
    pub fn answer_settings_request(&self, request: Settings) -> Result<Settings, Error> {
        let session = &self.core;
        let state = session.state();
        let mut current = lock(&session.settings);
        let mut request = request.for_minor(session.minor);
        request.bitrate_bps = request
            .bitrate_bps
            .map(|asked| asked_bitrate(asked, session.start_bitrate_bps, session.max_bitrate_bps));
        let next = apply_request(*current, request, session.max_bitrate_bps);
        match &*state {
            LinkState::Closed => return Err(Error::SessionClosed),
            LinkState::Connected {
                link, ready: true, ..
            } => {
                link.send(ControlMessage::Settings(next.for_minor(session.minor)));
            }
            LinkState::Connected { .. } | LinkState::Lost { .. } => {}
        }
        *current = next;
        Ok(next)
    }

    /// Tells a client of protocol 1.12 or later which apps the PC can start
    /// and whether one runs, and tells it again when it resumes. Does
    /// nothing for an older client.
    ///
    /// # Errors
    ///
    /// Fails if the session has ended.
    pub fn send_apps(&self, apps: Apps) -> Result<(), Error> {
        let session = &self.core;
        if session.minor < APPS_MINOR {
            return Ok(());
        }
        let state = session.state();
        match &*state {
            LinkState::Closed => return Err(Error::SessionClosed),
            LinkState::Connected {
                link, ready: true, ..
            } => link.send(ControlMessage::Apps(apps.clone())),
            LinkState::Connected { .. } | LinkState::Lost { .. } => {}
        }
        *lock(&session.apps) = Some(apps);
        Ok(())
    }

    /// The settings in effect, every field set.
    #[must_use]
    pub fn settings(&self) -> Settings {
        *lock(&self.core.settings)
    }

    /// The current mapping between headset `XrTime` and
    /// [`monotonic_ns`](crate::monotonic_ns), or `None` before the first
    /// clock sync answer of this connection.
    #[must_use]
    pub fn clock_offset(&self) -> Option<ClockOffset> {
        lock(&self.core.clock).best()
    }

    /// Ends the session for good and tells the client.
    pub fn close(self) {
        self.end("the server ended the session");
    }

    /// Ends the session for the reason `detail`, which the headset shows the
    /// user. The headset does not come back on its own. If its link is lost,
    /// it gets the reason when it tries to resume.
    pub fn end(&self, detail: &str) {
        self.core.end(None, Some((CloseReason::NORMAL, detail)));
    }
}

impl Drop for ServerSession {
    fn drop(&mut self) {
        self.core.end(
            None,
            Some((CloseReason::STOPPED, "the server is shutting down")),
        );
    }
}

#[derive(Debug)]
struct ServerCore {
    config: ServerConfig,
    fec: kestrel_fec::Config,
    udp: UdpSocket,
    udp_port: u16,
    slot: Mutex<Slot>,
    /// The last session ended for a reason, and the reason. Its headset may
    /// have been out of reach then, and gets the reason when it returns.
    ended: Mutex<Option<(SessionToken, String)>>,
    stopping: AtomicBool,
    handshakes: AtomicUsize,
    /// Where pairing requests go while pairing is on.
    pairing: Mutex<Option<Sender<PairingRequest>>>,
    /// A pairing run is in progress.
    pairing_busy: AtomicBool,
}

/// The server serves one headset at a time.
#[derive(Debug)]
enum Slot {
    Empty,
    /// An [`Incoming`] waits for the app.
    Pending,
    Active(Arc<SessionCore>),
}

enum Claim {
    New,
    Resume(Arc<SessionCore>),
    Busy,
    /// Someone ended the session to resume, for this reason.
    Ended(String),
}

impl ServerCore {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        lock(&self.slot)
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    fn advertised_udp_port(&self) -> u16 {
        self.config.advertised_udp_port.unwrap_or(self.udp_port)
    }

    /// Decides what a `SessionRequest` from `client` gets (protocol.md
    /// section 4.8).
    fn claim(&self, resume: Option<SessionToken>, client: PublicKey) -> Claim {
        let mut slot = self.slot();
        if let Slot::Active(session) = &*slot
            && !session.is_closed()
            && resume == Some(session.token)
            && session.client_key == client
        {
            return Claim::Resume(Arc::clone(session));
        }
        if let Some((token, detail)) = &*lock(&self.ended)
            && resume == Some(*token)
        {
            return Claim::Ended(detail.clone());
        }
        match &*slot {
            Slot::Active(session) if session.is_closed() => {}
            Slot::Active(session) if session.is_link_lost() => {
                session.close_state(Some(CloseCause::Replaced), None);
            }
            Slot::Active(_) | Slot::Pending => return Claim::Busy,
            Slot::Empty => {}
        }
        *slot = Slot::Pending;
        Claim::New
    }

    fn active(&self) -> Option<Arc<SessionCore>> {
        match &*self.slot() {
            Slot::Active(session) => Some(Arc::clone(session)),
            _ => None,
        }
    }

    fn release(&self, session: &SessionCore) {
        let mut slot = self.slot();
        if let Slot::Active(active) = &*slot
            && std::ptr::eq(Arc::as_ptr(active), session)
        {
            *slot = Slot::Empty;
        }
    }
}

#[derive(Debug)]
struct SessionCore {
    server: Arc<ServerCore>,
    token: SessionToken,
    /// The key of the headset that started the session; only it can resume.
    client_key: PublicKey,
    hello: Hello,
    /// The minor protocol version both sides use.
    minor: u16,
    capabilities: Capabilities,
    events: SyncSender<ServerEvent>,
    state: Mutex<LinkState>,
    /// Signals [`wait_until_ready`](Self::wait_until_ready) when `state`
    /// changes.
    link_changed: Condvar,
    /// The current connection's generation and datagram receiver. Only the
    /// datagram receive thread uses it.
    opener: Mutex<Option<(u64, DatagramOpener)>>,
    frame_indexes: [AtomicU32; 2],
    clock: Mutex<MinWindow<u64, ClockOffset>>,
    last_datagram_ns: AtomicU64,
    /// Every field set: what a resumed client gets.
    settings: Mutex<Settings>,
    /// The bitrate the session started with.
    start_bitrate_bps: u64,
    /// The apps last sent, which a resumed client gets too.
    apps: Mutex<Option<Apps>>,
    /// The most bitrate a client may ask for.
    max_bitrate_bps: u64,
    /// Numbers control connections, so a late report from a replaced one
    /// is ignored.
    generations: AtomicU64,
    /// The current connection's send history and rate.
    congestion: Mutex<Congestion>,
}

#[derive(Debug)]
enum LinkState {
    Connected {
        link: ControlLink,
        client_udp: SocketAddr,
        sealer: Arc<DatagramSealer>,
        generation: u64,
        /// The client has its first `Settings`, which from protocol 1.11 on
        /// follow the UDP check.
        ready: bool,
    },
    Lost {
        since: Instant,
        /// The connection failed the UDP check.
        udp_blocked: bool,
    },
    Closed,
}

impl SessionCore {
    fn state(&self) -> MutexGuard<'_, LinkState> {
        lock(&self.state)
    }

    fn send_event(&self, event: ServerEvent) {
        if let Err(TrySendError::Full(event)) = self.events.try_send(event) {
            tracing::debug!("event queue full, dropped {event:?}");
        }
    }

    /// The microphone is agreed and the settings last sent turned it on.
    fn microphone_on(&self) -> bool {
        self.capabilities.audio.contains(AudioSet::MICROPHONE)
            && lock(&self.settings).microphone == Some(true)
    }

    fn is_link_lost(&self) -> bool {
        matches!(*self.state(), LinkState::Lost { .. })
    }

    fn is_closed(&self) -> bool {
        matches!(*self.state(), LinkState::Closed)
    }

    /// Where datagrams go and their sealer, or `None` while the link is
    /// lost or in the UDP check.
    fn client_udp(&self) -> Result<Option<(SocketAddr, Arc<DatagramSealer>)>, Error> {
        match &*self.state() {
            LinkState::Connected {
                client_udp,
                sealer,
                ready: true,
                ..
            } => Ok(Some((*client_udp, Arc::clone(sealer)))),
            LinkState::Connected { .. } | LinkState::Lost { .. } => Ok(None),
            LinkState::Closed => Err(Error::SessionClosed),
        }
    }

    /// The client's IP and the generation of its connection, while
    /// connected.
    fn connected_client(&self) -> Option<(IpAddr, u64)> {
        match &*self.state() {
            LinkState::Connected {
                client_udp,
                generation,
                ..
            } => Some((client_udp.ip(), *generation)),
            LinkState::Lost { .. } | LinkState::Closed => None,
        }
    }

    /// Makes `link` the session's connection: sends `SessionAccept` and
    /// starts the packet counters, datagram keys and clock sync of the
    /// connection. The settings follow at once for a client older than the
    /// UDP check, or else from [`udp_works`](Self::udp_works). Returns the
    /// connection's generation, or `None` if the session has ended.
    fn connect(
        &self,
        link: ControlLink,
        keys: &ConnectionKeys,
        client_udp: SocketAddr,
        resumed: bool,
    ) -> Option<u64> {
        let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        let mut state = self.state();
        if matches!(*state, LinkState::Closed) {
            link.close(CloseReason::STOPPED, Some("the session has ended"));
            return None;
        }
        *lock(&self.opener) = Some((
            generation,
            DatagramOpener::new(Direction::ClientToServer, &keys.datagram_c2s),
        ));
        self.last_datagram_ns
            .store(monotonic_ns(), Ordering::Relaxed);
        lock(&self.clock).clear();
        *lock(&self.congestion) = Congestion::new();
        link.send(ControlMessage::SessionAccept(SessionAccept {
            token: self.token,
            resumed,
            udp_port: self.server.advertised_udp_port(),
        }));
        *state = LinkState::Connected {
            link,
            client_udp,
            sealer: Arc::new(DatagramSealer::new(
                Direction::ServerToClient,
                &keys.datagram_s2c,
            )),
            generation,
            ready: false,
        };
        drop(state);
        if self.minor < UDP_CHECK_SINCE_MINOR {
            self.udp_works(generation);
        }
        Some(generation)
    }

    /// Sends the settings of connection `generation` and reports a resumed
    /// session, once.
    fn udp_works(&self, generation: u64) {
        let mut state = self.state();
        let LinkState::Connected {
            link,
            generation: current,
            ready: ready @ false,
            ..
        } = &mut *state
        else {
            return;
        };
        if *current != generation {
            return;
        }
        link.send(ControlMessage::Settings(
            lock(&self.settings).for_minor(self.minor),
        ));
        if let Some(apps) = &*lock(&self.apps) {
            link.send(ControlMessage::Apps(apps.clone()));
        }
        *ready = true;
        self.link_changed.notify_all();
        // The first connection starts the session and every later one resumes
        // it.
        if generation > 1 {
            self.send_event(ServerEvent::Resumed);
        }
    }

    /// Waits for the end of the first connection's UDP check, and ends the
    /// session if it fails.
    fn wait_until_ready(&self) -> Result<(), Error> {
        let checking =
            |state: &mut LinkState| matches!(state, LinkState::Connected { ready: false, .. });
        let (state, _) = self
            .link_changed
            .wait_timeout_while(self.state(), UDP_CHECK_TIMEOUT * 2, checking)
            .unwrap_or_else(PoisonError::into_inner);
        let failure = match &*state {
            LinkState::Connected { ready: true, .. } => return Ok(()),
            LinkState::Lost {
                udp_blocked: true, ..
            } => Error::UdpBlocked,
            _ => Error::SessionClosed,
        };
        drop(state);
        self.end(None, None);
        Err(failure)
    }

    /// Whether connection `generation` is still in the UDP check.
    fn is_checking_udp(&self, generation: u64) -> bool {
        matches!(
            &*self.state(),
            LinkState::Connected { generation: current, ready: false, .. } if *current == generation
        )
    }

    fn dispatch(&self, link_events: &Receiver<LinkEvent>, generation: u64) {
        let check_ends = Instant::now() + UDP_CHECK_TIMEOUT;
        loop {
            let event = if self.is_checking_udp(generation) {
                let left = check_ends.saturating_duration_since(Instant::now());
                match link_events.recv_timeout(left) {
                    Err(RecvTimeoutError::Timeout) => {
                        if self.udp_blocked(generation) {
                            return;
                        }
                        continue;
                    }
                    received => received.ok(),
                }
            } else {
                link_events.recv().ok()
            };
            match event.unwrap_or(LinkEvent::Lost(LinkLoss::Closed)) {
                LinkEvent::Message(ControlMessage::Heartbeat) => {}
                LinkEvent::Message(ControlMessage::RecoveryRequest(request)) => {
                    if let Some(eye) = Eye::from_stream(request.stream) {
                        self.send_event(ServerEvent::RecoveryRequested {
                            eye,
                            frame_index: request.frame_index,
                            reference: request.reference,
                        });
                    } else {
                        tracing::debug!("recovery request for unknown stream {}", request.stream);
                    }
                }
                LinkEvent::Message(ControlMessage::SettingsRequest(settings)) => {
                    self.send_event(ServerEvent::SettingsRequested(settings));
                }
                LinkEvent::Message(ControlMessage::StartApp(StartApp { id }))
                    if self.minor >= APPS_MINOR =>
                {
                    self.send_event(ServerEvent::StartAppRequested(id));
                }
                LinkEvent::Message(ControlMessage::Close(close)) => {
                    if close.reason == CloseReason::NORMAL {
                        self.end(
                            Some(CloseCause::Peer {
                                reason: close.reason,
                                detail: close.message,
                            }),
                            None,
                        );
                    } else {
                        tracing::info!("client closed the link: {close:?}");
                        self.link_lost(generation);
                    }
                    return;
                }
                LinkEvent::Message(message) | LinkEvent::Greeting(message, _) => {
                    tracing::warn!("unexpected control message from the client: {message:?}");
                    if let LinkState::Connected { link, .. } = &*self.state() {
                        link.close(
                            CloseReason::PROTOCOL_ERROR,
                            Some("unexpected message during the session"),
                        );
                    }
                    self.link_lost(generation);
                    return;
                }
                LinkEvent::Lost(loss) => {
                    tracing::info!("control link lost: {loss:?}");
                    self.link_lost(generation);
                    return;
                }
            }
        }
    }

    /// Ends connection `generation` if it is still in the UDP check. Returns
    /// whether it was.
    fn udp_blocked(&self, generation: u64) -> bool {
        let mut state = self.state();
        if !matches!(
            &*state,
            LinkState::Connected { generation: current, ready: false, .. } if *current == generation
        ) {
            return false;
        }
        let port = self.server.advertised_udp_port();
        tracing::warn!(
            "no UDP datagrams get through to the headset and back; let UDP port {port} through \
             this PC's firewall"
        );
        // The application last heard that the link is lost, so there is no
        // event.
        let previous = mem::replace(
            &mut *state,
            LinkState::Lost {
                since: Instant::now(),
                udp_blocked: true,
            },
        );
        if let LinkState::Connected { link, .. } = previous {
            link.close(
                CloseReason::UDP_BLOCKED,
                Some(&format!(
                    "UDP port {port} is blocked, most likely by the PC's firewall"
                )),
            );
        }
        self.link_changed.notify_all();
        true
    }

    /// Starts the grace period if `generation` is still the session's
    /// connection.
    fn link_lost(&self, generation: u64) {
        let mut state = self.state();
        let LinkState::Connected {
            generation: current,
            ready,
            ..
        } = &*state
        else {
            return;
        };
        if *current != generation {
            return;
        }
        let was_ready = *ready;
        *state = LinkState::Lost {
            since: Instant::now(),
            udp_blocked: false,
        };
        self.link_changed.notify_all();
        // The application last heard that the link is lost if this
        // connection never got through the UDP check.
        if was_ready {
            self.send_event(ServerEvent::LinkLost);
        }
    }

    /// Marks the session closed and reports `cause`. A connected client gets
    /// `Close` with `farewell`'s reason and detail. Returns whether the
    /// session was still open.
    fn close_state(
        &self,
        cause: Option<CloseCause>,
        farewell: Option<(CloseReason, &str)>,
    ) -> bool {
        let mut state = self.state();
        let previous = mem::replace(&mut *state, LinkState::Closed);
        if matches!(previous, LinkState::Closed) {
            return false;
        }
        self.link_changed.notify_all();
        if let Some((reason, detail)) = farewell {
            if reason == CloseReason::NORMAL {
                *lock(&self.server.ended) = Some((self.token, detail.to_owned()));
            }
            if let LinkState::Connected { link, .. } = &previous {
                link.close(reason, Some(detail));
            }
        }
        if let Some(cause) = cause {
            self.send_event(ServerEvent::Closed(cause));
        }
        true
    }

    fn end(&self, cause: Option<CloseCause>, farewell: Option<(CloseReason, &str)>) {
        if self.close_state(cause, farewell) {
            self.server.release(self);
        }
    }

    /// Sends clock queries and watches for datagram silence and the end of
    /// the grace period until the session ends.
    fn run_timer(&self) {
        let mut interval = UDP_CHECK_QUERY_INTERVAL;
        while !self.server.stopping() {
            thread::sleep(interval);
            let now_ns = monotonic_ns();
            interval = clock::QUERY_INTERVAL;
            let (query_to, silent, expired) = match &*self.state() {
                LinkState::Connected {
                    client_udp,
                    sealer,
                    generation,
                    ready,
                    ..
                } => {
                    if !ready {
                        interval = UDP_CHECK_QUERY_INTERVAL;
                    }
                    let silent_since = self.last_datagram_ns.load(Ordering::Relaxed);
                    let silent = *ready
                        && Duration::from_nanos(now_ns.saturating_sub(silent_since)) > LINK_TIMEOUT;
                    (
                        Some((*client_udp, Arc::clone(sealer))),
                        silent.then_some(*generation),
                        false,
                    )
                }
                LinkState::Lost { since, .. } => (
                    None,
                    None,
                    since.elapsed() >= self.server.config.grace_period,
                ),
                LinkState::Closed => return,
            };
            if let Some(generation) = silent {
                tracing::info!("no datagrams from the client for {LINK_TIMEOUT:?}");
                self.link_lost(generation);
            } else if let Some((to, sealer)) = query_to {
                let query = ClockSync::Query {
                    server_send_ns: monotonic_ns(),
                };
                let sent = udp::send_message(
                    &self.server.udp,
                    to,
                    &sealer,
                    StreamId::CLOCK_SYNC,
                    |body| {
                        query.encode(body);
                        Ok(())
                    },
                );
                if let Err(error) = sent {
                    tracing::debug!("clock query not sent: {error}");
                }
            }
            if expired {
                self.end(Some(CloseCause::LinkLost), None);
            }
        }
    }

    /// Handles one datagram from the client.
    fn receive(&self, datagram: &mut [u8], from: SocketAddr, received_ns: u64) {
        let Some((client_ip, generation)) = self.connected_client() else {
            return;
        };
        if client_ip != from.ip() {
            return;
        }
        let opened = match lock(&self.opener).as_mut() {
            Some((opener_generation, opener)) if *opener_generation == generation => {
                opener.open(datagram)
            }
            _ => return,
        };
        let (header, payload) = match opened {
            Ok((Header::Message(header), payload)) => (header, payload),
            Ok((Header::Audio(header), payload)) => {
                self.last_datagram_ns.store(received_ns, Ordering::Relaxed);
                if header.stream == StreamId::MICROPHONE && self.microphone_on() {
                    self.send_event(ServerEvent::Microphone(AudioPacket {
                        sequence: header.sequence,
                        timestamp: header.timestamp,
                        opus: payload.to_vec(),
                    }));
                }
                return;
            }
            Ok((Header::Media(_), _)) => return,
            Err(Dropped::TooManyFailures) => {
                tracing::warn!("too many datagrams from the client failed to decrypt");
                if let LinkState::Connected { link, .. } = &*self.state() {
                    link.close(
                        CloseReason::PROTOCOL_ERROR,
                        Some("too many datagrams failed to decrypt"),
                    );
                }
                self.link_lost(generation);
                return;
            }
            Err(dropped) => {
                tracing::trace!("dropped a datagram from the client: {dropped:?}");
                return;
            }
        };
        self.last_datagram_ns.store(received_ns, Ordering::Relaxed);
        match header.stream {
            StreamId::CLOCK_SYNC => {
                if let Ok(ClockSync::Response {
                    server_send_ns,
                    client_receive,
                    client_send,
                }) = ClockSync::decode(payload)
                    && let Some(offset) = ClockOffset::from_exchange(
                        server_send_ns,
                        client_receive,
                        client_send,
                        received_ns,
                    )
                {
                    lock(&self.clock).push(received_ns, offset.round_trip_ns, offset);
                    if self.is_checking_udp(generation) {
                        self.udp_works(generation);
                    }
                }
            }
            StreamId::INPUT => input::decode(payload)
                .map_while(Result::ok)
                .for_each(|record| self.send_event(ServerEvent::Input(record))),
            StreamId::FEEDBACK => {
                let mut rate_feedback = false;
                for record in feedback::decode(payload).map_while(Result::ok) {
                    match &record {
                        FeedbackRecord::ReceiveTimes(samples) => {
                            lock(&self.congestion).received(samples);
                            rate_feedback = true;
                        }
                        FeedbackRecord::Loss(report) => {
                            lock(&self.congestion).lost(report, received_ns);
                            rate_feedback = true;
                        }
                        _ => {}
                    }
                    self.send_event(ServerEvent::Feedback(record));
                }
                if rate_feedback {
                    let bounds = self.rate_model().send_bounds();
                    lock(&self.congestion).update(received_ns, bounds);
                }
            }
            _ => {}
        }
    }

    /// What the current settings, loss and send rate make of a frame.
    fn rate_model(&self) -> RateModel {
        let settings = *lock(&self.settings);
        let config = &self.server.config;
        let congestion = lock(&self.congestion);
        let loss = congestion.loss(monotonic_ns());
        let fec = self.capabilities.fec.contains(FecSet::REED_SOLOMON_GF16);
        let ratio =
            |share: Option<Thousandths>, default: f32| share.map_or(default, Thousandths::ratio);
        let parity = if fec {
            ParityBounds {
                least: ratio(settings.min_parity, config.min_parity_ratio),
                most: ratio(settings.max_parity, config.max_parity_ratio),
            }
        } else {
            ParityBounds {
                least: 0.0,
                most: 0.0,
            }
        };
        let mut model = RateModel {
            frame_rate: settings
                .refresh_millihertz
                .map_or(90.0, |millihertz| f64::from(millihertz.max(1)) / 1000.0),
            fec: fec_config(self.server.fec.shard_payload(), parity.most)
                .expect("the shard payload was checked when the server started"),
            parity,
            loss,
            pacing: ratio(settings.pacing, config.pacing),
            min_bps: settings.min_bitrate_bps.unwrap_or(config.min_bitrate_bps),
            max_bps: settings.bitrate_bps.unwrap_or(config.min_bitrate_bps),
            video_bps: 0,
        };
        model.video_bps = match (settings.bitrate_mode, congestion.target_bps()) {
            (Some(BitrateMode::Adaptive), Some(send_bps)) => model.video_bps_for(send_bps),
            _ => model.max_bps,
        };
        model
    }
}

/// How a frame is split, protected and paced at the current settings and
/// loss, and how the send rate relates to each eye's bitrate.
#[derive(Debug, Clone, Copy)]
struct RateModel {
    frame_rate: f64,
    /// Block sizes that leave room for the most parity.
    fec: kestrel_fec::Config,
    parity: ParityBounds,
    loss: f64,
    pacing: f32,
    min_bps: u64,
    max_bps: u64,
    /// Each eye's bitrate now.
    video_bps: u64,
}

impl RateModel {
    fn parity_count(&self, data: u16) -> u16 {
        self.parity.parity_count(data, self.loss)
    }

    /// Data shards of a frame of the per-frame size of `video_bps`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn share_shards(&self, video_bps: u64) -> u16 {
        let share = self.share_bytes(video_bps) as usize;
        u16::try_from(share.div_ceil(self.fec.shard_payload()))
            .unwrap_or(u16::MAX)
            .clamp(1, self.fec.max_data_shards())
    }

    #[allow(clippy::cast_precision_loss)]
    fn share_bytes(&self, video_bps: u64) -> f64 {
        video_bps as f64 / 8.0 / self.frame_rate
    }

    /// Bytes on the wire per byte of frame payload, for a frame of the
    /// per-frame size of `video_bps`.
    #[allow(clippy::cast_precision_loss)]
    fn overhead(&self, video_bps: u64) -> f64 {
        let shard_payload = self.fec.shard_payload();
        let datagram = shard_payload + usize::from(ShardHeader::LEN) + TAG_LEN;
        (1.0 + self.parity_ratio(video_bps)) * datagram as f64 / shard_payload as f64
    }

    /// Parity shards per data shard of a frame of the per-frame size of
    /// `video_bps`.
    fn parity_ratio(&self, video_bps: u64) -> f64 {
        let data = self.share_shards(video_bps);
        f64::from(self.parity_count(data)) / f64::from(data)
    }

    /// The send rate of both eyes at `video_bps` each.
    #[allow(clippy::cast_precision_loss)]
    fn send_bps(&self, video_bps: u64) -> f64 {
        2.0 * video_bps as f64 * self.overhead(video_bps)
    }

    /// Each eye's bitrate at a send rate of `send_bps`, within the bounds.
    /// The overhead depends on the bitrate through the parity of a frame,
    /// so it is taken at the most bitrate first and then at the result.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn video_bps_for(&self, send_bps: f64) -> u64 {
        if send_bps >= self.send_bps(self.max_bps) {
            return self.max_bps;
        }
        let at = |video_bps| {
            ((send_bps / 2.0 / self.overhead(video_bps)) as u64)
                .clamp(self.min_bps.min(self.max_bps), self.max_bps)
        };
        at(at(self.max_bps))
    }

    /// The send rates of each eye's least and most bitrate.
    fn send_bounds(&self) -> (f64, f64) {
        let most = self.send_bps(self.max_bps);
        (self.send_bps(self.min_bps).min(most), most)
    }

    /// How long to spread a frame of `len` bytes over.
    #[allow(clippy::cast_precision_loss)]
    fn spread(&self, len: usize) -> Duration {
        let share = self.share_bytes(self.video_bps).max(1.0);
        let fraction = f64::from(self.pacing) * (len as f64 / share).min(1.0);
        Duration::from_secs_f64(fraction / self.frame_rate)
    }
}

/// Largest per-thread frame-encoding buffer kept across calls.
const MAX_RETAINED_FRAME_BYTES: usize = 2 << 20;

/// Pacing quantum in nanoseconds. Grouping shards whose due times fall within
/// 200 us avoids per-shard sleep slack while keeping each paced burst small.
const PACING_QUANTUM_NS: u64 = 200_000;

/// Hard cap on shards per paced quantum (~20 KB at 1200-byte shards), well
/// below a 50 KB shallow router queue even during a 500 KB keyframe.
const MAX_PACED_BURST: usize = 16;

#[derive(Default)]
struct SendScratch {
    encoder: Option<ReusableEncoder>,
    frame_bytes: Vec<u8>,
    batch_bytes: Vec<u8>,
    batch_ranges: Vec<(usize, usize)>,
    sent_records: Vec<(u64, u32, usize)>,
}

thread_local! {
    static SEND_SCRATCH: RefCell<SendScratch> = RefCell::new(SendScratch::default());
}

/// The reusable encoder for `config`, replaced when the config changes.
fn encoder_for(
    slot: &mut Option<ReusableEncoder>,
    config: kestrel_fec::Config,
) -> &mut ReusableEncoder {
    if slot
        .as_ref()
        .is_some_and(|encoder| encoder.config() != config)
    {
        *slot = None;
    }
    slot.get_or_insert_with(|| ReusableEncoder::new(config))
}

fn with_send_scratch<T>(f: impl FnOnce(&mut SendScratch) -> T) -> T {
    SEND_SCRATCH.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            f(&mut scratch)
        } else {
            let mut scratch = SendScratch::default();
            f(&mut scratch)
        }
    })
}

/// Spreads a frame's datagrams evenly over a time from the first one,
/// grouping shards within [`PACING_QUANTUM_NS`] into small `sendmmsg` batches.
struct Pacer {
    start_ns: u64,
    spread_ns: u64,
    count: usize,
}

impl Pacer {
    fn new(spread: Duration, count: usize) -> Self {
        let spread_ns = u64::try_from(spread.as_nanos()).unwrap_or(u64::MAX);
        Self {
            start_ns: if spread_ns == 0 { 0 } else { monotonic_ns() },
            spread_ns,
            count: count.max(1),
        }
    }

    fn due_ns(&self, position: usize) -> u64 {
        let offset = u128::from(self.spread_ns) * (position as u128) / (self.count as u128);
        self.start_ns
            .saturating_add(u64::try_from(offset).unwrap_or(u64::MAX))
    }

    /// Waits until shard `position` is due, then returns `(end, now_ns)` where
    /// `position..end` is the batch to send together. If the thread woke late
    /// by at least half a pacing quantum (e.g., OS preemption), shifts
    /// `start_ns` forward so remaining batches stay evenly paced instead of
    /// catching up in one router-overflowing burst.
    fn wait_and_batch(&mut self, position: usize) -> (usize, u64) {
        if self.spread_ns == 0 {
            return (self.count.min(position + SEND_BATCH_SIZE), monotonic_ns());
        }
        let mut due_ns = self.due_ns(position);
        let now_ns = if position > 0 {
            let woke_ns = time::sleep_until_ns(due_ns);
            let slip = woke_ns.saturating_sub(due_ns);
            if slip >= PACING_QUANTUM_NS / 2 {
                self.start_ns = self.start_ns.saturating_add(slip);
                due_ns = woke_ns;
            }
            woke_ns
        } else {
            self.start_ns
        };
        let limit = self.count.min(position + MAX_PACED_BURST);
        let horizon = due_ns.saturating_add(PACING_QUANTUM_NS);
        let mut end = position + 1;
        while end < limit && self.due_ns(end) < horizon {
            end += 1;
        }
        (end, now_ns)
    }
}

fn check_settings(settings: &Settings, capabilities: &Capabilities) -> Result<(), Error> {
    if let Some(codec) = settings.codec
        && !capabilities.codecs.contains(codec.flag())
    {
        return Err(Error::Settings("the codec is not one both sides support"));
    }
    if settings.microphone.is_some() && !capabilities.audio.contains(AudioSet::MICROPHONE) {
        return Err(Error::Settings(
            "the headset did not agree to the microphone",
        ));
    }
    if [settings.pacing, settings.min_parity, settings.max_parity]
        .into_iter()
        .flatten()
        .any(|share| share > Thousandths::ONE)
    {
        return Err(Error::Settings("pacing and parity must be at most 1.0"));
    }
    if settings.bitrate_bps == Some(0) || settings.min_bitrate_bps == Some(0) {
        return Err(Error::Settings("bitrates must be above 0"));
    }
    if settings
        .alpha
        .is_some_and(|alpha| !matches!(alpha.scale, 2 | 4))
    {
        return Err(Error::Settings("the alpha scale must be 2 or 4"));
    }
    Ok(())
}

fn check_order(settings: &Settings) -> Result<(), Error> {
    if is_reversed(settings.min_bitrate_bps, settings.bitrate_bps) {
        return Err(Error::Settings(
            "the least bitrate must be at most the bitrate",
        ));
    }
    if is_reversed(settings.min_parity, settings.max_parity) {
        return Err(Error::Settings("the least parity must be at most the most"));
    }
    Ok(())
}

fn is_reversed<T: PartialOrd>(least: Option<T>, most: Option<T>) -> bool {
    matches!((least, most), (Some(least), Some(most)) if least > most)
}

/// The bitrate a client means by asking for `asked`: a bitrate above the
/// most it may ask for stands for the one the session started with
/// (protocol.md section 4.9).
fn asked_bitrate(asked: u64, start_bitrate_bps: u64, max_bitrate_bps: u64) -> u64 {
    if asked > max_bitrate_bps {
        start_bitrate_bps
    } else {
        asked
    }
}

/// The settings after a client's `request` (protocol.md section 4.9), with
/// bitrates held to at most `max_bitrate_bps`.
fn apply_request(current: Settings, request: Settings, max_bitrate_bps: u64) -> Settings {
    let bitrate = |bps: u64| {
        bps.clamp(
            LEAST_REQUESTED_BITRATE_BPS.min(max_bitrate_bps),
            max_bitrate_bps,
        )
    };
    let share = |share: Thousandths| share.min(Thousandths::ONE);
    let foveation = current.foveation.unwrap_or(Thousandths::ONE).0;
    let fovea =
        |fovea: Thousandths| Thousandths(kestrel_foveation::fovea_within(fovea.0, foveation));
    let angle = |tenths: i16| {
        tenths.clamp(
            -kestrel_foveation::MAX_GAZE_OFFSET,
            kestrel_foveation::MAX_GAZE_OFFSET,
        )
    };
    let mut next = current.merged(Settings {
        bitrate_bps: request.bitrate_bps.map(bitrate),
        bitrate_mode: request.bitrate_mode,
        min_bitrate_bps: request.min_bitrate_bps.map(bitrate),
        pacing: request.pacing.map(share),
        min_parity: request.min_parity.map(share),
        max_parity: request.max_parity.map(share),
        fovea: request.fovea.map(fovea),
        fixed_gaze: request.fixed_gaze.map(|gaze| GazeOffset {
            right: angle(gaze.right),
            up: angle(gaze.up),
        }),
        ..Settings::default()
    });
    put_in_order(
        (&mut next.min_bitrate_bps, request.min_bitrate_bps.is_some()),
        (&mut next.bitrate_bps, request.bitrate_bps.is_some()),
    );
    put_in_order(
        (&mut next.min_parity, request.min_parity.is_some()),
        (&mut next.max_parity, request.max_parity.is_some()),
    );
    next
}

/// Makes the least at most the most. Each comes with whether the request
/// named it. The one the request left out moves to the other's value; if
/// it named both or neither, the least comes down.
fn put_in_order<T: PartialOrd + Copy>(
    (least, least_named): (&mut Option<T>, bool),
    (most, most_named): (&mut Option<T>, bool),
) {
    if let (Some(low), Some(high)) = (*least, *most)
        && low > high
    {
        if least_named && !most_named {
            *most = Some(low);
        } else {
            *least = Some(high);
        }
    }
}

/// One of [`MAX_HANDSHAKES`], released when the handshake ends.
struct HandshakeSlot(Arc<ServerCore>);

impl HandshakeSlot {
    fn take(core: &Arc<ServerCore>) -> Option<Self> {
        core.handshakes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |running| {
                (running < MAX_HANDSHAKES).then_some(running + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(core)))
    }
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        self.0.handshakes.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept_loop(
    listener: &TcpListener,
    core: &Arc<ServerCore>,
    incoming: &Sender<Result<Incoming, Error>>,
) {
    for stream in listener.incoming() {
        if core.stopping() {
            return;
        }
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!("accepting a connection failed: {error}");
                thread::sleep(POLL);
                continue;
            }
        };
        let Some(slot) = HandshakeSlot::take(core) else {
            tracing::warn!("too many handshakes, closed a connection");
            continue;
        };
        let (core, incoming) = (Arc::clone(core), incoming.clone());
        if let Err(error) = spawn("kestrel-handshake", move || {
            handshake(&core, stream, &incoming, slot);
        }) {
            tracing::warn!("cannot start a handshake thread: {error}");
        }
    }
}

/// Runs `Hello` to `SessionRequest` on a new connection, then resumes a
/// session, offers a new one to [`Server::accept`], or turns the client away.
fn handshake(
    core: &Arc<ServerCore>,
    stream: TcpStream,
    incoming: &Sender<Result<Incoming, Error>>,
    slot: HandshakeSlot,
) {
    let (link, link_events) = match ControlLink::open(stream, Role::Server) {
        Ok(opened) => opened,
        Err(error) => {
            tracing::warn!("cannot start a control connection: {error}");
            return;
        }
    };
    let mut deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let (hello, hello_frame) = match control::next_event(&link_events, deadline) {
        Ok((ControlMessage::Hello(hello), Some(frame)))
            if hello.version.major == PROTOCOL_MAJOR =>
        {
            (hello, frame)
        }
        Ok((ControlMessage::Hello(Hello { version, .. }), _))
        | Err(Interrupted::Lost(LinkLoss::ForeignVersion(version))) => {
            link.close(CloseReason::VERSION_MISMATCH, None);
            let _ = incoming.send(Err(Error::VersionMismatch {
                local: ProtocolVersion::CURRENT,
                peer: version,
            }));
            return;
        }
        // A client that measures its links closes them without `Hello`.
        Err(Interrupted::Lost(LinkLoss::Closed)) => {
            tracing::debug!("{} closed without Hello", link.peer());
            return;
        }
        other => return reject(&link, other.map(|(message, _)| message)),
    };
    let capabilities = hello.capabilities.intersection(core.config.capabilities);
    let welcome = ControlMessage::Welcome(Welcome {
        version: ProtocolVersion {
            major: PROTOCOL_MAJOR,
            minor: core.config.protocol_minor,
        },
        capabilities,
        server_name: core.config.name.clone(),
    });
    let mut welcome_frame = Vec::new();
    if let Err(error) = welcome.encode(&mut welcome_frame) {
        tracing::warn!("cannot encode Welcome: {error}");
        return;
    }
    link.send(welcome);
    let transcript = noise::transcript(&hello_frame, &welcome_frame);
    let mut pairing = None;
    let auth_init = loop {
        match control::next_message(&link_events, deadline) {
            Ok(ControlMessage::AuthInit(init)) => break init,
            Ok(ControlMessage::PairStart(start)) if pairing.is_none() => {
                let request = PairingContext {
                    core,
                    link: &link,
                    link_events: &link_events,
                    hello: &hello,
                    transcript: &transcript,
                };
                match request.run(&start) {
                    Some(paired) => pairing = Some(paired),
                    None => return,
                }
                deadline = Instant::now() + HANDSHAKE_TIMEOUT;
            }
            other => return reject(&link, other),
        }
    };
    let Some((keys, client_key)) =
        authenticate(core, &link, &auth_init, &transcript, pairing.as_ref())
    else {
        return;
    };
    let request = match control::next_message(&link_events, deadline) {
        Ok(ControlMessage::SessionRequest(request)) => request,
        other => {
            if let Some(paired) = pairing {
                paired.report(Err(PairingError::Disconnected));
            }
            return reject(&link, other);
        }
    };
    if let Some(paired) = pairing {
        paired.store(&core.config.keys, hello.device_name.as_deref());
    }
    start_session(
        core,
        Authenticated {
            link,
            link_events,
            keys,
            client_key,
            hello,
            capabilities,
            request,
        },
        incoming,
        slot,
    );
}

/// A connection that authenticated and sent `SessionRequest`.
struct Authenticated {
    link: ControlLink,
    link_events: Receiver<LinkEvent>,
    keys: ConnectionKeys,
    client_key: PublicKey,
    hello: Hello,
    capabilities: Capabilities,
    request: SessionRequest,
}

fn start_session(
    core: &Arc<ServerCore>,
    connection: Authenticated,
    incoming: &Sender<Result<Incoming, Error>>,
    slot: HandshakeSlot,
) {
    let Authenticated {
        link,
        link_events,
        keys,
        client_key,
        hello,
        capabilities,
        request,
    } = connection;
    let client_udp = SocketAddr::new(link.peer().ip(), request.udp_port);
    match core.claim(request.resume, client_key) {
        Claim::Resume(session) => {
            drop(slot);
            if let Some(generation) = session.connect(link, &keys, client_udp, true) {
                session.dispatch(&link_events, generation);
            }
        }
        Claim::New => {
            let minor = hello.version.minor.min(core.config.protocol_minor);
            let _ = incoming.send(Ok(Incoming {
                core: Arc::clone(core),
                peer: link.peer(),
                link: Some((link, link_events)),
                keys,
                client_key,
                hello: hello.for_minor(minor),
                capabilities,
                client_udp,
                max_bitrate_bps: None,
            }));
        }
        Claim::Busy => link.close(CloseReason::BUSY, Some("another headset is streaming")),
        Claim::Ended(detail) => link.close(CloseReason::NORMAL, Some(&detail)),
    }
}

/// Reads `AuthInit`, checks the client's key and answers with
/// `AuthResponse`. On a pairing connection the key must be the one from
/// `PairFinish`. Returns the connection keys and the client's key, or
/// `None` after closing with `AUTH_FAILED`.
fn authenticate(
    core: &ServerCore,
    link: &ControlLink,
    init: &AuthMessage,
    transcript: &Transcript,
    pairing: Option<&Paired>,
) -> Option<(ConnectionKeys, PublicKey)> {
    let fail = |detail: &str| {
        tracing::info!("authentication of {} failed: {detail}", link.peer());
        if let Some(paired) = pairing {
            paired.report(Err(PairingError::Failed(detail.into())));
        }
        link.close(CloseReason::AUTH_FAILED, Some(detail));
        None
    };
    let keys = &core.config.keys;
    let Ok(responder) = Responder::read(keys.secret(), transcript, &init.noise) else {
        return fail("the handshake did not decrypt");
    };
    let client = responder.client();
    let known = match pairing {
        Some(paired) => paired.client_key == client,
        None => match keys.is_paired(&client) {
            Ok(known) => known,
            Err(error) => {
                tracing::error!("{error}");
                false
            }
        },
    };
    if !known {
        return fail("this headset is not paired with this PC");
    }
    let (response, connection_keys) = responder.accept();
    link.send(ControlMessage::AuthResponse(AuthMessage {
        noise: response,
    }));
    link.seal(&connection_keys);
    Some((connection_keys, client))
}

/// The one pairing run the server allows at a time. Dropping it lets the
/// next one start.
struct PairingRun {
    outcome: SyncSender<Result<(), PairingError>>,
    core: Arc<ServerCore>,
}

impl PairingRun {
    fn report(&self, outcome: Result<(), PairingError>) {
        let _ = self.outcome.try_send(outcome);
    }
}

impl Drop for PairingRun {
    fn drop(&mut self) {
        self.core.pairing_busy.store(false, Ordering::Release);
    }
}

/// A pairing run that exchanged keys and waits for the client to finish
/// authenticating.
struct Paired {
    client_key: PublicKey,
    run: PairingRun,
}

impl Paired {
    fn report(&self, outcome: Result<(), PairingError>) {
        self.run.report(outcome);
    }

    /// Stores the client's key once a `SessionRequest` arrived sealed
    /// (protocol.md section 9.3).
    fn store(self, keys: &ServerKeys, name: Option<&str>) {
        let stored = keys.add_headset(self.client_key, name);
        if let Err(error) = &stored {
            tracing::error!("{error}");
        }
        self.report(stored.map_err(PairingError::Store));
    }
}

/// What a pairing run on a handshake thread needs.
struct PairingContext<'a> {
    core: &'a Arc<ServerCore>,
    link: &'a ControlLink,
    link_events: &'a Receiver<LinkEvent>,
    hello: &'a Hello,
    transcript: &'a Transcript,
}

impl PairingContext<'_> {
    /// Answers `PairStart`: asks the application for the code, runs CPace
    /// and exchanges keys. Returns `None` after closing the connection.
    fn run(&self, start: &PairStart) -> Option<Paired> {
        let server = self.core;
        let Some(requests) = lock(&server.pairing).clone() else {
            return self.refuse(&server.config.pairing_off_detail);
        };
        if server
            .pairing_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return self.refuse("Another headset is pairing with this PC. Try again in a moment.");
        }
        let (code_sender, entered) = mpsc::sync_channel(1);
        let (outcome, outcome_receiver) = mpsc::sync_channel(1);
        let run = PairingRun {
            outcome,
            core: Arc::clone(server),
        };
        let request = PairingRequest {
            device_name: self.hello.device_name.clone(),
            peer: self.link.peer(),
            code: code_sender,
            outcome: outcome_receiver,
        };
        if requests.send(request).is_err() {
            *lock(&server.pairing) = None;
            return self.refuse(&server.config.pairing_off_detail);
        }
        tracing::info!("{} asked to pair", self.link.peer());
        let code = match self.wait_for_code(&entered) {
            Ok(entered) => entered,
            Err(error) => {
                let detail = match &error {
                    PairingError::TimedOut => "No code was entered on the PC within 2 minutes.",
                    PairingError::Disconnected => "the headset disconnected",
                    _ => "Pairing was cancelled on the PC.",
                };
                run.report(Err(error));
                return self.refuse(detail);
            }
        };
        self.exchange(start, &code, run)
    }

    /// Waits for the user's code while watching the connection.
    fn wait_for_code(&self, code: &Receiver<PairingCode>) -> Result<PairingCode, PairingError> {
        let deadline = Instant::now() + PAIRING_TIMEOUT;
        loop {
            match code.recv_timeout(POLL) {
                Ok(code) => return Ok(code),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(PairingError::Failed("cancelled on the PC".into()));
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    return Err(PairingError::TimedOut);
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            match self.link_events.try_recv() {
                Ok(LinkEvent::Message(ControlMessage::Heartbeat)) | Err(TryRecvError::Empty) => {}
                Ok(_) | Err(TryRecvError::Disconnected) => return Err(PairingError::Disconnected),
            }
        }
    }

    /// Runs CPace with `code` and exchanges the static keys.
    fn exchange(&self, start: &PairStart, code: &PairingCode, run: PairingRun) -> Option<Paired> {
        let failed = |failure: RunFailure| {
            let error = match failure {
                RunFailure::WrongCode => PairingError::WrongCode,
                other => PairingError::Failed(other.to_string()),
            };
            tracing::info!("pairing with {} failed: {error}", self.link.peer());
            run.report(Err(error));
            self.refuse(&failure.to_string())
        };
        let (cpace, response) = match ServerRun::respond(start, code, self.transcript) {
            Ok(responded) => responded,
            Err(failure) => return failed(failure),
        };
        self.link.send(ControlMessage::PairResponse(response));
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let finish = match control::next_message(self.link_events, deadline) {
            Ok(ControlMessage::PairFinish(finish)) => finish,
            other => {
                // The client checks the code first, so a wrong code usually
                // shows up as its `Close`.
                run.report(Err(match &other {
                    Ok(ControlMessage::Close(close))
                        if close.message.as_deref()
                            == Some(RunFailure::WrongCode.to_string().as_str()) =>
                    {
                        PairingError::WrongCode
                    }
                    Ok(ControlMessage::Close(close)) => PairingError::Failed(
                        close
                            .message
                            .clone()
                            .unwrap_or_else(|| "the headset gave up".into()),
                    ),
                    _ => PairingError::Disconnected,
                }));
                reject(self.link, other);
                return None;
            }
        };
        let own_key = self.core.config.keys.public_key();
        match cpace.finish(&finish, &own_key) {
            Ok((client_key, complete)) => {
                self.link.send(ControlMessage::PairComplete(complete));
                Some(Paired { client_key, run })
            }
            Err(failure) => failed(failure),
        }
    }

    fn refuse(&self, detail: &str) -> Option<Paired> {
        self.link.close(CloseReason::PAIRING_FAILED, Some(detail));
        None
    }
}

/// Ends a handshake that did not get the message it waited for.
fn reject(link: &ControlLink, received: Result<ControlMessage, Interrupted>) {
    match received {
        Ok(ControlMessage::Close(close)) => {
            tracing::info!("client closed the handshake: {close:?}");
        }
        Ok(message) => {
            tracing::warn!("unexpected control message in the handshake: {message:?}");
            link.close(
                CloseReason::PROTOCOL_ERROR,
                Some("unexpected message during the handshake"),
            );
        }
        Err(interrupted) => tracing::info!("handshake ended: {interrupted:?}"),
    }
}

fn receive_loop(core: &ServerCore) {
    let mut batch = RecvBatch::new(16);
    while !core.stopping() {
        match batch.recv(&core.udp) {
            Ok(count) if count > 0 => {
                let received_ns = monotonic_ns();
                if let Some(session) = core.active() {
                    batch.for_each(|datagram, from| {
                        session.receive(datagram, from, received_ns);
                    });
                } else {
                    batch.for_each(|_, _| {});
                }
            }
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(error) => tracing::debug!("datagram receive failed: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use kestrel_proto::control::Codec;

    use super::*;

    fn model(loss: f64) -> RateModel {
        RateModel {
            frame_rate: 90.0,
            fec: fec_config(1200, 0.5).unwrap(),
            parity: ParityBounds {
                least: 0.05,
                most: 0.5,
            },
            loss,
            pacing: 0.25,
            min_bps: 10_000_000,
            max_bps: 50_000_000,
            video_bps: 50_000_000,
        }
    }

    fn current() -> Settings {
        Settings {
            bitrate_bps: Some(50_000_000),
            bitrate_mode: Some(BitrateMode::Adaptive),
            min_bitrate_bps: Some(10_000_000),
            pacing: Some(Thousandths(250)),
            min_parity: Some(Thousandths(100)),
            max_parity: Some(Thousandths(100)),
            ..Settings::default()
        }
    }

    #[test]
    fn a_bitrate_above_the_most_asks_for_the_one_the_session_started_with() {
        assert_eq!(
            asked_bitrate(120_000_000, 80_000_000, 200_000_000),
            120_000_000
        );
        assert_eq!(
            asked_bitrate(200_000_000, 80_000_000, 200_000_000),
            200_000_000
        );
        assert_eq!(asked_bitrate(u64::MAX, 80_000_000, 200_000_000), 80_000_000);
        assert_eq!(
            asked_bitrate(90_000_000, 50_000_000, 50_000_000),
            50_000_000
        );
    }

    #[test]
    fn requests_are_held_to_the_server_ranges() {
        let next = apply_request(
            current(),
            Settings {
                bitrate_bps: Some(80_000_000),
                min_bitrate_bps: Some(1),
                pacing: Some(Thousandths(4000)),
                max_parity: Some(Thousandths(u16::MAX)),
                ..Settings::default()
            },
            50_000_000,
        );
        assert_eq!(next.bitrate_bps, Some(50_000_000));
        assert_eq!(next.min_bitrate_bps, Some(LEAST_REQUESTED_BITRATE_BPS));
        assert_eq!(next.pacing, Some(Thousandths::ONE));
        assert_eq!(next.max_parity, Some(Thousandths::ONE));
    }

    #[test]
    fn the_fovea_fits_the_share_and_the_fixed_gaze_stays_near_ahead() {
        let strong = Settings {
            foveation: Some(Thousandths(700)),
            ..current()
        };
        let next = apply_request(
            strong,
            Settings {
                fovea: Some(Thousandths(250)),
                fixed_gaze: Some(GazeOffset {
                    right: 40,
                    up: -400,
                }),
                ..Settings::default()
            },
            50_000_000,
        );
        assert_eq!(next.fovea, Some(Thousandths(175)));
        assert_eq!(
            next.fixed_gaze,
            Some(GazeOffset {
                right: 40,
                up: -kestrel_foveation::MAX_GAZE_OFFSET
            })
        );
        let unwarped = apply_request(
            current(),
            Settings {
                fovea: Some(Thousandths(50)),
                ..Settings::default()
            },
            50_000_000,
        );
        assert_eq!(unwarped.fovea, Some(Thousandths(100)));
    }

    #[test]
    fn requests_keep_what_the_session_cannot_change() {
        let mut current = current();
        current.codec = Some(Codec::H265);
        current.refresh_millihertz = Some(90_000);
        current.microphone = Some(false);
        let next = apply_request(
            current,
            Settings {
                codec: Some(Codec::H264),
                refresh_millihertz: Some(120_000),
                microphone: Some(true),
                bitrate_mode: Some(BitrateMode::Fixed),
                ..Settings::default()
            },
            50_000_000,
        );
        assert_eq!(
            next,
            Settings {
                bitrate_mode: Some(BitrateMode::Fixed),
                ..current
            }
        );
    }

    #[test]
    fn a_least_above_the_most_moves_the_field_left_out() {
        let raise_least = Settings {
            min_parity: Some(Thousandths(300)),
            min_bitrate_bps: Some(60_000_000),
            ..Settings::default()
        };
        let next = apply_request(current(), raise_least, 50_000_000);
        assert_eq!(
            (next.min_parity, next.max_parity),
            (Some(Thousandths(300)), Some(Thousandths(300)))
        );
        assert_eq!(
            (next.min_bitrate_bps, next.bitrate_bps),
            (Some(50_000_000), Some(50_000_000))
        );

        let lower_most = Settings {
            max_parity: Some(Thousandths(50)),
            bitrate_bps: Some(5_000_000),
            ..Settings::default()
        };
        let next = apply_request(current(), lower_most, 50_000_000);
        assert_eq!(
            (next.min_parity, next.max_parity),
            (Some(Thousandths(50)), Some(Thousandths(50)))
        );
        assert_eq!(
            (next.min_bitrate_bps, next.bitrate_bps),
            (Some(5_000_000), Some(5_000_000))
        );

        let both = Settings {
            min_parity: Some(Thousandths(400)),
            max_parity: Some(Thousandths(200)),
            ..Settings::default()
        };
        let next = apply_request(current(), both, 50_000_000);
        assert_eq!(
            (next.min_parity, next.max_parity),
            (Some(Thousandths(200)), Some(Thousandths(200)))
        );
    }

    #[test]
    fn more_parity_makes_smaller_blocks() {
        let fec = |most| fec_config(1200, most).unwrap().max_data_shards();
        assert_eq!(fec(0.1), 230);
        assert_eq!(fec(1.0), 127);
    }

    #[test]
    fn send_rate_and_bitrate_convert_both_ways() {
        // Parity comes in whole shards, so the frame size the overhead is
        // taken at shifts it by a few percent.
        for loss in [0.0, 0.01, 0.1] {
            let model = model(loss);
            for video_bps in [10_000_000, 25_000_000, 50_000_000] {
                let back = model.video_bps_for(model.send_bps(video_bps));
                assert!(
                    back.abs_diff(video_bps) <= video_bps / 20,
                    "{video_bps} came back as {back} at {loss} loss"
                );
            }
        }
        let model = model(0.0);
        // A 69,444 byte frame is 58 data and 3 parity shards; each datagram
        // carries 1200 of its 1242 bytes.
        let send = model.send_bps(50_000_000);
        assert!(
            (send / 100e6 - 61.0 / 58.0 * 1242.0 / 1200.0).abs() < 1e-6,
            "{send}"
        );
        assert_eq!(model.video_bps_for(1e9), 50_000_000);
        assert_eq!(model.video_bps_for(1.0), 10_000_000);
    }

    #[test]
    fn the_most_send_rate_gives_the_most_bitrate() {
        for loss in [0.0, 0.01, 0.1] {
            for refresh in [72.0, 90.0, 120.0] {
                let mut model = model(loss);
                model.frame_rate = refresh;
                for parity in [0.1, 0.05] {
                    model.parity.least = parity;
                    assert_eq!(model.video_bps_for(model.send_bounds().1), model.max_bps);
                }
            }
        }
    }

    #[test]
    fn frames_below_the_share_are_spread_over_less_time() {
        let model = model(0.0);
        let share = 69_444;
        let interval = Duration::from_secs(1) / 90;
        let full = model.spread(share);
        assert!(full.abs_diff(interval / 4) < Duration::from_micros(1));
        assert!(model.spread(share / 2).abs_diff(interval / 8) < Duration::from_micros(1));
        assert!(model.spread(share * 5).abs_diff(interval / 4) < Duration::from_micros(1));
    }

    #[test]
    fn pacer_batches_unpaced_and_bounds_paced_quanta() {
        let mut unpaced = Pacer::new(Duration::ZERO, 150);
        let mut pos = 0;
        let mut sizes = Vec::new();
        while pos < 150 {
            let (end, _) = unpaced.wait_and_batch(pos);
            sizes.push(end - pos);
            pos = end;
        }
        assert_eq!(sizes, [64, 64, 22]);

        let spread = Duration::from_micros(2_000);
        let started = Instant::now();
        let mut paced = Pacer::new(spread, 100);
        let mut pos = 0;
        let mut batches = 0usize;
        while pos < 100 {
            let (end, _) = paced.wait_and_batch(pos);
            assert!((1..=MAX_PACED_BURST).contains(&(end - pos)));
            batches += 1;
            pos = end;
        }
        let elapsed = started.elapsed();
        assert!((5..=20).contains(&batches), "batches={batches}");
        assert!(
            elapsed >= Duration::from_micros(1_600),
            "elapsed={elapsed:?}"
        );
    }

    #[test]
    fn pacer_reschedules_after_preemption_instead_of_bursting() {
        let mut pacer = Pacer::new(Duration::from_micros(2_000), 100);
        let (batch1_end, _) = pacer.wait_and_batch(0);
        // Simulate a 3 ms OS preemption mid-frame (past the entire spread).
        thread::sleep(Duration::from_millis(3));
        let (batch2_end, t2) = pacer.wait_and_batch(batch1_end);
        let (_, t3) = pacer.wait_and_batch(batch2_end);
        // Without catch-up clamping, batch 3 would fire immediately (0 us gap).
        // With clamping, it waits its full pacing quantum (~200 us).
        let gap_ns = t3.saturating_sub(t2);
        assert!(
            gap_ns >= PACING_QUANTUM_NS / 2,
            "expected paced gap after preemption, got {gap_ns} ns"
        );
    }
}
