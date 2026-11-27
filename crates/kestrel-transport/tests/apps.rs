//! The apps the PC can start (protocol.md section 4.13), between peers of
//! this version and of version 1.11.

mod common;

use std::time::Duration;

use common::{Link, wait_for};
use kestrel_proto::control::{App, AppSource, Apps};
use kestrel_transport::{ClientEvent, ServerEvent};

fn apps(running: u16) -> Apps {
    Apps {
        running,
        apps: vec![
            App {
                id: "steam:620980".into(),
                name: "Beat Saber".into(),
                source: AppSource::Steam,
                starting: false,
            },
            App {
                id: "wayvr".into(),
                name: "WayVR".into(),
                source: AppSource::Other,
                starting: false,
            },
        ],
        error: None,
    }
}

#[test]
fn the_client_gets_the_apps_starts_one_and_gets_them_again_on_resume() {
    let link = Link::new(41, |_| {});
    let session = link.session();
    session.server.send_apps(apps(0)).expect("sent");
    let received = wait_for(&session.receivers.events, "the apps", |event| match event {
        ClientEvent::Apps(apps) => Some(apps),
        _ => None,
    });
    assert_eq!(received, apps(0));

    session.client.start_app("wayvr").expect("sent");
    let id = wait_for(&session.events, "the start request", |event| match event {
        ServerEvent::StartAppRequested(id) => Some(id),
        _ => None,
    });
    assert_eq!(id, "wayvr");

    let mut starting = apps(0);
    starting.apps[1].starting = true;
    session.server.send_apps(starting.clone()).expect("sent");
    link.tcp.cut();
    wait_for(&session.receivers.events, "the resume", |event| {
        matches!(event, ClientEvent::Connected { resumed: true, .. }).then_some(())
    });
    let again = wait_for(&session.receivers.events, "the apps", |event| match event {
        ClientEvent::Apps(apps) => Some(apps),
        _ => None,
    });
    assert_eq!(again, starting);
}

#[test]
fn a_1_11_client_gets_no_apps_and_sends_no_start_request() {
    let link = Link::new(42, |_| {});
    let mut config = link.client_config();
    config.protocol_minor = 11;
    let session = common::start_session(&link.server, link.connect(config));
    session
        .server
        .send_apps(apps(0))
        .expect("an older client is no error");
    session
        .client
        .start_app("wayvr")
        .expect("an older server is no error");
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        session
            .receivers
            .events
            .try_iter()
            .all(|event| !matches!(event, ClientEvent::Apps(_)))
    );
    assert!(
        session
            .events
            .try_iter()
            .all(|event| !matches!(event, ServerEvent::StartAppRequested(_)))
    );
}
