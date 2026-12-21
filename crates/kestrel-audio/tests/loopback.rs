//! The audio output stream end to end: a tone captured in real time on a
//! `kestrel-transport` server, sent through `kestrel-netsim` relays on
//! 127.0.0.1, and played out by a [`Playout`] at the output's own pace.
//! The signal is described in `common`.

#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Captured, Link, Run, TARGET};
use kestrel_audio::{Packetizer, Playout};
use kestrel_proto::feedback::{AudioPlayback, FeedbackRecord};
use kestrel_transport::ServerEvent;

fn run(loss: f64, seed: u64) -> Run {
    let link = Link::new(loss, seed);
    let captured = Captured::default();
    let playout = Arc::new(Mutex::new(Playout::new(TARGET).unwrap()));
    let stop = Arc::new(AtomicBool::new(false));
    let audio = link.receivers.audio;
    let receiver = common::receive(&playout, &captured, &stop, move || {
        audio.recv_timeout(Duration::from_millis(50)).ok()
    });

    let packetizer = Packetizer::new().unwrap();
    let lookahead = packetizer.lookahead();
    let session = Arc::new(link.session);
    let capture = common::capture(packetizer, &captured, {
        let session = Arc::clone(&session);
        move |packet| {
            session
                .send_audio(packet.sequence, packet.timestamp, packet.opus)
                .unwrap();
        }
    });

    // The output, on its own clock, reports its marks like the client.
    let played = common::play(&playout, |mark| {
        link.client
            .send_audio_playback(AudioPlayback {
                timestamp: mark.timestamp,
                played: i64::try_from(mark.played_ns).unwrap(),
            })
            .unwrap();
    });
    stop.store(true, Ordering::Relaxed);
    let delivery = receiver.join().unwrap();
    capture.join().unwrap();
    let stats = playout.lock().unwrap().stats();

    #[allow(clippy::cast_precision_loss)]
    let report_latency_ms = link
        .server_events
        .try_iter()
        .filter_map(|event| match event {
            ServerEvent::Feedback(FeedbackRecord::AudioPlayback(playback)) => Some(playback),
            _ => None,
        })
        .filter_map(|report| {
            let sample_ns =
                common::captured_at(&captured, report.timestamp.wrapping_sub(lookahead))?;
            Some((report.played as f64 - sample_ns as f64) / 1e6)
        })
        .collect();
    let (broken_windows, windows) = played.tone_windows();
    let capture_start_ns = captured.lock().unwrap().front().map(|&(_, ns)| ns).unwrap();

    Run {
        stats,
        broken_windows,
        windows,
        onset_latency_ms: played.onset_latency_ms(capture_start_ns, &delivery),
        report_latency_ms,
        datagrams_dropped: link.udp.downstream_stats().dropped,
        delivery,
    }
}

#[test]
fn a_tone_plays_without_gaps_on_a_clean_link() {
    let run = run(0.0, 1);
    common::check(&run, 0.0);
    if run.delivery.late() == 0 {
        assert_eq!(run.stats.concealed, 0);
        assert_eq!(run.broken_windows, 0, "{run:?}");
    }
}

#[test]
fn lost_packets_are_concealed_at_2_percent_loss() {
    let run = run(0.02, 2);
    common::check(&run, 0.02);
    // About 2% of 800 packets.
    assert!((5..=40).contains(&run.stats.concealed), "{run:?}");
    // A concealed packet disturbs the window it falls in and, as Opus
    // fades back in, at most the next.
    assert!(
        run.broken_windows <= 2 * usize::try_from(run.stats.concealed).unwrap(),
        "{run:?}"
    );
}
