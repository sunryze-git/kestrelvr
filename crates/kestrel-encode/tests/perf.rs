//! Headless Vulkan encode and view-scaler latency benchmarks.
//!
//! Ignored by default because they require a GPU with Vulkan Video H.265 and AV1 encode.
//! Run in release mode for realistic numbers:
//! `nix develop --command cargo test --release -p kestrel-encode --test perf -- --ignored --nocapture`

#[allow(dead_code, reason = "shared test helpers")]
mod support;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use ash::vk;
use kestrel_encode::{
    AlphaBand, BitDepth, Codec, Config, Device, Encoder, InputImage, QpRamp, RateControl,
    RateControlMode, ViewBuffer, ViewCrop, ViewScaler, ViewSource,
};
use kestrel_foveation::{Axis, Foveation};
use support::Upload;

const SWAPCHAIN_LEN: usize = 4;
const WARMUP_FRAMES: usize = 20;
const BENCH_FRAMES: usize = 120;
const VIEW_FRAMES: usize = 200;

fn fill_pattern(pixels: &mut [u8], width: usize, seed: usize) {
    for (idx, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (col, row) = (idx % width, idx / width);
        let hash =
            (col.wrapping_mul(2_654_435_761) ^ row.wrapping_mul(40_503) ^ seed.wrapping_mul(977))
                .wrapping_mul(2_246_822_519);
        let noise = hash.to_le_bytes()[2];
        let checker = if ((col + seed * 3) / 16 + row / 16).is_multiple_of(2) {
            180_u8
        } else {
            40_u8
        };
        let red = noise.wrapping_add(checker) / 2;
        let green = u8::try_from((col + row + seed * 5) & 0xff).expect("masked to u8");
        let blue = checker;
        let alpha = u8::try_from((col.wrapping_mul(3) + row) & 0xff).expect("masked to u8");
        *pixel = [red, green, blue, alpha];
    }
}

fn percentile(sorted: &[f64], pct: usize) -> f64 {
    sorted[(sorted.len() - 1) * pct / 100]
}

