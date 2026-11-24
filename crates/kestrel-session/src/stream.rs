//! The network side: the transport session of the headset being streamed to
//! and the thread that applies its events.

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::num::NonZeroI64;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use kestrel_proto::control::{
    AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Hello, Settings, TrackingSet,
};
use kestrel_proto::feedback::{FeedbackRecord, FrameTimes};
use kestrel_proto::input::{Haptics, InputRecord};
use kestrel_proto::{DEFAULT_PORT, ViewSize};
use kestrel_session_link::{FromSession, Headset, SessionLink, SharedServer};
use kestrel_transport::{
    ClockOffset, CloseCause, Error, Eye, Incoming, Server, ServerConfig, ServerEvent, ServerKeys,
    ServerSession, keys, monotonic_ns,
};
use tracing::{debug, info, warn};

use crate::ffi::{HeadsetIdentity, StreamConfig};
use crate::pacing::HeadsetTiming;
use crate::pose::Motion;
use crate::telemetry::{ClientTimes, Telemetry};
use crate::{HEAD_POSES, audio, controllers, frame_pacer};

/// Eye size when the headset reports none: the Quest 2's.
const DEFAULT_EYE_SIZE: ViewSize = ViewSize {
    width: 1832,
    height: 1920,
};

const REFRESH_MILLIHERTZ: u32 = 90_000;

/// Longest headset name Monado's system and device names hold, in bytes,
/// leaving room for the terminating NUL.
const MAX_HEADSET_NAME_BYTES: usize = 255;

/// Fixed bitrate of each eye's stream.
const BITRATE_BPS: u64 = 50_000_000;

/// How long the event thread waits for an event before checking whether a
/// telemetry summary is due, and how long a wait for a headset goes before
/// checking whether to give up.
const IDLE_POLL: Duration = Duration::from_millis(500);

#[derive(Debug, Parser)]
#[command(
    version,
    about = "KestrelVR session: Monado's OpenXR service streaming to one headset"
)]
struct Args {
    /// TCP address headsets connect to. UDP binds the same IP. Ignored when
    /// kestrel-server passes its listener.
    #[arg(long, env = "KESTREL_LISTEN", default_value_t = SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_PORT)))]
    listen: SocketAddr,
    /// UDP port to bind; 0 picks a free one.
    #[arg(long, env = "KESTREL_UDP_PORT", default_value_t = 0)]
    udp_port: u16,
    /// UDP port named to headsets instead of the bound one, for port
    /// forwarding or relays.
    #[arg(long, env = "KESTREL_ADVERTISE_UDP_PORT")]
    advertise_udp_port: Option<u16>,
    /// Server name shown on the headset.
    #[arg(long, env = "KESTREL_NAME", default_value = "kestrel-session")]
    name: String,
}

/// The server headsets connect to, and the link to kestrel-server if it
/// started this process.
#[derive(Debug)]
pub struct Listening {
    pub server: SharedServer,
    pub link: Option<Arc<SessionLink>>,
}

/// Binds the server headsets connect to, as the command line or the
/// environment says, offering the audio streams in `audio`. When
/// kestrel-server started the process, the server accepts on the daemon's
/// listener and the daemon handles pairing.
///
/// # Errors
///
/// Fails if the sockets cannot be bound or the daemon's descriptors cannot
/// be used.
pub fn bind(audio: AudioSet) -> Result<Listening> {
    let keys = ServerKeys::open(&keys::default_dir()?)?;
    let linked = SessionLink::from_env().context("cannot use the sockets kestrel-server passed")?;
    bind_with(&Args::parse(), keys, audio, linked)
}

