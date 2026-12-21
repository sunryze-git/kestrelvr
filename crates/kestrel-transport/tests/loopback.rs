//! Server and client over 127.0.0.1, through relays that add loss, delay and
//! link failures.

mod common;

use std::num::NonZeroI64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::{Link, bitstream, metadata, settings, wait_for, wait_for_frame};
use kestrel_netsim::{Impairment, Profile, Stall};
use kestrel_proto::control::{
    AudioSet, Capabilities, CloseReason, Codec, CodecSet, FecSet, TrackingSet,
};
use kestrel_proto::control::{Settings, Thousandths};
use kestrel_proto::feedback::{
    AudioCapture, AudioPlayback, DisplayTiming, FeedbackRecord, FrameTimes,
};
use kestrel_proto::input::{Buttons, ControllerInput, Haptics, HeadPose, InputRecord};
use kestrel_proto::{Fov, Hand, Pose, PoseFlags, Velocity};
use kestrel_transport::{
    AudioPacket, ClientEvent, CloseCause, Error, Eye, ReassemblyStats, ServerEvent, XrClock,
    monotonic_ns,
};

#[test]
fn handshake_negotiates_capabilities_and_delivers_settings() {
    let link = Link::new(1, |_| {});
    let (_client, receivers) = link.connect(link.client_config());
    let incoming = link.server.accept().expect("client arrives");
    let both = Capabilities {
        codecs: CodecSet::H265,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking: TrackingSet::CONTROLLER_POSE | TrackingSet::CONTROLLER_INPUT,
        audio: AudioSet::OUTPUT,
    };
    assert_eq!(incoming.capabilities(), both);
    assert_eq!(
        incoming.hello().device_name.as_deref(),
        Some("test headset")
    );
    assert_eq!(
        incoming.hello().refresh_rates_millihertz,
        [72_000, 90_000, 120_000]
    );
    let (session, _events) = incoming.accept(settings()).expect("session starts");
    assert_eq!(session.capabilities(), both);

    let (info, resumed) = wait_for(&receivers.events, "the session", |event| match event {
        ClientEvent::Connected { info, resumed } => Some((info, resumed)),
        _ => None,
    });
    assert!(!resumed);
    assert_eq!(info.capabilities, both);
    assert_eq!(
        info.settings,
        Settings {
            min_bitrate_bps: Some(10_000_000),
            pacing: Some(Thousandths(250)),
            min_parity: Some(Thousandths(100)),
            max_parity: Some(Thousandths(100)),
            ..settings()
        }
    );
    assert_eq!(session.settings(), info.settings);
    assert_eq!(info.server_name.as_deref(), Some("test server"));

    let change = kestrel_proto::control::Settings {
        bitrate_bps: Some(50_000_000),
        ..Default::default()
    };
    session.send_settings(change).expect("settings sent");
    let received = wait_for(&receivers.events, "new settings", |event| match event {
        ClientEvent::Settings(settings) => Some(settings),
        _ => None,
    });
    assert_eq!(received, change);
}

#[test]
fn accept_timeout_returns_none_until_a_headset_arrives() {
    let link = Link::new(15, |_| {});
    let waited = Instant::now();
    assert!(
        link.server
            .accept_timeout(Duration::from_millis(100))
            .expect("server runs")
            .is_none()
    );
    assert!(waited.elapsed() >= Duration::from_millis(100));
    let (_client, _receivers) = link.connect(link.client_config());
    let incoming = link
        .server
        .accept_timeout(common::TIMEOUT)
        .expect("server runs")
        .expect("client arrives");
    assert_eq!(
        incoming.hello().device_name.as_deref(),
        Some("test headset")
    );
}

#[test]
fn a_server_accepts_on_a_listener_it_was_given() {
    let listener = std::net::TcpListener::bind(common::loopback()).expect("listener binds");
    let addr = listener.local_addr().expect("listener has an address");
    let keys = common::Keys::unpaired();
    let server = kestrel_transport::Server::from_listener(listener, common::server_config(&keys))
        .expect("server starts");
    assert_eq!(server.local_addr(), addr);
    assert_eq!(server.udp_addr().ip(), addr.ip());
    let keys = keys.paired_at(addr);
    let client = kestrel_transport::Client::connect(common::client_config(addr, &keys))
        .expect("client starts");
    common::start_session(&server, client);
}

#[test]
fn settings_with_a_codec_the_client_lacks_are_refused() {
    let link = Link::new(2, |_| {});
    let (_client, receivers) = link.connect(link.client_config());
    let incoming = link.server.accept().expect("client arrives");
    let mut h264 = settings();
    h264.codec = Some(Codec::H264);
    assert!(matches!(incoming.accept(h264), Err(Error::Settings(_))));
    let cause = wait_for(&receivers.events, "the refusal", |event| match event {
        ClientEvent::Closed(cause) => Some(cause),
        _ => None,
    });
    assert!(matches!(
        cause,
        CloseCause::Peer {
            reason: CloseReason::NORMAL,
            ..
        }
    ));
}

