use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
#[cfg(all(feature = "v4l2", target_os = "linux"))]
use kestrel_decode::bench_support::V4l2Harness;
use kestrel_decode::bench_support::{
    MediaCodecHarness, PlanarSource, fill_nv12_from_yuv420p, fill_p010_from_yuv420p10le,
    h265_sps_visible_size,
};
use kestrel_decode::{Codec, Nv12Planes, P010Planes, contains_keyframe};

const BITSTREAM_SIZES: [usize; 2] = [100_000, 500_000];

/// Sample H.265 SPS with conformance window (2164x2162 coded as 2168x2168).
const CROPPED_SPS: [u8; 45] = [
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x96, 0xa0, 0x01, 0x0f, 0x20, 0x02, 0x1e, 0x77, 0x26, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0,
    0x5a, 0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x32, 0x10,
];

/// Deterministic pseudo-CABAC payload without accidental `00 00 01` start codes.
fn fill_emulation_safe(buf: &mut [u8]) {
    let mut state: u32 = 0x1234_5678;
    let mut zeros = 0u32;
    for byte in buf {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let mut b = (state >> 24) as u8;
        if zeros >= 2 && b <= 3 {
            b = 3;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        *byte = b;
    }
}

fn make_h265_pframe(size: usize) -> Vec<u8> {
    let mut data = vec![0u8; size];
    // AUD + TRAIL_R slice header followed by payload.
    data[..11].copy_from_slice(&[0, 0, 0, 1, 35 << 1, 1, 0x50, 0, 0, 1, 1 << 1]);
    fill_emulation_safe(&mut data[11..]);
    data
}

fn make_h265_keyframe(size: usize) -> Vec<u8> {
    let mut data = vec![0u8; size];
    let prefix = [
        0,
        0,
        0,
        1,
        35 << 1,
        1,
        0x50,
        0,
        0,
        1,
        0x40,
        1,
        9,
        9,
        0,
        0,
        1,
    ];
    let mut pos = 0;
    data[pos..pos + prefix.len()].copy_from_slice(&prefix);
    pos += prefix.len();
    data[pos..pos + CROPPED_SPS.len()].copy_from_slice(&CROPPED_SPS);
    pos += CROPPED_SPS.len();
    let idr = [0, 0, 1, 19 << 1, 1];
    data[pos..pos + idr.len()].copy_from_slice(&idr);
    pos += idr.len();
    fill_emulation_safe(&mut data[pos..]);
    data
}

fn make_h264_pframe(size: usize) -> Vec<u8> {
    let mut data = vec![0u8; size];
    data[..10].copy_from_slice(&[0, 0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x41]);
    fill_emulation_safe(&mut data[10..]);
    data
}

fn make_av1_temporal_unit(size: usize, keyframe: bool) -> Vec<u8> {
    let mut data = Vec::with_capacity(size);
    // Temporal delimiter (size 0).
    data.extend_from_slice(&[0x12, 0x00]);
    if keyframe {
        // Sequence header (size 2).
        data.extend_from_slice(&[0x0a, 0x02, 0x00, 0x00]);
    }
    // Frame OBU with LEB128 payload size.
    let payload_len = size.saturating_sub(data.len() + 6);
    data.push(0x32); // OBU_FRAME | has_size
    let mut rem = payload_len;
    loop {
        let mut byte = u8::try_from(rem & 0x7f).expect("7-bit value fits u8");
        rem >>= 7;
        if rem != 0 {
            byte |= 0x80;
        }
        data.push(byte);
        if rem == 0 {
            break;
        }
    }
    let first_byte = if keyframe { 0x10 } else { 0x30 };
    data.push(first_byte);
    data.resize(data.len() + payload_len.saturating_sub(1), 0x55);
    data
}

fn bench_bitstream(c: &mut Criterion) {
    let mut group = c.benchmark_group("bitstream");
    for size in BITSTREAM_SIZES {
        let label = format!("{}k", size / 1000);
        let h265_p = make_h265_pframe(size);
        let h265_k = make_h265_keyframe(size);
        let h264_p = make_h264_pframe(size);
        let av1_k = make_av1_temporal_unit(size, true);
        let av1_p = make_av1_temporal_unit(size, false);

        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(format!("annexb_h265_pframe_{label}"), |b| {
            b.iter(|| contains_keyframe(Codec::H265, black_box(&h265_p)));
        });
        group.bench_function(format!("annexb_h264_pframe_{label}"), |b| {
            b.iter(|| contains_keyframe(Codec::H264, black_box(&h264_p)));
        });
        group.bench_function(format!("annexb_h265_keyframe_{label}"), |b| {
            b.iter(|| contains_keyframe(Codec::H265, black_box(&h265_k)));
        });
        group.bench_function(format!("h265_sps_pframe_{label}"), |b| {
            b.iter(|| h265_sps_visible_size(black_box(&h265_p)));
        });
        group.bench_function(format!("h265_sps_keyframe_{label}"), |b| {
            b.iter(|| h265_sps_visible_size(black_box(&h265_k)));
        });
        group.bench_function(format!("obu_av1_keyframe_{label}"), |b| {
            b.iter(|| contains_keyframe(Codec::Av1, black_box(&av1_k)));
        });
        group.bench_function(format!("obu_av1_pframe_{label}"), |b| {
            b.iter(|| contains_keyframe(Codec::Av1, black_box(&av1_p)));
        });
    }
    group.finish();
}

fn bench_plane_conversion(c: &mut Criterion) {
    let mut group = c.benchmark_group("plane_convert");
    for (label, width, height) in [
        ("1832x1920", 1832usize, 1920usize),
        ("2704x2704", 2704, 2704),
    ] {
        let chroma_w = width / 2;
        let chroma_h = height / 2;

        // 8-bit YUV420P -> NV12 (recycled output buffers, steady state).
        let y_stride = width.next_multiple_of(64);
        let c_stride = chroma_w.next_multiple_of(64);
        let y: Vec<u8> = (0..y_stride * height)
            .map(|i| i.wrapping_mul(31).to_le_bytes()[0])
            .collect();
        let u: Vec<u8> = (0..c_stride * chroma_h)
            .map(|i| i.wrapping_mul(17).to_le_bytes()[0])
            .collect();
        let v: Vec<u8> = (0..c_stride * chroma_h)
            .map(|i| i.wrapping_mul(29).to_le_bytes()[0])
            .collect();
        let nv12_src = PlanarSource {
            y: &y,
            y_stride,
            u: &u,
            u_stride: c_stride,
            v: &v,
            v_stride: c_stride,
            width,
            chroma_width: chroma_w,
            height,
        };
        let mut nv12 = Nv12Planes::default();
        fill_nv12_from_yuv420p(&nv12_src, &mut nv12);
        let nv12_bytes = (width * height * 3 / 2) as u64;
        group.throughput(Throughput::Bytes(nv12_bytes));
        group.bench_function(format!("fill_nv12_{label}"), |b| {
            b.iter(|| {
                fill_nv12_from_yuv420p(black_box(&nv12_src), black_box(&mut nv12));
            });
        });

        // 10-bit YUV420P10LE -> P010 (recycled output buffers, steady state).
        let y10_stride = (width * 2).next_multiple_of(64);
        let c10_stride = (chroma_w * 2).next_multiple_of(64);
        let y10: Vec<u8> = (0..y10_stride * height)
            .map(|i| i.wrapping_mul(37).to_le_bytes()[0])
            .collect();
        let u10: Vec<u8> = (0..c10_stride * chroma_h)
            .map(|i| i.wrapping_mul(19).to_le_bytes()[0])
            .collect();
        let v10: Vec<u8> = (0..c10_stride * chroma_h)
            .map(|i| i.wrapping_mul(23).to_le_bytes()[0])
            .collect();
        let p010_src = PlanarSource {
            y: &y10,
            y_stride: y10_stride,
            u: &u10,
            u_stride: c10_stride,
            v: &v10,
            v_stride: c10_stride,
            width,
            chroma_width: chroma_w,
            height,
        };
        let mut p010 = P010Planes::default();
        fill_p010_from_yuv420p10le(&p010_src, &mut p010);
        let p010_bytes = (width * height * 3) as u64;
        group.throughput(Throughput::Bytes(p010_bytes));
        group.bench_function(format!("fill_p010_{label}"), |b| {
            b.iter(|| {
                fill_p010_from_yuv420p10le(black_box(&p010_src), black_box(&mut p010));
            });
        });
    }
    group.finish();
}

fn bench_state_machines(c: &mut Criterion) {
    let mut group = c.benchmark_group("state_machine");
    // 512-byte H.265 P-frame without fake-device error marker bytes (0xbb..=0xee).
    let mut trail = vec![0xaa; 512];
    trail[..6].copy_from_slice(&[0, 0, 0, 1, 1 << 1, 1]);

    let mut mc = MediaCodecHarness::new(0);
    group.bench_function("mediacodec_fake_decode_step", |b| {
        b.iter(|| black_box(mc.step(black_box(&trail))));
    });
    let mut mc_held = MediaCodecHarness::new(1);
    mc_held.step(&trail);
    group.bench_function("mediacodec_fake_decode_held1", |b| {
        b.iter(|| black_box(mc_held.step(black_box(&trail))));
    });

    #[cfg(all(feature = "v4l2", target_os = "linux"))]
    {
        let mut v4l2 = V4l2Harness::new(0);
        group.bench_function("v4l2_fake_decode_step", |b| {
            b.iter(|| black_box(v4l2.step(black_box(&trail))));
        });
        let mut v4l2_held = V4l2Harness::new(1);
        v4l2_held.step(&trail);
        group.bench_function("v4l2_fake_decode_held1", |b| {
            b.iter(|| black_box(v4l2_held.step(black_box(&trail))));
        });
        let mut v4l2_poll = V4l2Harness::new(1);
        v4l2_poll.step(&trail);
        group.bench_function("v4l2_fake_poll_held", |b| {
            b.iter(|| {
                let d = v4l2_poll.step(black_box(&trail));
                let p = v4l2_poll.release_and_poll();
                black_box(d + p)
            });
        });
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_bitstream,
    bench_plane_conversion,
    bench_state_machines
);
criterion_main!(benches);
