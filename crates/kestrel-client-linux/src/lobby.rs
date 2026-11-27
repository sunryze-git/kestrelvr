//! Lobby mode: `kestrel-client --openxr` without a server. The headset
//! shows the lobby ([docs/lobby.md]), which lists the PCs on the network,
//! pairs, connects and, during a stream, opens its menu with the left menu
//! button.
//!
//! [docs/lobby.md]: ../../../docs/lobby.md

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::mem;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use kestrel_client::discovery::{Browser, DiscoveryEvent};
use kestrel_client::display::{DrmPanels, PanelSource as _};
use kestrel_client::lobby::{
    Command, ControllerState, Fonts, HeadsetInfo, Lobby, LobbyUi, Pc, Prefs, Screen, StreamStats,
};
use kestrel_client::xr::panel::{PanelOptions, QuadPose};
use kestrel_client::xr::{self, Headset, HeadsetOptions, XrPoses, XrSink};
use kestrel_client::{
    Client, EyeView, FrameOutcome, FrameSink, FrameTiming, PoseSource, SinkError, settings,
};
use kestrel_proto::control::{AudioSet, BlendSet, Capabilities, FecSet, TrackingSet};
use kestrel_proto::input::{Buttons, ControllerInput, Haptics, InputRecord};
use kestrel_proto::{Hand, ViewSize};
use kestrel_transport::{ClientConfig, ClientKeys, XrClock, keys};

use crate::audio::{Audio, Playing};
use crate::microphone::Microphone;
use crate::{Args, Decoders, play, saved_choices, udp_bind};

/// How long a connection tries to reach the PC, from the first attempt or
/// from losing the link, before the lobby says the PC is not answering.
const RECONNECT_WINDOW: Duration = Duration::from_secs(15);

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

/// A connection and what plays its audio. Fields drop in order: the
/// client first, then the threads that hold links to it.
struct Session {
    client: Client,
    _playing: Option<Playing>,
    _microphone: Option<Microphone>,
    latencies: VecDeque<(Instant, Duration)>,
}

impl Session {
    /// Notes the time from first shard to display of each frame presented
    /// since the last call, and returns the median over the last second.
    fn stats(&mut self, now: Instant) -> StreamStats {
        for record in self.client.take_records() {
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
        let mut latencies: Vec<Duration> =
            self.latencies.iter().map(|(_, latency)| *latency).collect();
        latencies.sort_unstable();
        StreamStats {
            latency: latencies.get(latencies.len() / 2).copied(),
        }
    }
}

/// What lobby mode needs from the command line and the build.
pub struct Setup<'a> {
    pub args: &'a Args,
    pub decoders: Decoders,
}