#[test]
fn frames_from_1_kb_to_500_kb_arrive_intact() {
    // Without the relay: its extra hop can overflow a default 208 KiB
    // socket buffer during a 500 KB burst, which is not transport loss.
    let (_server, session, _keys) = common::direct_session();
    for eye in Eye::BOTH {
        let keyframe = metadata(1, true);
        let frame = session.round_trip(eye, &keyframe, &bitstream(1000, 0));
        assert_eq!(frame.metadata, keyframe);
        for (n, len) in [1_000, 10_000, 100_000, 250_000, 500_000]
            .into_iter()
            .enumerate()
        {
            let seed = u8::try_from(n + 1).expect("few frames");
            let sent_metadata = metadata(i64::from(seed) * 11_111_111, false);
            let sent = bitstream(len, seed);
            let frame = session.round_trip(eye, &sent_metadata, &sent);
            assert_eq!(frame.eye, eye);
            assert_eq!(frame.metadata, sent_metadata);
            assert!(
                frame.bitstream() == sent.as_slice(),
                "{len} byte frame differs"
            );
            assert!(frame.first_shard_received <= frame.reassembled);
        }
    }
}

/// Sends `count` frames of `len` bytes to the left eye, answering IDR
/// requests with keyframes. Returns how many frames arrived and how many
/// IDR requests came back.
fn stream_frames(session: &common::Session, count: u32, len: usize) -> (u32, u32) {
    let (mut delivered, mut idr_requests) = (0, 0);
    let mut keyframe = true;
    for n in 0..count {
        let seed = u8::try_from(n % 256).expect("below 256");
        let sent = bitstream(len, seed);
        session
            .server
            .send_frame(Eye::Left, &metadata(i64::from(n), keyframe), &sent)
            .expect("frame sent");
        keyframe = false;
        if let Some(frame) = wait_for_frame(&session.receivers.left, Duration::from_millis(80)) {
            assert!(frame.bitstream() == sent.as_slice());
            delivered += 1;
        }
        for event in session.events.try_iter() {
            if let ServerEvent::RecoveryRequested { eye, .. } = event {
                assert_eq!(eye, Eye::Left);
                idr_requests += 1;
                keyframe = true;
            }
        }
    }
    (delivered, idr_requests)
}

#[test]
fn parity_recovers_most_frames_at_5_percent_loss() {
    let link = Link::new(4, |_| {});
    let session = link.session();
    link.udp.set_downstream(Impairment {
        loss: 0.05,
        ..Impairment::default()
    });
    // 100 KB is 84 data and 9 parity shards. Without parity almost every
    // frame would lose a shard.
    let (delivered, idr_requests) = stream_frames(&session, 200, 100_000);
    let stats = link.udp.downstream_stats();
    let dropped_permille = stats.dropped * 1000 / (stats.dropped + stats.forwarded);
    eprintln!(
        "{delivered}/200 frames delivered, {idr_requests} IDR requests, {dropped_permille}\u{2030} of datagrams dropped"
    );
    assert!(dropped_permille >= 40, "{dropped_permille}\u{2030} dropped");
    assert!(delivered >= 185, "{delivered} of 200 frames delivered");
    assert!(idr_requests <= 10, "{idr_requests} IDR requests");
    let [left, right] = session.client.reassembly_stats();
    assert!(left.recovered >= 150, "{left:?}");
    assert!(left.lost <= 15, "{left:?}");
    assert_eq!(right, ReassemblyStats::default());
}

#[test]
fn without_parity_the_same_loss_breaks_most_frames() {
    let link = Link::new(4, |config| {
        config.min_parity_ratio = 0.0;
        config.max_parity_ratio = 0.0;
    });
    let session = link.session();
    link.udp.set_downstream(Impairment {
        loss: 0.05,
        ..Impairment::default()
    });
    let (delivered, idr_requests) = stream_frames(&session, 40, 100_000);
    eprintln!("{delivered}/40 frames delivered, {idr_requests} IDR requests");
    assert!(delivered <= 10, "{delivered} of 40 frames delivered");
    assert!(idr_requests >= 10, "{idr_requests} IDR requests");
    let [left, _] = session.client.reassembly_stats();
    assert_eq!(left.recovered, 0, "{left:?}");
    assert!(left.lost >= 30, "{left:?}");
}

