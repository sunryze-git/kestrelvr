use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use kestrel_fec::{Config, Encoder};
use kestrel_proto::datagram::{ShardHeader, StreamId, TAG_LEN};
use kestrel_proto::feedback::{LossReport, ReceiveSample};
use kestrel_proto::frame::{FrameFlags, FrameMetadata, FramePayload};
use kestrel_proto::{Fov, Pose};
use kestrel_transport::bench_support::{
    BenchCongestion, BenchLossTracker, BenchOpener, BenchReassembler, BenchSealer, parity_count,
};

const SHARD_PAYLOAD: usize = 1200;
const EPOCH_SIZE: u64 = 1 << 20;

fn encode_frame_shards(bitstream_len: usize, parity_ratio: f32) -> Vec<(ShardHeader, Vec<u8>)> {
    let bitstream: Vec<u8> = (0..bitstream_len)
        .map(|i| u8::try_from((i * 31) % 251).expect("below 251"))
        .collect();
    let metadata = FrameMetadata {
        display_time: 1_000_000,
        view_pose: Pose::default(),
        fov: Fov::default(),
        flags: FrameFlags::KEYFRAME,
        reference: None,
        foveation: None,
    };
    // Match ServerConfig::fec for 10% max parity (230 data shards per block).
    let config = Config::new(SHARD_PAYLOAD, 230).expect("valid config");
    let mut payload = FramePayload {
        block_count: 1,
        metadata,
        bitstream: &bitstream,
    };
    payload.block_count =
        u8::try_from(config.block_count(payload.encoded_len())).expect("fits in a u8 block count");
    let mut bytes = Vec::with_capacity(payload.encoded_len());
    payload.encode(&mut bytes).expect("encodes");
    Encoder::new(config)
        .encode(&bytes, parity_ratio)
        .expect("encodes")
        .into_iter()
        .map(|shard| {
            let header = ShardHeader {
                stream: StreamId::VIDEO_LEFT,
                counter: 0,
                frame_index: 0,
                block_index: shard.block,
                shard_index: shard.index,
                data_shards: shard.data_count,
                parity_shards: shard.parity_count,
                send_time_us: 0,
            };
            (header, shard.payload)
        })
        .collect()
}

fn bench_seal(c: &mut Criterion) {
    let mut group = c.benchmark_group("seal");
    let key = [0x42u8; 32];
    let body = vec![0xabu8; SHARD_PAYLOAD];

    group.throughput(Throughput::Bytes(SHARD_PAYLOAD as u64));
    group.bench_function("datagram_1200b", |b| {
        let sealer = BenchSealer::new(key);
        let mut buf = Vec::with_capacity(SHARD_PAYLOAD + 64);
        b.iter(|| {
            let counter = sealer.seal_packet(StreamId::INPUT, black_box(&body), &mut buf);
            black_box((counter, buf.len()))
        });
    });

    let shards_owned: Vec<(u8, u16, u16, u16, Vec<u8>)> = (0..100u16)
        .map(|i| {
            (
                0,
                i,
                90,
                10,
                vec![u8::try_from(i).expect("below 256"); SHARD_PAYLOAD],
            )
        })
        .collect();
    let shard_refs: Vec<(u8, u16, u16, u16, &[u8])> = shards_owned
        .iter()
        .map(|(b, i, d, p, data)| (*b, *i, *d, *p, data.as_slice()))
        .collect();
    group.throughput(Throughput::Bytes((100 * SHARD_PAYLOAD) as u64));
    group.bench_function("frame_100_shards", |b| {
        let sealer = BenchSealer::new(key);
        let mut buf = Vec::with_capacity(SHARD_PAYLOAD + usize::from(ShardHeader::LEN) + TAG_LEN);
        b.iter(|| {
            let mut total = 0usize;
            sealer.seal_media_batch(StreamId::VIDEO_LEFT, 1, &shard_refs, &mut buf, |_, pkt| {
                total += pkt.len();
            });
            black_box(total)
        });
    });

    bench_open_cases(&mut group, key, &body);
    group.finish();
}

