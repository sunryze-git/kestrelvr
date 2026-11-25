//! Settings the headset asks for (protocol.md section 4.9), between peers of
//! this version and of version 1.3.

mod common;

use std::thread;
use std::time::{Duration, Instant};

use common::{Link, Session, bitstream, metadata, settings, wait_for};
use kestrel_netsim::Impairment;
use kestrel_proto::control::{BitrateMode, Settings, Thousandths};
use kestrel_proto::datagram::{ShardHeader, TAG_LEN};
use kestrel_transport::{ClientEvent, Eye, ServerEvent};

/// Bytes of a datagram that carries a 1200-byte shard.
const SHARD_DATAGRAM: u64 = 1200 + ShardHeader::LEN as u64 + TAG_LEN as u64;

/// What sending one frame of `len` bytes cost: how long `send_frame` took
/// and how many shards reached the client's side of the relay.
fn send_one(link: &Link, session: &Session, index: u8, len: usize) -> (Duration, u64) {
    let before = link.udp.downstream_stats().forwarded_bytes;
    let started = Instant::now();
    session
        .server
        .send_frame(Eye::Left, &metadata(0, true), &bitstream(len, index))
        .expect("frame sent");
    let took = started.elapsed();
    session
        .receivers
        .left
        .recv_timeout(common::TIMEOUT)
        .expect("frame arrives");
    // Parity shards follow the data shards the frame was rebuilt from.
    thread::sleep(Duration::from_millis(50));
    let bytes = link.udp.downstream_stats().forwarded_bytes - before;
    // Clock sync queries are far smaller than a shard.
    (took, bytes / SHARD_DATAGRAM)
}

/// Answers the client's next request and returns the answer it received.
fn answer(session: &Session) -> Settings {
    let request = wait_for(&session.events, "the request", |event| match event {
        ServerEvent::SettingsRequested(request) => Some(request),
        _ => None,
    });
    let answer = session
        .server
        .answer_settings_request(request)
        .expect("answered");
    let received = wait_for(
        &session.receivers.events,
        "the answer",
        |event| match event {
            ClientEvent::Settings(settings) => Some(settings),
            _ => None,
        },
    );
    assert_eq!(
        received,
        answer.for_minor(session.server.hello().version.minor)
    );
    received
}

#[test]
fn bitrate_pacing_and_parity_change_mid_stream() {
    let link = Link::new(31, |_| {});
    let session = link.session();
    // 20 Mbit/s at 90 Hz: 27,778 bytes a frame, 24 data shards.
    let frame_len = 27_778;
    // The first frame also pays for setting up the FEC encoder.
    send_one(&link, &session, 0, frame_len);
    let (before_took, before_shards) = send_one(&link, &session, 1, frame_len);
    assert_eq!(session.server.video_bitrate(), 100_000_000);
    assert_eq!(before_shards, 24 + 3, "10% parity");

    let request = Settings {
        bitrate_bps: Some(20_000_000),
        min_bitrate_bps: Some(5_000_000),
        pacing: Some(Thousandths::ONE),
        min_parity: Some(Thousandths(300)),
        max_parity: Some(Thousandths(300)),
        ..Settings::default()
    };
    session.client.request_settings(request).expect("sent");
    let answer = answer(&session);
    assert_eq!(answer, session.server.settings());
    assert_eq!(answer, settings().merged(request));
    assert_eq!(session.server.video_bitrate(), 20_000_000);
    assert!((session.server.parity_ratio() - 0.3).abs() < 0.05);

    let (after_took, after_shards) = send_one(&link, &session, 2, frame_len);
    assert_eq!(after_shards, 24 + 8, "30% parity");
    // A frame of the bitrate's per-frame size spreads over the whole
    // 11.1 ms interval. Pacing sleeps, so a loaded machine can only make
    // the frame slower.
    assert!(after_took >= Duration::from_millis(10), "{after_took:?}");
    assert!(before_took < after_took, "{before_took:?} {after_took:?}");
}

/// Streams small frames for `duration`, which the client reports back.
fn stream_for(session: &Session, duration: Duration) {
    let until = Instant::now() + duration;
    let mut index = 0u8;
    while Instant::now() < until {
        session
            .server
            .send_frame(Eye::Left, &metadata(0, index == 0), &bitstream(2000, index))
            .expect("frame sent");
        index = index.wrapping_add(1);
        thread::sleep(Duration::from_millis(11));
    }
}

