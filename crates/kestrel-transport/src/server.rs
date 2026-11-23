//! The PC side: accepts headsets, keeps their sessions through link loss and
//! sends them video.

use std::io::{self, ErrorKind};
use std::mem;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kestrel_fec::Encoder;
use kestrel_proto::clock::ClockSync;
use kestrel_proto::control::{
    Capabilities, CloseReason, CodecSet, ControlMessage, FecSet, Hello, ProtocolVersion,
    SessionAccept, SessionToken, Settings, Welcome,
};
use kestrel_proto::datagram::{Datagram, ShardHeader, StreamId};
use kestrel_proto::feedback::{self, FeedbackRecord};
use kestrel_proto::frame::{FrameFlags, FrameMetadata, FramePayload};
use kestrel_proto::input::{self, Haptics, InputRecord};
use kestrel_proto::{Fov, PROTOCOL_MAJOR, Pose};

use crate::clock::{self, ClockOffset, MinWindow};
use crate::control::{self, ControlLink, Interrupted, LinkEvent, LinkLoss};
use crate::time::{monotonic_ns, monotonic_us};
use crate::udp::{self, PacketCounter};
use crate::{
    CloseCause, Error, Eye, LINK_TIMEOUT, MAX_BLOCK_SHARDS, MAX_DATAGRAM, is_complete, lock, spawn,
};

/// How long a new connection may take to reach `SessionRequest`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the datagram receiver checks whether the server was dropped.
/// Events queued for the application before new ones are dropped.
const EVENT_QUEUE: usize = 1024;

/// Handshakes running at once; further connections are closed unanswered.
const MAX_HANDSHAKES: usize = 4;

const POLL: Duration = Duration::from_millis(100);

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
    /// Parity shards per data shard, from 0.0 to 1.0.
    pub parity_ratio: f32,
    /// How long a session waits for its client to come back after the link
    /// is lost.
    pub grace_period: Duration,
}

impl ServerConfig {
    #[must_use]
    pub fn new(listen: SocketAddr, capabilities: Capabilities) -> Self {
        Self {
            listen,
            udp_port: 0,
            advertised_udp_port: None,
            name: None,
            capabilities,
            shard_payload: 1200,
            parity_ratio: 0.1,
            grace_period: Duration::from_secs(30),
        }
    }

    fn fec(&self) -> Result<kestrel_fec::Config, Error> {
        if !(0.0..=1.0).contains(&self.parity_ratio) {
            return Err(Error::Config("parity ratio must be within 0.0 and 1.0"));
        }
        let smallest_frame = FramePayload {
            block_count: 1,
            metadata: FrameMetadata {
                display_time: 0,
                view_pose: Pose::default(),
                fov: Fov::default(),
                flags: FrameFlags::empty(),
            },
            bitstream: &[],
        };
        // The first shard holds the frame prefix and metadata (protocol.md
        // section 5.3).
        if !(smallest_frame.encoded_len()..=1400).contains(&self.shard_payload) {
            return Err(Error::Config(
                "shard payload must be within 76 and 1400 bytes",
            ));
        }
        // Keeps k + ceil(k * ratio) below MAX_BLOCK_SHARDS, with one shard to
        // spare for rounding.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let max_data_shards =
            (f32::from(MAX_BLOCK_SHARDS - 1) / (1.0 + self.parity_ratio)).floor() as u16;
        kestrel_fec::Config::new(self.shard_payload, max_data_shards)
            .map_err(|_| Error::Config("shard payload must be even"))
    }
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
        let fec = config.fec()?;
        let listener = TcpListener::bind(config.listen)?;
        let tcp_addr = listener.local_addr()?;
        let udp = udp::bind(SocketAddr::new(tcp_addr.ip(), config.udp_port))?;
        udp.set_read_timeout(Some(POLL))?;
        let core = Arc::new(ServerCore {
            config,
            fec,
            udp_port: udp.local_addr()?.port(),
            udp,
            slot: Mutex::new(Slot::Empty),
            stopping: AtomicBool::new(false),
            handshakes: AtomicUsize::new(0),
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
            session.end(None, Some("the server is shutting down"));
        }
    }
}

