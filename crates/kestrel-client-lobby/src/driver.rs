//! The lobby's driver: runs the [`Lobby`] in the headset and carries out
//! its commands. It follows the PCs on the network, connects through
//! [`Client`] with the lobby's choices, plays the stream's audio, sends the
//! microphone and saves the lobby's choices. During a stream the left menu
//! button belongs to the lobby.
//!
//! [`run`] drives an OpenXR [`Headset`] that the platform created, with the
//! eye sizes its panel source reads. The platform supplies the rest of what
//! differs between headsets in a [`Setup`]: the config directory, the fonts,
//! the decoders and the audio API. It also hands [`run`] a function that
//! polls its own events, which can stop the lobby.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::error::Error as _;
use std::fmt::Write as _;
use std::mem;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use kestrel_client_core::discovery::{Browser, DiscoveryEvent};
use kestrel_client_core::{
    AudioLink, Client, DecoderFactory, EyeView, FrameOutcome, FrameSink, FrameTiming,
    MicrophoneLink, PoseSource, SinkError, State, settings,
};
use kestrel_client_xr::panel::{PanelOptions, QuadPose};
use kestrel_client_xr::{self as xr, Headset, XrPoses, XrSink};
use kestrel_proto::control::{
    AudioSet, BlendSet, Capabilities, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_proto::input::{
    Buttons, ControllerInput, HAND_JOINT_COUNT, HandJoint, HandJointFlags, HandJoints, Haptics,
    InputRecord,
};
use kestrel_proto::{Hand, ViewSize};
use kestrel_transport::{ClientConfig, ClientKeys, Pair, XrClock};

use super::meter::Meter;
use super::prefs::Performance;
use super::{
    Command, ControllerState, Fonts, HeadsetInfo, Lobby, LobbyUi, Pc, Prefs, Screen, StreamStats,
};

/// How long a new connection tries to reach the PC before the lobby says
/// the PC is not answering. After a lost link it tries for the longer
/// [`ClientConfig::reconnect_window`], in which a PC can restart.
const CONNECT_WINDOW: Duration = Duration::from_secs(15);

/// Most network changes the lobby takes in one frame, so that a host that
/// floods the network with advertisements cannot stall frames.
const MAX_EVENTS_PER_FRAME: usize = 16;

/// The window the in-stream menu's median latency covers.
const LATENCY_WINDOW: Duration = Duration::from_secs(1);

/// The tick when the pointer moves onto a control: short and light.
const TICK: Haptics = Haptics {
    hand: Hand::Right,
    duration_ns: 10_000_000,
    frequency_hz: 0.0,
    amplitude: 0.25,
};

/// Why the lobby stopped, other than the runtime ending the session.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DriverError {
    /// The lobby's quad layer could not be created.
    #[error("cannot create the lobby's panel")]
    Panel(#[source] xr::Error),
    /// A frame without a stream failed.
    #[error(transparent)]
    Frame(SinkError),
}

/// The platform's audio API: plays a connection's audio and records the
/// microphone while the PC wants it. PipeWire on Linux and AAudio on Android
/// fit it.
pub trait StreamAudio {
    /// An output opened for a connection, before it plays.
    type Output;
    /// Plays a connection's audio until dropped.
    type Playing;
    /// Follows the PC's microphone setting until dropped.
    type Microphone;

    /// Opens the output, to play `buffer` behind the newest packet. Logs why
    /// and returns `None` if audio is off.
    fn open_output(&self, buffer: Duration) -> Option<Self::Output>;

    /// Plays `link`'s packets on `output` and reports their play times on
    /// `clock`. Logs why and returns `None` if it cannot start.
    fn play(&self, output: Self::Output, link: AudioLink, clock: XrClock) -> Option<Self::Playing>;

    /// Records the microphone whenever the PC turns it on through `link`,
    /// with capture times on `clock`. Logs why and returns `None` if it
    /// cannot start.
    fn start_microphone(&self, link: MicrophoneLink, clock: XrClock) -> Option<Self::Microphone>;
}

/// What the driver needs from the platform.
pub struct Setup<A> {
    /// Where the keys, `stream-settings.json` and `lobby.json` live.
    pub config_dir: PathBuf,
    pub keys: ClientKeys,
    pub fonts: Fonts,
    /// The stream settings saved on this headset.
    pub choices: Settings,
    /// The codecs `decoders` opens.
    pub codecs: CodecSet,
    pub decoders: DecoderFactory,
    pub audio: A,
    /// Offer the microphone to the PC even while the lobby's Microphone
    /// setting is off.
    pub offer_microphone: bool,
    /// Look for PCs only on this network interface.
    pub mdns_interface: Option<String>,
    /// The local UDP port; any free port when `None`.
    pub udp_port: Option<u16>,
    /// The UDP port to name to the PC, when it reaches the headset through
    /// port forwarding or a relay.
    pub advertised_udp_port: Option<u16>,
}

impl<A> std::fmt::Debug for Setup<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Setup")
            .field("config_dir", &self.config_dir)
            .field("codecs", &self.codecs)
            .field("offer_microphone", &self.offer_microphone)
            .field("mdns_interface", &self.mdns_interface)
            .field("udp_port", &self.udp_port)
            .field("advertised_udp_port", &self.advertised_udp_port)
            .finish_non_exhaustive()
    }
}