#[test]
fn parity_follows_the_loss_the_client_reports() {
    let link = Link::new(4, |config| {
        config.min_parity_ratio = 0.05;
        config.max_parity_ratio = 0.5;
    });
    let session = link.session();
    assert!((session.server.parity_ratio() - 0.05).abs() < 0.01);
    link.udp.set_downstream(Impairment {
        loss: 0.05,
        ..Impairment::default()
    });
    let (delivered, _) = stream_frames(&session, 200, 100_000);
    let ratio = session.server.parity_ratio();
    eprintln!("{delivered}/200 frames delivered, parity ratio {ratio}");
    assert!(ratio > 0.12, "parity ratio {ratio} at 5% loss");
    assert!(delivered >= 190, "{delivered} of 200 frames delivered");
}

#[test]
fn unrecoverable_frame_requests_an_idr() {
    let link = Link::new(5, |_| {});
    let session = link.session();
    session.round_trip(Eye::Right, &metadata(0, true), &bitstream(50_000, 0));

    link.udp.set_downstream(Impairment {
        loss: 0.5,
        ..Impairment::default()
    });
    let lost = session
        .server
        .send_frame(Eye::Right, &metadata(1, false), &bitstream(100_000, 1))
        .expect("frame sent");
    std::thread::sleep(Duration::from_millis(20));
    link.udp.set_downstream(Impairment::default());

    // Feedback travels by datagram and may overtake the IDR request.
    let (mut requested, mut times) = (None, None);
    wait_for(&session.events, "an IDR request and feedback", |event| {
        match event {
            ServerEvent::RecoveryRequested {
                eye, frame_index, ..
            } => requested = Some((eye, frame_index)),
            ServerEvent::Feedback(FeedbackRecord::FrameTimes(frame_times))
                if frame_times.frame_index == lost =>
            {
                times = Some(frame_times);
            }
            _ => {}
        }
        (requested.is_some() && times.is_some()).then_some(())
    });
    assert_eq!(requested, Some((Eye::Right, Some(lost))));
    assert!(session.receivers.right.try_recv().is_err());
    // The client reported the frame as received but never reassembled.
    let times = times.expect("feedback arrived");
    assert!(times.first_shard_received.is_some());
    assert_eq!(times.reassembled, None);

    let frame = session.round_trip(Eye::Right, &metadata(2, true), &bitstream(50_000, 2));
    assert_eq!(frame.frame_index, lost + 1);
}

#[test]
fn frames_a_stalled_link_releases_at_once_all_reach_a_slow_decoder() {
    const FRAMES: u32 = 20;
    let link = Link::new(17, |_| {});
    let session = link.session();
    let first = session.round_trip(Eye::Left, &metadata(0, true), &bitstream(10_000, 0));
    // The frames sent during the stall, 14 at 90 Hz, arrive together.
    link.udp.set_downstream(Impairment {
        stall: Some(Stall {
            period: Duration::from_secs(60),
            length: Duration::from_millis(150),
        }),
        ..Impairment::default()
    });
    let server = &session.server;
    let received = std::thread::scope(|scope| {
        scope.spawn(|| {
            for n in 1..=FRAMES {
                let seed = u8::try_from(n).expect("few frames");
                server
                    .send_frame(
                        Eye::Left,
                        &metadata(i64::from(n), false),
                        &bitstream(10_000, seed),
                    )
                    .expect("frame sent");
                std::thread::sleep(Duration::from_micros(11_111));
            }
        });
        let mut indexes = Vec::new();
        while let Some(frame) = wait_for_frame(&session.receivers.left, Duration::from_millis(500))
        {
            indexes.push(frame.frame_index);
            // A hardware decoder takes about this long per frame.
            std::thread::sleep(Duration::from_millis(2));
        }
        indexes
    });
    let expected: Vec<u32> = (1..=FRAMES).map(|n| first.frame_index + n).collect();
    assert_eq!(received, expected);
    let idr_requests = session
        .events
        .try_iter()
        .filter(|event| matches!(event, ServerEvent::RecoveryRequested { .. }))
        .count();
    assert_eq!(idr_requests, 0);
}

#[test]
fn silent_link_is_reported_lost() {
    let link = Link::new(6, |_| {});
    let session = link.session();
    let silenced = Instant::now();
    link.tcp.set_stalled(true);
    link.udp.set_blackhole(true);
    wait_for(&session.events, "link loss on the server", |event| {
        matches!(event, ServerEvent::LinkLost).then_some(())
    });
    let server_after = silenced.elapsed();
    wait_for(
        &session.receivers.events,
        "link loss on the client",
        |event| matches!(event, ClientEvent::LinkLost).then_some(()),
    );
    let client_after = silenced.elapsed();
    for elapsed in [server_after, client_after] {
        assert!(
            (Duration::from_millis(1400)..Duration::from_millis(3000)).contains(&elapsed),
            "link loss reported after {elapsed:?}"
        );
    }
    // Frames are dropped while the link is down.
    session
        .server
        .send_frame(Eye::Left, &metadata(0, true), &bitstream(1000, 0))
        .expect("dropped without error");
}

