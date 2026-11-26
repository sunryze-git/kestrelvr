//! Eye gaze and the foveal region between peers of this version and of
//! version 1.6 (protocol.md sections 4.5, 4.9 and 6).

mod common;

use common::{Link, Session, settings, wait_for};
use kestrel_proto::PoseFlags;
use kestrel_proto::control::{GazeOffset, Settings, Thousandths, TrackingSet};
use kestrel_proto::input::{EyeGaze, InputRecord};
use kestrel_transport::{ClientConfig, ClientEvent, ServerEvent};

fn with_foveation() -> Settings {
    Settings {
        foveation: Some(Thousandths(700)),
        fovea: Some(Thousandths(150)),
        fixed_gaze: Some(GazeOffset::default()),
        ..settings()
    }
}

fn start(link: &Link, config: ClientConfig) -> Session {
    let (client, receivers) = link.connect(config);
    let (server, events) = link
        .server
        .accept()
        .expect("client arrives")
        .accept(with_foveation())
        .expect("session starts");
    wait_for(&receivers.events, "the session", |event| {
        matches!(event, ClientEvent::Connected { .. }).then_some(())
    });
    Session {
        client,
        receivers,
        server,
        events,
    }
}

/// Asks for a band too wide for share 0.7, a fixed gaze too far down and
/// pacing, which every peer here takes, and returns what the client
/// received.
fn ask_for_the_region(session: &Session) -> Settings {
    session
        .client
        .request_settings(Settings {
            fovea: Some(Thousandths(250)),
            fixed_gaze: Some(GazeOffset {
                right: 20,
                up: -300,
            }),
            pacing: Some(Thousandths(200)),
            ..Settings::default()
        })
        .expect("sent");
    let request = wait_for(&session.events, "the request", |event| match event {
        ServerEvent::SettingsRequested(request) => Some(request),
        _ => None,
    });
    session
        .server
        .answer_settings_request(request)
        .expect("answered");
    wait_for(
        &session.receivers.events,
        "the answer",
        |event| match event {
            ClientEvent::Settings(settings) => Some(settings),
            _ => None,
        },
    )
}

#[test]
fn a_1_7_client_sends_its_gaze_and_chooses_the_region() {
    let link = Link::new(51, |_| {});
    let mut config = link.client_config();
    config.capabilities.tracking |= TrackingSet::EYE_GAZE;
    let session = start(&link, config);
    assert!(
        session
            .server
            .capabilities()
            .tracking
            .contains(TrackingSet::EYE_GAZE)
    );
    let gaze = InputRecord::EyeGaze(EyeGaze {
        time: 2_000,
        flags: PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED,
        direction: [0.1, -0.2, -0.97],
    });
    session.client.send_input(&[gaze]).expect("input sent");
    let received = wait_for(&session.events, "the gaze", |event| match event {
        ServerEvent::Input(record) => Some(record),
        _ => None,
    });
    assert_eq!(received, gaze);

    let answer = ask_for_the_region(&session);
    assert_eq!(answer.fovea, Some(Thousandths(175)));
    assert_eq!(
        answer.fixed_gaze,
        Some(GazeOffset {
            right: 20,
            up: -kestrel_foveation::MAX_GAZE_OFFSET
        })
    );
}

#[test]
fn a_1_6_server_takes_no_gaze_and_no_region() {
    let link = Link::new(52, |config| {
        config.protocol_minor = 6;
        config.capabilities.tracking.remove(TrackingSet::EYE_GAZE);
    });
    let mut config = link.client_config();
    config.capabilities.tracking |= TrackingSet::EYE_GAZE;
    let session = start(&link, config);
    assert!(
        !session
            .server
            .capabilities()
            .tracking
            .contains(TrackingSet::EYE_GAZE)
    );
    let answer = ask_for_the_region(&session);
    assert_eq!(answer.pacing, Some(Thousandths(200)));
    assert_eq!((answer.fovea, answer.fixed_gaze), (None, None));
    assert_eq!(session.server.settings().fovea, Some(Thousandths(150)));
}

#[test]
fn a_1_6_client_gets_no_region_settings() {
    let link = Link::new(53, |_| {});
    let mut config = link.client_config();
    config.protocol_minor = 6;
    let session = start(&link, config);
    let answer = ask_for_the_region(&session);
    assert_eq!(answer.foveation, Some(Thousandths(700)));
    assert_eq!((answer.fovea, answer.fixed_gaze), (None, None));
    assert_eq!(
        session.server.settings().fixed_gaze,
        Some(GazeOffset::default())
    );
}
