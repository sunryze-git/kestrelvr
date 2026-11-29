//! A publisher and a viewer on the running PipeWire daemon. Needs a
//! PipeWire daemon with a session manager, and no other `kestrelvr.view`
//! node, such as a running KestrelVR session.

#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use kestrel_view::{DEFAULT_SIZE, Frame, Publisher, PublisherConfig, Size, Viewer, ViewerEvent};

const MAX_SIZE: Size = Size {
    width: 2064,
    height: 2208,
};

/// Frames that differ in every pixel's red and green bytes and carry their
/// index in the blue byte.
fn patterns(size: Size) -> Vec<Vec<u8>> {
    (0..4)
        .map(|frame| {
            let mut pixels = Vec::with_capacity(size.bytes());
            for y in 0..size.height {
                for x in 0..size.width {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "the pattern wraps coordinates to a byte"
                    )]
                    pixels.extend_from_slice(&[x as u8, y as u8, frame, 255]);
                }
            }
            pixels
        })
        .collect()
}

fn start_publisher() -> Publisher<Vec<u8>> {
    Publisher::start(
        PublisherConfig { max_size: MAX_SIZE },
        vec![Vec::new(), Vec::new(), Vec::new()],
    )
    .expect("the publisher starts")
}

/// Publishes whenever the publisher asks for a frame until `until` returns
/// `true` for an event or `limit` passes. Returns the frames received.
fn run(
    publisher: &Publisher<Vec<u8>>,
    events: &Receiver<ViewerEvent>,
    patterns: &[Vec<u8>],
    limit: Duration,
    mut until: impl FnMut(&ViewerEvent) -> bool,
) -> Vec<Frame> {
    let deadline = Instant::now() + limit;
    let mut sent = 0usize;
    let mut frames = Vec::new();
    while Instant::now() < deadline {
        if let Some(mut request) = publisher.request() {
            assert_eq!(request.size(), DEFAULT_SIZE);
            sent += 1;
            request
                .slot_mut()
                .clone_from(&patterns[sent % patterns.len()]);
            request.publish();
        }
        if let Ok(event) = events.recv_timeout(Duration::from_millis(1)) {
            let done = until(&event);
            match event {
                ViewerEvent::Frame(frame) => frames.push(frame),
                ViewerEvent::Failed(message) => panic!("the viewer failed: {message}"),
                ViewerEvent::Unlinked => {}
            }
            if done {
                break;
            }
        }
    }
    frames
}

fn assert_is_a_pattern(frame: &Frame, patterns: &[Vec<u8>]) {
    assert_eq!(frame.size, DEFAULT_SIZE);
    let index = usize::from(frame.data[2]);
    assert!(index < patterns.len(), "blue {index}");
    assert!(frame.data == patterns[index], "the pixels differ");
}

fn wait_for_unlinked(events: &Receiver<ViewerEvent>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ViewerEvent::Unlinked) => break,
            Ok(ViewerEvent::Frame(_)) => {}
            Ok(ViewerEvent::Failed(message)) => panic!("the viewer failed: {message}"),
            Err(error) => panic!("the viewer reported no Unlinked: {error}"),
        }
    }
}

#[test]
#[ignore = "needs a running PipeWire daemon and session manager"]
fn a_viewer_receives_the_published_frames() {
    let patterns = patterns(DEFAULT_SIZE);
    let (sender, events) = mpsc::channel();
    let viewer = Viewer::start(move |event| {
        let _ = sender.send(event);
    })
    .expect("the viewer starts");
    wait_for_unlinked(&events);

    let publisher = start_publisher();
    let frames = run(
        &publisher,
        &events,
        &patterns,
        Duration::from_secs(5),
        |event| matches!(event, ViewerEvent::Frame(_)),
    );
    let first = frames.first().expect("a frame arrives in 5 s");
    assert!(publisher.is_streaming());
    assert_is_a_pattern(first, &patterns);

    let frames = run(
        &publisher,
        &events,
        &patterns,
        Duration::from_secs(1),
        |_| false,
    );
    println!("the viewer received {} frames in 1 s", frames.len());
    assert!(
        (40..=62).contains(&frames.len()),
        "{} frames in 1 s at 60/1",
        frames.len()
    );
    for frame in &frames {
        assert_is_a_pattern(frame, &patterns);
    }

    drop(publisher);
    wait_for_unlinked(&events);

    let publisher = start_publisher();
    let frames = run(
        &publisher,
        &events,
        &patterns,
        Duration::from_secs(5),
        |event| matches!(event, ViewerEvent::Frame(_)),
    );
    assert!(
        !frames.is_empty(),
        "no frame arrived in 5 s after the publisher came back"
    );
    drop(viewer);
    let deadline = Instant::now() + Duration::from_secs(2);
    while publisher.is_streaming() {
        assert!(
            Instant::now() < deadline,
            "the publisher still streams after the viewer went away"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