/// A connection and what plays its audio. Fields drop in order: the
/// client first, then the threads that hold links to it.
struct Session<A: StreamAudio> {
    client: Client,
    _playing: Option<A::Playing>,
    _microphone: Option<A::Microphone>,
    latencies: VecDeque<(Instant, Duration)>,
    latency_scratch: Vec<Duration>,
}

impl<A: StreamAudio> Session<A> {
    /// Notes the time from first shard to display of each frame presented
    /// since the last call, and returns the median over the last second.
    fn stats(&mut self, now: Instant) -> StreamStats {
        for record in self.client.drain_records() {
            if record.outcome == FrameOutcome::Presented
                && let Some(latency) = record.client_time()
            {
                self.latencies.push_back((now, latency));
            }
        }
        while self
            .latencies
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > LATENCY_WINDOW)
        {
            self.latencies.pop_front();
        }
        self.latency_scratch.clear();
        self.latency_scratch
            .extend(self.latencies.iter().map(|(_, latency)| *latency));
        let latency = if self.latency_scratch.is_empty() {
            None
        } else {
            let mid = self.latency_scratch.len() / 2;
            let (_, median, _) = self.latency_scratch.select_nth_unstable(mid);
            Some(*median)
        };
        StreamStats { latency }
    }
}

/// Runs the lobby on `headset` until the OpenXR runtime ends the session or
/// `poll_events` breaks.
///
/// `poll_events` handles the platform's events that arrive within the
/// timeout it is given, and breaks once the app should stop. The driver
/// calls it with a zero timeout before each frame. While the session is not
/// running, it calls it with [`XrSink::wait_frame_with`]'s interval in place
/// of that sink's sleep, so it waits for the timeout when no event arrives.
///
/// # Errors
///
/// Fails if the lobby's panel cannot be created, or if a frame without a
/// stream fails. A stream that fails returns to the lobby.
pub fn run<A: StreamAudio>(
    headset: &mut Headset,
    setup: Setup<A>,
    mut poll_events: impl FnMut(Duration) -> ControlFlow<()>,
) -> Result<(), DriverError> {
    let Setup {
        config_dir,
        keys,
        fonts,
        choices,
        codecs,
        decoders,
        audio,
        offer_microphone,
        mdns_interface,
        udp_port,
        advertised_udp_port,
    } = setup;
    headset
        .add_panel(PanelOptions {
            size_px: LobbyUi::size_px(),
            capture: false,
        })
        .map_err(DriverError::Panel)?;
    let info = headset_info(headset, codecs);
    let prefs = Prefs::load(&config_dir).unwrap_or_else(|error| {
        tracing::warn!("{error}; the lobby starts with its defaults");
        Prefs::default()
    });
    let mut lobby = Lobby::new(keys.clone(), info, choices, prefs);
    let max_texture_side = headset
        .sink
        .panel_mut()
        .map_or(2048, |panel| panel.max_texture_side());
    let mut ui = LobbyUi::new(&fonts, max_texture_side, Instant::now());
    let connector = Connector {
        config_dir,
        keys,
        decoders,
        audio,
        offer_microphone,
        udp_port,
        advertised_udp_port,
        device_name: headset.system_name().to_owned(),
        vendor_id: headset.vendor_id(),
        tracking: headset.tracking(),
        clock: headset.clock(),
    };
    let mut network = Network::start(mdns_interface.as_deref(), &mut lobby);

    // The session's audio threads read the clock, which calls into the
    // OpenXR instance, so the session drops before this returns.
    let mut session: Option<Session<A>> = None;
    let records = RefCell::new(Vec::new());
    let (menu_open, sends_gaze) = (Cell::new(false), Cell::new(false));
    let poses = RefCell::new(&mut headset.poses);
    let result = loop {
        if poll_events(Duration::ZERO).is_break() {
            break Ok(());
        }
        let now = Instant::now();
        if let Some(session) = &mut session {
            follow_session(session, &mut lobby, now);
        }
        network.follow(&mut lobby, now);
        for command in lobby.take_commands() {
            connector.execute(command, &mut session, &mut lobby, &mut headset.sink);
        }

        let mut frames = LobbyFrames {
            sink: &mut headset.sink,
            poses: &poses,
            records: &records,
            menu_open: &menu_open,
            sends_gaze: &sends_gaze,
            lobby: &mut lobby,
            ui: &mut ui,
            poll_events: &mut poll_events,
        };
        let stopped = match &mut session {
            None => match frames.idle() {
                Ok(()) => None,
                Err(error) if stops_the_lobby(&*error) => break Ok(()),
                Err(error) => break Err(DriverError::Frame(error)),
            },
            Some(session) => {
                let mut source = LobbyPoses {
                    poses: &poses,
                    records: &records,
                    menu_open: &menu_open,
                    sends_gaze: &sends_gaze,
                };
                session.client.run_frame(&mut frames, &mut source).err()
            }
        };
        follow_ten_bit_failure(session.as_ref(), &mut lobby);
        if let Some(error) = stopped
            && stream_stopped(error, &mut session, &mut lobby, &mut headset.sink).is_break()
        {
            break Ok(());
        }
    };
    if session.is_some() {
        headset.sink.wait_idle();
    }
    drop(session);
    tracing::info!("OpenXR frames: {}", headset.sink.counts());
    result
}