#[test]
fn client_resumes_within_the_grace_period() {
    let link = Link::new(7, |_| {});
    let session = link.session();
    let first = session.round_trip(Eye::Left, &metadata(0, true), &bitstream(20_000, 0));

    link.tcp.set_stalled(true);
    link.udp.set_blackhole(true);
    wait_for(&session.events, "link loss", |event| {
        matches!(event, ServerEvent::LinkLost).then_some(())
    });
    link.tcp.set_stalled(false);
    link.udp.set_blackhole(false);

    wait_for(&session.events, "the resume", |event| {
        matches!(event, ServerEvent::Resumed).then_some(())
    });
    let resumed = wait_for(
        &session.receivers.events,
        "the resume",
        |event| match event {
            ClientEvent::Connected { resumed, .. } => Some(resumed),
            _ => None,
        },
    );
    assert!(resumed);

    // Frame indexes continue and the client waits for a keyframe.
    session
        .server
        .send_frame(Eye::Left, &metadata(1, false), &bitstream(20_000, 1))
        .expect("frame sent");
    let frame = session.round_trip(Eye::Left, &metadata(2, true), &bitstream(20_000, 2));
    assert_eq!(frame.frame_index, first.frame_index + 2);
}

#[test]
fn cut_connection_resumes_at_once() {
    let link = Link::new(8, |_| {});
    let session = link.session();
    let cut = Instant::now();
    link.tcp.cut();
    wait_for(&session.events, "the resume", |event| {
        matches!(event, ServerEvent::Resumed).then_some(())
    });
    assert!(
        cut.elapsed() < Duration::from_secs(1),
        "took {:?}",
        cut.elapsed()
    );
    session.round_trip(Eye::Right, &metadata(0, true), &bitstream(5000, 0));
}

#[test]
fn session_ends_when_the_grace_period_runs_out() {
    let link = Link::new(9, |config| config.grace_period = Duration::from_secs(1));
    let session = link.session();
    link.tcp.set_stalled(true);
    link.udp.set_blackhole(true);
    let cause = wait_for(
        &session.events,
        "the end of the session",
        |event| match event {
            ServerEvent::Closed(cause) => Some(cause),
            _ => None,
        },
    );
    assert_eq!(cause, CloseCause::LinkLost);
    assert!(matches!(
        session
            .server
            .send_frame(Eye::Left, &metadata(0, true), &[0; 10]),
        Err(Error::SessionClosed)
    ));

    // The client's token no longer names a session, so it gets a new one.
    link.tcp.set_stalled(false);
    link.udp.set_blackhole(false);
    let incoming = link.server.accept().expect("client comes back");
    let (_session, _events) = incoming.accept(settings()).expect("new session");
    let resumed = wait_for(
        &session.receivers.events,
        "the new session",
        |event| match event {
            ClientEvent::Connected { resumed, .. } => Some(resumed),
            _ => None,
        },
    );
    assert!(!resumed);
}

#[test]
fn hello_names_the_display_rate_the_render_loop_reported_last() {
    let link = Link::new(15, |config| config.grace_period = Duration::from_secs(1));
    let mut config = link.client_config();
    config.display_refresh_millihertz = Some(90_000);
    let (client, receivers) = link.connect(config);
    let incoming = link.server.accept().expect("client arrives");
    assert_eq!(incoming.hello().display_refresh_millihertz, Some(90_000));
    let (_session, events) = incoming.accept(settings()).expect("session starts");
    wait_for(&receivers.events, "the session", |event| {
        matches!(event, ClientEvent::Connected { .. }).then_some(())
    });
    client
        .send_display_timing(DisplayTiming {
            predicted_display_time: 0,
            predicted_display_period_ns: 8_333_333,
            latch_time: 0,
        })
        .expect("display timing sent");

    link.tcp.set_stalled(true);
    link.udp.set_blackhole(true);
    wait_for(&events, "the end of the session", |event| {
        matches!(event, ServerEvent::Closed(_)).then_some(())
    });
    link.tcp.set_stalled(false);
    link.udp.set_blackhole(false);
    let incoming = link.server.accept().expect("client comes back");
    assert_eq!(incoming.hello().display_refresh_millihertz, Some(120_000));
}

