use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use kestrel_encode::QpRamp;
use kestrel_encode::bench_support::{
    append_av1_without_padding, append_h265_without_filler, write_qp_ramp_row,
};

/// Builds a synthetic Annex B payload of `payload_len` bytes containing realistic zero runs
/// and emulation-prevention sequences (`00 00 03`), never forming an accidental `00 00 01`.
fn h265_payload(payload_len: usize, seed: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload_len);
    let mut state = seed | 1;
    let mut zeros = 0_u32;
    while out.len() < payload_len {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let byte = if state.trailing_zeros() >= 5 {
            0
        } else {
            (state & 0xff) as u8
        };
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
            if out.len() == payload_len {
                break;
            }
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn h265_nal(start_code: &[u8], nal_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(start_code.len() + 2 + payload.len());
    out.extend_from_slice(start_code);
    out.push(nal_type << 1);
    out.push(1);
    out.extend_from_slice(payload);
    out
}

fn h265_filler(start_code: &[u8], payload_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(start_code.len() + 3 + payload_len);
    out.extend_from_slice(start_code);
    out.push(38 << 1);
    out.push(1);
    out.resize(out.len() + payload_len, 0xff);
    out.push(0x80);
    out
}

fn encode_leb128(mut value: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = u8::try_from(value & 0x7f).expect("masked to 7 bits");
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn av1_obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 8 + payload.len());
    out.push((obu_type << 3) | 0b10);
    encode_leb128(payload.len(), &mut out);
    out.extend_from_slice(payload);
    out
}

fn h265_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("h265_append_without_filler");

    for size in [100_000_usize, 500_000_usize] {
        let payload = h265_payload(size, 0x1234_5678);
        let no_filler = h265_nal(&[0, 0, 0, 1], 1, &payload);
        let mut out = Vec::with_capacity(no_filler.len());
        group.throughput(Throughput::Bytes(no_filler.len() as u64));
        group.bench_function(format!("no_filler_{}k", size / 1000), |b| {
            b.iter(|| {
                out.clear();
                append_h265_without_filler(black_box(&no_filler), &mut out);
                black_box(out.len())
            });
        });
    }

    // RADV CBR pattern: 150 KB slice followed by 250 KB filler NAL.
    let slice_payload = h265_payload(150_000, 0x9abc_def0);
    let mut cbr_stream = h265_nal(&[0, 0, 0, 1], 1, &slice_payload);
    cbr_stream.extend_from_slice(&h265_filler(&[0, 0, 1], 250_000));
    let mut out = Vec::with_capacity(cbr_stream.len());
    group.throughput(Throughput::Bytes(cbr_stream.len() as u64));
    group.bench_function("cbr_150k_slice_250k_filler", |b| {
        b.iter(|| {
            out.clear();
            append_h265_without_filler(black_box(&cbr_stream), &mut out);
            black_box(out.len())
        });
    });

    // Mixed multi-NAL stream (IDR + slices + interspersed filler, 3-byte and 4-byte start codes).
    let mut mixed = Vec::new();
    mixed.extend_from_slice(&h265_nal(&[0, 0, 0, 1], 32, &[0xaa; 24]));
    mixed.extend_from_slice(&h265_nal(&[0, 0, 0, 1], 33, &[0xbb; 48]));
    mixed.extend_from_slice(&h265_nal(&[0, 0, 0, 1], 34, &[0xcc; 16]));
    for i in 0..4_u32 {
        let p = h265_payload(40_000, 100 + i);
        mixed.extend_from_slice(&h265_nal(&[0, 0, 0, 1], 19, &p));
        mixed.extend_from_slice(&h265_filler(&[0, 0, 1], 20_000));
    }
    let mut out = Vec::with_capacity(mixed.len());
    group.throughput(Throughput::Bytes(mixed.len() as u64));
    group.bench_function("mixed_multi_nal_240k", |b| {
        b.iter(|| {
            out.clear();
            append_h265_without_filler(black_box(&mixed), &mut out);
            black_box(out.len())
        });
    });

    group.finish();
}