/// Returns to the lobby after a stream's frame failed with `error`, or
/// breaks if the error stops the lobby.
fn stream_stopped<A: StreamAudio>(
    error: kestrel_client_core::Error,
    session: &mut Option<Session<A>>,
    lobby: &mut Lobby,
    sink: &mut dyn FrameSink,
) -> ControlFlow<()> {
    match error {
        kestrel_client_core::Error::Sink(sink) if stops_the_lobby(&*sink) => {
            return ControlFlow::Break(());
        }
        kestrel_client_core::Error::Closed(cause) => {
            lobby.client_state(&State::Closed(cause), Instant::now());
        }
        error => {
            tracing::warn!("the stream stopped: {error}");
            lobby.connection_failed(&error.to_string());
        }
    }
    if session.is_some() {
        sink.wait_idle();
        *session = None;
    }
    ControlFlow::Continue(())
}

/// Marks 10-bit as failed in the lobby once `session` has given it up. It
/// runs after each frame, since a frame that gives up 10-bit video can also
/// end the session.
fn follow_ten_bit_failure<A: StreamAudio>(session: Option<&Session<A>>, lobby: &mut Lobby) {
    if session.is_some_and(|session| session.client.ten_bit_failure().is_some()) {
        lobby.ten_bit_failed();
    }
}

/// Shows `session`'s state and numbers in the lobby.
fn follow_session<A: StreamAudio>(session: &mut Session<A>, lobby: &mut Lobby, now: Instant) {
    lobby.client_state(session.client.state(), now);
    lobby.apps_changed(session.client.apps());
    lobby.stream_stats(session.stats(now));
}

/// What the settings pages need to know about `headset`, which decodes
/// `codecs`.
fn headset_info(headset: &Headset, codecs: CodecSet) -> HeadsetInfo {
    HeadsetInfo {
        eye_base: headset.eye_base(),
        refresh_rates_millihertz: headset.refresh_rates_millihertz().to_vec(),
        runtime_name: headset.runtime_name().to_owned(),
        codecs,
        passthrough: headset.sink.has_passthrough(),
        performance_levels: headset.sink.has_performance_levels(),
        eye_tracking: headset.has_eye_tracking(),
        ten_bit_failed: false,
    }
}

/// The `XR_EXT_performance_settings` level of `performance`.
fn performance_level(performance: Performance) -> openxr::PerfSettingsLevelEXT {
    match performance {
        Performance::PowerSavings => openxr::PerfSettingsLevelEXT::POWER_SAVINGS,
        Performance::SustainedLow => openxr::PerfSettingsLevelEXT::SUSTAINED_LOW,
        Performance::SustainedHigh => openxr::PerfSettingsLevelEXT::SUSTAINED_HIGH,
        Performance::Boost => openxr::PerfSettingsLevelEXT::BOOST,
    }
}

/// The PCs on the network and how fast they answer.
struct Network {
    browser: Option<Browser>,
    meter: Option<Meter>,
}

impl Network {
    /// Starts browsing for PCs on `interface`, or on every interface. Tells
    /// the lobby why if browsing cannot start.
    fn start(interface: Option<&str>, lobby: &mut Lobby) -> Self {
        let browser = match interface {
            Some(interface) => Browser::on_interface(interface),
            None => Browser::start(),
        };
        Self {
            browser: browser
                .inspect_err(|error| lobby.search_failed(error.to_string()))
                .ok(),
            meter: Meter::start()
                .inspect_err(|error| tracing::warn!("cannot measure the links to PCs: {error}"))
                .ok(),
        }
    }

    fn follow(&mut self, lobby: &mut Lobby, now: Instant) {
        follow_browser(self.browser.as_ref(), lobby);
        if let Some(meter) = &mut self.meter {
            meter.follow(lobby, now);
        }
    }
}

