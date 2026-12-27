//! The lobby in the state of each screen of the approved design, for the
//! screen renders and the panel tests on a headset.

use std::path::Path;
use std::time::{Duration, Instant};

use egui::{Pos2, Rect, pos2};
use kestrel_client_core::State;
use kestrel_client_core::discovery::{DiscoveredServer, FoundAddress};
use kestrel_client_core::display::{EyeBase, EyeBaseSource};
use kestrel_client_core::settings::Setting;
use kestrel_proto::ViewSize;
use kestrel_proto::control::{
    App, AppSource, Apps, AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, GazeOffset,
    ProtocolVersion, Settings, Thousandths, TrackingSet,
};
use kestrel_proto::discovery::{Advertisement, Fingerprint};
use kestrel_transport::{ClientKeys, PublicKey, SessionInfo};

use super::address::Key;
use super::fonts::Fonts;
use super::input::{ControllerState, HandInput, QuadPlacement};
use super::kit::PANEL;
use super::model::{GazeAxis, HeadsetInfo, Lobby, Page, StreamStats};
use super::prefs::Prefs;
use super::ui::{Drawn, LobbyUi, PANEL_DISTANCE_M, PANEL_WIDTH_M};

/// The design's page is the panel's 1280 by 800 points at this offset.
const DESIGN_OFFSET: egui::Vec2 = egui::vec2(320.0, 200.0);

/// A screen to draw: its design file's name, the lobby in that state, the
/// pointer's position in the design's page, how far to scroll and whether
/// the grip holds the panel.
pub struct Scene {
    pub name: &'static str,
    pub lobby: Lobby,
    pub pointer: Option<Pos2>,
    /// Pixels to scroll down before drawing.
    pub scroll: f32,
    pub held: bool,
}

/// The headset the designs assume: 2160 by 2160 per eye, decoding H.264
/// and H.265, on a runtime that can switch between 72, 90 and 120 Hz.
#[must_use]
pub fn headset() -> HeadsetInfo {
    HeadsetInfo {
        eye_base: EyeBase {
            size: ViewSize {
                width: 2160,
                height: 2160,
            },
            source: EyeBaseSource::Panel,
        },
        refresh_rates_millihertz: vec![72_000, 90_000, 120_000],
        runtime_name: "Monado".to_owned(),
        codecs: CodecSet::H264 | CodecSet::H265,
        passthrough: true,
        performance_levels: true,
        eye_tracking: true,
        ten_bit_failed: false,
    }
}

/// The Steam Frame: SteamVR lists only the rate the display shows, which
/// it sets per app in its own settings.
fn steam_frame() -> HeadsetInfo {
    HeadsetInfo {
        refresh_rates_millihertz: vec![120_000],
        runtime_name: "SteamVR/OpenXR".to_owned(),
        ..headset()
    }
}

const DESK_PC_KEY: PublicKey = PublicKey([7; 32]);

fn server(
    name: &str,
    address: &str,
    version: ProtocolVersion,
    fingerprint: Fingerprint,
) -> DiscoveredServer {
    DiscoveredServer {
        instance: name.to_owned(),
        advertisement: Advertisement {
            name: name.to_owned(),
            version,
            fingerprint,
            udp_port: None,
        },
        addresses: vec![FoundAddress {
            address: address.parse().expect("an address"),
            interface: "wlan0".to_owned(),
        }],
    }
}

/// desk-pc, paired; workshop, not paired; living-room, of protocol 2.0.
fn network() -> [DiscoveredServer; 3] {
    [
        server(
            "desk-pc",
            "192.168.1.20:9770",
            ProtocolVersion::CURRENT,
            DESK_PC_KEY.fingerprint(),
        ),
        server(
            "workshop",
            "192.168.1.31:9770",
            ProtocolVersion::CURRENT,
            Fingerprint([2; 16]),
        ),
        server(
            "living-room",
            "192.168.1.44:9770",
            ProtocolVersion { major: 2, minor: 0 },
            Fingerprint([3; 16]),
        ),
    ]
}

