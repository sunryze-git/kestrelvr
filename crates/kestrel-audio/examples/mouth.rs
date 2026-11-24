//! Measures the microphone path on one PC without a microphone. Creates a
//! PipeWire source that plays a test signal, the "mouth", and records the
//! session's "KestrelVR headset microphone" source. A client recording the
//! mouth (`kestrel-client --microphone-input kvr.mouth`) closes the loop.
//!
//! The signal is a 440 Hz tone on the left and a 1 kHz burst every 500 ms
//! on the right. Every 5 s the example prints the delay from each burst
//! leaving the mouth to reaching the recorder, and the level of the tone.
//!
//! `cargo run -p kestrel-audio --features pipewire --example mouth -- SECONDS`

use std::f64::consts::TAU;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kestrel_audio::pipewire::{Capture, SOURCE_NODE_NAME, VirtualSource};
use kestrel_audio::{SAMPLE_RATE, quantum_queue};

const MOUTH_NODE_NAME: &str = "kvr.mouth";
const BURST_EVERY: usize = SAMPLE_RATE as usize / 2;
const BURST_FRAMES: usize = SAMPLE_RATE as usize / 20;
const REPORT_INTERVAL: Duration = Duration::from_secs(5);

fn main() -> Result<()> {
    let seconds: u64 = std::env::args()
        .nth(1)
        .map(|seconds| seconds.parse())
        .transpose()
        .context("SECONDS is a whole number")?
        .unwrap_or(30);

    // The mouth reports when each burst starts. The channel is bounded, so
    // sending on PipeWire's data thread does not allocate.
    let (onsets, spoken) = mpsc::sync_channel(64);
    let mut position = 0usize;
    let _mouth = VirtualSource::start(
        MOUTH_NODE_NAME,
        "KestrelVR test mouth",
        move |out, cycle_ns| {
            for (offset, frame) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                if position.is_multiple_of(BURST_EVERY) {
                    let _ = onsets.try_send(cycle_ns + frames_ns(offset));
                }
                *frame = signal(position);
                position += 1;
            }
        },
    )?;

    let (quanta, recorded) = quantum_queue(256);
    let _recorder = Capture::start(
        "KestrelVR mouth test",
        Some(SOURCE_NODE_NAME),
        move |samples, captured_ns| {
            quanta.send(samples, captured_ns);
        },
    )?;
    println!("playing into {MOUTH_NODE_NAME} and recording {SOURCE_NODE_NAME} for {seconds} s");

    let end = Instant::now() + Duration::from_secs(seconds);
    let mut report = Instant::now() + REPORT_INTERVAL;
    let mut spoken_ns = Vec::new();
    let mut latencies_ms = Vec::new();
    let mut all_ms = Vec::new();
    let (mut quiet, mut square_sum, mut frames) = (0usize, 0.0, 0usize);
    while Instant::now() < end {
        let Ok(quantum) = recorded.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        spoken_ns.extend(spoken.try_iter());
        for (offset, frame) in quantum.samples.as_chunks::<2>().0.iter().enumerate() {
            let [tone, burst] = *frame;
            square_sum += f64::from(tone) * f64::from(tone);
            frames += 1;
            if burst.abs() > 0.1 {
                if quiet >= SAMPLE_RATE as usize / 10 {
                    let heard_ns = quantum.time_ns + frames_ns(offset);
                    if let Some(&said_ns) = spoken_ns.iter().rev().find(|&&said| said <= heard_ns) {
                        #[allow(clippy::cast_precision_loss)]
                        latencies_ms.push((heard_ns - said_ns) as f64 / 1e6);
                    }
                }
                quiet = 0;
            } else {
                quiet += 1;
            }
        }
        recorded.recycle(quantum);
        if Instant::now() >= report {
            report += REPORT_INTERVAL;
            #[allow(clippy::cast_precision_loss)]
            let rms = (square_sum / frames.max(1) as f64).sqrt();
            println!(
                "tone rms {rms:.4}; burst delay {}",
                summary(&mut latencies_ms)
            );
            all_ms.append(&mut latencies_ms);
            (square_sum, frames) = (0.0, 0);
        }
    }
    all_ms.append(&mut latencies_ms);
    println!("all bursts: {}", summary(&mut all_ms));
    Ok(())
}

/// Sample `n` of the signal, left and right.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn signal(n: usize) -> [f32; 2] {
    let time = n as f64 / f64::from(SAMPLE_RATE);
    let tone = 0.25 * (TAU * 440.0 * time).sin();
    let burst = if n % BURST_EVERY < BURST_FRAMES {
        0.5 * (TAU * 1000.0 * time).sin()
    } else {
        0.0
    };
    [tone as f32, burst as f32]
}

fn frames_ns(frames: usize) -> u64 {
    frames as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE)
}

/// Median and range in ms, and the count.
fn summary(values: &mut [f64]) -> String {
    if values.is_empty() {
        return "none heard".into();
    }
    values.sort_by(f64::total_cmp);
    format!(
        "p50 {:.1} ms ({:.1} to {:.1}), {} bursts",
        values[values.len() / 2],
        values[0],
        values[values.len() - 1],
        values.len()
    )
}