fn bind_with(
    args: &Args,
    keys: ServerKeys,
    audio: AudioSet,
    linked: Option<(TcpListener, Arc<SessionLink>)>,
) -> Result<Listening> {
    let mut config = server_config(args.listen, keys);
    config.name = Some(args.name.clone());
    config.capabilities.audio = audio;
    config.udp_port = args.udp_port;
    config.advertised_udp_port = args.advertise_udp_port;
    let (server, link) = if let Some((listener, link)) = linked {
        config.pairing_off_detail = "Pairing is off on this PC. Run kestrel pair on the PC.".into();
        let server = Server::from_listener(listener, config).with_context(|| {
            format!("cannot bind UDP port {} for kestrel-server", args.udp_port)
        })?;
        (server, Some(link))
    } else {
        let server = Server::bind(config).with_context(|| {
            format!(
                "cannot listen on {} and UDP port {}",
                args.listen, args.udp_port
            )
        })?;
        (server, None)
    };
    if let Some(port) = args.advertise_udp_port {
        info!("naming UDP port {port} to headsets");
    }
    let server = Arc::new(Mutex::new(server));
    if let Some(link) = &link {
        link.serve_pairing(Arc::clone(&server))
            .context("cannot start the pairing thread")?;
    }
    Ok(Listening { server, link })
}

fn server_config(listen: SocketAddr, keys: ServerKeys) -> ServerConfig {
    let mut config = ServerConfig::new(
        listen,
        Capabilities {
            codecs: CodecSet::H265,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::all(),
            audio: AudioSet::empty(),
        },
        keys,
    );
    config.pairing_off_detail =
        "Pairing needs kestrel-server on this PC. Start it and run kestrel pair.".into();
    config
}

/// The stream to the current headset and what the encoders and the event
/// thread share.
#[derive(Debug)]
pub struct Stream {
    state: Arc<StreamState>,
}

#[derive(Debug)]
struct StreamState {
    /// The current headset's session. A headset that replaces one waiting
    /// for its client gets a new session.
    session: RwLock<Arc<ServerSession>>,
    /// Dropped after the session, so that a headset that loses its link can
    /// resume until the stream ends.
    server: SharedServer,
    link: Option<Arc<SessionLink>>,
    config: StreamConfig,
    /// The first headset's, like `config`.
    identity: HeadsetIdentity,
    /// The headset is reachable. Frames are not encoded while it is away.
    link_up: AtomicBool,
    /// Make the next frame of each eye a keyframe.
    keyframe_wanted: [AtomicBool; 2],
    /// The session is ending on Monado's request, so a closed stream must
    /// not stop Monado again.
    ending: AtomicBool,
    telemetry: Mutex<Telemetry>,
}

impl Stream {
    /// Waits for a headset on the server and starts streaming to it. The
    /// event thread calls `stop` once the stream has ended for good, unless
    /// [`end`](Self::end) was called first. The session's state goes to
    /// kestrel-server over the link, if there is one.
    ///
    /// # Errors
    ///
    /// Fails if `cancel` is set before a headset arrives, the server stops,
    /// or the session cannot start.
    pub fn start(listening: Listening, cancel: &AtomicBool, stop: fn()) -> Result<Self> {
        let Listening { server, link } = listening;
        {
            let server = server.lock().unwrap_or_else(PoisonError::into_inner);
            info!(
                "waiting for a headset on {} (UDP {})",
                server.local_addr(),
                server.udp_addr()
            );
        }
        report(link.as_deref(), &FromSession::Waiting);
        let incoming =
            accept_headset(&server, cancel)?.context("stopped while waiting for a headset")?;
        let config = stream_config(incoming.hello());
        let identity = headset_identity(incoming.hello());
        let (session, events) = start_streaming(incoming, &config, link.as_deref())?;
        let state = Arc::new(StreamState {
            session: RwLock::new(Arc::new(session)),
            server,
            link,
            config,
            identity,
            link_up: AtomicBool::new(true),
            keyframe_wanted: [AtomicBool::new(false), AtomicBool::new(false)],
            ending: AtomicBool::new(false),
            telemetry: Mutex::new(Telemetry::new(monotonic_ns())),
        });
        thread::Builder::new()
            .name("kestrel-events".into())
            .spawn({
                let state = Arc::downgrade(&state);
                move || {
                    if handle_events(events, &state).is_break() {
                        stop();
                    }
                }
            })
            .context("cannot start the event thread")?;
        Ok(Self { state })
    }