/// Runs the lobby until the OpenXR runtime ends the session.
pub fn run(setup: &Setup<'_>) -> anyhow::Result<()> {
    let config_dir = keys::default_dir()?;
    let keys = ClientKeys::open(&config_dir)?;
    let fonts = Fonts::load()?;
    let mut headset = Headset::new(&HeadsetOptions {
        capture: false,
        panels: DrmPanels::system().eye_sizes(),
    })
    .context("cannot start the OpenXR session")?;
    headset
        .add_panel(PanelOptions {
            size_px: LobbyUi::size_px(),
            capture: false,
        })
        .context("cannot create the lobby's panel")?;
    let info = headset_info(&headset, &setup.decoders);
    let prefs = Prefs::load(&config_dir).unwrap_or_else(|error| {
        tracing::warn!("{error}; the lobby starts with its defaults");
        Prefs::default()
    });
    let mut lobby = Lobby::new(keys.clone(), info, saved_choices(&config_dir), prefs);
    let max_texture_side = headset
        .sink
        .panel_mut()
        .map_or(2048, |panel| panel.max_texture_side());
    let mut ui = LobbyUi::new(&fonts, max_texture_side, Instant::now());
    let connector = Connector {
        setup,
        config_dir: &config_dir,
        keys: &keys,
        device_name: headset.system_name().to_owned(),
        vendor_id: headset.vendor_id(),
        tracking: headset.tracking(),
        clock: headset.clock(),
    };
    let browser = match &setup.args.mdns_interface {
        Some(interface) => Browser::on_interface(interface),
        None => Browser::start(),
    };
    let browser = browser
        .inspect_err(|error| lobby.search_failed(error.to_string()))
        .ok();

    // Declared after `headset`, so its audio threads stop before the
    // instance their clock calls into is destroyed.
    let mut session: Option<Session> = None;
    let records = RefCell::new(Vec::new());
    let (menu_open, sends_gaze) = (Cell::new(false), Cell::new(false));
    let poses = RefCell::new(&mut headset.poses);
    let result = loop {
        follow_network(browser.as_ref(), &mut lobby);
        let now = Instant::now();
        if let Some(session) = &mut session {
            follow_session(session, &mut lobby, now);
        }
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
        };
        let frame = match &mut session {
            None => frames.idle(),
            Some(session) => {
                let mut source = LobbyPoses {
                    poses: &poses,
                    records: &records,
                    menu_open: &menu_open,
                    sends_gaze: &sends_gaze,
                };
                session
                    .client
                    .run_frame(&mut frames, &mut source)
                    .map_err(anyhow::Error::from)
            }
        };
        follow_ten_bit_failure(session.as_ref(), &mut lobby);
        match frame {
            Ok(()) => {}
            Err(error) if session_ended(&error) => break Ok(()),
            Err(error) => match error.downcast::<kestrel_client::Error>() {
                Ok(kestrel_client::Error::Closed(cause)) => {
                    lobby.client_state(&kestrel_client::State::Closed(cause), Instant::now());
                    session = None;
                }
                Ok(error) => {
                    tracing::warn!("the stream stopped: {error}");
                    lobby.connection_failed(&error.to_string());
                    session = None;
                }
                Err(error) => break Err(error),
            },
        }
    };
    drop(session);
    tracing::info!("OpenXR frames: {}", headset.sink.counts());
    result
}

/// Marks 10-bit as failed in the lobby once `session` has given it up. It
/// runs after each frame, since a frame that gives up 10-bit video can also
/// end the session.
fn follow_ten_bit_failure(session: Option<&Session>, lobby: &mut Lobby) {
    if session.is_some_and(|session| session.client.ten_bit_failure().is_some()) {
        lobby.ten_bit_failed();
    }
}

/// Shows `session`'s state and numbers in the lobby.
fn follow_session(session: &mut Session, lobby: &mut Lobby, now: Instant) {
    lobby.client_state(session.client.state(), now);
    lobby.stream_stats(session.stats(now));
}

/// What the settings pages need to know about `headset`, which decodes with
/// `decoders`.
fn headset_info(headset: &Headset, decoders: &Decoders) -> HeadsetInfo {
    HeadsetInfo {
        eye_base: headset.eye_base(),
        refresh_rates_millihertz: headset.refresh_rates_millihertz().to_vec(),
        runtime_name: headset.runtime_name().to_owned(),
        codecs: decoders.codecs(|memory| headset.draws_ten_bit(memory)),
        passthrough: headset.sink.has_passthrough(),
        eye_tracking: headset.has_eye_tracking(),
        ten_bit_failed: false,
    }
}

/// Follows the PCs found on the network.
fn follow_network(browser: Option<&Browser>, lobby: &mut Lobby) {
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
                    "found {} at {}",
                    server.instance,
                    server
                        .address()
                        .map_or_else(|| "no address".to_owned(), |address| address.to_string())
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
struct Connector<'a> {
    setup: &'a Setup<'a>,
    config_dir: &'a Path,
    keys: &'a ClientKeys,
    device_name: String,
    vendor_id: u32,
    tracking: TrackingSet,
    clock: XrClock,
}