/// A session with desk-pc of protocol 1.`minor` that shares only H.265.
fn session(minor: u16, mode: BitrateMode) -> SessionInfo {
    SessionInfo {
        server_version: ProtocolVersion { major: 1, minor },
        server_name: Some("desk-pc".to_owned()),
        capabilities: Capabilities {
            codecs: CodecSet::H265,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::all(),
            audio: AudioSet::OUTPUT,
        },
        settings: Settings {
            codec: Some(Codec::H265),
            view_size: Some(ViewSize {
                width: 2160,
                height: 2160,
            }),
            refresh_millihertz: Some(90_000),
            bitrate_bps: Some(50_000_000),
            bitrate_mode: Some(mode),
            microphone: Some(false),
            min_bitrate_bps: (minor >= 4).then_some(10_000_000),
            pacing: (minor >= 4).then_some(Thousandths(250)),
            min_parity: (minor >= 4).then_some(Thousandths(100)),
            max_parity: (minor >= 4).then_some(Thousandths(100)),
            foveation: (minor >= 6).then_some(Thousandths::ONE),
            fovea: (minor >= 7).then_some(Thousandths(kestrel_foveation::DEFAULT_FOVEA)),
            fixed_gaze: (minor >= 7).then(kestrel_proto::control::GazeOffset::default),
            alpha: None,
        },
    }
}

/// A lobby on `headset` that knows the three PCs, with `config` as its
/// config directory.
fn lobby_on(config: &Path, headset: HeadsetInfo) -> Lobby {
    let keys = ClientKeys::open(config).expect("a key store");
    keys.add_server("192.168.1.20:9770", Some("desk-pc"), DESK_PC_KEY)
        .expect("the key is stored");
    let mut lobby = Lobby::new(keys, headset, Settings::default(), Prefs::default());
    lobby.pcs_found(&network());
    lobby
}

fn lobby(config: &Path) -> Lobby {
    lobby_on(config, headset())
}

/// Streams from desk-pc, then ends the stream, so the settings pages know
/// it.
fn after_session(lobby: &mut Lobby, minor: u16, mode: BitrateMode, now: Instant) {
    lobby.connect(0);
    lobby.client_state(&State::Streaming(session(minor, mode)), now);
    lobby.cancel();
    lobby.take_commands();
}

/// What desk-pc can start, with `running` apps running.
fn desk_pc_apps(running: u16) -> Apps {
    let app = |id: &str, name: &str, source| App {
        id: id.to_owned(),
        name: name.to_owned(),
        source,
        starting: false,
    };
    Apps {
        running,
        apps: vec![
            app("steam:620980", "Beat Saber", AppSource::Steam),
            app("steam:438100", "VRChat", AppSource::Steam),
            app("wayvr", "WayVR", AppSource::Other),
            app("added:xr-desktop", "XR Desktop", AppSource::Other),
        ],
        error: None,
    }
}

/// Streams from desk-pc of protocol 1.12, which sent `apps`.
fn streaming_apps(config: &Path, now: Instant, apps: &Apps) -> Lobby {
    let mut lobby = lobby(config);
    lobby.display_period(11_111_111);
    lobby.connect(0);
    lobby.client_state(&State::Streaming(session(12, BitrateMode::Adaptive)), now);
    lobby.apps_changed(Some(apps));
    lobby.take_commands();
    lobby
}

fn design(x: f32, y: f32) -> Pos2 {
    pos2(x, y) - DESIGN_OFFSET
}