    pub fn config(&self) -> StreamConfig {
        self.state.config
    }

    pub fn identity(&self) -> HeadsetIdentity {
        self.state.identity.clone()
    }

    /// Encoder settings for each eye.
    pub fn encoder_config(&self) -> kestrel_encode::Config {
        kestrel_encode::Config {
            width: self.state.config.eye_width,
            height: self.state.config.eye_height,
            frame_rate: self.state.config.refresh_millihertz.div_ceil(1000),
            bitrate: BITRATE_BPS,
        }
    }

    /// The current headset's session. The first frame of each eye sent to
    /// a new session must be a keyframe.
    pub fn session(&self) -> Arc<ServerSession> {
        self.state.session()
    }

    pub fn is_link_up(&self) -> bool {
        self.state.link_up.load(Ordering::Relaxed)
    }

    /// Whether the next frame of `eye` must be a keyframe. Clears the
    /// request.
    pub fn take_keyframe_request(&self, eye: Eye) -> bool {
        self.state.keyframe_wanted[eye as usize].swap(false, Ordering::Relaxed)
    }

    pub fn telemetry(&self) -> MutexGuard<'_, Telemetry> {
        self.state.telemetry()
    }

    /// Sends a vibration to the headset, if it is reachable and takes
    /// haptics.
    pub fn send_haptics(&self, haptics: &Haptics) {
        if !self.is_link_up() {
            return;
        }
        let session = self.session();
        if !session
            .capabilities()
            .tracking
            .contains(TrackingSet::HAPTICS)
        {
            return;
        }
        debug!("haptics from the app: {haptics:?}");
        if let Err(error) = session.send_haptics(&[*haptics]) {
            debug!("haptics not sent: {error}");
        }
    }

    /// Marks the end as Monado's, before the stream is dropped.
    pub fn end(&self) {
        self.state.ending.store(true, Ordering::Relaxed);
    }
}

