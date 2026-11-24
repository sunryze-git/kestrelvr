//! The PipeWire devices on the running PipeWire daemon: a tone played out
//! of a [`Playout`] by a [`Playback`] aimed at a [`VirtualSink`], and one
//! played out of a [`VirtualSource`] that a [`Capture`] records, so the
//! tests are silent. Needs a PipeWire daemon with a session manager.

#![cfg(feature = "pipewire")]
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::f64::consts::TAU;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_audio::pipewire::{Capture, Playback, VirtualSink, VirtualSource};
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

#[test]
#[ignore = "needs a running PipeWire daemon and session manager"]
fn a_capture_records_the_virtual_source() {
    let source_name = format!("kestrelvr.test-source-{}", std::process::id());
    let mut generated = 0usize;
    let _source = VirtualSource::start(&source_name, "KestrelVR test source", move |out, _| {
        for frame in out.as_chunks_mut::<2>().0 {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let value =
                (0.5 * (TAU * 440.0 * generated as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
            *frame = [value, value];
            generated += 1;
        }
    })
    .expect("the source starts");

    let captured = Arc::new(Mutex::new((Vec::<f32>::new(), Vec::<u64>::new())));
    let capture = Capture::start("KestrelVR test", Some(&source_name), {
        let captured = Arc::clone(&captured);
        move |samples, captured_ns| {
            let mut captured = captured.lock().unwrap();
            captured.0.extend_from_slice(samples);
            captured.1.push(captured_ns);
        }
    })
    .expect("the capture starts");
    thread::sleep(Duration::from_secs(2));
    #[allow(clippy::cast_precision_loss)]
    let delay_ms = capture.input_delay_ns() as f64 / 1e6;
    drop(capture);

    let captured = captured.lock().unwrap();
    let (samples, times) = &*captured;
    let last_second = &samples[samples.len().saturating_sub(2 * 48_000)..];
    #[allow(clippy::cast_precision_loss)]
    let rms = (last_second
        .iter()
        .map(|&s| f64::from(s).powi(2))
        .sum::<f64>()
        / last_second.len() as f64)
        .sqrt();
    println!(
        "captured {} frames in {} quanta, input delay {delay_ms:.1} ms, RMS of the last second {rms:.3}",
        samples.len() / 2,
        times.len()
    );
    assert!(samples.len() >= 2 * 48_000, "{} samples", samples.len());
    assert!(times.windows(2).all(|pair| pair[0] <= pair[1]));
    assert!((rms - 0.354).abs() < 0.03, "RMS {rms}");
}

#[test]
#[ignore = "needs a running PipeWire daemon and session manager"]
fn a_capture_of_a_missing_node_records_nothing() {
    let missing = format!("kestrelvr.test-missing-{}", std::process::id());
    let quanta = Arc::new(Mutex::new(0usize));
    let capture = Capture::start("KestrelVR test", Some(&missing), {
        let quanta = Arc::clone(&quanta);
        move |_, _| *quanta.lock().unwrap() += 1
    })
    .expect("the capture starts");
    thread::sleep(Duration::from_secs(1));
    drop(capture);
    assert_eq!(*quanta.lock().unwrap(), 0);
}
