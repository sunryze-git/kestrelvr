use std::hint::black_box;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use kestrel_fec::{Config, Decoder, Encoder, LENGTH_PREFIX, ReusableEncoder};

const FRAME_SIZES: [usize; 3] = [100_000, 250_000, 500_000];
const PARITY_RATIO: f32 = 0.1;

fn frame(size: usize) -> Vec<u8> {
    let mut frame: Vec<u8> = (0..size)
        .map(|i| u8::try_from(i * 31 % 251).expect("below 251"))
        .collect();
    let prefix = u32::try_from(size).expect("frame fits a u32");
    frame[..LENGTH_PREFIX].copy_from_slice(&prefix.to_le_bytes());
    frame
}

fn throughput(c: &mut Criterion) {
    let config = Config::new(1200, 256).expect("valid config");
    let encoder = Encoder::new(config);
    let mut reusable_encoder = ReusableEncoder::new(config);
    let mut reusable_lossless_decoder = Decoder::new(config);
    let mut reusable_lossy_decoder = Decoder::new(config);
    let mut group = c.benchmark_group("fec");
    for size in FRAME_SIZES {
        let frame = frame(size);
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(format!("encode_{}k", size / 1000), |b| {
            b.iter(|| encoder.encode(&frame, PARITY_RATIO).expect("encodes"));
        });
        group.bench_function(format!("reusable_encode_{}k", size / 1000), |b| {
            b.iter(|| {
                let batch = reusable_encoder
                    .encode(&frame, PARITY_RATIO)
                    .expect("encodes");
                for shard in &batch {
                    black_box(shard);
                }
            });
        });

        let all_shards = encoder.encode(&frame, PARITY_RATIO).expect("encodes");

        // All data shards arrive intact: no parity recovery needed.
        let lossless: Vec<_> = all_shards
            .iter()
            .filter(|shard| shard.index < shard.data_count)
            .cloned()
            .collect();
        group.bench_function(format!("decode_lossless_{}k", size / 1000), |b| {
            b.iter_batched(
                || lossless.clone(),
                |shards| {
                    let mut decoder = Decoder::new(config);
                    shards
                        .into_iter()
                        .find_map(|shard| decoder.push(shard).expect("valid shard"))
                        .expect("frame recovers")
                },
                BatchSize::LargeInput,
            );
        });
        group.bench_function(format!("reusable_decode_lossless_{}k", size / 1000), |b| {
            b.iter(|| {
                reusable_lossless_decoder.reset();
                for shard in &lossless {
                    if let Some(recovered) = reusable_lossless_decoder
                        .push_ref(shard.as_shard_ref())
                        .expect("valid shard")
                    {
                        black_box(recovered);
                        return;
                    }
                }
                panic!("frame did not recover");
            });
        });

        // Dropping the first data shard of every block forces parity decoding.
        let lossy: Vec<_> = all_shards
            .into_iter()
            .filter(|shard| shard.index != 0)
            .collect();
        group.bench_function(format!("decode_lossy_{}k", size / 1000), |b| {
            b.iter_batched(
                || lossy.clone(),
                |shards| {
                    let mut decoder = Decoder::new(config);
                    shards
                        .into_iter()
                        .find_map(|shard| decoder.push(shard).expect("valid shard"))
                        .expect("frame recovers")
                },
                BatchSize::LargeInput,
            );
        });
        group.bench_function(format!("reusable_decode_lossy_{}k", size / 1000), |b| {
            b.iter(|| {
                reusable_lossy_decoder.reset();
                for shard in &lossy {
                    if let Some(recovered) = reusable_lossy_decoder
                        .push_ref(shard.as_shard_ref())
                        .expect("valid shard")
                    {
                        black_box(recovered);
                        return;
                    }
                }
                panic!("frame did not recover");
            });
        });
    }
    group.finish();
}

criterion_group!(benches, throughput);
criterion_main!(benches);