impl StreamState {
    fn session(&self) -> Arc<ServerSession> {
        Arc::clone(&self.session.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn telemetry(&self) -> MutexGuard<'_, Telemetry> {
        self.telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Streams to the headset that replaced the current one and returns the
    /// new session's events, or `None` if the stream ends first.
    fn replace_headset(&self) -> Result<Option<Receiver<ServerEvent>>> {
        let Some(incoming) = accept_headset(&self.server, &self.ending)? else {
            return Ok(None);
        };
        let (session, events) = start_streaming(incoming, &self.config, self.link.as_deref())?;
        *self.session.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(session);
        self.link_up.store(true, Ordering::Relaxed);
        Ok(Some(events))
    }
}

/// Waits for a headset that decodes H.265. Returns `None` once `give_up` is
/// set. The server is locked for one poll at a time, so that the link
/// thread can turn pairing on and off in between.
fn accept_headset(server: &Mutex<Server>, give_up: &AtomicBool) -> Result<Option<Incoming>> {
    while !give_up.load(Ordering::Relaxed) {
        let accepted = server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .accept_timeout(IDLE_POLL);
        match accepted {
            Ok(Some(incoming)) if incoming.capabilities().codecs.contains(CodecSet::H265) => {
                return Ok(Some(incoming));
            }
            Ok(None) => {}
            Ok(Some(incoming)) => warn!(
                "turned away {}: it cannot decode H.265",
                incoming.peer_addr()
            ),
            Err(error @ Error::VersionMismatch { .. }) => warn!("{error}"),
            Err(error) => return Err(error).context("cannot accept headsets"),
        }
    }
    Ok(None)
}

/// Starts `incoming`'s session with `config`. Monado's HMD keeps the first
/// headset's eye size, so a later headset gets that size too.
fn start_streaming(
    incoming: Incoming,
    config: &StreamConfig,
    link: Option<&SessionLink>,
) -> Result<(ServerSession, Receiver<ServerEvent>)> {
    info!(
        "{} connected from {}; streaming {}x{} per eye at {} Hz",
        incoming
            .hello()
            .device_name
            .as_deref()
            .unwrap_or("a headset"),
        incoming.peer_addr(),
        config.eye_width,
        config.eye_height,
        f64::from(config.refresh_millihertz) / 1000.0
    );
    let headset = Headset {
        name: incoming.hello().device_name.clone(),
        address: incoming.peer_addr(),
        public_key: incoming.client_key(),
    };
    let started = incoming
        .accept(settings(config))
        .context("cannot start the session")?;
    report(link, &FromSession::Streaming { headset });
    Ok(started)
}

fn report(link: Option<&SessionLink>, message: &FromSession) {
    if let Some(link) = link {
        link.report(message);
    }
}

/// The headset's eye size, rounded down to even sizes for the encoder, at
/// 90 Hz.
fn stream_config(hello: &Hello) -> StreamConfig {
    let reported = hello.view_size;
    let size = if reported.width == 0 || reported.height == 0 {
        DEFAULT_EYE_SIZE
    } else {
        reported
    };
    StreamConfig {
        eye_width: u32::from(size.width & !1),
        eye_height: u32::from(size.height & !1),
        refresh_millihertz: REFRESH_MILLIHERTZ,
    }
}

/// The name and vendor id the headset's runtime reports, as `Hello` carries
/// them, with the name cut to what Monado holds.
fn headset_identity(hello: &Hello) -> HeadsetIdentity {
    let mut name = hello.device_name.clone().unwrap_or_default();
    if name.len() > MAX_HEADSET_NAME_BYTES {
        let end = name.floor_char_boundary(MAX_HEADSET_NAME_BYTES);
        name.truncate(end);
    }
    HeadsetIdentity {
        name,
        vendor_id: hello.vendor_id.unwrap_or_default(),
        has_vendor_id: hello.vendor_id.is_some(),
    }
}

/// H.265 at a fixed bitrate.
fn settings(config: &StreamConfig) -> Settings {
    Settings {
        codec: Some(Codec::H265),
        view_size: Some(ViewSize {
            width: u16::try_from(config.eye_width).unwrap_or(u16::MAX),
            height: u16::try_from(config.eye_height).unwrap_or(u16::MAX),
        }),
        refresh_millihertz: Some(config.refresh_millihertz),
        bitrate_bps: Some(BITRATE_BPS),
        bitrate_mode: Some(BitrateMode::Fixed),
    }
}

/// Applies events until the stream has ended. Breaks if Monado has to stop.
fn handle_events(mut events: Receiver<ServerEvent>, state: &Weak<StreamState>) -> ControlFlow<()> {
    loop {
        let received = events.recv_timeout(IDLE_POLL);
        let Some(state) = state.upgrade() else {
            return ControlFlow::Continue(());
        };
        match received {
            Ok(ServerEvent::Closed(cause)) => {
                state.link_up.store(false, Ordering::Relaxed);
                if state.ending.load(Ordering::Relaxed) {
                    return ControlFlow::Continue(());
                }
                if cause != CloseCause::Replaced {
                    info!("stream closed ({cause:?}); stopping the session");
                    return ControlFlow::Break(());
                }
                info!("a new headset replaced the one that lost its link");
                match state.replace_headset() {
                    Ok(Some(replaced)) => events = replaced,
                    Ok(None) => return ControlFlow::Continue(()),
                    Err(error) => {
                        warn!("{error:#}; stopping the session");
                        return ControlFlow::Break(());
                    }
                }
            }
            Ok(event) => handle_event(&event, &state),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return ControlFlow::Continue(()),
        }
        state.telemetry().report_if_due(monotonic_ns());
    }
}

/// Applies one event other than `Closed`.
fn handle_event(event: &ServerEvent, state: &StreamState) {
    let clock = || state.session().clock_offset();
    // Samples before the first clock sync cannot be placed in time.
    let server_ns = |xr_time| clock().map(|clock| clock.to_server_ns(xr_time).cast_signed());
    match event {
        ServerEvent::Input(InputRecord::HeadPose(head)) => {
            if let Some(at_ns) = server_ns(head.time) {
                HEAD_POSES
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(
                        at_ns,
                        &Motion::reported(head.pose, &head.velocity, head.flags),
                    );
            }
        }
        ServerEvent::Input(InputRecord::ControllerPose(pose)) => {
            if let Some(at_ns) = server_ns(pose.time) {
                controllers().push_pose(at_ns, pose);
            }
        }
        ServerEvent::Input(InputRecord::ControllerInput(input)) => {
            if let Some(at_ns) = server_ns(input.time)
                && controllers().push_input(at_ns, input)
            {
                debug!(
                    "{:?} controller: buttons {:?}, trigger {}, squeeze {}, thumbstick {:?}",
                    input.hand, input.buttons, input.trigger, input.squeeze, input.thumbstick
                );
            }
        }
        ServerEvent::Feedback(FeedbackRecord::FrameTimes(times)) => {
            if let (Some(eye), Some(clock)) = (Eye::from_stream(times.stream), clock()) {
                let client = client_times(times, clock);
                let mut telemetry = state.telemetry();
                if let (Some(sent), Some(decoded_ns)) = (
                    telemetry.sent_frame(eye, times.frame_index),
                    client.decode_end_ns,
                ) {
                    frame_pacer().record_decoded(eye, sent, decoded_ns.cast_signed());
                }
                telemetry.record_client(eye, times.frame_index, client);
            }
        }
        ServerEvent::Feedback(FeedbackRecord::DisplayTiming(timing)) => {
            if let Some(clock) = clock() {
                let server_ns = |xr_time| clock.to_server_ns(xr_time).cast_signed();
                frame_pacer().set_headset_timing(
                    HeadsetTiming {
                        display_ns: server_ns(timing.predicted_display_time),
                        period_ns: timing.predicted_display_period_ns,
                        latch_ns: server_ns(timing.latch_time),
                    },
                    monotonic_ns().cast_signed(),
                );
            }
        }
        ServerEvent::Feedback(FeedbackRecord::AudioPlayback(playback)) => {
            if let (Some(played_ns), Some(captured_ns)) = (
                server_ns(playback.played),
                audio::captured_ns(playback.timestamp),
            ) {
                let latency_ns = played_ns.cast_unsigned().saturating_sub(captured_ns);
                state.telemetry().record_audio_latency(latency_ns);
            }
        }
        ServerEvent::IdrRequested { eye, frame_index } => {
            info!("{eye:?} eye asked for a keyframe after frame {frame_index:?}");
            state.keyframe_wanted[*eye as usize].store(true, Ordering::Relaxed);
        }
        ServerEvent::LinkLost => {
            info!("link lost; pausing encoding until the headset resumes");
            state.link_up.store(false, Ordering::Relaxed);
            report(state.link.as_deref(), &FromSession::LinkLost);
        }
        ServerEvent::Resumed => {
            info!("headset resumed");
            for wanted in &state.keyframe_wanted {
                wanted.store(true, Ordering::Relaxed);
            }
            state.link_up.store(true, Ordering::Relaxed);
            report(state.link.as_deref(), &FromSession::LinkUp);
        }
        ServerEvent::Input(_)
        | ServerEvent::Feedback(_)
        | ServerEvent::SettingsRequested(_)
        | ServerEvent::Closed(_) => {}
    }
}

fn client_times(times: &FrameTimes, clock: ClockOffset) -> ClientTimes {
    let server_ns = |stage: Option<NonZeroI64>| stage.map(|time| clock.to_server_ns(time.get()));
    ClientTimes {
        received_ns: server_ns(times.reassembled),
        decode_start_ns: server_ns(times.decode_start),
        decode_end_ns: server_ns(times.decode_end),
        composited_ns: server_ns(times.composited),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use std::time::Instant;

    use kestrel_netsim::{TcpProxy, UdpProxy};
    use kestrel_proto::control::ProtocolVersion;
    use kestrel_proto::frame::{FrameFlags, FrameMetadata};
    use kestrel_proto::input::{Buttons, ControllerInput, ControllerPose};
    use kestrel_proto::{Fov, Hand, Pose, PoseFlags, Velocity};
    use kestrel_transport::{
        Client, ClientConfig, ClientEvent, ClientKeys, ClientReceivers, XrClock,
    };
    use tempfile::TempDir;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(15);

    fn loopback() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
    }

    /// A PC and a headset that paired, with their stores in temporary
    /// directories.
    struct Keys {
        server: ServerKeys,
        client: ClientKeys,
        _dirs: [TempDir; 2],
    }

    fn paired_keys() -> Keys {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let server = ServerKeys::open(dirs[0].path()).unwrap();
        let client = ClientKeys::open(dirs[1].path()).unwrap();
        server.add_headset(client.public_key(), None).unwrap();
        Keys {
            server,
            client,
            _dirs: dirs,
        }
    }

    fn client_config(server: SocketAddr, keys: &Keys) -> ClientConfig {
        keys.client
            .add_server(&server.to_string(), None, keys.server.public_key())
            .unwrap();
        let mut config = ClientConfig::new(
            server,
            hello(0, 0).capabilities,
            ViewSize {
                width: 1832,
                height: 1920,
            },
            vec![90_000],
            keys.client.clone(),
        );
        config.udp_bind = loopback();
        config
    }

    fn unlinked(server: Server) -> Listening {
        Listening {
            server: Arc::new(Mutex::new(server)),
            link: None,
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_connected(receivers: &ClientReceivers) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receivers.events.recv_timeout(left) {
                Ok(ClientEvent::Connected { resumed, .. }) => return resumed,
                Ok(_) => {}
                Err(error) => panic!("no session: {error}"),
            }
        }
    }

    static REPLACED_STOPPED: AtomicBool = AtomicBool::new(false);

    #[test]
    fn new_headset_takes_over_without_stopping_monado() {
        // The first headset goes through relays, so that it can go silent
        // like a killed client process.
        let udp = UdpProxy::new(1).expect("UDP relay binds");
        let keys = paired_keys();
        let mut config = server_config(loopback(), keys.server.clone());
        config.advertised_udp_port = Some(udp.client_side().port());
        let server = Server::bind(config).expect("server binds");
        udp.set_server(server.udp_addr());
        let tcp = TcpProxy::new(server.local_addr()).expect("TCP relay binds");
        let direct = server.local_addr();

        let mut first_config = client_config(tcp.addr(), &keys);
        first_config.advertised_udp_port = Some(udp.server_side().port());
        let (first, _first_receivers) = Client::connect(first_config).expect("client starts");
        udp.set_client(first.local_udp_addr());
        let stream = Stream::start(unlinked(server), &AtomicBool::new(false), || {
            REPLACED_STOPPED.store(true, Ordering::Relaxed);
        })
        .expect("stream starts");
        let first_session = stream.session();

        tcp.set_stalled(true);
        udp.set_blackhole(true);
        wait_until("link loss", || !stream.is_link_up());

        let (_second, second_receivers) =
            Client::connect(client_config(direct, &keys)).expect("client starts");
        assert!(!wait_for_connected(&second_receivers));
        wait_until("the new session", || {
            stream.is_link_up() && !Arc::ptr_eq(&stream.session(), &first_session)
        });
        let metadata = FrameMetadata {
            display_time: 0,
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: FrameFlags::KEYFRAME,
        };
        let index = stream
            .session()
            .send_frame(Eye::Left, &metadata, &[7; 3000])
            .expect("frame sent");
        assert_eq!(index, 0);
        let frame = second_receivers
            .left
            .recv_timeout(TIMEOUT)
            .expect("frame arrives");
        assert_eq!(frame.frame_index, 0);
        assert!(!REPLACED_STOPPED.load(Ordering::Relaxed));
    }

    #[test]
    fn headsets_send_to_the_advertised_udp_port() {
        let udp = UdpProxy::new(2).expect("UDP relay binds");
        let relay_port = udp.client_side().port().to_string();
        let args = Args::try_parse_from([
            "kestrel-session",
            "--listen",
            "127.0.0.1:0",
            "--advertise-udp-port",
            &relay_port,
        ])
        .expect("arguments parse");
        let keys = paired_keys();
        let listening =
            bind_with(&args, keys.server.clone(), AudioSet::empty(), None).expect("server binds");
        let (udp_addr, tcp_addr) = {
            let server = listening.server.lock().unwrap();
            (server.udp_addr(), server.local_addr())
        };
        udp.set_server(udp_addr);
        let (client, _receivers) =
            Client::connect(client_config(tcp_addr, &keys)).expect("client starts");
        udp.set_client(client.local_udp_addr());
        let stream =
            Stream::start(listening, &AtomicBool::new(false), || {}).expect("stream starts");
        // Clock sync answers are the client's first datagrams.
        wait_until("a clock sync through the relay", || {
            stream.session().clock_offset().is_some()
        });
        assert!(udp.upstream_stats().forwarded > 0);
    }

    #[test]
    fn waiting_for_a_headset_ends_when_cancelled() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let cancel = AtomicBool::new(false);
        let waited = Instant::now();
        let error = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            Stream::start(unlinked(server), &cancel, || {}).expect_err("no headset connects")
        });
        assert_eq!(error.to_string(), "stopped while waiting for a headset");
        assert!(waited.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn the_session_reports_its_headset_to_kestrel_server() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let (client, receivers) =
            Client::connect(client_config(server.local_addr(), &keys)).expect("client starts");
        let (daemon, session_end) = UnixStream::pair().expect("socket pair");
        let listening = Listening {
            server: Arc::new(Mutex::new(server)),
            link: Some(SessionLink::new(session_end)),
        };
        let _stream =
            Stream::start(listening, &AtomicBool::new(false), || {}).expect("stream starts");
        wait_for_connected(&receivers);
        let mut lines = BufReader::new(daemon).lines();
        let mut next = || -> FromSession {
            kestrel_session_link::decode(&lines.next().expect("a line").expect("readable"))
                .expect("a message")
        };
        assert_eq!(next(), FromSession::Waiting);
        let FromSession::Streaming { headset } = next() else {
            panic!("expected the streaming report");
        };
        assert_eq!(headset.public_key, keys.client.public_key());
        assert_eq!(headset.address.ip(), client.local_udp_addr().ip());
    }