impl Connector<'_> {
    fn execute(
        &self,
        command: Command,
        session: &mut Option<Session>,
        lobby: &mut Lobby,
        sink: &mut dyn FrameSink,
    ) {
        match command {
            Command::Connect { pc, pair } => {
                // The old connection goes before the new one binds its socket.
                *session = None;
                match self.connect(&pc, pair, lobby) {
                    Ok(new) => *session = Some(new),
                    Err(error) => lobby.connection_failed(&format!("{error:#}")),
                }
            }
            Command::Disconnect => *session = None,
            Command::RequestSettings(settings) => {
                if let Some(session) = session
                    && let Err(error) = session.client.request_settings(settings)
                {
                    tracing::warn!("settings not asked for: {error}");
                }
            }
            Command::SetRefreshRate(millihertz) => sink.set_refresh_rate(millihertz),
            Command::SaveChoices(choices) => {
                if let Err(error) = settings::save(self.config_dir, &choices) {
                    tracing::warn!("{error}");
                }
            }
            Command::SavePrefs(prefs) => {
                if let Err(error) = prefs.save(self.config_dir) {
                    tracing::warn!("{error}");
                }
            }
        }
    }

    /// Starts connecting to `pc` with the lobby's choices, pairing first if
    /// `pair` is set.
    fn connect(&self, pc: &Pc, pair: bool, lobby: &Lobby) -> anyhow::Result<Session> {
        let args = self.setup.args;
        let prefs = lobby.prefs();
        let audio = if args.no_audio {
            None
        } else {
            Audio::start(
                Duration::from_millis(u64::from(prefs.audio_buffer_ms)),
                args.audio_output.as_deref(),
            )
        };
        let offer_microphone = prefs.microphone || args.microphone;
        let microphone = if offer_microphone {
            AudioSet::MICROPHONE
        } else {
            AudioSet::empty()
        };
        let headset = lobby.headset();
        let mut config = ClientConfig::new(
            pc.address,
            Capabilities {
                codecs: headset.codecs,
                fec: FecSet::REED_SOLOMON_GF16,
                tracking: self.tracking,
                audio: Audio::capabilities(audio.as_ref()) | microphone,
            },
            headset.eye_base.size,
            headset.refresh_rates_millihertz.clone(),
            self.keys.clone(),
        );
        config.server_address.clone_from(&pc.key_address);
        config.server_key = pc.key;
        config.pair = pair;
        config.reconnect_window = RECONNECT_WINDOW;
        if let Some(port) = args.udp_port {
            config.udp_bind = udp_bind(pc.address, port);
        }
        config.advertised_udp_port = args.advertise_udp_port;
        config.device_name = Some(self.device_name.clone());
        if prefs.passthrough && headset.passthrough {
            config.blend = BlendSet::ALPHA_BLEND;
        }
        config.vendor_id = Some(self.vendor_id);
        config.display_refresh_millihertz = lobby.display_refresh_millihertz();
        config.clock = self.clock.clone();
        settings::configure(&mut config, &lobby.connection_settings());
        tracing::info!(
            "connecting to {} at {}{}",
            pc.name,
            pc.address,
            if pair { " to pair" } else { "" }
        );
        let mut client = Client::connect(config, self.setup.decoders.factory.clone())
            .with_context(|| format!("cannot connect to {}", pc.name))?;
        let playing = play(audio, &mut client, self.clock.clone());
        let microphone = offer_microphone
            .then(|| {
                Microphone::start(
                    client.microphone(),
                    args.microphone_input.clone(),
                    self.clock.clone(),
                )
            })
            .flatten();
        Ok(Session {
            client,
            _playing: playing,
            _microphone: microphone,
            latencies: VecDeque::new(),
        })
    }
}

/// The frame sink in lobby mode: the headset's sink, with the lobby drawn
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
}

impl LobbyFrames<'_, '_> {
    /// A frame without a stream: the lobby alone.
    fn idle(&mut self) -> anyhow::Result<()> {
        let timing = self.wait_frame().map_err(anyhow::Error::from_boxed)?;
        self.present(&timing, [None, None])
            .map_err(anyhow::Error::from_boxed)?;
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
        let timing = self.sink.wait_frame()?;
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
}

/// The pose source in lobby mode: the records [`LobbyFrames`] sampled for
/// this frame. The left menu button belongs to the lobby, and while the
/// menu is open the PC sees the controllers at rest. The PC gets the gaze
/// only during a foveated stream, and not while the calibration shows the
/// band, so the band holds the fixed gaze the user sets there.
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
                .filter_map(|record| record_for_the_pc(*record, menu_open, sends_gaze)),
        );
    }

    fn haptics(&mut self, haptics: &Haptics) {
        self.poses.borrow_mut().haptics(haptics);
    }
}