#[test]
fn hello_carries_the_eye_views_between_peers_of_version_1_9() {
    let eye_fovs = [
        Fov {
            angle_left: -0.9,
            angle_right: 0.8,
            angle_up: 0.85,
            angle_down: -0.95,
        },
        Fov {
            angle_left: -0.8,
            angle_right: 0.9,
            angle_up: 0.85,
            angle_down: -0.95,
        },
    ];
    let views = |server_minor: u16, client_minor: u16| {
        let link = Link::new(37, |config| config.protocol_minor = server_minor);
        let mut config = link.client_config();
        config.eye_fovs = Some(eye_fovs);
        config.ipd_micrometers = Some(64_000);
        config.protocol_minor = client_minor;
        let _client = link.connect(config);
        let incoming = link.server.accept().expect("client arrives");
        (incoming.hello().eye_fovs, incoming.hello().ipd_micrometers)
    };
    assert_eq!(views(9, 9), (Some(eye_fovs), Some(64_000)));
    assert_eq!(views(8, 9), (None, None));
    assert_eq!(views(9, 8), (None, None));
}

#[test]
fn new_headset_replaces_a_session_waiting_for_its_client() {
    let link = Link::new(14, |_| {});
    let session = link.session();
    link.tcp.set_stalled(true);
    link.udp.set_blackhole(true);
    wait_for(&session.events, "link loss", |event| {
        matches!(event, ServerEvent::LinkLost).then_some(())
    });
    // A second headset reaches the server directly, without a token.
    let mut config = link.client_config();
    config.server = link.server.local_addr();
    let (other, _receivers) = kestrel_transport::Client::connect(config).expect("client starts");
    link.udp.set_client(other.local_udp_addr());
    link.udp.set_blackhole(false);
    let incoming = link.server.accept().expect("second headset arrives");
    let cause = wait_for(
        &session.events,
        "the end of the first session",
        |event| match event {
            ServerEvent::Closed(cause) => Some(cause),
            _ => None,
        },
    );
    assert_eq!(cause, CloseCause::Replaced);
    incoming.accept(settings()).expect("second session starts");
}

#[test]
fn a_new_session_replaces_the_clients_own_with_other_codecs() {
    let link = Link::new(15, |_| {});
    let session = link.session();
    session
        .client
        .start_new_session(
            CodecSet::H264 | CodecSet::H265,
            Settings {
                codec: Some(Codec::H265),
                ..Settings::default()
            },
        )
        .expect("client runs");
    wait_for(&session.receivers.events, "the lost link", |event| {
        matches!(event, ClientEvent::LinkLost).then_some(())
    });
    let incoming = link.server.accept().expect("client comes back");
    assert_eq!(
        incoming.hello().capabilities.codecs,
        CodecSet::H264 | CodecSet::H265
    );
    assert_eq!(incoming.hello().codec, Some(Codec::H265));
    let cause = wait_for(
        &session.events,
        "the end of the first session",
        |event| match event {
            ServerEvent::Closed(cause) => Some(cause),
            _ => None,
        },
    );
    assert_eq!(cause, CloseCause::Replaced);
    incoming.accept(settings()).expect("second session starts");
    let resumed = wait_for(
        &session.receivers.events,
        "the new session",
        |event| match event {
            ClientEvent::Connected { resumed, .. } => Some(resumed),
            _ => None,
        },
    );
    assert!(!resumed);
}

#[test]
fn second_headset_is_turned_away_while_one_streams() {
    let link = Link::new(10, |_| {});
    let _session = link.session();
    let mut config = link.client_config();
    config.connect_window = Duration::from_millis(500);
    let (_other, receivers) = kestrel_transport::Client::connect(config).expect("client starts");
    let cause = wait_for(&receivers.events, "the refusal", |event| match event {
        ClientEvent::Closed(cause) => Some(cause),
        _ => None,
    });
    assert!(matches!(
        cause,
        CloseCause::Peer {
            reason: CloseReason::BUSY,
            ..
        }
    ));
}

#[test]
fn closing_either_side_ends_the_session() {
    let link = Link::new(11, |_| {});
    let session = link.session();
    session.client.close();
    let cause = wait_for(
        &session.events,
        "the end of the session",
        |event| match event {
            ServerEvent::Closed(cause) => Some(cause),
            _ => None,
        },
    );
    assert!(matches!(
        cause,
        CloseCause::Peer {
            reason: CloseReason::NORMAL,
            ..
        }
    ));

    let session = link.session();
    session.server.close();
    let cause = wait_for(
        &session.receivers.events,
        "the end of the session",
        |event| match event {
            ClientEvent::Closed(cause) => Some(cause),
            _ => None,
        },
    );
    assert!(matches!(
        cause,
        CloseCause::Peer {
            reason: CloseReason::NORMAL,
            ..
        }
    ));
    assert!(matches!(
        session.client.send_input(&[]),
        Err(Error::SessionClosed)
    ));
}

