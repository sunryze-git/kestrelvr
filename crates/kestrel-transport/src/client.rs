//! The headset side: connects, reconnects after a lost link, and turns
//! datagrams into frames.

use std::io::ErrorKind;
use std::mem;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::num::NonZeroI64;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use kestrel_proto::clock::ClockSync;
use kestrel_proto::control::{
    Capabilities, Close, CloseReason, ControlMessage, Hello, IdrRequest, ProtocolVersion,
    SessionAccept, SessionRequest, SessionToken, Settings, Welcome,
};
use kestrel_proto::datagram::{Datagram, StreamId};
use kestrel_proto::feedback::{DisplayTiming, FeedbackRecord, FrameTimes, ReceiveSample};
use kestrel_proto::input::{self, Haptics, InputRecord};
use kestrel_proto::{PROTOCOL_MAJOR, ViewSize};

use crate::clock::MinWindow;
use crate::control::{self, ControlLink, Interrupted, LinkEvent, LinkLoss};
use crate::loss::LossTracker;
use crate::reassembly::{Outcome, Reassembler, ReassemblyStats, ReceivedFrame};
use crate::time::{XrClock, monotonic_ns, monotonic_us};
use crate::udp::{self, PacketCounter};
use crate::{CloseCause, Error, Eye, LINK_TIMEOUT, MAX_DATAGRAM, is_complete, lock, spawn};

/// How long a connection may take from `Hello` to the first `Settings`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause between connection attempts.
const RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// How often blocked threads check whether the client was dropped.
const POLL: Duration = Duration::from_millis(50);

/// Reassembled frames waiting for the app, per eye. A frame that finds the
/// queue full is dropped and the eye waits for a keyframe.
const FRAME_QUEUE: usize = 4;

/// Events queued for the application before new ones are dropped.
const EVENT_QUEUE: usize = 1024;

/// Every this many media datagrams one gets its receive time reported.
const SAMPLE_EVERY: u64 = 8;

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
    /// Recommended per-eye render size.
    pub view_size: ViewSize,
    pub refresh_rates_millihertz: Vec<u32>,
    /// How long after its first shard a frame may stay incomplete. Then it
    /// is dropped and the eye's next keyframe requested.
    pub frame_deadline: Duration,
    /// How long to keep trying to reach the server, counted from the first
    /// attempt or from losing the link. Matches the server's grace period
    /// by default.
    pub reconnect_window: Duration,
    pub clock: XrClock,
}

impl ClientConfig {
    #[must_use]
    pub fn new(
        server: SocketAddr,
        capabilities: Capabilities,
        view_size: ViewSize,
        refresh_rates_millihertz: Vec<u32>,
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
            view_size,
            refresh_rates_millihertz,
            frame_deadline: Duration::from_millis(100),
            reconnect_window: Duration::from_secs(30),
            clock: XrClock::monotonic(),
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
    /// The settings in effect, every field set.
    pub settings: Settings,
}

/// What the client reports to the app.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// A session started or, with `resumed`, continued after a lost link.
    /// Each eye drops frames until its next keyframe.
    Connected {
        info: SessionInfo,
        resumed: bool,
    },
    /// The server changed settings. Fields left out are unchanged.
    Settings(Settings),
    Haptics(Haptics),
    /// The control connection went silent or closed. The client reconnects
    /// in the background.
    LinkLost,
    /// The client stopped trying. No events follow.
    Closed(CloseCause),
}

/// Where the client delivers frames and events.
#[derive(Debug)]
pub struct ClientReceivers {
    pub left: Receiver<ReceivedFrame>,
    pub right: Receiver<ReceivedFrame>,
    pub events: Receiver<ClientEvent>,
}

/// The connection to one server. Dropping it ends the session without
/// waiting for the background threads, which stop within a poll interval or
/// an unanswered connect attempt.
#[derive(Debug)]
pub struct Client {
    core: Arc<ClientCore>,
    wake: Sender<()>,
    local_udp: SocketAddr,
}

