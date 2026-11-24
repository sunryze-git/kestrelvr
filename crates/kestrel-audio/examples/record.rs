//! Creates a PipeWire sink that plays nowhere and prints the level of what
//! is played into it every second, so a client's audio output can be
//! checked without speakers: `kestrel-client --audio-output NODE`.
//!
//! `cargo run -p kestrel-audio --features pipewire --example record -- NODE SECONDS`

use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kestrel_audio::SAMPLE_RATE;
use kestrel_audio::pipewire::VirtualSink;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let node = args.next().unwrap_or_else(|| "kestrelvr.record".into());
    let seconds: u64 = args
        .next()
        .map(|seconds| seconds.parse())
        .transpose()
        .context("SECONDS is a whole number")?
        .unwrap_or(10);
    let (quanta, received) = mpsc::channel();
    let _sink = VirtualSink::start(&node, "KestrelVR recorder", move |samples, _| {
        let _ = quanta.send(samples.to_vec());
    })?;
    println!("recording what is played into {node} for {seconds} s");
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut second = Vec::new();
    while let Ok(samples) = received.recv_timeout(end.saturating_duration_since(Instant::now())) {
        second.extend_from_slice(&samples);
        if second.len() >= 2 * SAMPLE_RATE as usize {
            let peak = second
                .iter()
                .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
            #[expect(
                clippy::cast_precision_loss,
                reason = "one second of samples fits an f64"
            )]
            let rms = (second.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>()
                / second.len() as f64)
                .sqrt();
            println!("rms {rms:.4} peak {peak:.4}");
            second.clear();
        }
    }
    Ok(())
}