#[test]
fn dropping_the_client_waits_for_a_clock_read_to_finish() {
    let link = Link::new(12, |_| {});
    let reading = Arc::new(AtomicBool::new(false));
    let (entered, clock_entered) = mpsc::sync_channel(1);
    let mut config = link.client_config();
    config.clock = XrClock::new({
        let reading = Arc::clone(&reading);
        move || {
            reading.store(true, Ordering::SeqCst);
            let _ = entered.try_send(());
            // Stands in for a runtime call that is still running when the
            // client is dropped.
            thread::sleep(Duration::from_millis(100));
            reading.store(false, Ordering::SeqCst);
            monotonic_ns().cast_signed()
        }
    });
    let session = common::start_session(&link.server, link.connect(config));
    while clock_entered.try_recv().is_ok() {}
    session
        .server
        .send_frame(Eye::Left, &metadata(0, true), &bitstream(1000, 0))
        .expect("frame sent");
    clock_entered
        .recv_timeout(Duration::from_secs(5))
        .expect("the client reads the clock for the frame");
    drop(session.client);
    assert!(!reading.load(Ordering::SeqCst));
}

#[test]
fn input_feedback_and_haptics_cross_the_link() {
    let link = Link::new(12, |_| {});
    let session = link.session();
    let pose = Pose {
        orientation: [0.0, 0.6, 0.0, 0.8],
        position: [0.0, 1.7, 0.0],
    };
    let records = [
        InputRecord::HeadPose(HeadPose {
            time: 1_000,
            flags: PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID,
            pose,
            velocity: Velocity::default(),
        }),
        InputRecord::ControllerInput(ControllerInput {
            time: 1_001,
            hand: Hand::Right,
            buttons: Buttons::PRIMARY_CLICK | Buttons::TRIGGER_TOUCH,
            trigger: 0.75,
            squeeze: 0.0,
            thumbstick: [0.5, -0.5],
        }),
    ];
    session.client.send_input(&records).expect("input sent");
    for expected in records {
        let received = wait_for(&session.events, "input", |event| match event {
            ServerEvent::Input(record) => Some(record),
            _ => None,
        });
        assert_eq!(received, expected);
    }

    let frame = session.round_trip(Eye::Left, &metadata(0, true), &bitstream(3000, 0));
    let automatic = wait_for(&session.events, "receive feedback", |event| match event {
        ServerEvent::Feedback(FeedbackRecord::FrameTimes(times)) => Some(times),
        _ => None,
    });
    assert_eq!(automatic, frame.frame_times());
    let decoded = FrameTimes {
        decode_start: NonZeroI64::new(frame.reassembled + 100),
        decode_end: NonZeroI64::new(frame.reassembled + 2_000_000),
        ..frame.frame_times()
    };
    session
        .client
        .send_frame_times(decoded)
        .expect("feedback sent");
    let received = wait_for(&session.events, "decode feedback", |event| match event {
        ServerEvent::Feedback(FeedbackRecord::FrameTimes(times)) if times.decode_end.is_some() => {
            Some(times)
        }
        _ => None,
    });
    assert_eq!(received, decoded);

    let timing = DisplayTiming {
        predicted_display_time: frame.reassembled + 11_000_000,
        predicted_display_period_ns: 11_111_111,
        latch_time: frame.reassembled + 9_000_000,
    };
    session
        .client
        .send_display_timing(timing)
        .expect("display timing sent");
    let received = wait_for(&session.events, "display timing", |event| match event {
        ServerEvent::Feedback(FeedbackRecord::DisplayTiming(timing)) => Some(timing),
        _ => None,
    });
    assert_eq!(received, timing);

    let haptics = Haptics {
        hand: Hand::Left,
        duration_ns: 20_000_000,
        frequency_hz: 160.0,
        amplitude: 0.5,
    };
    session
        .server
        .send_haptics(&[haptics])
        .expect("haptics sent");
    let received = wait_for(&session.receivers.events, "haptics", |event| match event {
        ClientEvent::Haptics(haptics) => Some(haptics),
        _ => None,
    });
    assert_eq!(received, haptics);

    session
        .client
        .request_keyframe(Eye::Right, None)
        .expect("request sent");
    let requested = wait_for(&session.events, "an IDR request", |event| match event {
        ServerEvent::RecoveryRequested {
            eye, frame_index, ..
        } => Some((eye, frame_index)),
        _ => None,
    });
    assert_eq!(requested, (Eye::Right, None));
}

#[test]
fn audio_and_playback_reports_cross_the_link() {
    let link = Link::new(16, |_| {});
    let session = link.session();
    for sequence in 0..20 {
        let seed = u8::try_from(sequence).expect("few packets");
        let sent = AudioPacket {
            sequence: (u32::MAX - 10).wrapping_add(sequence),
            timestamp: sequence.wrapping_mul(480),
            opus: bitstream(100 + usize::from(seed), seed),
        };
        session
            .server
            .send_audio(sent.sequence, sent.timestamp, &sent.opus)
            .expect("audio sent");
        let received = session
            .receivers
            .audio
            .recv_timeout(common::TIMEOUT)
            .expect("audio arrives");
        assert_eq!(received, sent);
    }

    let playback = AudioPlayback {
        timestamp: 960,
        played: 1_234_567,
    };
    session
        .client
        .send_audio_playback(playback)
        .expect("playback report sent");
    let received = wait_for(
        &session.events,
        "the playback report",
        |event| match event {
            ServerEvent::Feedback(FeedbackRecord::AudioPlayback(playback)) => Some(playback),
            _ => None,
        },
    );
    assert_eq!(received, playback);
}

