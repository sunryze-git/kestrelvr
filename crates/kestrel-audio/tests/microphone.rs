//! The microphone stream end to end: a tone captured in real time on a
//! `kestrel-transport` client, sent through `kestrel-netsim` relays on
//! 127.0.0.1, and played out on the server by a [`Playout`] at the pace of
//! the PC's virtual source. The signal is described in `common`.
//!
//! The client reports capture times as the headset does, and the latency
//! the server derives from them and its output's marks is checked against
//! the burst onsets.

#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Captured, Link, Run, TARGET};
use kestrel_audio::{Packetizer, Playout, PlayoutMark, SAMPLE_RATE};
use kestrel_proto::feedback::{AudioCapture, FeedbackRecord};
use kestrel_transport::ServerEvent;

/// How often the client reports a capture time, as protocol.md section 7
/// asks at least.
const CAPTURE_REPORT_INTERVAL: Duration = Duration::from_secs(1);

fn run(loss: f64, seed: u64) -> Run {
    let link = Link::new(loss, seed);
    assert!(link.client.microphone_on());
    let client = Arc::new(link.client);

    let packetizer = Packetizer::new().unwrap();
    let lookahead = packetizer.lookahead();
    let captured = Captured::default();
    let mut reported = None::<Instant>;
    let capture = common::capture(packetizer, &captured, {
        let client = Arc::clone(&client);
        move |packet| {
            client
                .send_microphone(packet.sequence, packet.timestamp, packet.opus)
                .unwrap();
            if reported.is_none_or(|at| at.elapsed() >= CAPTURE_REPORT_INTERVAL) {
                reported = Some(Instant::now());
                // The decoder outputs this packet's first sample at its
                // timestamp plus the lookahead.
                client
                    .send_audio_capture(AudioCapture {
                        timestamp: packet.timestamp.wrapping_add(lookahead),
                        captured: i64::try_from(packet.captured_ns).unwrap(),
                    })
                    .unwrap();
            }
        }
    });

    // The server's events carry both the packets and the capture reports.
    let capture_reports = Arc::new(Mutex::new(Vec::new()));
    let playout = Arc::new(Mutex::new(Playout::new(TARGET).unwrap()));
    let stop = Arc::new(AtomicBool::new(false));
    let events = link.server_events;
    let receiver = common::receive(&playout, &captured, &stop, {
        let capture_reports = Arc::clone(&capture_reports);
        move || loop {
            match events.recv_timeout(Duration::from_millis(50)) {
                Ok(ServerEvent::Microphone(packet)) => return Some(packet),
                Ok(ServerEvent::Feedback(FeedbackRecord::AudioCapture(capture))) => {
                    capture_reports.lock().unwrap().push(capture);
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
            }
        }
    });

    // The virtual source's output, on the PC's clock. Its marks with the
    // latest capture report give the latency, as kestrel-session works it
    // out.
    let mut report_latency_ms = Vec::new();
    let played = common::play(&playout, |mark| {
        if let Some(&capture) = capture_reports.lock().unwrap().last() {
            report_latency_ms.push(latency_ms(mark, capture));
        }
    });
    stop.store(true, Ordering::Relaxed);
    let delivery = receiver.join().unwrap();
    capture.join().unwrap();
    let stats = playout.lock().unwrap().stats();
    let (broken_windows, windows) = played.tone_windows();
    let capture_start_ns = captured.lock().unwrap().front().map(|&(_, ns)| ns).unwrap();

    Run {
        stats,
        broken_windows,
        windows,
        onset_latency_ms: played.onset_latency_ms(capture_start_ns, &delivery),
        report_latency_ms,
        datagrams_dropped: link.udp.upstream_stats().dropped,
        delivery,
    }
}

/// From the capture of the sample at `mark` to the output taking it in,
/// with the capture time carried forward from a report on the sample
/// clock.
fn latency_ms(mark: PlayoutMark, capture: AudioCapture) -> f64 {
    let frames = f64::from(mark.timestamp.wrapping_sub(capture.timestamp).cast_signed());
    #[allow(clippy::cast_precision_loss)]
    let captured_ns = capture.captured as f64 + frames * 1e9 / f64::from(SAMPLE_RATE);
    #[allow(clippy::cast_precision_loss)]
    let latency = (mark.played_ns as f64 - captured_ns) / 1e6;
    latency
}

#[test]
fn the_microphone_reaches_the_pc_without_gaps_on_a_clean_link() {
    let run = run(0.0, 3);
    common::check(&run, 0.0);
    if run.delivery.late() == 0 {
        assert_eq!(run.stats.concealed, 0);
        assert_eq!(run.broken_windows, 0, "{run:?}");
    }
}

#[test]
fn lost_microphone_packets_are_concealed_at_2_percent_loss() {
    let run = run(0.02, 4);
    common::check(&run, 0.02);
    assert!((5..=40).contains(&run.stats.concealed), "{run:?}");
    assert!(
        run.broken_windows <= 2 * usize::try_from(run.stats.concealed).unwrap(),
        "{run:?}"
    );
}