fn av1_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("av1_append_without_padding");

    for size in [100_000_usize, 500_000_usize] {
        let mut no_padding = av1_obu(1, &[0x11; 16]);
        no_padding.extend_from_slice(&av1_obu(6, &vec![0x5a; size]));
        let mut out = Vec::with_capacity(no_padding.len());
        group.throughput(Throughput::Bytes(no_padding.len() as u64));
        group.bench_function(format!("no_padding_{}k", size / 1000), |b| {
            b.iter(|| {
                out.clear();
                append_av1_without_padding(black_box(&no_padding), &mut out);
                black_box(out.len())
            });
        });
    }

    let mut with_padding = av1_obu(6, &vec![0x5a; 150_000]);
    with_padding.extend_from_slice(&av1_obu(15, &vec![0; 250_000]));
    let mut out = Vec::with_capacity(with_padding.len());
    group.throughput(Throughput::Bytes(with_padding.len() as u64));
    group.bench_function("150k_frame_250k_padding", |b| {
        b.iter(|| {
            out.clear();
            append_av1_without_padding(black_box(&with_padding), &mut out);
            black_box(out.len())
        });
    });

    let mut many_obus = Vec::new();
    for _ in 0..8 {
        many_obus.extend_from_slice(&av1_obu(5, &[0x22; 32]));
        many_obus.extend_from_slice(&av1_obu(4, &vec![0x33; 20_000]));
        many_obus.extend_from_slice(&av1_obu(15, &vec![0; 10_000]));
    }
    let mut out = Vec::with_capacity(many_obus.len());
    group.throughput(Throughput::Bytes(many_obus.len() as u64));
    group.bench_function("many_obus_240k", |b| {
        b.iter(|| {
            out.clear();
            append_av1_without_padding(black_box(&many_obus), &mut out);
            black_box(out.len())
        });
    });

    group.finish();
}

fn qp_ramp_benches(c: &mut Criterion) {
    let ramp = QpRamp {
        center: [0.46, 0.52],
        reach: [0.15, 0.15],
        length: 0.25,
        most: 10,
    };
    let mut group = c.benchmark_group("qp_ramp");

    let mut row_135 = vec![0_i16; 135];
    group.throughput(Throughput::Elements(135));
    group.bench_function("write_row_135_blocks", |b| {
        b.iter(|| {
            write_qp_ramp_row(
                black_box(&ramp),
                &mut row_135,
                black_box(42),
                (16, 16),
                (2160, 2160),
                black_box(10),
            );
            black_box(row_135[0])
        });
    });

    // Full 2160x2160 map at 16x16 blocks (135x135) and at 64x64 CTBs (34x34).
    let mut map_16 = vec![0_i16; 135 * 135];
    group.throughput(Throughput::Elements((135 * 135) as u64));
    group.bench_function("write_map_2160_16x16", |b| {
        b.iter(|| {
            let ramp = black_box(ramp);
            for (r, row) in map_16.as_chunks_mut::<135>().0.iter_mut().enumerate() {
                let block_row = u32::try_from(r).expect("fits u32");
                write_qp_ramp_row(&ramp, row, block_row, (16, 16), (2160, 2160), 10);
            }
            black_box(map_16[0])
        });
    });

    let mut map_64 = vec![0_i16; 34 * 34];
    group.throughput(Throughput::Elements((34 * 34) as u64));
    group.bench_function("write_map_2160_64x64", |b| {
        b.iter(|| {
            let ramp = black_box(ramp);
            for (r, row) in map_64.as_chunks_mut::<34>().0.iter_mut().enumerate() {
                let block_row = u32::try_from(r).expect("fits u32");
                write_qp_ramp_row(&ramp, row, block_row, (64, 64), (2160, 2160), 10);
            }
            black_box(map_64[0])
        });
    });

    group.finish();
}

criterion_group!(benches, h265_benches, av1_benches, qp_ramp_benches);
criterion_main!(benches);
