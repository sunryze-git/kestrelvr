use std::io::{BufRead, BufReader, Write};
use std::net::Ipv4Addr;
use std::sync::mpsc::Receiver;
use std::time::Instant;

use kestrel_proto::ViewSize;
use kestrel_proto::control::{AudioSet, Capabilities, CodecSet, FecSet, TrackingSet};
use kestrel_transport::{
    Client, ClientConfig, ClientEvent, ClientKeys, CloseCause, Pair, ServerConfig, ServerKeys,
};
use tempfile::TempDir;

use super::*;

const TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn messages_are_tagged_json_lines() {
    assert_eq!(
        encode(&ToSession::Code {
            request: 3,
            code: "483920".into()
        }),
        b"{\"type\":\"code\",\"request\":3,\"code\":\"483920\"}\n"
    );
    let result = FromSession::PairingResult {
        request: 2,
        outcome: PairingOutcome::Failed {
            detail: "no key".into(),
        },
    };
    let line = encode(&result);
    assert_eq!(
        line,
        b"{\"type\":\"pairing-result\",\"request\":2,\"outcome\":{\"result\":\"failed\",\"detail\":\"no key\"}}\n"
    );
    let text = std::str::from_utf8(&line).unwrap();
    assert_eq!(decode::<FromSession>(text.trim_end()).unwrap(), result);
    assert_eq!(
        decode::<FromSession>("{\"type\":\"link-lost\"}").unwrap(),
        FromSession::LinkLost
    );
}

#[test]
fn slimevr_state_is_flat() {
    for (state, name) in [
        (SlimeVrState::Off, "off"),
        (SlimeVrState::NoServer, "no-server"),
        (SlimeVrState::UnsupportedServer, "unsupported-server"),
        (SlimeVrState::DriverOff, "driver-off"),
        (SlimeVrState::DriverTaken, "driver-taken"),
        (SlimeVrState::Connected, "connected"),
    ] {
        let message = FromSession::SlimeVr { state, trackers: 0 };
        let line = encode(&message);
        assert_eq!(
            std::str::from_utf8(&line).unwrap(),
            format!("{{\"type\":\"slimevr\",\"state\":\"{name}\",\"trackers\":0}}\n")
        );
        let text = std::str::from_utf8(&line).unwrap();
        assert_eq!(decode::<FromSession>(text.trim_end()).unwrap(), message);
    }
}

#[test]
fn telemetry_is_flat_with_its_latencies_in_a_list() {
    let telemetry = FromSession::Telemetry(Telemetry {
        frame_rate: 90.0,
        encoder_mbps: Some(50.0),
        recovery_requests: 2,
        latency: vec![StageLatency {
            stage: Stage::CommitToDecoded,
            p50_ms: 4.5,
            p99_ms: 6.25,
        }],
        ..Telemetry::default()
    });
    let line = encode(&telemetry);
    let text = std::str::from_utf8(&line).unwrap();
    assert!(
        text.starts_with("{\"type\":\"telemetry\",\"frame_rate\":90.0,"),
        "{text}"
    );
    assert!(
        text.contains("{\"stage\":\"commit-to-decoded\",\"p50_ms\":4.5,\"p99_ms\":6.25}"),
        "{text}"
    );
    assert_eq!(decode::<FromSession>(text.trim_end()).unwrap(), telemetry);
}

#[test]
fn stream_settings_are_flat() {
    let settings = FromSession::Settings(StreamSettings {
        codec: "h265".into(),
        eye_width: 2160,
        eye_height: 2160,
        refresh_millihertz: 90_000,
        bitrate_bps: 50_000_000,
        adaptive: true,
        min_bitrate_bps: 10_000_000,
        pacing: 0.25,
        min_parity: 0.1,
        max_parity: 0.3,
        foveation: 0.8,
        fovea: 0.15,
        eye_tracked: true,
    });
    let line = encode(&settings);
    assert_eq!(
        line,
        b"{\"type\":\"settings\",\"codec\":\"h265\",\"eye_width\":2160,\"eye_height\":2160,\
          \"refresh_millihertz\":90000,\"bitrate_bps\":50000000,\"adaptive\":true,\
          \"min_bitrate_bps\":10000000,\"pacing\":0.25,\"min_parity\":0.1,\"max_parity\":0.3,\
          \"foveation\":0.8,\"fovea\":0.15,\"eye_tracked\":true}\n"
    );
    let text = std::str::from_utf8(&line).unwrap();
    assert_eq!(decode::<FromSession>(text.trim_end()).unwrap(), settings);
}