#[test]
fn audio_needs_the_headsets_agreement() {
    let link = Link::new(17, |_| {});
    let mut config = link.client_config();
    config.capabilities.audio = AudioSet::empty();
    let session = common::start_session(&link.server, link.connect(config));
    assert!(
        !session
            .server
            .capabilities()
            .audio
            .contains(AudioSet::OUTPUT)
    );
    assert!(matches!(
        session.server.send_audio(0, 0, &[0; 10]),
        Err(Error::AudioNotAgreed)
    ));
}

#[test]
fn microphone_flows_only_while_the_server_turns_it_on() {
    let link = Link::new(18, |_| {});
    let mut config = link.client_config();
    config.capabilities.audio = AudioSet::OUTPUT | AudioSet::MICROPHONE;
    let (client, receivers) = link.connect(config);
    let incoming = link.server.accept().expect("client arrives");
    assert!(incoming.capabilities().audio.contains(AudioSet::MICROPHONE));
    let (server, events) = incoming.accept(settings()).expect("session starts");
    wait_for(&receivers.events, "the session", |event| {
        matches!(event, ClientEvent::Connected { .. }).then_some(())
    });
    // A complete Settings without the field leaves the microphone off.
    assert!(!client.microphone_on());
    assert!(matches!(
        client.send_microphone(0, 0, &[0; 10]),
        Err(Error::MicrophoneOff)
    ));

    let turn = |on| {
        server
            .send_settings(Settings {
                microphone: Some(on),
                ..Settings::default()
            })
            .expect("settings sent");
        wait_for(&receivers.events, "the microphone setting", |event| {
            matches!(event, ClientEvent::Settings(_)).then_some(())
        });
        assert_eq!(client.microphone_on(), on);
    };
    turn(true);
    for sequence in 0..20 {
        let seed = u8::try_from(sequence).expect("few packets");
        let sent = AudioPacket {
            sequence,
            timestamp: sequence * 480,
            opus: bitstream(60 + usize::from(seed), seed),
        };
        client
            .send_microphone(sent.sequence, sent.timestamp, &sent.opus)
            .expect("microphone packet sent");
        let received = wait_for(&events, "the microphone packet", |event| match event {
            ServerEvent::Microphone(packet) => Some(packet),
            _ => None,
        });
        assert_eq!(received, sent);
    }
    let capture = AudioCapture {
        timestamp: 960,
        captured: 7_654_321,
    };
    client
        .send_audio_capture(capture)
        .expect("capture report sent");
    let received = wait_for(&events, "the capture report", |event| match event {
        ServerEvent::Feedback(FeedbackRecord::AudioCapture(capture)) => Some(capture),
        _ => None,
    });
    assert_eq!(received, capture);

    turn(false);
    assert!(matches!(
        client.send_microphone(20, 9600, &[0; 10]),
        Err(Error::MicrophoneOff)
    ));
}

#[test]
fn the_microphone_needs_the_headsets_agreement() {
    let link = Link::new(19, |_| {});
    let session = link.session();
    assert!(
        !session
            .server
            .capabilities()
            .audio
            .contains(AudioSet::MICROPHONE)
    );
    assert!(matches!(
        session.server.send_settings(Settings {
            microphone: Some(true),
            ..Settings::default()
        }),
        Err(Error::Settings(_))
    ));
    assert!(!session.client.microphone_on());
}