/// Every screen of the design, in the order of its files.
#[must_use]
#[expect(clippy::too_many_lines, reason = "one short setup per design file")]
pub fn all(config: &Path, now: Instant) -> Vec<Scene> {
    let mut scenes = Vec::new();
    let mut scene = |name, lobby, pointer, scroll| {
        scenes.push(Scene {
            name,
            lobby,
            pointer,
            scroll,
            held: false,
        });
    };

    scene("1-pcs", lobby(config), Some(design(1500.0, 458.0)), 0.0);

    let mut links = lobby(config);
    let mut two_links = network();
    two_links[0].addresses.push(FoundAddress {
        address: "10.35.78.20:9770".parse().expect("an address"),
        interface: "wlanap".to_owned(),
    });
    links.pcs_found(&two_links);
    for (address, micros) in [("192.168.1.20:9770", 4_400), ("10.35.78.20:9770", 2_000)] {
        links.link_measured(
            address.parse().expect("an address"),
            Some(Duration::from_micros(micros)),
        );
    }
    scene("1c-pcs-links", links, Some(design(1130.0, 586.0)), 0.0);

    let keys = ClientKeys::open(config).expect("a key store");
    let empty = Lobby::new(keys, headset(), Settings::default(), Prefs::default());
    scene("1b-pcs-empty", empty, Some(design(1528.0, 588.0)), 0.0);

    let mut pairing = lobby(config);
    pairing.connect(1);
    let code = "483920".parse().expect("six digits");
    pairing.client_state(
        &State::Pairing(code),
        // The code arrived 17.1 s ago, so 1:42 is left.
        now.checked_sub(Duration::from_millis(17_100))
            .expect("the clock started long ago"),
    );
    scene("2-pairing", pairing, Some(design(1500.0, 946.0)), 0.0);

    let mut connecting = lobby(config);
    connecting.connect(0);
    scene(
        "3a-connecting",
        connecting,
        Some(design(1012.0, 790.0)),
        0.0,
    );

    let mut unreachable = lobby(config);
    unreachable.connect(0);
    unreachable.client_state(&State::Closed(kestrel_transport::CloseCause::LinkLost), now);
    scene(
        "3b-unreachable",
        unreachable,
        Some(design(1062.0, 846.0)),
        0.0,
    );

    let mut refused = lobby(config);
    refused.connect(1);
    refused.client_state(
        &State::Closed(kestrel_transport::CloseCause::Peer {
            reason: kestrel_proto::control::CloseReason::AUTH_FAILED,
            detail: None,
        }),
        now,
    );
    scene("3c-refused", refused, Some(design(1062.0, 812.0)), 0.0);

    let mut blocked = lobby(config);
    blocked.connect(0);
    blocked.client_state(
        &State::Closed(kestrel_transport::CloseCause::UdpBlocked { port: 9771 }),
        now,
    );
    scene("3d-udp-blocked", blocked, None, 0.0);

    let mut ended = lobby(config);
    ended.connect(0);
    ended.client_state(
        &State::Closed(kestrel_transport::CloseCause::Peer {
            reason: kestrel_proto::control::CloseReason::NORMAL,
            detail: Some(
                "the PC cannot encode H.265 10-bit at 2704x2704 for the right eye. Choose another \
                 codec or a lower eye resolution in Settings"
                    .to_owned(),
            ),
        }),
        now,
    );
    scene("3e-ended-by-pc", ended, None, 0.0);

    let mut settings = lobby(config);
    settings.display_period(11_111_111);
    settings.show_page(Page::Settings);
    scene("4-settings", settings, Some(design(1538.0, 428.0)), 0.0);

    let mut advanced = lobby(config);
    after_session(&mut advanced, 4, BitrateMode::Fixed, now);
    advanced.change(Settings {
        bitrate_mode: Some(BitrateMode::Fixed),
        ..Settings::default()
    });
    advanced.show_page(Page::Advanced);
    scene("4b-advanced", advanced, Some(design(1482.0, 650.0)), 0.0);

    let mut scrolled = lobby(config);
    after_session(&mut scrolled, 4, BitrateMode::Adaptive, now);
    scrolled.show_page(Page::Advanced);
    scene(
        "4c-advanced-scrolled",
        scrolled,
        Some(design(1384.0, 588.0)),
        1000.0,
    );

    let mut older = lobby(config);
    after_session(&mut older, 3, BitrateMode::Adaptive, now);
    older.show_page(Page::Advanced);
    scene(
        "4d-advanced-older-pc",
        older,
        Some(design(1494.0, 840.0)),
        1000.0,
    );

    let mut fixed_rate = lobby_on(config, steam_frame());
    fixed_rate.show_page(Page::Settings);
    scene(
        "4e-settings-fixed-rate",
        fixed_rate,
        Some(design(1538.0, 428.0)),
        0.0,
    );

    let mut limited = lobby(config);
    limited.choose_eye_percent(200);
    limited.connect(0);
    let mut limited_session = session(5, BitrateMode::Adaptive);
    limited_session.settings.view_size = Some(ViewSize {
        width: 4206,
        height: 4206,
    });
    limited.client_state(&State::Streaming(limited_session), now);
    limited.cancel();
    limited.show_page(Page::Advanced);
    scene(
        "4f-advanced-eye-size-limit",
        limited,
        Some(design(1070.0, 645.0)),
        0.0,
    );

    let mut recommended = lobby_on(
        config,
        HeadsetInfo {
            eye_base: EyeBase {
                size: ViewSize {
                    width: 1728,
                    height: 1728,
                },
                source: EyeBaseSource::Runtime,
            },
            ..steam_frame()
        },
    );
    recommended.step(Setting::EyeSize, 3);
    recommended.show_page(Page::Advanced);
    scene(
        "4g-advanced-recommended-size",
        recommended,
        Some(design(1464.0, 624.0)),
        0.0,
    );

    let mut below_native = lobby(config);
    below_native.choose_eye_percent(85);
    below_native.show_page(Page::Advanced);
    scene(
        "4h-advanced-below-native",
        below_native,
        Some(design(1165.0, 645.0)),
        0.0,
    );

    let mut bitrate_limit = lobby(config);
    bitrate_limit.display_period(11_111_111);
    bitrate_limit.change(Settings {
        bitrate_bps: Some(90_000_000),
        ..Settings::default()
    });
    bitrate_limit.connect(0);
    bitrate_limit.client_state(&State::Streaming(session(5, BitrateMode::Adaptive)), now);
    bitrate_limit.menu_button();
    bitrate_limit.show_page(Page::Settings);
    scene(
        "4i-settings-bitrate-limit",
        bitrate_limit,
        Some(design(1538.0, 428.0)),
        0.0,
    );

    let mut bitrate_chosen = lobby(config);
    bitrate_chosen.display_period(11_111_111);
    bitrate_chosen.step(Setting::Bitrate, -1);
    bitrate_chosen.show_page(Page::Settings);
    scene(
        "4j-settings-bitrate-chosen",
        bitrate_chosen,
        Some(design(1048.0, 516.0)),
        0.0,
    );

    let mut stream = lobby(config);
    stream.display_period(11_111_111);
    stream.connect(0);
    stream.client_state(&State::Streaming(session(4, BitrateMode::Adaptive)), now);
    stream.menu_button();
    stream.stream_stats(StreamStats {
        latency: Some(Duration::from_millis(38)),
    });
    scene("5-in-stream", stream, Some(design(545.0, 698.0)), 0.0);

    let mut stream_apps = streaming_apps(config, now, &desk_pc_apps(1));
    stream_apps.menu_button();
    stream_apps.stream_stats(StreamStats {
        latency: Some(Duration::from_millis(38)),
    });
    scene(
        "5b-in-stream-apps",
        stream_apps,
        Some(design(928.0, 704.0)),
        0.0,
    );

    let mut manual = lobby(config);
    manual.show_page(Page::AddManually);
    for key in "192.168.1.42".chars() {
        manual.press_key(match key {
            '.' => Key::Dot,
            digit => Key::Digit(u8::try_from(digit.to_digit(10).expect("a digit")).expect("small")),
        });
    }
    scene("6-add-manually", manual, Some(design(1066.0, 560.0)), 0.0);

    let mut invalid = lobby(config);
    invalid.show_page(Page::AddManually);
    for key in "192.168.1.300".chars() {
        invalid.press_key(match key {
            '.' => Key::Dot,
            digit => Key::Digit(u8::try_from(digit.to_digit(10).expect("a digit")).expect("small")),
        });
    }
    scene(
        "6b-add-manually-invalid",
        invalid,
        Some(design(1270.0, 640.0)),
        0.0,
    );

    let mut region = lobby_on(config, steam_frame());
    region.choose_foveation(Thousandths(800));
    region.connect(0);
    let mut light = session(7, BitrateMode::Adaptive);
    light.settings.foveation = Some(Thousandths(800));
    region.client_state(&State::Streaming(light.clone()), now);
    region.menu_button();
    region.show_page(Page::Calibration);
    region.step_fixed_gaze(GazeAxis::Up, -4);
    // The PC's answer.
    light.settings.fixed_gaze = Some(GazeOffset { right: 0, up: -40 });
    region.client_state(&State::Streaming(light), now);
    scene(
        "8-foveation-region",
        region,
        Some(design(1490.0, 560.0)),
        0.0,
    );

    let mut before_stream = lobby_on(
        config,
        HeadsetInfo {
            eye_tracking: false,
            ten_bit_failed: false,
            ..headset()
        },
    );
    before_stream.choose_foveation(Thousandths(700));
    before_stream.step(Setting::Fovea, 10);
    before_stream.show_page(Page::Calibration);
    scene(
        "8b-foveation-region-before-stream",
        before_stream,
        Some(design(1062.0, 560.0)),
        0.0,
    );

    scene(
        "9-apps",
        streaming_apps(config, now, &desk_pc_apps(0)),
        Some(design(1448.0, 450.0)),
        0.0,
    );
    let mut starting = desk_pc_apps(0);
    starting.apps[0].starting = true;
    scene(
        "9b-apps-starting",
        streaming_apps(config, now, &starting),
        None,
        0.0,
    );
    let failed = Apps {
        error: Some(
            "VRChat did not connect to KestrelVR within 2 minutes. Check that KestrelVR is the \
             default OpenXR runtime."
                .to_owned(),
        ),
        ..desk_pc_apps(0)
    };
    scene(
        "9c-apps-failed",
        streaming_apps(config, now, &failed),
        None,
        0.0,
    );
    let none = Apps {
        apps: Vec::new(),
        ..desk_pc_apps(0)
    };
    scene(
        "9d-apps-empty",
        streaming_apps(config, now, &none),
        None,
        0.0,
    );

    let mut steamvr_menu = lobby_on(config, steam_frame());
    steamvr_menu.set_runtime_has_controllers(true);
    scene("7-steamvr-menu", steamvr_menu, None, 0.0);

    scenes.push(Scene {
        name: "8-pcs-held",
        lobby: lobby(config),
        pointer: Some(design(960.0, 940.0)),
        scroll: 0.0,
        held: true,
    });

    for scene in &mut scenes {
        scene.lobby.take_commands();
    }
    scenes
}