/// A headset that completed the handshake and asked for a new session.
/// Dropping it turns the headset away.
#[derive(Debug)]
pub struct Incoming {
    core: Arc<ServerCore>,
    link: Option<(ControlLink, Receiver<LinkEvent>)>,
    hello: Hello,
    capabilities: Capabilities,
    peer: SocketAddr,
    client_udp: SocketAddr,
}

impl Incoming {
    /// The headset's `Hello`: its capabilities, name, view size and refresh
    /// rates.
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

    /// Starts the session with `settings`, which must set every field and
    /// name a codec from [`capabilities`](Self::capabilities). Returns the
    /// session and the channel of its events, which disconnects after the
    /// session ends.
    ///
    /// # Errors
    ///
    /// Fails on incomplete or unsupported settings, which turns the headset
    /// away, or if a thread cannot be started.
    pub fn accept(
        mut self,
        settings: Settings,
    ) -> Result<(ServerSession, Receiver<ServerEvent>), Error> {
        check_settings(&settings, self.capabilities.codecs)?;
        if !is_complete(&settings) {
            return Err(Error::Settings("the first settings must set every field"));
        }
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(|error| Error::Io(io::Error::other(error)))?;
        let Some((link, link_events)) = self.link.take() else {
            return Err(Error::SessionClosed);
        };
        let (events, receiver) = mpsc::sync_channel(EVENT_QUEUE);
        let session = Arc::new(SessionCore {
            server: Arc::clone(&self.core),
            token: SessionToken(token),
            hello: self.hello.clone(),
            capabilities: self.capabilities,
            events,
            state: Mutex::new(LinkState::Lost {
                since: Instant::now(),
                client_ip: self.client_udp.ip(),
            }),
            counter: PacketCounter::default(),
            frame_indexes: [AtomicU32::new(0), AtomicU32::new(0)],
            clock: Mutex::new(MinWindow::new()),
            last_datagram_ns: AtomicU64::new(0),
            settings: Mutex::new(settings),
            generations: AtomicU64::new(0),
        });
        let generation = session
            .connect(link, self.client_udp, false)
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
        Ok((ServerSession { core: session }, receiver))
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if let Some((link, _)) = self.link.take() {
            link.close(CloseReason::NORMAL, Some("the server declined the session"));
            let mut slot = self.core.slot();
            if matches!(*slot, Slot::Pending) {
                *slot = Slot::Empty;
            }
        }
    }
}

/// What a session reports to the server.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerEvent {
    Input(InputRecord),
    Feedback(FeedbackRecord),
    /// The client could not decode a frame of `eye` and drops that eye's
    /// frames until a keyframe. Make the eye's next frame one.
    IdrRequested {
        eye: Eye,
        frame_index: Option<u32>,
    },
    /// The user changed a setting on the headset. Answer with
    /// [`ServerSession::send_settings`].
    SettingsRequested(Settings),
    /// No control frame, or no datagram from the client, for 2 s. Frames
    /// are dropped until the client resumes or the grace period ends.
    LinkLost,
    /// The client came back within the grace period. Make the next frame of
    /// each eye a keyframe.
    Resumed,
    /// The session ended. No events follow.
    Closed(CloseCause),
}