fn summarize(label: &str, values_us: &mut [f64]) {
    values_us.sort_by(f64::total_cmp);
    #[expect(clippy::cast_precision_loss, reason = "sample count is small")]
    let mean = values_us.iter().sum::<f64>() / values_us.len() as f64;
    println!(
        "  {label:<14} mean {mean:7.1} us | p50 {:7.1} | p95 {:7.1} | p99 {:7.1} | max {:7.1}",
        percentile(values_us, 50),
        percentile(values_us, 95),
        percentile(values_us, 99),
        percentile(values_us, 100),
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "benchmark case parameters are explicit"
)]
fn bench_encode_case(
    device: &Arc<Device>,
    name: &str,
    src_extent: vk::Extent2D,
    format: vk::Format,
    config: Config,
    foveation: Option<Foveation>,
    alpha: bool,
    qp_ramp: Option<QpRamp>,
    rotating_images: bool,
) {
    let mut encoder = Encoder::new(Arc::clone(device), 0, config).expect("create encoder");
    let count = if rotating_images { SWAPCHAIN_LEN } else { 1 };
    let mut uploads: Vec<Upload> = (0..count)
        .map(|i| {
            let mut u = Upload::new(device, src_extent.width, src_extent.height, format);
            fill_pattern(u.pixels(), src_extent.width as usize, i);
            u.copy();
            u
        })
        .collect();

    let mut total_us = Vec::with_capacity(BENCH_FRAMES);
    let mut convert_us = Vec::with_capacity(BENCH_FRAMES);
    let mut encode_us = Vec::with_capacity(BENCH_FRAMES);
    let mut cpu_us = Vec::with_capacity(BENCH_FRAMES);
    let mut bytes_sum = 0_usize;

    for frame_idx in 0..(WARMUP_FRAMES + BENCH_FRAMES) {
        let upload = &mut uploads[frame_idx % count];
        let input = InputImage {
            foveation,
            alpha,
            qp_ramp,
            ..upload.input()
        };
        // SAFETY: each upload image is live, in SHADER_READ_ONLY_OPTIMAL, and owned by the
        // compute queue family.
        let frame = unsafe { encoder.encode(&input) }.expect("encode frame");
        if frame_idx >= WARMUP_FRAMES {
            let t = frame.timing.total.as_secs_f64() * 1e6;
            let c = frame
                .timing
                .gpu_convert
                .map_or(0.0, |d| d.as_secs_f64() * 1e6);
            let e = frame
                .timing
                .gpu_encode
                .map_or(0.0, |d| d.as_secs_f64() * 1e6);
            total_us.push(t);
            convert_us.push(c);
            encode_us.push(e);
            cpu_us.push((t - c - e).max(0.0));
            bytes_sum += frame.data.len();
        }
    }

    println!(
        "\n[encode] {name} (avg frame {} B, {} swapchain imgs)",
        bytes_sum / BENCH_FRAMES,
        count
    );
    summarize("total", &mut total_us);
    summarize("gpu_convert", &mut convert_us);
    summarize("gpu_encode", &mut encode_us);
    summarize("host_overhead", &mut cpu_us);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video encode; run in --release with -- --ignored --nocapture"]
#[expect(
    clippy::too_many_lines,
    reason = "lists all GPU encode benchmark scenarios in one table"
)]
fn bench_gpu_encode_pipeline() {
    let device = Device::new().expect("Vulkan Video encode device");

    // Report memory types available on this physical device.
    // SAFETY: physical_device belongs to instance.
    let mem_props = unsafe {
        device
            .instance()
            .get_physical_device_memory_properties(device.physical_device())
    };
    println!("=== Device Memory Types ===");
    for i in 0..mem_props.memory_type_count {
        let mt = mem_props.memory_types[i as usize];
        println!(
            "  type {i}: heap {} flags {:?}",
            mt.heap_index, mt.property_flags
        );
    }

    // Check which memory type RADV allows for VIDEO_ENCODE_DST_KHR bitstreams.
    let probe_buf_info = vk::BufferCreateInfo::default()
        .size(1024 * 1024)
        .usage(vk::BufferUsageFlags::VIDEO_ENCODE_DST_KHR)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    // SAFETY: valid create info on live device; buffer is destroyed immediately.
    let bitstream_reqs = unsafe {
        let buf = device
            .device()
            .create_buffer(&probe_buf_info, None)
            .expect("probe buffer");
        let reqs = device.device().get_buffer_memory_requirements(buf);
        device.device().destroy_buffer(buf, None);
        reqs
    };
    let cached_mask = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED;
    let chosen_bitstream_type = (0..mem_props.memory_type_count).find(|&i| {
        bitstream_reqs.memory_type_bits & (1 << i) != 0
            && mem_props.memory_types[i as usize]
                .property_flags
                .contains(cached_mask)
    });
    println!(
        "  VIDEO_ENCODE_DST_KHR memory_type_bits={:#x}, HOST_CACHED type={chosen_bitstream_type:?}",
        bitstream_reqs.memory_type_bits
    );

    let full = vk::Extent2D {
        width: 2160,
        height: 2160,
    };

    // 1. Native 2160x2160 H.265 8-bit CBR 60 Mbps quality 1 (session defaults), 4 rotating images.
    bench_encode_case(
        &device,
        "h265_8bit_2160_native_60m_q1",
        full,
        vk::Format::R8G8B8A8_UNORM,
        Config {
            width: 2160,
            height: 2160,
            frame_rate: 90,
            max_frame_rate: 90,
            bitrate: 60_000_000,
            rate_control: RateControl {
                mode: RateControlMode::Cbr,
                buffer_frames: 2,
            },
            quality_level: 1,
            codec: Codec::H265,
            bit_depth: BitDepth::Eight,
            alpha_band: None,
            qp_ramp: false,
        },
        None,
        false,
        None,
        true,
    );

    // 2. High-bitrate 200 Mbps CBR (large ~278 KB CBR bitstream with filler).
    bench_encode_case(
        &device,
        "h265_8bit_2160_native_200m_cbr_filler",
        full,
        vk::Format::R8G8B8A8_UNORM,
        Config {
            width: 2160,
            height: 2160,
            frame_rate: 90,
            max_frame_rate: 90,
            bitrate: 200_000_000,
            rate_control: RateControl {
                mode: RateControlMode::Cbr,
                buffer_frames: 1,
            },
            quality_level: 0,
            codec: Codec::H265,
            bit_depth: BitDepth::Eight,
            alpha_band: None,
            qp_ramp: false,
        },
        None,
        false,
        None,
        true,
    );

    // 3. Foveated 2160 -> 1620 (75% medium) H.265 8-bit sRGB + alpha_band + qp_ramp.
    let fov_med = Foveation {
        x: Axis::aligned(2160, 1620, 0.42, 0.15),
        y: Axis::aligned(2160, 1620, 0.52, 0.15),
    };
    let alpha_band = AlphaBand {
        scale: 2,
        top: (1620_u32 + 4).next_multiple_of(16),
        rows: 1620_u32.div_ceil(2).div_ceil(2).next_multiple_of(2),
    };
    let ramp = QpRamp::around_band(&fov_med, 0.25, 8);
    bench_encode_case(
        &device,
        "h265_8bit_2160_to_1620_fov_srgb_alpha_qp",
        full,
        vk::Format::B8G8R8A8_SRGB,
        Config {
            width: 1620,
            height: 1620,
            frame_rate: 90,
            max_frame_rate: 90,
            bitrate: 60_000_000,
            rate_control: RateControl {
                mode: RateControlMode::Cbr,
                buffer_frames: 2,
            },
            quality_level: 1,
            codec: Codec::H265,
            bit_depth: BitDepth::Eight,
            alpha_band: Some(alpha_band),
            qp_ramp: device.quantization_map(),
        },
        Some(fov_med),
        true,
        device.quantization_map().then_some(ramp),
        true,
    );

    // 4. Foveated 2160 -> 1512 (70% strong) H.265 10-bit P010.
    let fov_strong = Foveation {
        x: Axis::aligned(2160, 1512, 0.42, 0.15),
        y: Axis::aligned(2160, 1512, 0.52, 0.15),
    };
    bench_encode_case(
        &device,
        "h265_10bit_2160_to_1512_fov_p010",
        full,
        vk::Format::R8G8B8A8_SRGB,
        Config {
            width: 1512,
            height: 1512,
            frame_rate: 90,
            max_frame_rate: 90,
            bitrate: 60_000_000,
            rate_control: RateControl {
                mode: RateControlMode::Cbr,
                buffer_frames: 2,
            },
            quality_level: 1,
            codec: Codec::H265,
            bit_depth: BitDepth::Ten,
            alpha_band: None,
            qp_ramp: false,
        },
        Some(fov_strong),
        false,
        None,
        true,
    );

    // 5. Foveated 2160 -> 1512 AV1 8-bit (1512 is a multiple of 8).
    if device.av1() {
        bench_encode_case(
            &device,
            "av1_8bit_2160_to_1512_fov",
            full,
            vk::Format::R8G8B8A8_UNORM,
            Config {
                width: 1512,
                height: 1512,
                frame_rate: 90,
                max_frame_rate: 90,
                bitrate: 60_000_000,
                rate_control: RateControl {
                    mode: RateControlMode::Cbr,
                    buffer_frames: 2,
                },
                quality_level: 1,
                codec: Codec::Av1,
                bit_depth: BitDepth::Eight,
                alpha_band: None,
                qp_ramp: false,
            },
            Some(fov_strong),
            false,
            None,
            true,
        );
    }
}