#[test]
fn the_congestion_controller_follows_the_requested_least_bitrate() {
    let link = Link::new(32, |_| {});
    let session = link.session();
    session
        .client
        .request_settings(Settings {
            bitrate_mode: Some(BitrateMode::Adaptive),
            min_bitrate_bps: Some(60_000_000),
            ..Settings::default()
        })
        .expect("sent");
    answer(&session);
    // Loss above 10% makes the controller cut the rate.
    link.udp.set_downstream(Impairment {
        loss: 0.2,
        ..Impairment::default()
    });
    // Each cut takes the rate to 85% of the last; the least stops them.
    let mut held = session.server.video_bitrate();
    for _ in 0..10 {
        stream_for(&session, Duration::from_millis(500));
        held = session.server.video_bitrate();
        assert!(held >= 60_000_000, "{held}");
        if held == 60_000_000 {
            break;
        }
    }
    assert_eq!(held, 60_000_000);
    let state = session.server.congestion().expect("feedback arrived");
    assert!(state.causes.loss > 0, "{state:?}");

    session
        .client
        .request_settings(Settings {
            min_bitrate_bps: Some(5_000_000),
            ..Settings::default()
        })
        .expect("sent");
    answer(&session);
    stream_for(&session, Duration::from_millis(1500));
    let lowered = session.server.video_bitrate();
    assert!(lowered < 60_000_000, "{lowered}");
}

#[test]
fn a_new_session_asks_for_the_clients_choices() {
    let link = Link::new(33, |_| {});
    let mut config = link.client_config();
    config.settings_request = Settings {
        pacing: Some(Thousandths(500)),
        ..Settings::default()
    };
    let session = common::start_session(&link.server, link.connect(config));
    let answer = answer(&session);
    assert_eq!(answer.pacing, Some(Thousandths(500)));
}

#[test]
fn a_1_3_client_gets_and_sends_only_1_3_settings() {
    let link = Link::new(34, |_| {});
    let mut config = link.client_config();
    config.protocol_minor = 3;
    let session = common::start_session(&link.server, link.connect(config));
    assert_eq!(session.server.hello().version.minor, 3);
    // The server still uses its own least bitrate, pacing and parity.
    assert_eq!(
        session.server.settings().pacing,
        Some(Thousandths::from_ratio(0.25))
    );
    session
        .client
        .request_settings(Settings {
            bitrate_bps: Some(30_000_000),
            pacing: Some(Thousandths(0)),
            ..Settings::default()
        })
        .expect("sent");
    let answer = answer(&session);
    assert_eq!(
        answer,
        settings().merged(Settings {
            bitrate_bps: Some(30_000_000),
            ..Settings::default()
        })
    );
    assert_eq!(answer.pacing, None, "the 1.3 client is not sent pacing");
    assert_eq!(
        session.server.settings().pacing,
        Some(Thousandths::from_ratio(0.25))
    );
}

#[test]
fn a_1_3_server_gets_and_sends_only_1_3_settings() {
    let link = Link::new(35, |config| config.protocol_minor = 3);
    let (client, receivers) = link.connect(link.client_config());
    let (server, events) = link
        .server
        .accept()
        .expect("client arrives")
        .accept(settings())
        .expect("session starts");
    let info = wait_for(&receivers.events, "the session", |event| match event {
        ClientEvent::Connected { info, .. } => Some(info),
        _ => None,
    });
    assert_eq!(info.server_version.minor, 3);
    assert_eq!(info.settings, settings());
    client
        .request_settings(Settings {
            bitrate_bps: Some(30_000_000),
            max_parity: Some(Thousandths(200)),
            ..Settings::default()
        })
        .expect("sent");
    let request = wait_for(&events, "the request", |event| match event {
        ServerEvent::SettingsRequested(request) => Some(request),
        _ => None,
    });
    assert_eq!(
        request,
        Settings {
            bitrate_bps: Some(30_000_000),
            ..Settings::default()
        }
    );
    drop(server);
}

#[test]
fn a_session_bitrate_below_the_configured_least_lowers_the_least() {
    let link = Link::new(36, |_| {});
    let (_client, _receivers) = link.connect(link.client_config());
    let (server, _events) = link
        .server
        .accept()
        .expect("client arrives")
        .accept(Settings {
            bitrate_bps: Some(5_000_000),
            ..settings()
        })
        .expect("session starts");
    assert_eq!(server.settings().min_bitrate_bps, Some(5_000_000));
}
