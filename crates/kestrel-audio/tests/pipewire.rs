//! Both PipeWire devices on the running PipeWire daemon: a tone played out
//! of a [`Playout`] by a [`Playback`] aimed at a [`VirtualSink`], so the
//! test is silent. Needs a PipeWire daemon with a session manager.

#![cfg(feature = "pipewire")]
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::f64::consts::TAU;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_audio::pipewire::{Playback, VirtualSink};
use kestrel_audio::{PACKET_FRAMES, Packetizer, Playout, SAMPLE_RATE};

#[test]
#[ignore = "needs a running PipeWire daemon and session manager"]
fn a_tone_reaches_the_sink_through_playback() {
    let sink_name = format!("kestrelvr.test-{}", std::process::id());
    let captured = Arc::new(Mutex::new((Vec::<f32>::new(), Vec::<u64>::new())));
    let _sink = VirtualSink::start(&sink_name, "KestrelVR test sink", {
        let captured = Arc::clone(&captured);
        move |samples, cycle_ns| {
            let mut captured = captured.lock().unwrap();
            captured.0.extend_from_slice(samples);
            captured.1.push(cycle_ns);
        }
    })
    .expect("the sink starts");

    let playout = Arc::new(Mutex::new(Playout::new(Duration::from_millis(30)).unwrap()));
    let playback = Playback::start("KestrelVR test", Some(&sink_name), Arc::clone(&playout))
        .expect("playback starts");

    let mut packetizer = Packetizer::new().unwrap();
    let start = Instant::now();
    for packet in 0..300 {
        let first = packet * PACKET_FRAMES;
        let samples: Vec<f32> = (first..first + PACKET_FRAMES)
            .flat_map(|n| {
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let value = (0.5 * (TAU * 440.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
                [value, value]
            })
            .collect();
        packetizer
            .push(&samples, 0, |packet| {
                playout
                    .lock()
                    .unwrap()
                    .push(packet.sequence, packet.timestamp, packet.opus);
            })
            .unwrap();
        let due = start + Duration::from_millis(10 * (packet as u64 + 1));
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
    }
    let stats = playout.lock().unwrap().stats();
    #[allow(clippy::cast_precision_loss)]
    let delay_ms = playback.output_delay_ns() as f64 / 1e6;
    drop(playback);

    let captured = captured.lock().unwrap();
    let (samples, cycles) = &*captured;
    let quantum = samples.len() / 2 / cycles.len().max(1);
    let last_second = &samples[samples.len().saturating_sub(2 * 48_000)..];
    #[allow(clippy::cast_precision_loss)]
    let rms = (last_second
        .iter()
        .map(|&s| f64::from(s).powi(2))
        .sum::<f64>()
        / last_second.len() as f64)
        .sqrt();
    println!(
        "{stats:?}; output delay {delay_ms:.1} ms; sink received {} frames in {} cycles of about {quantum}; RMS of the last second {rms:.3}",
        samples.len() / 2,
        cycles.len()
    );
    assert!(stats.playing, "{stats:?}");
    assert_eq!(stats.underruns, 0, "{stats:?}");
    assert!(cycles.windows(2).all(|pair| pair[0] <= pair[1]));
    // A 0.5 sine has an RMS of 0.354.
    assert!((rms - 0.354).abs() < 0.03, "RMS {rms}");
}