/// Follows the PCs found on the network.
fn follow_browser(browser: Option<&Browser>, lobby: &mut Lobby) {
    let Some(browser) = browser else {
        return;
    };
    let mut found = Vec::new();
    for _ in 0..MAX_EVENTS_PER_FRAME {
        let Some(event) = browser.next_event(Duration::ZERO) else {
            break;
        };
        match event {
            DiscoveryEvent::Found(server) => {
                tracing::info!(
                    "found {} at {:?}",
                    server.instance,
                    server
                        .addresses
                        .iter()
                        .map(|found| format!("{} on {}", found.address, found.interface))
                        .collect::<Vec<_>>()
                );
                found.push(server);
            }
            DiscoveryEvent::Lost { instance } => {
                tracing::info!("{instance} withdrew its advertisement");
                if !found.is_empty() {
                    lobby.pcs_found(&mem::take(&mut found));
                }
                lobby.pc_lost(&instance);
            }
        }
    }
    if !found.is_empty() {
        lobby.pcs_found(&found);
    }
}

/// Carries out the lobby's commands: starts connections with what the
/// headset reports, and saves the lobby's choices.
struct Connector<A> {
    config_dir: PathBuf,
    keys: ClientKeys,
    decoders: DecoderFactory,
    audio: A,
    offer_microphone: bool,
    udp_port: Option<u16>,
    advertised_udp_port: Option<u16>,
    device_name: String,
    vendor_id: u32,
    tracking: TrackingSet,
    clock: XrClock,
}

impl<A: StreamAudio> Connector<A> {
    fn execute(
        &self,
        command: Command,
        session: &mut Option<Session<A>>,
        lobby: &mut Lobby,
        sink: &mut dyn FrameSink,
    ) {
        match command {
            Command::Connect { pc, pair } => {
                // The old connection goes before the new one binds its socket.
                if session.is_some() {
                    sink.wait_idle();
                    *session = None;
                }
                match self.connect(&pc, pair, lobby, sink) {
                    Ok(new) => *session = Some(new),
                    Err(error) => lobby.connection_failed(&format!(
                        "cannot connect to {}: {}",
                        pc.name,
                        with_causes(&error)
                    )),
                }
            }
            Command::Disconnect => {
                if session.is_some() {
                    sink.wait_idle();
                    *session = None;
                }
            }
            Command::RequestSettings(settings) => {
                if let Some(session) = session
                    && let Err(error) = session.client.request_settings(settings)
                {
                    tracing::warn!("settings not asked for: {error}");
                }
            }
            Command::StartApp(id) => {
                if let Some(session) = session
                    && let Err(error) = session.client.start_app(&id)
                {
                    tracing::warn!("{id} not started: {error}");
                }
            }
            Command::SetRefreshRate(millihertz) => sink.set_refresh_rate(millihertz),
            Command::SaveChoices(choices) => {
                if let Err(error) = settings::save(&self.config_dir, &choices) {
                    tracing::warn!("{error}");
                }
            }
            Command::SavePrefs(prefs) => {
                if let Err(error) = prefs.save(&self.config_dir) {
                    tracing::warn!("{error}");
                }
            }
        }
    }

    /// Starts connecting to `pc` with the lobby's choices and the eye views
    /// `sink` reports, pairing first as `pair` says.
    fn connect(
        &self,
        pc: &Pc,
        pair: Pair,
        lobby: &Lobby,
        sink: &dyn FrameSink,
    ) -> Result<Session<A>, kestrel_client_core::Error> {
        let prefs = lobby.prefs();
        let output = self
            .audio
            .open_output(Duration::from_millis(u64::from(prefs.audio_buffer_ms)));
        let offer_microphone = prefs.microphone || self.offer_microphone;
        let mut audio = if output.is_some() {
            AudioSet::OUTPUT
        } else {
            AudioSet::empty()
        };
        if offer_microphone {
            audio |= AudioSet::MICROPHONE;
        }
        let headset = lobby.headset();
        let mut config = ClientConfig::new(
            pc.address,
            Capabilities {
                codecs: headset.codecs,
                fec: FecSet::REED_SOLOMON_GF16,
                tracking: self.tracking,
                audio,
            },
            headset.eye_base.size,
            headset.refresh_rates_millihertz.clone(),
            self.keys.clone(),
        );
        config.server_key = pc.key;
        config.pair = pair;
        config.connect_window = CONNECT_WINDOW;
        if let Some(port) = self.udp_port {
            config.udp_bind.set_port(port);
        }
        config.advertised_udp_port = self.advertised_udp_port;
        config.device_name = Some(self.device_name.clone());
        if prefs.passthrough && headset.passthrough {
            config.blend = BlendSet::ALPHA_BLEND;
        }
        config.vendor_id = Some(self.vendor_id);
        config.display_refresh_millihertz = hello_refresh_millihertz(sink, lobby);
        if let Some(views) = sink.eye_views() {
            config.eye_fovs = Some(views.fovs);
            config.ipd_micrometers = views.ipd_micrometers;
        }
        config.clock = self.clock.clone();
        settings::configure(&mut config, &lobby.connection_settings());
        tracing::info!(
            "connecting to {} at {}{}",
            pc.name,
            pc.address,
            if pair == Pair::Always { " to pair" } else { "" }
        );
        let mut client = Client::connect(config, self.decoders.clone())?;
        let link = client.take_audio();
        let playing = output
            .zip(link)
            .and_then(|(output, link)| self.audio.play(output, link, self.clock.clone()));
        let microphone = offer_microphone
            .then(|| {
                self.audio
                    .start_microphone(client.microphone(), self.clock.clone())
            })
            .flatten();
        Ok(Session {
            client,
            _playing: playing,
            _microphone: microphone,
            latencies: VecDeque::with_capacity(256),
            latency_scratch: Vec::with_capacity(256),
        })
    }
}