/// One headset's session. Dropping it ends the session.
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

    /// Sends one eye's encoded frame and returns its frame index, which
    /// feedback and IDR requests refer to. The frame is split into shards
    /// with parity as configured. While the link is lost the frame is
    /// dropped.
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
        let Some(to) = session.client_udp()? else {
            return Ok(frame_index);
        };
        let mut payload = FramePayload {
            block_count: 0,
            metadata: *metadata,
            bitstream,
        };
        let len = payload.encoded_len();
        payload.block_count =
            u8::try_from(server.fec.block_count(len)).map_err(|_| Error::FrameTooLarge { len })?;
        let mut bytes = Vec::with_capacity(len);
        payload.encode(&mut bytes)?;
        let ratio = if session.capabilities.fec.contains(FecSet::REED_SOLOMON_GF8) {
            server.config.parity_ratio
        } else {
            0.0
        };
        let shards = Encoder::new(server.fec)
            .encode(&bytes, ratio)
            .map_err(|_| Error::FrameTooLarge { len })?;
        let mut datagram =
            Vec::with_capacity(usize::from(ShardHeader::LEN) + server.fec.shard_payload());
        let mut first_error = None;
        for shard in shards {
            datagram.clear();
            ShardHeader {
                stream: eye.stream(),
                counter: session.counter.next(),
                frame_index,
                block_index: shard.block,
                shard_index: shard.index,
                data_shards: shard.data_count,
                parity_shards: shard.parity_count,
                send_time_us: monotonic_us(),
            }
            .encode(&mut datagram);
            datagram.extend_from_slice(&shard.payload);
            if let Err(error) = server.udp.send_to(&datagram, to) {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error.into()),
            None => Ok(frame_index),
        }
    }

    /// Sends haptics records on the input stream. Dropped while the link is
    /// lost.
    ///
    /// # Errors
    ///
    /// Fails if the session has ended or the datagram cannot be sent.
    pub fn send_haptics(&self, haptics: &[Haptics]) -> Result<(), Error> {
        let session = &self.core;
        let Some(to) = session.client_udp()? else {
            return Ok(());
        };
        udp::send_message(
            &session.server.udp,
            to,
            &session.counter,
            StreamId::INPUT,
            |body| {
                haptics
                    .iter()
                    .try_for_each(|haptics| InputRecord::Haptics(*haptics).encode(body))
            },
        )
    }

    /// Tells the client which settings are now in effect. Fields left out
    /// are unchanged.
    ///
    /// # Errors
    ///
    /// Fails if the codec is not in the session's codec set or the session
    /// has ended.
    pub fn send_settings(&self, settings: Settings) -> Result<(), Error> {
        let session = &self.core;
        check_settings(&settings, session.capabilities.codecs)?;
        let state = session.state();
        let mut current = lock(&session.settings);
        match &*state {
            LinkState::Closed => return Err(Error::SessionClosed),
            LinkState::Connected { link, .. } => link.send(ControlMessage::Settings(settings)),
            LinkState::Lost { .. } => {}
        }
        *current = merge(*current, settings);
        Ok(())
    }

    /// The current mapping between headset `XrTime` and
    /// [`monotonic_ns`](crate::monotonic_ns), or `None` before the first
    /// clock sync answer of this connection.
    #[must_use]
    pub fn clock_offset(&self) -> Option<ClockOffset> {
        lock(&self.core.clock).best()
    }

    /// Ends the session and tells the client.
    pub fn close(self) {
        drop(self);
    }
}

impl Drop for ServerSession {
    fn drop(&mut self) {
        self.core.end(None, Some("the server ended the session"));
    }
}

#[derive(Debug)]
struct ServerCore {
    config: ServerConfig,
    fec: kestrel_fec::Config,
    udp: UdpSocket,
    udp_port: u16,
    slot: Mutex<Slot>,
    stopping: AtomicBool,
    handshakes: AtomicUsize,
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

