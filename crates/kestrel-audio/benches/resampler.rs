use std::f64::consts::PI;
use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use kestrel_audio::{CHANNELS, PACKET_FRAMES, Resampler, SAMPLE_RATE};

fn tone(start: usize, count: usize) -> Vec<f32> {
    (start..start + count)
        .flat_map(|n| {
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let phase = 2.0 * PI * 440.0 * n as f64 / f64::from(SAMPLE_RATE);
            #[allow(clippy::cast_possible_truncation)]
            let value = (0.5 * phase.sin()) as f32;
            [value, -value]
        })
        .collect()
}

fn resampler_benches(c: &mut Criterion) {
    let packet = tone(0, PACKET_FRAMES);
    let mut group = c.benchmark_group("audio_resampler");

    for (name, quantum, rate) in [
        ("produce_256_drift", 256usize, 1.000_3_f64),
        ("produce_480_drift", 480usize, 1.000_3_f64),
        ("produce_480_unity", 480usize, 1.0_f64),
    ] {
        group.throughput(Throughput::Elements(quantum as u64));
        group.bench_function(name, |b| {
            let mut resampler = Resampler::new();
            let mut timestamp = 0u32;
            for _ in 0..4 {
                resampler.push(timestamp, &packet);
                timestamp = timestamp.wrapping_add(u32::try_from(PACKET_FRAMES).expect("fits u32"));
            }
            let mut out = vec![0.0f32; quantum * CHANNELS];
            b.iter(|| {
                while resampler.needed(quantum, rate) > resampler.len() {
                    resampler.push(timestamp, &packet);
                    timestamp =
                        timestamp.wrapping_add(u32::try_from(PACKET_FRAMES).expect("fits u32"));
                }
                let written = resampler.produce(black_box(&mut out), black_box(rate));
                black_box(written)
            });
        });
    }

    group.finish();
}

criterion_group!(benches, resampler_benches);
criterion_main!(benches);
