use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use kestrel_foveation::{Axis, Foveation};

const SOURCE_LEN: u32 = 2160;
const ENCODED_LEN: u32 = 1512;

fn warp(c: &mut Criterion) {
    let centered = Axis::aligned(SOURCE_LEN, ENCODED_LEN, 0.5, 0.15);
    let off_center = Axis::aligned(SOURCE_LEN, ENCODED_LEN, 0.38, 0.15);
    let foveation = Foveation {
        x: off_center,
        y: centered,
    };

    #[expect(clippy::cast_precision_loss, reason = "benchmark sizes fit f32")]
    let source_coords: Vec<f32> = (0..SOURCE_LEN)
        .map(|i| (i as f32 + 0.5) / SOURCE_LEN as f32)
        .collect();
    #[expect(clippy::cast_precision_loss, reason = "benchmark sizes fit f32")]
    let encoded_coords: Vec<f32> = (0..ENCODED_LEN)
        .map(|i| (i as f32 + 0.5) / ENCODED_LEN as f32)
        .collect();

    let mut group = c.benchmark_group("foveation");

    group.throughput(Throughput::Elements(u64::from(SOURCE_LEN)));
    group.bench_function("axis_encoded_of_2160", |b| {
        b.iter(|| {
            let axis = black_box(off_center);
            let mut sum = 0.0_f32;
            for &pos in &source_coords {
                sum += axis.encoded_of(pos);
            }
            black_box(sum)
        });
    });

    group.throughput(Throughput::Elements(u64::from(ENCODED_LEN)));
    group.bench_function("axis_source_of_1512", |b| {
        b.iter(|| {
            let axis = black_box(off_center);
            let mut sum = 0.0_f32;
            for &pos in &encoded_coords {
                sum += axis.source_of(pos);
            }
            black_box(sum)
        });
    });

    group.bench_function("axis_source_span_1512", |b| {
        b.iter(|| {
            let axis = black_box(off_center);
            let mut sum = 0.0_f32;
            for &pos in &encoded_coords {
                sum += axis.source_span(pos);
            }
            black_box(sum)
        });
    });

    group.throughput(Throughput::Elements(u64::from(SOURCE_LEN)));
    group.bench_function("axis_encoded_positions_2160_to_1512", |b| {
        b.iter(|| {
            black_box(off_center).encoded_positions(SOURCE_LEN as usize, ENCODED_LEN as usize)
        });
    });

    group.throughput(Throughput::Elements(1));
    group.bench_function("foveation_shader_warp", |b| {
        b.iter(|| black_box(foveation).shader_warp());
    });

    group.finish();
}

criterion_group!(benches, warp);
criterion_main!(benches);