#[test]
fn clock_sync_converges_through_a_delayed_link() {
    const AHEAD_NS: i64 = 7_000_000_000;
    const ONE_WAY: Duration = Duration::from_millis(15);
    let link = Link::new(13, |_| {});
    let impairment = Impairment {
        delay: ONE_WAY,
        jitter: Duration::from_millis(3),
        ..Impairment::default()
    };
    link.udp.set_upstream(impairment);
    link.udp.set_downstream(impairment);
    let mut config = link.client_config();
    config.clock = XrClock::new(|| monotonic_ns().cast_signed() + AHEAD_NS);
    let (client, receivers) = link.connect(config);
    let (session, _events) = link
        .server
        .accept()
        .expect("client arrives")
        .accept(settings())
        .expect("session starts");
    wait_for(&receivers.events, "the session", |event| {
        matches!(event, ClientEvent::Connected { .. }).then_some(())
    });
    std::thread::sleep(Duration::from_millis(1500));

    let offset = session.clock_offset().expect("clock synced");
    let error_ns = (offset.offset_ns - AHEAD_NS).abs();
    eprintln!(
        "server offset error {error_ns} ns, round trip {} ns",
        offset.round_trip_ns
    );
    assert!(error_ns < 2_000_000, "offset is off by {error_ns} ns");
    assert!(offset.round_trip_ns >= 30_000_000);
    let now = monotonic_ns();
    assert_eq!(offset.to_server_ns(offset.to_xr_time(now)), now);

    // The client's estimate trails by the one-way delay (protocol.md
    // section 8 sends it no round trip).
    let xr_now = monotonic_ns().cast_signed() + AHEAD_NS;
    let true_server = monotonic_ns();
    let estimate = client.to_server_ns(xr_now).expect("queries arrived");
    let behind = Duration::from_nanos(true_server.saturating_sub(estimate));
    eprintln!("client estimate behind by {behind:?}");
    assert!(
        (Duration::from_millis(14)..Duration::from_millis(19)).contains(&behind),
        "client estimate is behind by {behind:?}"
    );
}

#[test]
fn paced_stream_crosses_shallow_queue_without_burst_drops() {
    let run = |pacing: Option<Thousandths>, frames: u32| {
        let link = Link::new(21, |_| {});
        let session = link.session();
        session
            .server
            .send_settings(Settings {
                bitrate_bps: Some(50_000_000),
                pacing,
                ..Default::default()
            })
            .expect("settings sent");
        wait_for(&session.receivers.events, "50 Mbit/s settings", |event| {
            matches!(event, ClientEvent::Settings(_)).then_some(())
        });
        link.udp.set_downstream(Profile::SHALLOW_QUEUE.downstream);
        link.udp.set_upstream(Profile::SHALLOW_QUEUE.upstream);
        let mut delivered = 0u32;
        let mut keyframe = true;
        let mut next_frame = Instant::now();
        for n in 0..frames {
            let seed = u8::try_from(n).expect("below 256");
            let sent = bitstream(65_000, seed);
            session
                .server
                .send_frame(Eye::Left, &metadata(i64::from(n), keyframe), &sent)
                .expect("frame sent");
            keyframe = false;
            if let Some(frame) = wait_for_frame(&session.receivers.left, Duration::from_millis(80))
            {
                assert!(frame.bitstream() == sent.as_slice());
                delivered += 1;
            }
            for event in session.events.try_iter() {
                if matches!(event, ServerEvent::RecoveryRequested { .. }) {
                    keyframe = true;
                }
            }
            next_frame += Duration::from_micros(11_111);
            thread::sleep(next_frame.saturating_duration_since(Instant::now()));
        }
        (delivered, link.udp.downstream_stats())
    };

    // Unpaced 65 KB frames (~76 KB on wire) overflow the 200 Mbit/s, 2 ms
    // (50 KB) shallow queue on every frame.
    let (unpaced_delivered, unpaced_stats) = run(Some(Thousandths(0)), 15);
    eprintln!(
        "shallow-queue unpaced: {unpaced_delivered}/15 delivered, {} queue_full",
        unpaced_stats.queue_full
    );
    assert!(
        unpaced_stats.queue_full >= 150,
        "expected shallow-queue overflow without pacing: {unpaced_stats:?}"
    );

    // Pacing over 25% of the 90 Hz interval keeps the queue below 50 KB.
    let (paced_delivered, paced_stats) = run(None, 40);
    eprintln!(
        "shallow-queue paced: {paced_delivered}/40 delivered, {} forwarded, {} queue_full",
        paced_stats.forwarded, paced_stats.queue_full
    );
    assert!(
        paced_delivered >= 38,
        "{paced_delivered}/40 frames delivered, {paced_stats:?}"
    );
    assert!(
        paced_stats.queue_full <= 20,
        "expected minimal shallow-queue drops under pacing: {paced_stats:?}"
    );
}

#[test]
fn reordered_and_burst_lossy_stream_recovers_cleanly() {
    let link = Link::new(22, |config| {
        config.min_parity_ratio = 0.1;
        config.max_parity_ratio = 0.5;
    });
    let session = link.session();
    link.udp.set_downstream(Impairment {
        jitter: Duration::from_millis(3),
        ..Profile::LOSS_AND_BURSTS.downstream
    });
    link.udp.set_upstream(Profile::LOSS_AND_BURSTS.upstream);
    let (delivered, _idr) = stream_frames(&session, 100, 80_000);
    let [left, _] = session.client.reassembly_stats();
    eprintln!("loss-bursts-jitter: {delivered}/100 delivered, stats={left:?}");
    assert!(
        delivered >= 80,
        "{delivered}/100 frames delivered, {left:?}"
    );
    assert!(
        left.recovered > 0,
        "expected FEC recovery under loss: {left:?}"
    );
}