    static CLOSED_STOPPED: AtomicBool = AtomicBool::new(false);

    #[test]
    fn headset_closing_the_session_stops_monado() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let (client, receivers) =
            Client::connect(client_config(server.local_addr(), &keys)).expect("client starts");
        let _stream = Stream::start(unlinked(server), &AtomicBool::new(false), || {
            CLOSED_STOPPED.store(true, Ordering::Relaxed);
        })
        .expect("stream starts");
        wait_for_connected(&receivers);
        client.close();
        wait_until("Monado to be stopped", || {
            CLOSED_STOPPED.load(Ordering::Relaxed)
        });
    }

    #[test]
    fn controllers_reach_monado_and_haptics_reach_the_headset() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let mut config = client_config(server.local_addr(), &keys);
        config.capabilities.tracking = TrackingSet::all();
        let (client, receivers) = Client::connect(config).expect("client starts");
        let stream =
            Stream::start(unlinked(server), &AtomicBool::new(false), || {}).expect("stream starts");
        wait_for_connected(&receivers);
        wait_until("a clock sync", || stream.session().clock_offset().is_some());

        let pose = Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.3, 1.0, -0.2],
        };
        let input = ControllerInput {
            time: 0,
            hand: Hand::Right,
            buttons: Buttons::PRIMARY_CLICK,
            trigger: 0.0,
            squeeze: 1.0,
            thumbstick: [0.0, -1.0],
        };
        let flags = PoseFlags::POSITION_VALID | PoseFlags::LINEAR_VELOCITY_VALID;
        wait_until("the controller in Monado's state", || {
            let time = XrClock::monotonic().now();
            let records = [
                InputRecord::ControllerPose(ControllerPose {
                    time,
                    hand: Hand::Right,
                    flags,
                    grip: pose,
                    aim: pose,
                    velocity: Velocity {
                        linear: [0.0, 0.0, -1.5],
                        angular: [0.0; 3],
                    },
                }),
                InputRecord::ControllerInput(ControllerInput { time, ..input }),
            ];
            client.send_input(&records).expect("input sent");
            let controllers = controllers();
            controllers.input(Hand::Right).is_some()
                && controllers.predict(Hand::Right, 0).flags == flags
        });
        let grip = crate::predicted_controller_poses(crate::ffi::ControllerHand::Right, 0).grip;
        assert!(grip.linear_velocity_valid && !grip.angular_velocity_valid);
        assert_eq!(grip.linear_velocity, [0.0, 0.0, -1.5]);
        let state = controllers().input(Hand::Right).expect("buttons arrived");
        assert_eq!(
            (state.buttons, state.squeeze, state.thumbstick),
            (input.buttons, input.squeeze, input.thumbstick)
        );

        let vibration = Haptics {
            hand: Hand::Right,
            duration_ns: -1,
            frequency_hz: 0.0,
            amplitude: 0.5,
        };
        stream.send_haptics(&vibration);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receivers.events.recv_timeout(left) {
                Ok(ClientEvent::Haptics(haptics)) => break assert_eq!(haptics, vibration),
                Ok(_) => {}
                Err(error) => panic!("no haptics: {error}"),
            }
        }
    }

    fn hello(width: u16, height: u16) -> Hello {
        Hello {
            version: ProtocolVersion::CURRENT,
            capabilities: Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::REED_SOLOMON_GF16,
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            device_name: None,
            view_size: ViewSize { width, height },
            refresh_rates_millihertz: vec![72_000, 90_000],
            vendor_id: None,
        }
    }

    #[test]
    fn stream_follows_the_headset_eye_size_rounded_to_even() {
        let config = stream_config(&hello(2161, 2160));
        assert_eq!(
            config,
            StreamConfig {
                eye_width: 2160,
                eye_height: 2160,
                refresh_millihertz: 90_000,
            }
        );
        assert_eq!(
            settings(&config),
            Settings {
                codec: Some(Codec::H265),
                view_size: Some(ViewSize {
                    width: 2160,
                    height: 2160
                }),
                refresh_millihertz: Some(90_000),
                bitrate_bps: Some(50_000_000),
                bitrate_mode: Some(BitrateMode::Fixed),
            }
        );
    }

    #[test]
    fn identity_comes_from_hello_and_fits_monado() {
        let frame = Hello {
            device_name: Some("SteamVR/OpenXR : cv".into()),
            vendor_id: Some(0x28de),
            ..hello(2160, 2160)
        };
        assert_eq!(
            headset_identity(&frame),
            HeadsetIdentity {
                name: "SteamVR/OpenXR : cv".into(),
                vendor_id: 0x28de,
                has_vendor_id: true,
            }
        );
        assert_eq!(
            headset_identity(&hello(2160, 2160)),
            HeadsetIdentity {
                name: String::new(),
                vendor_id: 0,
                has_vendor_id: false,
            }
        );
        let long = Hello {
            device_name: Some("é".repeat(200)),
            ..hello(2160, 2160)
        };
        let name = headset_identity(&long).name;
        assert_eq!(name.len(), 254, "cut before the two-byte character at 254");
    }

    #[test]
    fn missing_eye_size_falls_back_to_quest_2() {
        let config = stream_config(&hello(0, 1920));
        assert_eq!((config.eye_width, config.eye_height), (1832, 1920));
    }
}