/// The display rate `Hello` names: the rate `sink` reports as settled, else
/// the rate the lobby measured.
fn hello_refresh_millihertz(sink: &dyn FrameSink, lobby: &Lobby) -> Option<u32> {
    sink.settled_refresh_millihertz()
        .or_else(|| lobby.display_refresh_millihertz())
}

/// `error` and the errors that caused it, on one line.
fn with_causes(error: &kestrel_client_core::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let _ = write!(text, ": {error}");
        cause = error.source();
    }
    text
}

/// The frame sink in the lobby: the headset's sink, with the lobby drawn
/// and shown on top. Each `wait_frame` samples the controllers at the
/// predicted display time and runs the lobby with them.
struct LobbyFrames<'a, 'p> {
    sink: &'a mut XrSink,
    poses: &'a RefCell<&'p mut XrPoses>,
    records: &'a RefCell<Vec<InputRecord>>,
    /// Whether the lobby shows over the stream after this frame's input.
    menu_open: &'a Cell<bool>,
    /// Whether the PC gets the gaze after this frame's input.
    sends_gaze: &'a Cell<bool>,
    lobby: &'a mut Lobby,
    ui: &'a mut LobbyUi,
    poll_events: &'a mut dyn FnMut(Duration) -> ControlFlow<()>,
}

impl LobbyFrames<'_, '_> {
    /// A frame without a stream: the lobby alone.
    fn idle(&mut self) -> Result<(), SinkError> {
        let timing = self.wait_frame()?;
        self.present(&timing, [None, None])?;
        Ok(())
    }

    fn update_lobby(&mut self, time: i64) -> Result<(), xr::Error> {
        let mut records = self.records.borrow_mut();
        records.clear();
        self.poses.borrow_mut().sample(time, &mut records);
        let input = ControllerState::from_records(&records);
        drop(records);
        let mut frame = self.ui.frame(self.lobby, &input, Instant::now());
        self.menu_open.set(self.lobby.screen() != Screen::Hidden);
        self.sends_gaze.set(self.lobby.sends_gaze());
        self.sink.show_foveation_band(self.lobby.is_calibrating());
        if let Some(tick) = frame.tick {
            self.poses
                .borrow_mut()
                .haptics(&Haptics { hand: tick, ..TICK });
        }
        // A stream's frames stay opaque, also those without a picture yet.
        self.sink
            .set_passthrough(self.lobby.prefs().passthrough && !self.lobby.is_streaming());
        self.sink
            .set_performance_level(performance_level(self.lobby.prefs().performance));
        let Some(panel) = self.sink.panel_mut() else {
            return Ok(());
        };
        if let Some(drawn) = &mut frame.drawn {
            panel.draw(
                &mut drawn.textures,
                &drawn.primitives,
                drawn.pixels_per_point,
            )?;
        }
        panel.show(frame.panel.map(|placement| QuadPose {
            pose: placement.pose,
            size_m: placement.size_m,
        }));
        panel.show_ray(frame.ray.map(|(pose, size_m)| QuadPose { pose, size_m }));
        Ok(())
    }
}

impl FrameSink for LobbyFrames<'_, '_> {
    fn set_refresh_rate(&mut self, millihertz: u32) {
        self.sink.set_refresh_rate(millihertz);
    }

    fn set_eye_size(&mut self, size: ViewSize) {
        self.sink.set_eye_size(size);
    }

    fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
        let poll_events = &mut *self.poll_events;
        let timing = self.sink.wait_frame_with(|interval| {
            if poll_events(interval).is_break() {
                return Err(Box::new(PlatformStopped));
            }
            Ok(())
        })?;
        self.lobby
            .display_period(timing.predicted_display_period_ns);
        self.lobby
            .set_runtime_has_controllers(self.sink.runtime_has_controllers());
        self.update_lobby(timing.predicted_display_time)?;
        Ok(timing)
    }

    fn present(
        &mut self,
        timing: &FrameTiming,
        eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        self.sink.present(timing, eyes)
    }

    fn wait_idle(&mut self) {
        self.sink.wait_idle();
    }
}