#[test]
#[ignore = "needs a GPU with Vulkan Video encode; run in --release with -- --ignored --nocapture"]
fn bench_gpu_view_scaler() {
    let device = Device::new().expect("Vulkan device");
    let mut scaler = ViewScaler::new(&device).expect("create ViewScaler");
    let full = vk::Extent2D {
        width: 2160,
        height: 2160,
    };

    for (label, format, output) in [
        (
            "view_2160_to_1920x1080_srgb",
            vk::Format::R8G8B8A8_SRGB,
            vk::Extent2D {
                width: 1920,
                height: 1080,
            },
        ),
        (
            "view_2160_to_540x540_srgb_4x",
            vk::Format::R8G8B8A8_SRGB,
            vk::Extent2D {
                width: 540,
                height: 540,
            },
        ),
    ] {
        let uploads: Vec<Upload> = (0..SWAPCHAIN_LEN)
            .map(|i| {
                let mut u = Upload::new(&device, full.width, full.height, format);
                fill_pattern(u.pixels(), full.width as usize, i);
                u.copy();
                u
            })
            .collect();
        let target_len = u64::from(output.width) * u64::from(output.height) * 4;
        let target = ViewBuffer::new(&device, target_len).expect("view buffer");
        let crop = ViewCrop::around(full, output, [0.5, 0.5]);

        let mut times_us = Vec::with_capacity(VIEW_FRAMES);
        for i in 0..(WARMUP_FRAMES + VIEW_FRAMES) {
            let input = uploads[i % SWAPCHAIN_LEN].input();
            let source = ViewSource {
                image: input.image,
                format: input.format,
                extent: input.extent,
                array_layer: input.array_layer,
                layout: input.layout,
            };
            let start = Instant::now();
            // SAFETY: upload image and target buffer outlive wait().
            unsafe { scaler.submit(&source, crop, output, &target) }.expect("submit view");
            scaler
                .wait(&target, Duration::from_secs(1))
                .expect("wait view");
            if i >= WARMUP_FRAMES {
                times_us.push(start.elapsed().as_secs_f64() * 1e6);
            }
        }
        println!("\n[view] {label}");
        summarize("submit+wait", &mut times_us);
    }
}