/// The daemon's end of a link, and a transport server whose pairing the
/// session's end serves.
struct Fixture {
    daemon: UnixStream,
    lines: BufReader<UnixStream>,
    link: Arc<SessionLink>,
    server: SharedServer,
    server_keys: ServerKeys,
    client_keys: ClientKeys,
    _dirs: [TempDir; 2],
}

impl Fixture {
    /// A fixture whose daemon starts with pairing `on`.
    fn new(on: bool) -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let server_keys = ServerKeys::open(dirs[0].path()).unwrap();
        let client_keys = ClientKeys::open(dirs[1].path()).unwrap();
        let mut config = ServerConfig::new(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            capabilities(),
            server_keys.clone(),
        );
        config.pairing_off_detail = "Pairing is off.".into();
        let server = Arc::new(Mutex::new(Server::bind(config).unwrap()));
        let (mut daemon, session) = UnixStream::pair().unwrap();
        daemon
            .write_all(&encode(&ToSession::Pairing { on }))
            .unwrap();
        let link = SessionLink::new(session);
        link.serve_pairing(Arc::clone(&server)).unwrap();
        let lines = BufReader::new(daemon.try_clone().unwrap());
        let mut fixture = Self {
            daemon,
            lines,
            link,
            server,
            server_keys,
            client_keys,
            _dirs: dirs,
        };
        assert_eq!(fixture.receive(), FromSession::Pairing { on });
        fixture
    }

    fn send(&mut self, message: &ToSession) {
        self.daemon.write_all(&encode(message)).unwrap();
    }

    fn receive(&mut self) -> FromSession {
        self.daemon.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        decode(line.trim_end()).unwrap()
    }

    fn pairing_client(&self) -> (Client, Receiver<ClientEvent>) {
        let mut config = ClientConfig::new(
            lock(&self.server).local_addr(),
            capabilities(),
            ViewSize {
                width: 1832,
                height: 1920,
            },
            vec![90_000],
            self.client_keys.clone(),
        );
        config.udp_bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        config.device_name = Some("test headset".into());
        config.pair = Pair::Always;
        let (client, receivers) = Client::connect(config).unwrap();
        (client, receivers.events)
    }
}

fn capabilities() -> Capabilities {
    Capabilities {
        codecs: CodecSet::H265,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking: TrackingSet::empty(),
        audio: AudioSet::empty(),
    }
}

fn next_event<T>(
    events: &Receiver<ClientEvent>,
    mut wanted: impl FnMut(ClientEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = events.recv_timeout(left).expect("client event");
        if let Some(found) = wanted(event) {
            return found;
        }
    }
}

#[test]
fn the_daemon_pairs_a_headset_through_the_link() {
    let mut fixture = Fixture::new(true);
    let (_client, events) = fixture.pairing_client();
    let code = next_event(&events, |event| match event {
        ClientEvent::PairingCode(code) => Some(code),
        _ => None,
    });
    let FromSession::PairingRequest {
        request,
        name,
        address,
    } = fixture.receive()
    else {
        panic!("expected a pairing request");
    };
    assert_eq!(name.as_deref(), Some("test headset"));
    assert!(address.ip().is_loopback());
    fixture.send(&ToSession::Code {
        request,
        code: code.to_string(),
    });
    assert_eq!(
        fixture.receive(),
        FromSession::PairingResult {
            request,
            outcome: PairingOutcome::Paired
        }
    );
    assert!(
        fixture
            .server_keys
            .is_paired(&fixture.client_keys.public_key())
            .unwrap()
    );
}

#[test]
fn a_headset_that_gives_up_ends_its_request() {
    let mut fixture = Fixture::new(true);
    let (client, _events) = fixture.pairing_client();
    let FromSession::PairingRequest { request, .. } = fixture.receive() else {
        panic!("expected a pairing request");
    };
    drop(client);
    assert_eq!(
        fixture.receive(),
        FromSession::PairingResult {
            request,
            outcome: PairingOutcome::Disconnected
        }
    );
}

#[test]
fn turning_pairing_off_turns_headsets_away() {
    let mut fixture = Fixture::new(true);
    fixture.send(&ToSession::Pairing { on: false });
    assert_eq!(fixture.receive(), FromSession::Pairing { on: false });
    let (_client, events) = fixture.pairing_client();
    let detail = next_event(&events, |event| match event {
        ClientEvent::Closed(CloseCause::Peer { detail, .. }) => Some(detail),
        _ => None,
    });
    assert_eq!(detail.as_deref(), Some("Pairing is off."));
}

