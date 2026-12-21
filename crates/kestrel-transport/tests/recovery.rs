//! What a headset does when the PC stops, and when UDP is blocked.

mod common;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{
    Link, Session, bitstream, client_config, metadata, server_config, settings, wait_for,
};
use kestrel_netsim::Impairment;
use kestrel_proto::control::CloseReason;
use kestrel_transport::{
    Client, ClientEvent, CloseCause, Error, Eye, Incoming, Server, ServerEvent, ServerKeys,
};

const BLOCKED: Impairment = Impairment {
    loss: 1.0,
    burst: None,
    rate_limit: None,
    delay: Duration::ZERO,
    jitter: Duration::ZERO,
    stall: None,
};

fn restarted(address: std::net::SocketAddr, keys: &ServerKeys) -> Server {
    let mut config =
        kestrel_transport::ServerConfig::new(address, common::server_capabilities(), keys.clone());
    config.name = Some("test server".into());
    Server::bind(config).expect("the port is free again")
}

/// Waits for the headset to come back to `server`.
fn returned_to(server: Server) -> (Server, Incoming) {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let incoming = server.accept().expect("the server accepts");
        let _ = sender.send((server, incoming));
    });
    receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the headset returns")
}

#[test]
fn the_client_returns_after_the_server_stops_and_starts() {
    let keys = common::Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let address = server.local_addr();
    let keys = keys.paired_at(address);
    let mut config = client_config(address, &keys);
    config.connect_window = Duration::from_millis(500);
    let session = common::start_session(&server, Client::connect(config).expect("client starts"));
    let Session {
        client,
        receivers,
        server: running,
        events,
    } = session;
    drop((running, events, server));
    wait_for(&receivers.events, "the lost link", |event| match event {
        ClientEvent::LinkLost => Some(()),
        ClientEvent::Closed(cause) => panic!("gave up: {cause:?}"),
        _ => None,
    });

    // Longer than a new connection would try.
    std::thread::sleep(Duration::from_secs(1));
    let (_server, incoming) = returned_to(restarted(address, &keys.server));
    let (running, events) = incoming.accept(settings()).expect("session starts");
    let resumed = wait_for(&receivers.events, "the session", |event| match event {
        ClientEvent::Connected { resumed, .. } => Some(resumed),
        _ => None,
    });
    assert!(!resumed, "the new server does not know the old session");
    let session = Session {
        client,
        receivers,
        server: running,
        events,
    };
    session.round_trip(Eye::Left, &metadata(0, true), &bitstream(5000, 0));
}

#[test]
fn a_server_that_stays_stopped_is_the_cause_the_client_reports() {
    let keys = common::Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let keys = keys.paired_at(server.local_addr());
    let mut config = client_config(server.local_addr(), &keys);
    config.reconnect_window = Duration::from_secs(1);
    let session = common::start_session(&server, Client::connect(config).expect("client starts"));
    drop((session.server, session.events, server));
    let cause = closed(&session.receivers.events);
    assert!(
        matches!(&cause, CloseCause::Peer { reason, .. } if *reason == CloseReason::STOPPED),
        "{cause:?}"
    );
}

#[test]
fn an_unanswered_headset_tries_again_when_the_server_stops() {
    let keys = common::Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let address = server.local_addr();
    let keys = keys.paired_at(address);
    let (_client, receivers) =
        Client::connect(client_config(address, &keys)).expect("client starts");
    let incoming = server.accept().expect("headset arrives");
    drop((incoming, server));

    let (_server, incoming) = returned_to(restarted(address, &keys.server));
    let _session = incoming.accept(settings()).expect("session starts");
    wait_for(&receivers.events, "the session", |event| match event {
        ClientEvent::Connected { .. } => Some(()),
        ClientEvent::Closed(cause) => panic!("gave up: {cause:?}"),
        _ => None,
    });
}

#[test]
fn a_declined_headset_gets_the_reason_and_stays_away() {
    let link = Link::new(1, |_| {});
    let (_client, receivers) = link.connect(link.client_config());
    link.server
        .accept()
        .expect("headset arrives")
        .decline("no codec in common");
    assert_eq!(
        closed(&receivers.events),
        CloseCause::Peer {
            reason: CloseReason::NORMAL,
            detail: Some("no codec in common".into()),
        }
    );
}

/// The cause the client stopped with. It must not have connected.
fn closed(events: &mpsc::Receiver<ClientEvent>) -> CloseCause {
    wait_for(events, "the end", |event| match event {
        ClientEvent::Closed(cause) => Some(cause),
        ClientEvent::Connected { .. } => panic!("connected"),
        _ => None,
    })
}