    /// Decides what a `SessionRequest` gets (protocol.md section 4.8).
    fn claim(&self, resume: Option<SessionToken>) -> Claim {
        let mut slot = self.slot();
        match &*slot {
            Slot::Active(session) if session.is_closed() => {
                *slot = Slot::Pending;
                Claim::New
            }
            Slot::Active(session) if resume == Some(session.token) => {
                Claim::Resume(Arc::clone(session))
            }
            Slot::Active(session) if session.is_link_lost() => {
                session.close_state(Some(CloseCause::Replaced), None);
                *slot = Slot::Pending;
                Claim::New
            }
            Slot::Active(_) | Slot::Pending => Claim::Busy,
            Slot::Empty => {
                *slot = Slot::Pending;
                Claim::New
            }
        }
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
    hello: Hello,
    capabilities: Capabilities,
    events: SyncSender<ServerEvent>,
    state: Mutex<LinkState>,
    counter: PacketCounter,
    frame_indexes: [AtomicU32; 2],
    clock: Mutex<MinWindow<u64, ClockOffset>>,
    last_datagram_ns: AtomicU64,
    /// Every field set: what a resumed client gets.
    settings: Mutex<Settings>,
    /// Numbers control connections, so a late report from a replaced one
    /// is ignored.
    generations: AtomicU64,
}

#[derive(Debug)]
enum LinkState {
    Connected {
        link: ControlLink,
        client_udp: SocketAddr,
        generation: u64,
    },
    Lost {
        since: Instant,
        client_ip: IpAddr,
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

    fn is_link_lost(&self) -> bool {
        matches!(*self.state(), LinkState::Lost { .. })
    }

    fn is_closed(&self) -> bool {
        matches!(*self.state(), LinkState::Closed)
    }

    /// Where datagrams go, or `None` while the link is lost.
    fn client_udp(&self) -> Result<Option<SocketAddr>, Error> {
        match &*self.state() {
            LinkState::Connected { client_udp, .. } => Ok(Some(*client_udp)),
            LinkState::Lost { .. } => Ok(None),
            LinkState::Closed => Err(Error::SessionClosed),
        }
    }

    fn client_ip(&self) -> Option<IpAddr> {
        match &*self.state() {
            LinkState::Connected { client_udp, .. } => Some(client_udp.ip()),
            LinkState::Lost { client_ip, .. } => Some(*client_ip),
            LinkState::Closed => None,
        }
    }

    /// Makes `link` the session's connection: sends `SessionAccept` and the
    /// settings and restarts the packet counter and clock sync. Returns the
    /// connection's generation, or `None` if the session has ended.
    fn connect(&self, link: ControlLink, client_udp: SocketAddr, resumed: bool) -> Option<u64> {
        let generation = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        let mut state = self.state();
        if matches!(*state, LinkState::Closed) {
            link.close(CloseReason::NORMAL, Some("the session has ended"));
            return None;
        }
        self.counter.reset();
        self.last_datagram_ns
            .store(monotonic_ns(), Ordering::Relaxed);
        lock(&self.clock).clear();
        link.send(ControlMessage::SessionAccept(SessionAccept {
            token: self.token,
            resumed,
            udp_port: self.server.advertised_udp_port(),
        }));
        link.send(ControlMessage::Settings(*lock(&self.settings)));
        *state = LinkState::Connected {
            link,
            client_udp,
            generation,
        };
        drop(state);
        if resumed {
            self.send_event(ServerEvent::Resumed);
        }
        Some(generation)
    }

    fn dispatch(&self, link_events: &Receiver<LinkEvent>, generation: u64) {
        loop {
            let event = link_events
                .recv()
                .unwrap_or(LinkEvent::Lost(LinkLoss::Closed));
            match event {
                LinkEvent::Message(ControlMessage::Heartbeat) => {}
                LinkEvent::Message(ControlMessage::IdrRequest(request)) => {
                    match Eye::from_stream(request.stream) {
                        Some(eye) => self.send_event(ServerEvent::IdrRequested {
                            eye,
                            frame_index: request.frame_index,
                        }),
                        None => {
                            tracing::debug!("IDR request for unknown stream {}", request.stream);
                        }
                    }
                }
                LinkEvent::Message(ControlMessage::SettingsRequest(settings)) => {
                    self.send_event(ServerEvent::SettingsRequested(settings));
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
                LinkEvent::Message(message) => {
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

    /// Starts the grace period if `generation` is still the session's
    /// connection.
    fn link_lost(&self, generation: u64) {
        let mut state = self.state();
        let LinkState::Connected {
            client_udp,
            generation: current,
            ..
        } = &*state
        else {
            return;
        };
        if *current != generation {
            return;
        }
        let client_ip = client_udp.ip();
        *state = LinkState::Lost {
            since: Instant::now(),
            client_ip,
        };
        drop(state);
        self.send_event(ServerEvent::LinkLost);
    }

    /// Marks the session closed and reports `cause`. With `farewell`, a
    /// connected client gets `Close(NORMAL)` with that detail. Returns
    /// whether the session was still open.
    fn close_state(&self, cause: Option<CloseCause>, farewell: Option<&str>) -> bool {
        let previous = mem::replace(&mut *self.state(), LinkState::Closed);
        if let (LinkState::Connected { link, .. }, Some(detail)) = (&previous, farewell) {
            link.close(CloseReason::NORMAL, Some(detail));
        }
        if matches!(previous, LinkState::Closed) {
            return false;
        }
        if let Some(cause) = cause {
            self.send_event(ServerEvent::Closed(cause));
        }
        true
    }

    fn end(&self, cause: Option<CloseCause>, farewell: Option<&str>) {
        if self.close_state(cause, farewell) {
            self.server.release(self);
        }
    }

    /// Sends clock queries and watches for datagram silence and the end of
    /// the grace period until the session ends.
    fn run_timer(&self) {
        while !self.server.stopping() {
            thread::sleep(clock::QUERY_INTERVAL);
            let now_ns = monotonic_ns();
            let (query_to, silent, expired) = match &*self.state() {
                LinkState::Connected {
                    client_udp,
                    generation,
                    ..
                } => {
                    let silent_since = self.last_datagram_ns.load(Ordering::Relaxed);
                    let silent =
                        Duration::from_nanos(now_ns.saturating_sub(silent_since)) > LINK_TIMEOUT;
                    (Some(*client_udp), silent.then_some(*generation), false)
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
            } else if let Some(to) = query_to {
                let query = ClockSync::Query {
                    server_send_ns: monotonic_ns(),
                };
                let sent = udp::send_message(
                    &self.server.udp,
                    to,
                    &self.counter,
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
    fn receive(&self, datagram: &[u8], from: SocketAddr, received_ns: u64) {
        if self.client_ip() != Some(from.ip()) {
            return;
        }
        let Ok(Datagram::Message { header, payload }) = Datagram::decode(datagram) else {
            return;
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
                }
            }
            StreamId::INPUT => input::decode(payload)
                .map_while(Result::ok)
                .for_each(|record| self.send_event(ServerEvent::Input(record))),
            StreamId::FEEDBACK => feedback::decode(payload)
                .map_while(Result::ok)
                .for_each(|record| self.send_event(ServerEvent::Feedback(record))),
            _ => {}
        }
    }
}

fn check_settings(settings: &Settings, codecs: CodecSet) -> Result<(), Error> {
    match settings.codec {
        Some(codec) if !codecs.contains(codec.flag()) => {
            Err(Error::Settings("the codec is not one both sides support"))
        }
        _ => Ok(()),
    }
}

fn merge(current: Settings, update: Settings) -> Settings {
    Settings {
        codec: update.codec.or(current.codec),
        view_size: update.view_size.or(current.view_size),
        refresh_millihertz: update.refresh_millihertz.or(current.refresh_millihertz),
        bitrate_bps: update.bitrate_bps.or(current.bitrate_bps),
        bitrate_mode: update.bitrate_mode.or(current.bitrate_mode),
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
    let (link, link_events) = match ControlLink::open(stream) {
        Ok(opened) => opened,
        Err(error) => {
            tracing::warn!("cannot start a control connection: {error}");
            return;
        }
    };
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let hello = match control::next_message(&link_events, deadline) {
        Ok(ControlMessage::Hello(hello)) if hello.version.major == PROTOCOL_MAJOR => hello,
        Ok(ControlMessage::Hello(Hello { version, .. }))
        | Err(Interrupted::Lost(LinkLoss::ForeignVersion(version))) => {
            link.close(CloseReason::VERSION_MISMATCH, None);
            let _ = incoming.send(Err(Error::VersionMismatch {
                local: ProtocolVersion::CURRENT,
                peer: version,
            }));
            return;
        }
        other => return reject(&link, other),
    };
    let capabilities = hello.capabilities.intersection(core.config.capabilities);
    link.send(ControlMessage::Welcome(Welcome {
        version: ProtocolVersion::CURRENT,
        capabilities,
        server_name: core.config.name.clone(),
    }));
    let request = match control::next_message(&link_events, deadline) {
        Ok(ControlMessage::SessionRequest(request)) => request,
        other => return reject(&link, other),
    };
    let client_udp = SocketAddr::new(link.peer().ip(), request.udp_port);
    match core.claim(request.resume) {
        Claim::Resume(session) => {
            drop(slot);
            if let Some(generation) = session.connect(link, client_udp, true) {
                session.dispatch(&link_events, generation);
            }
        }
        Claim::New => {
            let _ = incoming.send(Ok(Incoming {
                core: Arc::clone(core),
                peer: link.peer(),
                link: Some((link, link_events)),
                hello,
                capabilities,
                client_udp,
            }));
        }
        Claim::Busy => link.close(CloseReason::BUSY, Some("another headset is streaming")),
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
    let mut buf = vec![0; MAX_DATAGRAM];
    while !core.stopping() {
        let (len, from) = match core.udp.recv_from(&mut buf) {
            Ok(received) => received,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(error) => {
                tracing::debug!("datagram receive failed: {error}");
                continue;
            }
        };
        let received_ns = monotonic_ns();
        if let Some(session) = core.active() {
            session.receive(&buf[..len], from, received_ns);
        }
    }
}