#[test]
#[ignore = "needs a GPU with Vulkan Video encode; verifies input view cache LRU eviction"]
fn input_view_cache_handles_lru_eviction_on_gpu() {
    let device = Device::new().expect("Vulkan Video encode device");
    let config = Config {
        width: 384,
        height: 256,
        frame_rate: 90,
        max_frame_rate: 90,
        bitrate: 5_000_000,
        rate_control: RateControl {
            mode: RateControlMode::Cbr,
            buffer_frames: 2,
        },
        quality_level: 1,
        codec: Codec::H265,
        bit_depth: BitDepth::Eight,
        alpha_band: None,
        qp_ramp: false,
    };
    let mut encoder = Encoder::new(Arc::clone(&device), 0, config).expect("create encoder");
    // Allocate 20 live images simultaneously (exceeds the 16-slot view cache) so every handle
    // stays distinct while exercising cache fill, hits, LRU eviction, and descriptor updates.
    let uploads: Vec<Upload> = (0..20)
        .map(|i| {
            let mut u = Upload::new(&device, 384, 256, vk::Format::R8G8B8A8_UNORM);
            fill_pattern(u.pixels(), 384, i);
            u.copy();
            u
        })
        .collect();
    for round in 0..2 {
        for upload in &uploads {
            let input = upload.input();
            // SAFETY: upload stays alive for the whole loop and is owned by the compute queue.
            let frame = unsafe { encoder.encode(&input) }.expect("encode frame across cache churn");
            assert!(
                !frame.data.is_empty(),
                "round {round} produced an empty frame"
            );
        }
    }
}