fn bench_open_cases(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    key: [u8; 32],
    body: &[u8],
) {
    let sealed_64: Vec<Vec<u8>> = {
        let sealer = BenchSealer::new(key);
        (0..64)
            .map(|_| {
                let mut buf = Vec::with_capacity(SHARD_PAYLOAD + 64);
                sealer.seal_packet(StreamId::INPUT, body, &mut buf);
                buf
            })
            .collect()
    };
    group.throughput(Throughput::Bytes((64 * SHARD_PAYLOAD) as u64));
    group.bench_function("open_64x1200b", |b| {
        b.iter_batched(
            || (BenchOpener::new(key), sealed_64.clone()),
            |(mut opener, mut pkts)| {
                let mut total = 0usize;
                for pkt in &mut pkts {
                    let (_, payload) = opener.open(pkt).expect("valid datagram");
                    total += payload.len();
                }
                black_box(total)
            },
            BatchSize::SmallInput,
        );
    });

    let sealed_gap_100: Vec<Vec<u8>> = {
        let sealer = BenchSealer::new(key);
        let mut out = Vec::with_capacity(64);
        let mut scratch = Vec::with_capacity(SHARD_PAYLOAD + 64);
        for _ in 0..64 {
            let mut buf = Vec::with_capacity(SHARD_PAYLOAD + 64);
            sealer.seal_packet(StreamId::INPUT, body, &mut buf);
            out.push(buf);
            for _ in 0..99 {
                sealer.seal_packet(StreamId::INPUT, &[], &mut scratch);
            }
        }
        out
    };
    group.throughput(Throughput::Elements(64));
    group.bench_function("open_64_gap_100", |b| {
        b.iter_batched(
            || (BenchOpener::new(key), sealed_gap_100.clone()),
            |(mut opener, mut pkts)| {
                let mut total = 0usize;
                for pkt in &mut pkts {
                    let (_, payload) = opener.open(pkt).expect("valid datagram");
                    total += payload.len();
                }
                black_box(total)
            },
            BatchSize::SmallInput,
        );
    });

    let sealed_rollover: [Vec<u8>; 2] = {
        let sealer = BenchSealer::with_start_counter(key, EPOCH_SIZE - 1);
        let mut a = Vec::with_capacity(SHARD_PAYLOAD + 64);
        let mut b = Vec::with_capacity(SHARD_PAYLOAD + 64);
        sealer.seal_packet(StreamId::INPUT, body, &mut a);
        sealer.seal_packet(StreamId::INPUT, body, &mut b);
        [a, b]
    };
    group.throughput(Throughput::Elements(2));
    group.bench_function("open_epoch_rollover", |b| {
        b.iter_batched(
            || (BenchOpener::new(key), sealed_rollover.clone()),
            |(mut opener, mut pkts)| {
                let mut total = 0usize;
                for pkt in &mut pkts {
                    let (_, payload) = opener.open(pkt).expect("valid datagram");
                    total += payload.len();
                }
                black_box(total)
            },
            BatchSize::SmallInput,
        );
    });
}

fn bench_reassembly_ordered(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    name: &str,
    bytes: u64,
    shards: &[(ShardHeader, Vec<u8>)],
) {
    let start = Instant::now();
    let deadline = Duration::from_millis(100);
    group.throughput(Throughput::Bytes(bytes));
    group.bench_function(name, |b| {
        let mut reassembler = BenchReassembler::new(deadline, 2);
        let mut frame_index = 1u32;
        let mut counter = 1u64;
        b.iter(|| {
            let mut delivered = 0;
            for (h, payload) in shards {
                let mut header = *h;
                header.frame_index = frame_index;
                header.counter = counter;
                counter += 1;
                delivered += reassembler.push(&header, payload, start, 1).0;
            }
            assert_eq!(delivered, 1);
            frame_index = frame_index.wrapping_add(1);
            black_box(delivered)
        });
    });
}

fn bench_reassembly_reordered(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    name: &str,
    bytes: u64,
    stride: u64,
    shards: &[(u64, ShardHeader, Vec<u8>)],
) {
    let start = Instant::now();
    let deadline = Duration::from_millis(100);
    group.throughput(Throughput::Bytes(bytes));
    group.bench_function(name, |b| {
        let mut reassembler = BenchReassembler::new(deadline, 2);
        let mut frame_index = 1u32;
        let mut base_counter = 1u64;
        b.iter(|| {
            let mut delivered = 0;
            for (offset, h, payload) in shards {
                let mut header = *h;
                header.frame_index = frame_index;
                header.counter = base_counter + *offset;
                delivered += reassembler.push(&header, payload, start, 1).0;
            }
            assert_eq!(delivered, 1);
            base_counter += stride;
            frame_index = frame_index.wrapping_add(1);
            black_box(delivered)
        });
    });
}