/// The panel where the scenes put it, [`PANEL_DISTANCE_M`] ahead at 1.5 m.
#[must_use]
pub fn placement() -> QuadPlacement {
    QuadPlacement {
        pose: kestrel_proto::Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, 1.5, -PANEL_DISTANCE_M],
        },
        size_m: [PANEL_WIDTH_M, PANEL_WIDTH_M * PANEL.y / PANEL.x],
        size_points: PANEL,
        drawn: Rect::from_min_size(Pos2::ZERO, PANEL),
    }
}

/// The controllers with the right hand's ray on `pointer`, coming from
/// below and to the right as in the designs, and its thumbstick pulled
/// back when `scroll` is set.
#[must_use]
pub fn input(pointer: Option<Pos2>, scroll: bool) -> ControllerState {
    let quad = placement();
    let mut state = ControllerState {
        head: Some(kestrel_proto::Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, 1.5, 0.0],
        }),
        ..ControllerState::default()
    };
    state.hands[1] = HandInput {
        aim: pointer.map(|pointer| quad.ray_between(pos2(1460.0, 1040.0), 0.5, pointer)),
        thumbstick: [0.0, if scroll { -1.0 } else { 0.0 }],
        ..HandInput::default()
    };
    state
}

/// Runs `scene` through the lobby's UI as a headset would, with the
/// pointer moving onto its spot and scrolling first and, for a held scene,
/// the grip pulled after the pointer arrives. Returns the output of every
/// frame that drew. The last one shows the scene; the earlier ones hold
/// texture changes a painter applies first.
#[must_use]
pub fn frames(scene: &mut Scene, fonts: &Fonts, started: Instant) -> Vec<Drawn> {
    let mut ui = LobbyUi::new(fonts, 8192, started);
    let mut drawn = Vec::new();
    let step = Duration::from_millis(100);
    let mut now = started;
    let mut run = |ui: &mut LobbyUi, lobby: &mut Lobby, input: &ControllerState, now: Instant| {
        if let Some(frame) = ui.frame(lobby, input, now).drawn {
            drawn.push(frame);
        }
    };
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a few frames of scrolling"
    )]
    let scrolls = (scene.scroll / 140.0).ceil() as u32;
    for _ in 0..scrolls {
        run(&mut ui, &mut scene.lobby, &input(None, true), now);
        now += step;
    }
    // Ending 0.6 s in puts the searching rings at 30% of their cycle, as
    // in the design.
    let last = (started + Duration::from_millis(400)).max(now);
    let mut pointing = input(scene.pointer, false);
    for at in [last, last + step, last + 2 * step] {
        run(&mut ui, &mut scene.lobby, &pointing, at);
        if scene.held {
            pointing.hands[1].squeeze = 1.0;
        }
    }
    drawn
}