impl Client {
    /// Binds the UDP socket and starts connecting in the background. The
    /// session is reported as [`ClientEvent::Connected`].
    ///
    /// # Errors
    ///
    /// Fails if the UDP socket cannot be bound or a thread cannot be
    /// started.
    pub fn connect(config: ClientConfig) -> Result<(Self, ClientReceivers), Error> {
        let udp = udp::bind(config.udp_bind)?;
        let local_udp = udp.local_addr()?;
        let (events, event_receiver) = mpsc::sync_channel(EVENT_QUEUE);
        let (left, left_receiver) = mpsc::sync_channel(FRAME_QUEUE);
        let (right, right_receiver) = mpsc::sync_channel(FRAME_QUEUE);
        let core = Arc::new(ClientCore {
            config,
            udp,
            local_udp_port: local_udp.port(),
            counter: PacketCounter::default(),
            link: Mutex::new(None),
            epochs: AtomicU64::new(0),
            server_clock: Mutex::new(MinWindow::new()),
            reassembly: Mutex::default(),
            events,
            stopping: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });
        let (wake, woken) = mpsc::channel();
        spawn("kestrel-client-control", {
            let core = Arc::clone(&core);
            move || core.supervise(&woken)
        })?;
        spawn("kestrel-client-udp", {
            let core = Arc::clone(&core);
            move || core.receive_loop(&[left, right])
        })?;
        Ok((
            Self {
                core,
                wake,
                local_udp,
            },
            ClientReceivers {
                left: left_receiver,
                right: right_receiver,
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
    /// composing. Only servers of protocol version 0.1 or later take it
    /// ([`DisplayTiming::SINCE_MINOR`]).
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped or the datagram cannot be sent.
    pub fn send_display_timing(&self, timing: DisplayTiming) -> Result<(), Error> {
        self.core.send_datagram(StreamId::FEEDBACK, |body| {
            FeedbackRecord::DisplayTiming(timing).encode(body)
        })
    }

    /// Asks for a keyframe on `eye`, for example after a decoder error.
    /// The client does this on its own when a frame cannot be reassembled.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped.
    pub fn request_idr(&self, eye: Eye, frame_index: Option<u32>) -> Result<(), Error> {
        self.core
            .send_control(ControlMessage::IdrRequest(IdrRequest {
                stream: eye.stream(),
                frame_index,
            }))
    }

    /// Asks the server to change settings. The answer arrives as
    /// [`ClientEvent::Settings`] and may differ from the request.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped.
    pub fn request_settings(&self, settings: Settings) -> Result<(), Error> {
        self.core
            .send_control(ControlMessage::SettingsRequest(settings))
    }

    /// Converts headset `XrTime` to server monotonic time, or `None` before
    /// the first clock query of this connection.
    ///
    /// Protocol v0 gives the client only the server's send time of each
    /// query, so the result trails the server clock by the smallest
    /// server-to-client delay, about half the round trip on a symmetric
    /// link. The server's own estimate,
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
        *lock(&self.core.reassembly)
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
    }
}

#[derive(Debug)]
struct ClientCore {
    config: ClientConfig,
    udp: UdpSocket,
    local_udp_port: u16,
    counter: PacketCounter,
    link: Mutex<Option<ActiveLink>>,
    /// Counts `SessionAccept`s, so the datagram receiver knows when to start
    /// over.
    epochs: AtomicU64,
    /// Smallest `XrTime` minus server time seen in clock queries.
    server_clock: Mutex<MinWindow<i64, i64>>,
    /// The datagram receiver's counts, kept current by its thread.
    reassembly: Mutex<[ReassemblyStats; 2]>,
    events: SyncSender<ClientEvent>,
    stopping: AtomicBool,
    closed: AtomicBool,
}

#[derive(Debug)]
struct ActiveLink {
    control: ControlLink,
    server_udp: SocketAddr,
    epoch: u64,
}

/// A connection that reached `SessionAccept`.
struct Established {
    link: ControlLink,
    link_events: Receiver<LinkEvent>,
    welcome: Welcome,
    accept: SessionAccept,
    deadline: Instant,
}

enum Attempt {
    /// Try again until the reconnect window ends; the cause is reported if
    /// it does.
    Retry(Option<CloseCause>),
    Fatal(CloseCause),
}

enum SessionEnd {
    Lost,
    Closed(CloseCause),
}

impl ClientCore {
    fn link(&self) -> MutexGuard<'_, Option<ActiveLink>> {
        lock(&self.link)
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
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
        let Some(to) = self.link().as_ref().map(|active| active.server_udp) else {
            return Ok(());
        };
        udp::send_message(&self.udp, to, &self.counter, stream, write_body)
    }

    /// Connects, serves the session and reconnects after a lost link until
    /// the reconnect window runs out or the server ends the session.
    fn supervise(&self, woken: &Receiver<()>) {
        let mut token = None;
        let mut trying_since = Instant::now();
        let mut failure = CloseCause::LinkLost;
        let cause = loop {
            if self.stopping() {
                break None;
            }
            let served = self.establish(token).and_then(|established| {
                token = Some(established.accept.token);
                self.serve(established)
            });
            match served {
                Ok(SessionEnd::Lost) => {
                    if !self.stopping() {
                        self.send_event(ClientEvent::LinkLost);
                    }
                    trying_since = Instant::now();
                    failure = CloseCause::LinkLost;
                }
                Ok(SessionEnd::Closed(cause)) | Err(Attempt::Fatal(cause)) => break Some(cause),
                Err(Attempt::Retry(cause)) => {
                    if let Some(cause) = cause {
                        failure = cause;
                    }
                    if trying_since.elapsed() >= self.config.reconnect_window {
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

    /// Runs one connection from TCP connect to `SessionAccept`.
    fn establish(&self, token: Option<SessionToken>) -> Result<Established, Attempt> {
        let config = &self.config;
        let stream = TcpStream::connect_timeout(&config.server, LINK_TIMEOUT).map_err(|error| {
            tracing::debug!("cannot reach {}: {error}", config.server);
            Attempt::Retry(None)
        })?;
        let (link, link_events) = ControlLink::open(stream).map_err(|error| {
            tracing::warn!("cannot start a control connection: {error}");
            Attempt::Retry(None)
        })?;
        link.send(ControlMessage::Hello(Hello {
            version: ProtocolVersion::CURRENT,
            capabilities: config.capabilities,
            device_name: config.device_name.clone(),
            view_size: config.view_size,
            refresh_rates_millihertz: config.refresh_rates_millihertz.clone(),
        }));
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let welcome = match self.next_message(&link_events, deadline) {
            Ok(ControlMessage::Welcome(welcome)) if welcome.version.major == PROTOCOL_MAJOR => {
                welcome
            }
            Ok(ControlMessage::Welcome(Welcome { version, .. }))
            | Err(Interrupted::Lost(LinkLoss::ForeignVersion(version))) => {
                link.close(CloseReason::VERSION_MISMATCH, None);
                return Err(Attempt::Fatal(CloseCause::VersionMismatch {
                    local: ProtocolVersion::CURRENT,
                    peer: version,
                }));
            }
            other => return Err(refused(&link, other)),
        };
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
            welcome,
            accept,
            deadline,
        })
    }

    /// [`control::next_message`] that gives up early when the client is
    /// dropped.
    fn next_message(
        &self,
        link_events: &Receiver<LinkEvent>,
        deadline: Instant,
    ) -> Result<ControlMessage, Interrupted> {
        loop {
            let slice = deadline.min(Instant::now() + POLL);
            match control::next_message(link_events, slice) {
                Err(Interrupted::Timeout) if !self.stopping() && Instant::now() < deadline => {}
                result => return result,
            }
        }
    }

    /// Publishes the connection, so datagrams flow while the first
    /// `Settings` is on its way, and handles control messages until the link
    /// is lost or the session ends.
    fn serve(&self, established: Established) -> Result<SessionEnd, Attempt> {
        let Established {
            link,
            link_events,
            welcome,
            accept,
            deadline,
        } = established;
        let server_udp = SocketAddr::new(link.peer().ip(), accept.udp_port);
        self.counter.reset();
        lock(&self.server_clock).clear();
        let epoch = self.epochs.fetch_add(1, Ordering::Relaxed) + 1;
        *self.link() = Some(ActiveLink {
            control: link,
            server_udp,
            epoch,
        });
        let settings = match self.next_message(&link_events, deadline) {
            Ok(ControlMessage::Settings(settings)) if is_complete(&settings) => settings,
            other => {
                let active = self.link().take().expect("only serve clears the link");
                return Err(refused(&active.control, other));
            }
        };
        self.send_event(ClientEvent::Connected {
            info: SessionInfo {
                server_version: welcome.version,
                server_name: welcome.server_name,
                capabilities: welcome.capabilities,
                settings,
            },
            resumed: accept.resumed,
        });
        let end = loop {
            let event = link_events
                .recv()
                .unwrap_or(LinkEvent::Lost(LinkLoss::Closed));
            match event {
                LinkEvent::Message(ControlMessage::Heartbeat) => {}
                LinkEvent::Message(ControlMessage::Settings(settings)) => {
                    self.send_event(ClientEvent::Settings(settings));
                }
                LinkEvent::Message(ControlMessage::Close(close)) => {
                    break close_end(close);
                }
                LinkEvent::Message(message) => {
                    tracing::warn!("unexpected control message from the server: {message:?}");
                    if let Some(active) = &*self.link() {
                        active.control.close(
                            CloseReason::PROTOCOL_ERROR,
                            Some("unexpected message during the session"),
                        );
                    }
                    break SessionEnd::Lost;
                }
                LinkEvent::Lost(loss) => {
                    tracing::info!("control link lost: {loss:?}");
                    break SessionEnd::Lost;
                }
            }
        };
        *self.link() = None;
        Ok(end)
    }

    /// Answers clock queries, rebuilds frames and sends feedback until the
    /// client is dropped.
    fn receive_loop(&self, frames: &[SyncSender<ReceivedFrame>; 2]) {
        let mut receiver = DatagramReceiver {
            core: self,
            reassembler: Reassembler::new(self.config.frame_deadline),
            loss: LossTracker::new(),
            samples: Vec::new(),
            media_received: 0,
            epoch: 0,
            outcomes: Vec::new(),
        };
        let mut buf = vec![0; MAX_DATAGRAM];
        let mut read_timeout = None;
        while !self.stopping() {
            let now = Instant::now();
            let until_deadline = receiver
                .reassembler
                .next_deadline()
                .map_or(POLL, |deadline| deadline.saturating_duration_since(now));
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
            match self.udp.recv_from(&mut buf) {
                Ok((len, from)) => {
                    let at = (Instant::now(), self.config.clock.now());
                    receiver.receive(&buf[..len], from, at);
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(error) => tracing::debug!("datagram receive failed: {error}"),
            }
            receiver
                .reassembler
                .expire(Instant::now(), &mut receiver.outcomes);
            receiver.handle_outcomes(frames);
            *lock(&self.reassembly) = receiver.reassembler.stats();
        }
    }
}

/// State of the datagram receiver thread.
struct DatagramReceiver<'a> {
    core: &'a ClientCore,
    reassembler: Reassembler,
    loss: LossTracker,
    samples: Vec<ReceiveSample>,
    media_received: u64,
    epoch: u64,
    outcomes: Vec<Outcome>,
}

impl DatagramReceiver<'_> {
    fn receive(&mut self, datagram: &[u8], from: SocketAddr, at: (Instant, i64)) {
        let Some((server_udp, epoch)) = self
            .core
            .link()
            .as_ref()
            .map(|active| (active.server_udp, active.epoch))
        else {
            return;
        };
        if epoch != self.epoch {
            self.epoch = epoch;
            self.reassembler.reset();
            self.loss = LossTracker::new();
            self.samples.clear();
        }
        if from.ip() != server_udp.ip() {
            return;
        }
        match Datagram::decode(datagram) {
            Ok(Datagram::Media { header, payload }) => {
                self.loss.record(header.counter);
                self.media_received += 1;
                if self.media_received.is_multiple_of(SAMPLE_EVERY)
                    && self.samples.len() < MAX_SAMPLES
                {
                    self.samples.push(ReceiveSample {
                        counter: header.counter,
                        time_us: monotonic_us(),
                    });
                }
                self.reassembler
                    .push(&header, payload, at, &mut self.outcomes);
            }
            Ok(Datagram::Message { header, payload }) => {
                self.loss.record(header.counter);
                match header.stream {
                    StreamId::CLOCK_SYNC => self.answer_clock_query(payload, at.1, server_udp),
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
            Err(error) => tracing::debug!("dropping a datagram: {error}"),
        }
    }

    fn answer_clock_query(&self, payload: &[u8], received: i64, to: SocketAddr) {
        let Ok(ClockSync::Query { server_send_ns }) = ClockSync::decode(payload) else {
            return;
        };
        let response = ClockSync::Response {
            server_send_ns,
            client_receive: received,
            client_send: self.core.config.clock.now(),
        };
        let sent = udp::send_message(
            &self.core.udp,
            to,
            &self.core.counter,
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
            lock(&self.core.server_clock).push(monotonic_ns(), ahead, ahead);
        }
    }

    fn handle_outcomes(&mut self, frames: &[SyncSender<ReceivedFrame>; 2]) {
        while !self.outcomes.is_empty() {
            for outcome in mem::take(&mut self.outcomes) {
                match outcome {
                    Outcome::Delivered(frame) => {
                        let (eye, times) = (frame.eye, frame.frame_times());
                        if let Err(TrySendError::Full(frame)) = frames[eye.index()].try_send(frame)
                        {
                            tracing::debug!("frame {} not taken by the app", frame.frame_index);
                            self.reassembler.not_taken(
                                eye,
                                frame.frame_index,
                                Instant::now(),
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
                    Outcome::RequestIdr { eye, frame_index } => {
                        let _ = self
                            .core
                            .send_control(ControlMessage::IdrRequest(IdrRequest {
                                stream: eye.stream(),
                                frame_index: Some(frame_index),
                            }));
                    }
                }
            }
        }
    }

    /// Sends the per-frame feedback datagram of protocol.md section 7.
    fn send_feedback(&mut self, times: FrameTimes) {
        let mut records = Vec::with_capacity(3);
        records.extend(self.loss.report().map(FeedbackRecord::Loss));
        if !self.samples.is_empty() {
            records.push(FeedbackRecord::ReceiveTimes(mem::take(&mut self.samples)));
        }
        records.push(FeedbackRecord::FrameTimes(times));
        let sent = self.core.send_datagram(StreamId::FEEDBACK, |body| {
            records.iter().try_for_each(|record| record.encode(body))
        });
        if let Err(error) = sent {
            tracing::debug!("feedback not sent: {error}");
        }
    }
}

/// What a `Close` from the server means for the session. Any reason but
/// `NORMAL` ends only the connection, and the client tries to resume.
fn close_end(close: Close) -> SessionEnd {
    if close.reason == CloseReason::NORMAL {
        SessionEnd::Closed(CloseCause::Peer {
            reason: close.reason,
            detail: close.message,
        })
    } else {
        tracing::info!("server closed the link: {close:?}");
        SessionEnd::Lost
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
            (CloseReason::BUSY, _) => Attempt::Retry(Some(CloseCause::Peer {
                reason: close.reason,
                detail: close.message,
            })),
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