/// The pose source in the lobby: the records [`LobbyFrames`] sampled for
/// this frame. The left menu button belongs to the lobby, and while the
/// menu is open the PC sees the controllers at rest and the hands
/// untracked. The PC gets the gaze only during a foveated stream, and not
/// while the calibration shows the band, so the band holds the fixed gaze
/// the user sets there.
struct LobbyPoses<'a, 'p> {
    poses: &'a RefCell<&'p mut XrPoses>,
    records: &'a RefCell<Vec<InputRecord>>,
    menu_open: &'a Cell<bool>,
    sends_gaze: &'a Cell<bool>,
}

impl PoseSource for LobbyPoses<'_, '_> {
    fn sample(&mut self, _time: i64, records: &mut Vec<InputRecord>) {
        let (menu_open, sends_gaze) = (self.menu_open.get(), self.sends_gaze.get());
        records.extend(
            self.records
                .borrow()
                .iter()
                .filter_map(|record| record_for_the_pc(record, menu_open, sends_gaze)),
        );
    }

    fn haptics(&mut self, haptics: &Haptics) {
        self.poses.borrow_mut().haptics(haptics);
    }
}

/// `record` as the PC gets it, if it does.
fn record_for_the_pc(
    record: &InputRecord,
    menu_open: bool,
    sends_gaze: bool,
) -> Option<InputRecord> {
    match *record {
        InputRecord::ControllerInput(input) => {
            Some(InputRecord::ControllerInput(for_the_pc(input, menu_open)))
        }
        InputRecord::EyeGaze(_) if !sends_gaze => None,
        InputRecord::HandJoints(hand) if menu_open => Some(InputRecord::HandJoints(HandJoints {
            flags: HandJointFlags::empty(),
            joints: [HandJoint::default(); HAND_JOINT_COUNT],
            ..hand
        })),
        other => Some(other),
    }
}

/// The controller's input as the PC gets it.
fn for_the_pc(input: ControllerInput, menu_open: bool) -> ControllerInput {
    if menu_open {
        return ControllerInput {
            buttons: Buttons::empty(),
            trigger: 0.0,
            squeeze: 0.0,
            thumbstick: [0.0; 2],
            ..input
        };
    }
    let mut buttons = input.buttons;
    if input.hand == Hand::Left {
        buttons.remove(Buttons::MENU_CLICK);
    }
    ControllerInput { buttons, ..input }
}

/// The platform's event poll broke while a frame waited for the session to
/// run.
#[derive(Debug, thiserror::Error)]
#[error("the platform stopped the lobby")]
struct PlatformStopped;

