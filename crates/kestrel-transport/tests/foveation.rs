//! Foveation between peers of this version and of version 1.5
//! (protocol.md sections 4.5, 4.9 and 5.3).

mod common;

use common::{Link, bitstream, metadata, settings, wait_for};
use kestrel_proto::control::{Settings, Thousandths};
use kestrel_proto::frame::{Axis, Foveation, FrameMetadata};
use kestrel_transport::{ClientEvent, Eye};

fn foveated() -> FrameMetadata {
    let axis = Axis::aligned(2160, 1512, 0.5, 0.15);
    FrameMetadata {
        foveation: Some(Foveation { x: axis, y: axis }),
        ..metadata(0, true)
    }
}

fn with_foveation() -> Settings {
    Settings {
        foveation: Some(Thousandths(700)),
        ..settings()
    }
}

#[test]
fn hello_carries_the_share_the_client_asks_for() {
    let link = Link::new(41, |_| {});
    let mut config = link.client_config();
    config.settings_request = Settings {
        foveation: Some(Thousandths(800)),
        ..Settings::default()
    };
    let (_client, _receivers) = link.connect(config);
    let incoming = link.server.accept().expect("client arrives");
    assert_eq!(incoming.hello().foveation, Some(Thousandths(800)));
}

#[test]
fn a_1_6_client_gets_the_warp_and_the_share() {
    let link = Link::new(42, |_| {});
    let mut config = link.client_config();
    config.protocol_minor = 6;
    let (client, receivers) = link.connect(config);
    let (server, events) = link
        .server
        .accept()
        .expect("client arrives")
        .accept(with_foveation())
        .expect("session starts");
    let info = wait_for(&receivers.events, "the session", |event| match event {
        ClientEvent::Connected { info, .. } => Some(info),
        _ => None,
    });
    assert_eq!(info.settings.foveation, Some(Thousandths(700)));
    assert_eq!(server.protocol_minor(), 6);
    let session = common::Session {
        client,
        receivers,
        server,
        events,
    };
    let frame = session.round_trip(Eye::Left, &foveated(), &bitstream(3000, 1));
    assert_eq!(frame.metadata, foveated());
}

#[test]
fn a_1_5_client_gets_neither_the_warp_nor_the_share() {
    let link = Link::new(43, |_| {});
    let mut config = link.client_config();
    config.protocol_minor = 5;
    let (client, receivers) = link.connect(config);
    let (server, events) = link
        .server
        .accept()
        .expect("client arrives")
        .accept(with_foveation())
        .expect("session starts");
    let info = wait_for(&receivers.events, "the session", |event| match event {
        ClientEvent::Connected { info, .. } => Some(info),
        _ => None,
    });
    assert_eq!(info.settings.foveation, None);
    assert_eq!(server.protocol_minor(), 5);
    let session = common::Session {
        client,
        receivers,
        server,
        events,
    };
    let frame = session.round_trip(Eye::Left, &foveated(), &bitstream(3000, 2));
    assert_eq!(
        frame.metadata,
        FrameMetadata {
            foveation: None,
            ..foveated()
        }
    );
}

#[test]
fn a_1_5_server_sends_no_share() {
    let link = Link::new(44, |config| config.protocol_minor = 5);
    let (_client, receivers) = link.connect(link.client_config());
    let (_server, _events) = link
        .server
        .accept()
        .expect("client arrives")
        .accept(with_foveation())
        .expect("session starts");
    let info = wait_for(&receivers.events, "the session", |event| match event {
        ClientEvent::Connected { info, .. } => Some(info),
        _ => None,
    });
    assert_eq!(info.server_version.minor, 5);
    assert_eq!(info.settings.foveation, None);
}