fn bench_reassembly(c: &mut Criterion) {
    let mut group = c.benchmark_group("reassembly");

    let shards_100k = encode_frame_shards(100_000, 0.1);
    let shards_500k = encode_frame_shards(500_000, 0.1);

    let shards_100k_loss5: Vec<(ShardHeader, Vec<u8>)> = shards_100k
        .iter()
        .enumerate()
        .filter(|(i, _)| !matches!(i, 5 | 25 | 45 | 65))
        .map(|(_, s)| s.clone())
        .collect();

    let shards_100k_reordered: Vec<(u64, ShardHeader, Vec<u8>)> = {
        let mut indexed: Vec<(u64, ShardHeader, Vec<u8>)> = shards_100k
            .iter()
            .enumerate()
            .map(|(i, (h, p))| (i as u64, *h, p.clone()))
            .collect();
        for chunk in indexed.chunks_mut(8) {
            chunk.reverse();
        }
        indexed
    };

    let shards_500k_reordered_loss: Vec<(u64, ShardHeader, Vec<u8>)> = {
        let mut indexed: Vec<(u64, ShardHeader, Vec<u8>)> = shards_500k
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 33 != 10)
            .map(|(i, (h, p))| (i as u64, *h, p.clone()))
            .collect();
        for chunk in indexed.chunks_mut(8) {
            chunk.reverse();
        }
        indexed
    };

    bench_reassembly_ordered(&mut group, "lossless_100k", 100_000, &shards_100k);
    bench_reassembly_ordered(&mut group, "lossless_500k", 500_000, &shards_500k);
    bench_reassembly_ordered(&mut group, "loss_5pct_100k", 100_000, &shards_100k_loss5);
    bench_reassembly_reordered(
        &mut group,
        "reordered_100k",
        100_000,
        shards_100k.len() as u64,
        &shards_100k_reordered,
    );
    bench_reassembly_reordered(
        &mut group,
        "reordered_loss_500k",
        500_000,
        shards_500k.len() as u64,
        &shards_500k_reordered_loss,
    );

    group.finish();
}

fn bench_loss_tracker(c: &mut Criterion) {
    let mut group = c.benchmark_group("loss_tracker");

    group.throughput(Throughput::Elements(1000));
    group.bench_function("record_in_order_1000", |b| {
        let mut tracker = BenchLossTracker::new();
        let mut counter = 0u64;
        b.iter(|| {
            for _ in 0..1000 {
                tracker.record(counter);
                counter += 1;
            }
            black_box(counter)
        });
    });

    group.throughput(Throughput::Elements(100));
    group.bench_function("record_gap_100_x100", |b| {
        let mut tracker = BenchLossTracker::new();
        let mut counter = 0u64;
        b.iter(|| {
            for _ in 0..100 {
                counter += 100;
                tracker.record(counter);
            }
            black_box(counter)
        });
    });

    group.throughput(Throughput::Elements(400));
    group.bench_function("report_400", |b| {
        let mut tracker = BenchLossTracker::new();
        let mut counter = 0u64;
        b.iter(|| {
            for i in 0..400u64 {
                if i % 20 != 7 {
                    tracker.record(counter + i);
                }
            }
            counter += 400;
            black_box(tracker.report())
        });
    });

    group.finish();
}

fn bench_congestion(c: &mut Criterion) {
    let mut group = c.benchmark_group("congestion");

    group.bench_function("frame_cycle_100_shards", |b| {
        let mut congestion = BenchCongestion::new();
        let mut counter = 0u64;
        let mut time_us = 0u32;
        let mut now_ns = 0u64;
        let mut samples = Vec::with_capacity(32);
        let bounds = (20e6, 150e6);
        b.iter(|| {
            samples.clear();
            for i in 0..100u32 {
                let send_us = time_us.wrapping_add(i * 30);
                congestion.sent(counter, send_us, 1242, false);
                if i % 4 == 0 {
                    samples.push(ReceiveSample {
                        counter,
                        time_us: send_us.wrapping_add(2_000),
                    });
                }
                counter += 1;
            }
            congestion.received(&samples);
            let report = LossReport {
                highest_counter: counter - 1,
                bitmap: vec![0xff; 13],
            };
            now_ns += 11_111_000;
            time_us = time_us.wrapping_add(11_111);
            congestion.lost(&report, now_ns);
            black_box(congestion.update(now_ns, bounds))
        });
    });

    group.bench_function("loss_rate_100_reports", |b| {
        let mut congestion = BenchCongestion::new();
        let mut now_ns = 0u64;
        let mut highest = 100u64;
        for _ in 0..100 {
            let report = LossReport {
                highest_counter: highest,
                bitmap: vec![0xfe; 13],
            };
            congestion.lost(&report, now_ns);
            now_ns += 10_000_000;
            highest += 100;
        }
        b.iter(|| black_box(congestion.loss(black_box(now_ns))));
    });

    group.finish();
}

fn bench_parity(c: &mut Criterion) {
    let mut group = c.benchmark_group("parity");
    for (name, data, loss) in [
        ("0pct_58", 58u16, 0.0f64),
        ("1pct_58", 58, 0.01),
        ("5pct_84", 84, 0.05),
        ("15pct_200", 200, 0.15),
    ] {
        group.bench_function(name, |b| {
            b.iter(|| black_box(parity_count(0.05, 0.5, black_box(data), black_box(loss))));
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_seal,
    bench_reassembly,
    bench_loss_tracker,
    bench_congestion,
    bench_parity
);
criterion_main!(benches);
