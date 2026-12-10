use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use kestrel_solarxr::frame::{REWRITE_SEND_LIMIT, write_frame};
use kestrel_solarxr::rewrite::{self, TrackerStatus};
use kestrel_solarxr::{Pose, Quat, Vec3};

const SKELETON_UPDATE: &[u8] = include_bytes!("../fixtures/rewrite/skeleton_update.bin");

struct Sink;

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        black_box(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn solarxr_benches(c: &mut Criterion) {
    let pose = Pose {
        orientation: Quat {
            x: 0.1,
            y: 0.2,
            z: 0.3,
            w: 0.927_361_85,
        },
        position: Vec3 {
            x: 0.25,
            y: 1.62,
            z: -0.4,
        },
    };
    let mut group = c.benchmark_group("solarxr_rewrite");

    group.bench_function("update_tracker_position", |b| {
        b.iter(|| {
            black_box(rewrite::update_tracker_position(
                black_box(3),
                black_box(pose),
            ))
        });
    });

    group.bench_function("update_tracker_status", |b| {
        b.iter(|| {
            black_box(rewrite::update_tracker_status(
                black_box(3),
                black_box(TrackerStatus::Ok),
            ))
        });
    });

    group.bench_function("frame_update_tracker_position", |b| {
        let mut sink = Sink;
        b.iter(|| {
            let bytes = rewrite::update_tracker_position(black_box(3), black_box(pose));
            write_frame(&mut sink, &bytes, REWRITE_SEND_LIMIT).expect("frame fits");
        });
    });

    group.bench_function("frame_encode_update_tracker_position_zero_alloc", |b| {
        let mut sink = Sink;
        b.iter(|| {
            let bytes = rewrite::encode_update_tracker_position(black_box(3), black_box(pose));
            write_frame(&mut sink, &bytes, REWRITE_SEND_LIMIT).expect("frame fits");
        });
    });

    group.bench_function("decode_skeleton_update", |b| {
        b.iter(|| black_box(rewrite::decode(black_box(SKELETON_UPDATE)).expect("valid fixture")));
    });

    group.finish();
}

criterion_group!(benches, solarxr_benches);
criterion_main!(benches);