#[test]
fn the_daemon_turns_the_microphone_on_and_off() {
    let mut fixture = Fixture::new(false);
    assert_eq!(fixture.link.microphone(), None);
    for on in [true, false] {
        fixture.send(&ToSession::Microphone { on });
        // Messages are applied in order, so the answer to this one comes
        // after the microphone changed.
        fixture.send(&ToSession::Code {
            request: 1,
            code: "000000".into(),
        });
        assert!(matches!(
            fixture.receive(),
            FromSession::PairingResult { .. }
        ));
        assert_eq!(fixture.link.microphone(), Some(on));
    }
    assert_eq!(
        encode(&ToSession::Microphone { on: true }),
        b"{\"type\":\"microphone\",\"on\":true}\n"
    );
}

#[test]
fn the_daemon_turns_finger_tracking_on_and_off() {
    let mut fixture = Fixture::new(false);
    assert_eq!(fixture.link.finger_tracking(), None);
    for on in [true, false] {
        fixture.send(&ToSession::FingerTracking { on });
        fixture.send(&ToSession::Code {
            request: 1,
            code: "000000".into(),
        });
        assert!(matches!(
            fixture.receive(),
            FromSession::PairingResult { .. }
        ));
        assert_eq!(fixture.link.finger_tracking(), Some(on));
    }
    assert_eq!(
        encode(&ToSession::FingerTracking { on: true }),
        b"{\"type\":\"finger-tracking\",\"on\":true}\n"
    );
}

#[test]
fn the_daemon_chooses_the_view_eye() {
    let mut fixture = Fixture::new(false);
    assert_eq!(fixture.link.view_eye(), None);
    for eye in [ViewEye::Right, ViewEye::Left] {
        fixture.send(&ToSession::ViewEye { eye });
        fixture.send(&ToSession::Code {
            request: 1,
            code: "000000".into(),
        });
        assert!(matches!(
            fixture.receive(),
            FromSession::PairingResult { .. }
        ));
        assert_eq!(fixture.link.view_eye(), Some(eye));
    }
    assert_eq!(
        encode(&ToSession::ViewEye {
            eye: ViewEye::Right
        }),
        b"{\"type\":\"view-eye\",\"eye\":\"right\"}\n"
    );
}

#[test]
fn view_eyes_have_names_and_indices() {
    for eye in ViewEye::ALL {
        assert_eq!(ViewEye::from_name(eye.name()), Some(eye));
    }
    assert_eq!(ViewEye::from_name("both"), None);
    assert_eq!(ViewEye::default(), ViewEye::Left);
    assert_eq!(ViewEye::Left.index(), 0);
    assert_eq!(ViewEye::Right.index(), 1);
}

#[test]
fn the_daemon_sets_the_next_stream_and_ends_the_connection() {
    let mut fixture = Fixture::new(false);
    assert_eq!(fixture.link.stream_defaults(), None);
    assert!(!fixture.link.take_disconnect());
    let defaults = StreamDefaults {
        bitrate_mbps: Some(70),
        foveation: "light".into(),
        ten_bit: false,
    };
    fixture.send(&ToSession::Stream(defaults.clone()));
    fixture.send(&ToSession::Disconnect);
    fixture.send(&ToSession::Code {
        request: 1,
        code: "000000".into(),
    });
    assert!(matches!(
        fixture.receive(),
        FromSession::PairingResult { .. }
    ));
    assert_eq!(fixture.link.stream_defaults(), Some(defaults.clone()));
    assert!(fixture.link.take_disconnect());
    assert!(!fixture.link.take_disconnect());
    assert_eq!(
        encode(&ToSession::Stream(defaults)),
        b"{\"type\":\"stream\",\"bitrate_mbps\":70,\"foveation\":\"light\",\"ten_bit\":false}\n"
    );
    assert_eq!(
        encode(&FromSession::Apps { count: 2 }),
        b"{\"type\":\"apps\",\"count\":2}\n"
    );
}

#[test]
fn the_session_keeps_the_apps_the_daemon_sent_last() {
    let mut fixture = Fixture::new(false);
    assert_eq!(fixture.link.app_list(), None);
    let list = AppList {
        apps: vec![App {
            id: "steam:620980".into(),
            name: "Beat Saber".into(),
            steam: true,
            starting: true,
        }],
        error: None,
    };
    fixture.send(&ToSession::AppList(list.clone()));
    fixture.send(&ToSession::Code {
        request: 1,
        code: "000000".into(),
    });
    assert!(matches!(
        fixture.receive(),
        FromSession::PairingResult { .. }
    ));
    assert_eq!(fixture.link.app_list().as_deref(), Some(&list));
    assert_eq!(
        encode(&FromSession::StartApp { id: "wayvr".into() }),
        b"{\"type\":\"start-app\",\"id\":\"wayvr\"}\n"
    );
}