/// `record` as the PC gets it, if it does.
fn record_for_the_pc(
    record: InputRecord,
    menu_open: bool,
    sends_gaze: bool,
) -> Option<InputRecord> {
    match record {
        InputRecord::ControllerInput(input) => {
            Some(InputRecord::ControllerInput(for_the_pc(input, menu_open)))
        }
        InputRecord::EyeGaze(_) if !sends_gaze => None,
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

/// Whether the client stopped because the runtime ended the session.
fn session_ended(error: &anyhow::Error) -> bool {
    let sink = match error.downcast_ref::<kestrel_client::Error>() {
        Some(kestrel_client::Error::Sink(sink)) => sink.downcast_ref::<xr::Error>(),
        _ => error.downcast_ref::<xr::Error>(),
    };
    matches!(sink, Some(xr::Error::SessionEnded))
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use clap::Parser as _;
    use kestrel_client::display::{EyeBase, EyeBaseSource};
    use kestrel_client::lobby::Connection;
    use kestrel_client::lobby::address::Key;
    use kestrel_proto::PoseFlags;
    use kestrel_proto::control::{BitrateMode, CloseReason, Codec, CodecSet, Settings};
    use kestrel_proto::input::EyeGaze;
    use kestrel_transport::{CloseCause, Server, ServerConfig, ServerEvent, ServerKeys};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(30);

    /// Paces the loop like a 90 Hz display and shows nothing.
    struct StillSink(XrClock);

    impl FrameSink for StillSink {
        fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
            std::thread::sleep(Duration::from_millis(11));
            Ok(FrameTiming {
                predicted_display_time: self.0.now(),
                predicted_display_period_ns: 11_111_111,
            })
        }

        fn present(
            &mut self,
            _timing: &FrameTiming,
            _eyes: [Option<EyeView<'_>>; 2],
        ) -> Result<i64, SinkError> {
            Ok(self.0.now())
        }
    }

    struct NoPoses;

    impl PoseSource for NoPoses {
        fn sample(&mut self, _time: i64, _records: &mut Vec<InputRecord>) {}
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

    /// The lobby's commands carried out by lobby mode's connector against
    /// a transport server on loopback: an address typed by hand pairs with
    /// the code the lobby shows, streams, and the menu's Disconnect ends
    /// the session.
    #[test]
    fn the_lobby_pairs_streams_and_disconnects_through_the_transport() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let server_keys = ServerKeys::open(dirs[0].path()).unwrap();
        let server = pc(&server_keys);
        let requests = server.accept_pairing();
        let address = server.local_addr();

        let args = Args::parse_from(["kestrel-client", "--openxr", "--no-audio"]);
        let decoders = crate::decoders().unwrap();
        let codecs = decoders.codecs(|_| false);
        let setup = Setup {
            args: &args,
            decoders,
        };
        let keys = ClientKeys::open(dirs[1].path()).unwrap();
        let connector = Connector {
            setup: &setup,
            config_dir: dirs[1].path(),
            keys: &keys,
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
            refresh_rates_millihertz: vec![90_000],
            runtime_name: String::new(),
            codecs,
            passthrough: false,
            eye_tracking: false,
            ten_bit_failed: false,
        };
        let mut lobby = Lobby::new(keys.clone(), info, Settings::default(), Prefs::default());
        lobby.show_page(kestrel_client::lobby::Page::AddManually);
        type_address(&mut lobby, address);
        lobby.connect_manually();

        let mut session = None;
        let mut stream = None;
        let mut sink = StillSink(XrClock::monotonic());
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
        assert_eq!(record_for_the_pc(gaze, true, true), Some(gaze));
        assert_eq!(record_for_the_pc(gaze, true, false), None);
        assert_eq!(
            record_for_the_pc(
                InputRecord::ControllerInput(input(Hand::Right)),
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
    fn an_open_menu_shows_the_pc_the_controllers_at_rest() {
        let right = for_the_pc(input(Hand::Right), true);
        assert_eq!(right.buttons, Buttons::empty());
        assert_eq!(right.thumbstick, [0.0; 2]);
        assert!(right.trigger.abs() < f32::EPSILON);
        assert_eq!(right.time, 1);
    }
}