fn blocked_udp_stops_a_new_connection(block: impl FnOnce(&Link)) {
    let link = Link::new(2, |_| {});
    block(&link);
    let started = Instant::now();
    let (_client, receivers) = link.connect(link.client_config());
    let refused = link
        .server
        .accept()
        .expect("headset arrives")
        .accept(settings());
    assert!(matches!(refused, Err(Error::UdpBlocked)), "{refused:?}");
    assert_eq!(
        closed(&receivers.events),
        CloseCause::UdpBlocked {
            port: link.udp.client_side().port()
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );

    // The next headset is not turned away as if this one still streamed.
    link.udp.set_upstream(Impairment::default());
    link.udp.set_downstream(Impairment::default());
    link.session()
        .round_trip(Eye::Left, &metadata(0, true), &bitstream(5000, 0));
}

#[test]
fn a_firewall_that_blocks_udp_to_the_pc_stops_the_connection() {
    blocked_udp_stops_a_new_connection(|link| link.udp.set_upstream(BLOCKED));
}

#[test]
fn a_firewall_that_blocks_udp_to_the_headset_stops_the_connection() {
    blocked_udp_stops_a_new_connection(|link| link.udp.set_downstream(BLOCKED));
}

#[test]
fn a_session_resumes_once_udp_is_back() {
    let link = Link::new(3, |_| {});
    let session = link.session();
    link.udp.set_blackhole(true);
    wait_for(&session.events, "link loss", |event| {
        matches!(event, ServerEvent::LinkLost).then_some(())
    });
    // Long enough for a reconnect over TCP to fail its UDP check.
    std::thread::sleep(Duration::from_secs(5));
    assert!(
        session.events.try_iter().count() == 0,
        "the server reported more than the lost link"
    );
    link.udp.set_blackhole(false);
    wait_for(&session.events, "the resume", |event| {
        matches!(event, ServerEvent::Resumed).then_some(())
    });
    wait_for(
        &session.receivers.events,
        "the resume",
        |event| match event {
            ClientEvent::Connected { resumed, .. } => {
                assert!(resumed);
                Some(())
            }
            ClientEvent::Closed(cause) => panic!("gave up: {cause:?}"),
            _ => None,
        },
    );
    session.round_trip(Eye::Left, &metadata(0, true), &bitstream(5000, 0));
}

#[test]
fn a_headset_out_of_reach_when_its_session_is_ended_gets_the_reason_later() {
    let link = Link::new(6, |_| {});
    let session = link.session();
    link.tcp.set_stalled(true);
    link.udp.set_blackhole(true);
    wait_for(&session.events, "link loss", |event| {
        matches!(event, ServerEvent::LinkLost).then_some(())
    });
    session.server.end("ended on the PC");
    link.tcp.set_stalled(false);
    link.udp.set_blackhole(false);
    link.tcp.cut();
    assert_eq!(
        closed(&session.receivers.events),
        CloseCause::Peer {
            reason: CloseReason::NORMAL,
            detail: Some("ended on the PC".into()),
        }
    );

    // The user connects again.
    drop(session);
    link.session()
        .round_trip(Eye::Left, &metadata(0, true), &bitstream(5000, 0));
}

#[test]
fn no_frame_is_sent_during_the_udp_check() {
    let link = Link::new(7, |_| {});
    let session = link.session();
    link.udp.set_upstream(BLOCKED);
    link.tcp.cut();
    wait_for(&session.events, "link loss", |event| {
        matches!(event, ServerEvent::LinkLost).then_some(())
    });
    // The client is back over TCP, and its clock sync answers are lost.
    std::thread::sleep(Duration::from_secs(1));
    session
        .server
        .send_frame(Eye::Left, &metadata(0, true), &bitstream(5000, 0))
        .expect("the frame is dropped");
    let received =
        common::frames(&session.receivers, Eye::Left).recv_timeout(Duration::from_millis(500));
    assert!(received.is_err(), "a frame arrived before the resume");

    link.udp.set_upstream(Impairment::default());
    wait_for(&session.events, "the resume", |event| {
        matches!(event, ServerEvent::Resumed).then_some(())
    });
    session.round_trip(Eye::Left, &metadata(1, true), &bitstream(5000, 1));
}

#[test]
fn settings_changed_during_the_udp_check_arrive_with_the_first_settings() {
    let link = Link::new(4, |_| {});
    let session = link.session();
    link.udp.set_blackhole(true);
    wait_for(&session.receivers.events, "link loss", |event| {
        matches!(event, ClientEvent::LinkLost).then_some(())
    });
    // The client is back over TCP and waits for the check.
    std::thread::sleep(Duration::from_millis(1000));
    session
        .server
        .send_settings(kestrel_proto::control::Settings {
            refresh_millihertz: Some(72_000),
            ..Default::default()
        })
        .expect("settings kept");
    link.udp.set_blackhole(false);
    let info = wait_for(
        &session.receivers.events,
        "the resume",
        |event| match event {
            ClientEvent::Connected { info, .. } => Some(info),
            ClientEvent::Closed(cause) => panic!("gave up: {cause:?}"),
            _ => None,
        },
    );
    assert_eq!(info.settings.refresh_millihertz, Some(72_000));
}

/// One side of protocol 1.10, which has no UDP check.
fn older_peer_streams_and_resumes(server_minor: u16, client_minor: u16) {
    let link = Link::new(5, |config| config.protocol_minor = server_minor);
    let mut config = link.client_config();
    config.protocol_minor = client_minor;
    let session = common::start_session(&link.server, link.connect(config));
    session.round_trip(Eye::Left, &metadata(0, true), &bitstream(5000, 0));
    link.tcp.cut();
    wait_for(&session.events, "the resume", |event| {
        matches!(event, ServerEvent::Resumed).then_some(())
    });
    wait_for(&session.receivers.events, "the resume", |event| {
        matches!(event, ClientEvent::Connected { resumed: true, .. }).then_some(())
    });
    session.round_trip(Eye::Left, &metadata(1, true), &bitstream(5000, 1));
}

#[test]
fn a_client_of_1_10_streams_and_resumes() {
    older_peer_streams_and_resumes(11, 10);
}

#[test]
fn a_server_of_1_10_streams_and_resumes() {
    older_peer_streams_and_resumes(10, 11);
}