/// Whether a frame failed because the runtime ended the session or the
/// platform stopped the lobby.
fn stops_the_lobby(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<PlatformStopped>()
        || matches!(
            error.downcast_ref::<xr::Error>(),
            Some(xr::Error::SessionEnded)
        )
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::Arc;

    use kestrel_client_core::display::{EyeBase, EyeBaseSource};
    use kestrel_decode::{AccessUnit, DecodeError, DecodedFrame, Decoder};
    use kestrel_proto::PoseFlags;
    use kestrel_proto::control::{BitrateMode, CloseReason, Codec};
    use kestrel_proto::input::EyeGaze;
    use kestrel_transport::{CloseCause, Server, ServerConfig, ServerEvent, ServerKeys};

    use super::*;
    use crate::address::Key;
    use crate::{Connection, Page};

    const TIMEOUT: Duration = Duration::from_secs(30);

    /// Paces the loop like a 90 Hz display and shows nothing. It reports
    /// `settled` as the display's settled rate.
    struct StillSink {
        clock: XrClock,
        settled: Option<u32>,
        wait_idle_calls: usize,
    }

    impl StillSink {
        fn new(settled: Option<u32>) -> Self {
            Self {
                clock: XrClock::monotonic(),
                settled,
                wait_idle_calls: 0,
            }
        }
    }

    impl FrameSink for StillSink {
        fn settled_refresh_millihertz(&self) -> Option<u32> {
            self.settled
        }

        fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
            std::thread::sleep(Duration::from_millis(11));
            Ok(FrameTiming {
                predicted_display_time: self.clock.now(),
                predicted_display_period_ns: 11_111_111,
            })
        }

        fn present(
            &mut self,
            _timing: &FrameTiming,
            _eyes: [Option<EyeView<'_>>; 2],
        ) -> Result<i64, SinkError> {
            Ok(self.clock.now())
        }

        fn wait_idle(&mut self) {
            self.wait_idle_calls += 1;
        }
    }

    struct NoPoses;

    impl PoseSource for NoPoses {
        fn sample(&mut self, _time: i64, _records: &mut Vec<InputRecord>) {}
    }

    /// A decoder that never outputs a picture.
    struct Blank;

    impl Decoder for Blank {
        fn decode(
            &mut self,
            _unit: &AccessUnit<'_>,
            _output: &mut Vec<DecodedFrame>,
        ) -> Result<(), DecodeError> {
            Ok(())
        }

        fn flush(&mut self, _output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
            Ok(())
        }
    }

    /// Audio that is always off.
    struct NoAudio;

    impl StreamAudio for NoAudio {
        type Output = ();
        type Playing = ();
        type Microphone = ();

        fn open_output(&self, _buffer: Duration) -> Option<()> {
            None
        }

        fn play(&self, (): (), _link: AudioLink, _clock: XrClock) -> Option<()> {
            None
        }

        fn start_microphone(&self, _link: MicrophoneLink, _clock: XrClock) -> Option<()> {
            None
        }
    }

    fn type_address(lobby: &mut Lobby, address: SocketAddr) {
        let mut keys = |text: String| {
            for key in text.chars() {
                lobby.press_key(match key {
                    '.' => Key::Dot,
                    digit => Key::Digit(u8::try_from(digit.to_digit(10).unwrap()).unwrap()),
                });
            }
        };
        keys(address.ip().to_string());
        lobby.press_key(Key::NextField);
        lobby.press_key(Key::Clear);
        let port = address.port().to_string();
        for key in port.chars() {
            lobby.press_key(Key::Digit(u8::try_from(key.to_digit(10).unwrap()).unwrap()));
        }
    }

    /// The lobby's commands carried out by the connector against a
    /// transport server on loopback: an address typed by hand pairs with
    /// the code the lobby shows, streams, and the menu's Disconnect ends
    /// the session.
    #[test]
    fn the_lobby_pairs_streams_and_disconnects_through_the_transport() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let server_keys = ServerKeys::open(dirs[0].path()).unwrap();
        let server = pc(&server_keys);
        let requests = server.accept_pairing();
        let address = server.local_addr();

        let keys = ClientKeys::open(dirs[1].path()).unwrap();
        let connector = Connector {
            config_dir: dirs[1].path().to_owned(),
            keys: keys.clone(),
            decoders: Arc::new(|_| Ok(Box::new(Blank) as Box<dyn Decoder>)),
            audio: NoAudio,
            offer_microphone: false,
            udp_port: None,
            advertised_udp_port: None,
            device_name: "test headset".to_owned(),
            vendor_id: 0,
            tracking: TrackingSet::empty(),
            clock: XrClock::monotonic(),
        };
        let info = HeadsetInfo {
            eye_base: EyeBase {
                size: EYE,
                source: EyeBaseSource::Runtime,
            },
            refresh_rates_millihertz: vec![72_000, 90_000],
            runtime_name: String::new(),
            codecs: CodecSet::H265,
            passthrough: false,
            performance_levels: false,
            eye_tracking: false,
            ten_bit_failed: false,
        };
        let mut lobby = Lobby::new(keys.clone(), info, Settings::default(), Prefs::default());
        lobby.show_page(Page::AddManually);
        type_address(&mut lobby, address);
        lobby.connect_manually();

        let mut session = None;
        let mut stream = None;
        let mut sink = StillSink::new(Some(72_000));
        let deadline = Instant::now() + TIMEOUT;
        while !lobby.is_streaming() {
            assert!(Instant::now() < deadline, "{:?}", lobby.connection());
            for command in lobby.take_commands() {
                connector.execute(command, &mut session, &mut lobby, &mut sink);
            }
            if let Some(session) = &mut session {
                session.client.run_frame(&mut sink, &mut NoPoses).unwrap();
                lobby.client_state(session.client.state(), Instant::now());
            }
            if let Connection::Pairing { digits, .. } = lobby.connection()
                && let Ok(request) = requests.try_recv()
            {
                assert_eq!(request.device_name(), Some("test headset"));
                let code: String = digits.iter().map(u8::to_string).collect();
                request.enter_code(code.parse().unwrap()).unwrap();
            }
            if let Some(incoming) = server.accept_timeout(Duration::ZERO).unwrap() {
                assert_eq!(incoming.hello().display_refresh_millihertz, Some(72_000));
                stream = Some(
                    incoming
                        .accept(Settings {
                            codec: Some(Codec::H265),
                            view_size: Some(EYE),
                            refresh_millihertz: Some(90_000),
                            bitrate_bps: Some(10_000_000),
                            bitrate_mode: Some(BitrateMode::Fixed),
                            ..Settings::default()
                        })
                        .unwrap(),
                );
            }
        }
        assert_eq!(lobby.screen(), Screen::Hidden);
        assert_eq!(
            keys.server_key(&address.to_string()).unwrap(),
            Some(server_keys.public_key())
        );
        let (_server_session, events) = stream.expect("the server accepted the session");

        lobby.menu_button();
        assert_eq!(lobby.screen(), Screen::Menu);
        lobby.cancel();
        for command in lobby.take_commands() {
            connector.execute(command, &mut session, &mut lobby, &mut sink);
        }
        assert!(session.is_none());
        assert_eq!(sink.wait_idle_calls, 1);
        assert_eq!(lobby.screen(), Screen::Pcs);
        // The headset ended the session, and the PC saw it.
        let closed =
            std::iter::from_fn(|| events.recv_timeout(TIMEOUT).ok()).find_map(
                |event| match event {
                    ServerEvent::Closed(cause) => Some(cause),
                    _ => None,
                },
            );
        assert!(
            matches!(&closed, Some(CloseCause::Peer { reason, .. }) if *reason == CloseReason::NORMAL),
            "{closed:?}"
        );
    }

    const EYE: ViewSize = ViewSize {
        width: 64,
        height: 64,
    };

    /// A transport server on loopback named "test PC".
    fn pc(keys: &ServerKeys) -> Server {
        let mut config = ServerConfig::new(
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0),
            Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::REED_SOLOMON_GF16,
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            keys.clone(),
        );
        config.name = Some("test PC".into());
        Server::bind(config).unwrap()
    }

    /// Without a settled rate from the sink, `Hello` names the rate the
    /// lobby measured from the display period.
    #[test]
    fn hello_names_the_measured_rate_until_the_display_settles() {
        let dir = tempfile::tempdir().unwrap();
        let info = HeadsetInfo {
            eye_base: EyeBase {
                size: EYE,
                source: EyeBaseSource::Runtime,
            },
            refresh_rates_millihertz: vec![72_000, 90_000],
            runtime_name: String::new(),
            codecs: CodecSet::H265,
            passthrough: false,
            performance_levels: false,
            eye_tracking: false,
            ten_bit_failed: false,
        };
        let keys = ClientKeys::open(dir.path()).unwrap();
        let mut lobby = Lobby::new(keys, info, Settings::default(), Prefs::default());
        lobby.display_period(13_888_889);
        let mut sink = StillSink::new(None);
        let measured = lobby.display_refresh_millihertz();
        assert!(measured.is_some_and(|rate| rate.abs_diff(72_000) < 10));
        assert_eq!(hello_refresh_millihertz(&sink, &lobby), measured);
        sink.settled = Some(90_000);
        assert_eq!(hello_refresh_millihertz(&sink, &lobby), Some(90_000));
    }

    fn input(hand: Hand) -> ControllerInput {
        ControllerInput {
            time: 1,
            hand,
            buttons: Buttons::MENU_CLICK | Buttons::PRIMARY_CLICK,
            trigger: 0.8,
            squeeze: 0.5,
            thumbstick: [0.1, -0.9],
        }
    }

    #[test]
    fn the_left_menu_button_stays_with_the_lobby() {
        let left = for_the_pc(input(Hand::Left), false);
        assert_eq!(left.buttons, Buttons::PRIMARY_CLICK);
        assert!((left.trigger - 0.8).abs() < f32::EPSILON);
        assert_eq!(for_the_pc(input(Hand::Right), false), input(Hand::Right));
    }

    #[test]
    fn the_gaze_reaches_the_pc_only_when_it_is_sent() {
        let gaze = InputRecord::EyeGaze(EyeGaze {
            time: 1,
            flags: PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED,
            direction: [0.0, 0.0, -1.0],
        });
        assert_eq!(record_for_the_pc(&gaze, true, true), Some(gaze));
        assert_eq!(record_for_the_pc(&gaze, true, false), None);
        assert_eq!(
            record_for_the_pc(
                &InputRecord::ControllerInput(input(Hand::Right)),
                true,
                false
            ),
            Some(InputRecord::ControllerInput(for_the_pc(
                input(Hand::Right),
                true
            )))
        );
    }

    #[test]
    fn an_open_menu_shows_the_pc_untracked_hands() {
        let mut joints = [HandJoint::default(); HAND_JOINT_COUNT];
        joints[9].position = [100, 200, 300];
        let hand = InputRecord::HandJoints(HandJoints {
            time: 1,
            hand: Hand::Left,
            flags: HandJointFlags::ACTIVE,
            joints,
        });
        assert_eq!(record_for_the_pc(&hand, false, false), Some(hand));
        assert_eq!(
            record_for_the_pc(&hand, true, false),
            Some(InputRecord::HandJoints(HandJoints {
                time: 1,
                hand: Hand::Left,
                flags: HandJointFlags::empty(),
                joints: [HandJoint::default(); HAND_JOINT_COUNT],
            }))
        );
    }

    #[test]
    fn an_open_menu_shows_the_pc_the_controllers_at_rest() {
        let right = for_the_pc(input(Hand::Right), true);
        assert_eq!(right.buttons, Buttons::empty());
        assert_eq!(right.thumbstick, [0.0; 2]);
        assert!(right.trigger.abs() < f32::EPSILON);
        assert_eq!(right.time, 1);
    }
}
