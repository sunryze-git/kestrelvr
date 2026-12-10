use std::f32::consts::FRAC_PI_2;
use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use glam::Quat;
use kestrel_proto::Pose;
use kestrel_session::pacing::{FramePacer, HeadsetTiming, SentFrame};
use kestrel_session::pose::{Motion, PoseHistory};
use kestrel_transport::Eye;

const MS: i64 = 1_000_000;
const PERIOD_NS: i64 = 11_111_111;

fn sample_pose(step: i64) -> Pose {
    #[expect(clippy::cast_precision_loss, reason = "small step index")]
    let t = step as f32 * 0.01;
    Pose {
        orientation: Quat::from_rotation_y(FRAC_PI_2 * t).to_array(),
        position: [t, 1.6, -0.5 * t],
    }
}

fn populated_history(linear: bool, angular: bool) -> (PoseHistory, i64) {
    let mut history = PoseHistory::new();
    let mut newest_ns = 0;
    for step in 0..16 {
        newest_ns = step * 10 * MS;
        let motion = Motion {
            pose: sample_pose(step),
            linear_velocity: linear.then_some([1.0, 0.0, -0.5]),
            angular_velocity: angular.then_some([0.0, FRAC_PI_2, 0.0]),
        };
        history.push(newest_ns, &motion);
    }
    (history, newest_ns)
}

fn pose_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("pose_history");

    let (full_vel, newest_ns) = populated_history(true, true);
    group.bench_function("extrapolate_with_velocities", |b| {
        b.iter(|| black_box(full_vel.predict(black_box(newest_ns + 25 * MS))));
    });

    let (no_vel, newest_ns) = populated_history(false, false);
    group.bench_function("extrapolate_without_velocities", |b| {
        b.iter(|| black_box(no_vel.predict(black_box(newest_ns + 25 * MS))));
    });

    let (linear_only, newest_ns) = populated_history(true, false);
    group.bench_function("extrapolate_linear_only", |b| {
        b.iter(|| black_box(linear_only.predict(black_box(newest_ns + 25 * MS))));
    });

    group.bench_function("interpolate", |b| {
        b.iter(|| black_box(full_vel.predict(black_box(75 * MS))));
    });

    group.bench_function("push_steady", |b| {
        let (mut history, mut time_ns) = populated_history(true, true);
        let motion = Motion {
            pose: sample_pose(16),
            linear_velocity: Some([1.0, 0.0, -0.5]),
            angular_velocity: Some([0.0, FRAC_PI_2, 0.0]),
        };
        b.iter(|| {
            time_ns += 10 * MS;
            black_box(history.push(black_box(time_ns), black_box(&motion)))
        });
    });

    group.finish();
}

fn warmed_pacer() -> (FramePacer, i64) {
    let mut pacer = FramePacer::new();
    let mut frame = 0i64;
    for i in 0..200i64 {
        let now_ns = i * PERIOD_NS;
        let jitter = ((i * 37) % 11) * 100_000;
        pacer.set_headset_timing(
            HeadsetTiming {
                display_ns: now_ns + 20 * MS,
                period_ns: PERIOD_NS,
                latch_ns: now_ns + 18 * MS + jitter,
            },
            now_ns,
        );
        let sent = SentFrame {
            commit_ns: now_ns,
            display_ns: now_ns + 20 * MS,
            keyframe: false,
        };
        let pipeline = 5 * MS + ((i * 53) % 40) * 100_000;
        pacer.record_decoded(Eye::Left, sent, now_ns + pipeline - 200_000);
        pacer.record_decoded(Eye::Right, sent, now_ns + pipeline);
        frame = i + 1;
    }
    (pacer, frame)
}

fn pacing_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("frame_pacer");

    group.bench_function("set_headset_timing", |b| {
        let (mut pacer, mut step) = warmed_pacer();
        b.iter(|| {
            let now_ns = step * PERIOD_NS;
            let jitter = ((step * 37) % 11) * 100_000;
            step += 1;
            black_box(pacer.set_headset_timing(
                black_box(HeadsetTiming {
                    display_ns: now_ns + 20 * MS,
                    period_ns: PERIOD_NS,
                    latch_ns: now_ns + 18 * MS + jitter,
                }),
                black_box(now_ns),
            ))
        });
    });

    group.bench_function("record_decoded_pair", |b| {
        let (mut pacer, mut step) = warmed_pacer();
        b.iter(|| {
            let commit_ns = step * PERIOD_NS;
            let pipeline = 5 * MS + ((step * 53) % 40) * 100_000;
            let sent = SentFrame {
                commit_ns,
                display_ns: commit_ns + 20 * MS,
                keyframe: false,
            };
            step += 1;
            pacer.record_decoded(Eye::Left, black_box(sent), commit_ns + pipeline - 200_000);
            pacer.record_decoded(Eye::Right, black_box(sent), commit_ns + pipeline);
        });
    });

    group.bench_function("record_decoded_with_pending", |b| {
        let (mut pacer, mut step) = warmed_pacer();
        // Keep 6 unmatched frames sitting in `pending`, as happens after packet drops.
        for orphan in 0..6 {
            let commit_ns = (step + orphan) * PERIOD_NS;
            pacer.record_decoded(
                Eye::Left,
                SentFrame {
                    commit_ns,
                    display_ns: commit_ns + 20 * MS,
                    keyframe: false,
                },
                commit_ns + 5 * MS,
            );
        }
        step += 10;
        b.iter(|| {
            let commit_ns = step * PERIOD_NS;
            let pipeline = 5 * MS + ((step * 53) % 40) * 100_000;
            let sent = SentFrame {
                commit_ns,
                display_ns: commit_ns + 20 * MS,
                keyframe: false,
            };
            step += 1;
            pacer.record_decoded(Eye::Left, black_box(sent), commit_ns + pipeline - 200_000);
            pacer.record_decoded(Eye::Right, black_box(sent), commit_ns + pipeline);
        });
    });

    group.bench_function("predict", |b| {
        let (mut pacer, mut step) = warmed_pacer();
        b.iter(|| {
            let now_ns = step * PERIOD_NS;
            step += 1;
            black_box(pacer.predict(black_box(now_ns)))
        });
    });

    group.finish();
}

criterion_group!(benches, pose_benches, pacing_benches);
criterion_main!(benches);
