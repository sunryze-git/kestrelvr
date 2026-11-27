//! Encodes synthetic moving content on the GPU, decodes the stream with ffmpeg and compares it
//! with a CPU reference conversion of the same content.
//!
//! These tests need a GPU with Vulkan Video H.265 and AV1 encode and the ffmpeg CLI, so they are
//! ignored by default. Run them with
//! `cargo nextest run -p kestrel-encode --run-ignored only --no-capture --test-threads 1`.

use std::{
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

mod support;

use ash::vk;
use kestrel_encode::{
    AlphaBand, BitDepth, Codec, Config, Device, EncodedFrame, Encoder, Error, FrameType,
    InputImage, Limits, QpRamp, Queue, QueueLock, RateControl, RateControlMode, RawDevice,
};
use kestrel_foveation::{Axis, Foveation};
use support::{Upload, raw_pix_fmt, to_bytes, yuv420_codes};

const FRAME_RATE: u32 = 90;
/// A per-eye bitrate for streaming. The test content needs far less, so the encoder runs
/// below it.
const STREAMING_BITRATE: u32 = 50_000_000;
/// Luma and chroma move this many pixels per frame, right and down.
const PAN: (usize, usize) = (4, 2);

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_quest2_eye() {
    run(Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_steam_frame_eye() {
    run(Case {
        width: 2160,
        height: 2160,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_steam_frame_eye_at_the_session_defaults() {
    // kestrel-session's defaults at 90 Hz.
    run(Case {
        width: 2160,
        height: 2160,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        bitrate: 60_000_000,
        rate_control: RateControl {
            mode: RateControlMode::Cbr,
            buffer_frames: 2,
        },
        quality_level: 1,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_steam_frame_eye_in_main_10() {
    run(Case {
        width: 2160,
        height: 2160,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        bit_depth: BitDepth::Ten,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn keeps_the_foveated_band_in_main_10() {
    foveated_band(BitDepth::Ten);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video AV1 encode and ffmpeg; run with --run-ignored only"]
fn encodes_quest2_eye_in_av1() {
    run(Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        codec: Codec::Av1,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video AV1 encode and ffmpeg; run with --run-ignored only"]
fn encodes_steam_frame_eye_in_av1_at_the_session_defaults() {
    run(Case {
        width: 2160,
        height: 2160,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        bitrate: 60_000_000,
        rate_control: RateControl {
            mode: RateControlMode::Cbr,
            buffer_frames: 2,
        },
        quality_level: 1,
        codec: Codec::Av1,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video AV1 encode and ffmpeg; run with --run-ignored only"]
fn encodes_steam_frame_eye_in_av1_ten_bit() {
    run(Case {
        width: 2160,
        height: 2160,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        codec: Codec::Av1,
        bit_depth: BitDepth::Ten,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video AV1 encode; run with --run-ignored only"]
fn av1_takes_only_aligned_pictures() {
    let device = Device::new().expect("a Vulkan device with AV1 encode");
    let config = |width| Config {
        width,
        height: 2160,
        frame_rate: FRAME_RATE,
        max_frame_rate: FRAME_RATE,
        bitrate: STREAMING_BITRATE.into(),
        rate_control: RateControl::default(),
        quality_level: 0,
        codec: Codec::Av1,
        bit_depth: BitDepth::Eight,
        alpha_band: None,
        qp_ramp: false,
    };
    assert!(Encoder::new(Arc::clone(&device), 0, config(2160)).is_ok());
    // 2164 pixels would be coded as 2168, which AV1 cannot crop.
    assert!(matches!(
        Encoder::new(Arc::clone(&device), 0, config(2164)),
        Err(Error::Unsupported(_))
    ));
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_srgb_bgra_input() {
    run(Case {
        width: 1832,
        height: 1920,
        format: vk::Format::B8G8R8A8_SRGB,
        frames: FRAME_RATE as usize / 3,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn keeps_the_foveated_band_at_full_resolution() {
    foveated_band(BitDepth::Eight);
}

fn foveated_band(bit_depth: BitDepth) {
    // A 2160-pixel eye at 0.65 of its size, with the band 216 pixels to each side of the
    // center: source pixels 864 to 1295 land on picture pixels 486 to 917.
    let case = Case {
        width: 2160,
        height: 2160,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: FRAME_RATE as usize,
        bit_depth,
        ..Case::STREAMING
    };
    let picture = 1404;
    let axis = Axis::aligned(case.width, picture, 0.5, 0.1);
    let foveation = Foveation { x: axis, y: axis };
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    let mut encoder = Encoder::new(
        Arc::clone(&device),
        0,
        Config {
            width: picture,
            height: picture,
            frame_rate: FRAME_RATE,
            max_frame_rate: FRAME_RATE,
            bitrate: case.bitrate.into(),
            rate_control: case.rate_control,
            quality_level: case.quality_level,
            codec: case.codec,
            bit_depth: case.bit_depth,
            alpha_band: None,
            qp_ramp: false,
        },
    )
    .expect("the encoder supports this configuration");
    let canvas = Canvas::new(case);
    let mut upload = Upload::new(&device, case.width, case.height, case.format);
    let mut stream = Vec::new();
    for index in 0..case.frames {
        canvas.upload(&mut upload, index);
        let input = InputImage {
            foveation: Some(foveation),
            ..upload.input()
        };
        // SAFETY: the upload image is live, in SHADER_READ_ONLY_OPTIMAL with the case's format
        // and size, owned by the compute family, and written by a copy that has completed.
        let frame = unsafe { encoder.encode(&input) }.expect("encoding a frame succeeds");
        stream.extend_from_slice(&frame.data);
    }
    let path = std::env::temp_dir().join(format!(
        "kestrel-encode-foveated-{}.h265",
        std::process::id()
    ));
    std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
    check_decode(
        &path,
        Case {
            width: picture,
            height: picture,
            ..case
        },
        case.frames,
    );
    let band = psnr(
        &path,
        &canvas,
        case,
        0..case.frames,
        [",crop=432:432:486:486", ",crop=432:432:864:864"],
    );
    std::fs::remove_file(&path).expect("the temporary stream can be removed");
    println!("foveated band: {}", band.planes);
    assert!(
        band.mean >= case.min_mean_psnr_db,
        "the band's mean PSNR {:.2} dB is below {} dB",
        band.mean,
        case.min_mean_psnr_db
    );
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn writes_the_alpha_band_at_half_resolution() {
    alpha_band(2, true);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn writes_the_alpha_band_at_quarter_resolution() {
    alpha_band(4, true);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn writes_an_opaque_alpha_band_for_an_opaque_frame() {
    alpha_band(2, false);
}

/// Encodes a square of alpha 1 and a horizontal ramp of alpha over alpha 0, with colour
/// premultiplied by alpha, and compares the decoded band with each block's mean alpha.
fn alpha_band(scale: u32, from_source: bool) {
    const SIZE: u32 = 1024;
    const FRAMES: usize = 10;
    let alpha_of = |x: u32, y: u32| -> u8 {
        if y < 128 {
            u8::try_from(x / 4).expect("x is below 1024")
        } else if (256..768).contains(&x) && (256..768).contains(&y) {
            255
        } else {
            0
        }
    };
    let rows = SIZE.div_ceil(scale).div_ceil(scale).next_multiple_of(2);
    let band = AlphaBand {
        scale,
        top: (SIZE + 4).next_multiple_of(16),
        rows,
    };
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    let mut encoder = Encoder::new(
        Arc::clone(&device),
        0,
        Config {
            width: SIZE,
            height: SIZE,
            frame_rate: FRAME_RATE,
            max_frame_rate: FRAME_RATE,
            bitrate: STREAMING_BITRATE.into(),
            rate_control: RateControl::default(),
            quality_level: 0,
            codec: Codec::H265,
            bit_depth: BitDepth::Eight,
            alpha_band: Some(band),
            qp_ramp: false,
        },
    )
    .expect("the encoder supports this configuration");
    let mut upload = Upload::new(&device, SIZE, SIZE, vk::Format::R8G8B8A8_UNORM);
    for (index, pixel) in upload
        .pixels()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let index = u32::try_from(index).expect("the image has fewer than 2^32 pixels");
        let alpha = alpha_of(index % SIZE, index / SIZE);
        *pixel = [alpha, alpha, alpha, alpha];
    }
    upload.copy();
    let mut stream = Vec::new();
    for _ in 0..FRAMES {
        let input = InputImage {
            alpha: from_source,
            qp_ramp: None,
            ..upload.input()
        };
        // SAFETY: the upload image is live, in SHADER_READ_ONLY_OPTIMAL with its format and
        // size, owned by the compute family, and written by a copy that has completed.
        let frame = unsafe { encoder.encode(&input) }.expect("encoding a frame succeeds");
        stream.extend_from_slice(&frame.data);
    }
    let path = std::env::temp_dir().join(format!(
        "kestrel-encode-alpha-{scale}-{from_source}-{}.h265",
        std::process::id(),
    ));
    std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
    let width = SIZE as usize;
    let last = last_luma(
        &path,
        Codec::H265,
        width,
        (band.top + band.rows) as usize,
        FRAMES,
    );
    std::fs::remove_file(&path).expect("the temporary stream can be removed");

    let expected = |texel_x: u32, texel_y: u32| {
        if !from_source {
            return 255;
        }
        let block = (0..scale).flat_map(|dy| (0..scale).map(move |dx| (dx, dy)));
        let sum: u32 = block
            .map(|(dx, dy)| u32::from(alpha_of(texel_x * scale + dx, texel_y * scale + dy)))
            .sum();
        (sum + scale * scale / 2) / (scale * scale)
    };
    let (mean_error, largest_error) = band_error(&last, width, band, SIZE, expected);
    println!("alpha band at 1/{scale}: mean error {mean_error:.2}, largest {largest_error}");
    assert!(
        mean_error < 1.5,
        "the band's mean error is {mean_error:.2} codes"
    );
    assert!(
        largest_error <= 24,
        "a band texel is off by {largest_error} codes"
    );
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn writes_the_alpha_band_of_a_foveated_picture() {
    foveated_alpha_band(Codec::H265);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video AV1 encode and ffmpeg; run with --run-ignored only"]
fn writes_the_alpha_band_of_a_foveated_av1_picture() {
    foveated_alpha_band(Codec::Av1);
}

fn foveated_alpha_band(codec: Codec) {
    // White squares premultiplied by their alpha, so the colour's luma is its alpha, warped
    // around a center off the middle of both axes.
    const EYE: u32 = 2160;
    // A multiple of 8, since AV1 cannot crop a picture's width.
    const PICTURE: u32 = 1400;
    const FRAMES: usize = 10;
    let alpha_of = |x: u32, y: u32| -> u8 {
        if (x / 120 + y / 120).is_multiple_of(2) {
            255
        } else {
            0
        }
    };
    let foveation = Foveation {
        x: Axis::aligned(EYE, PICTURE, 0.4, 0.1),
        y: Axis::aligned(EYE, PICTURE, 0.35, 0.1),
    };
    let band = AlphaBand {
        scale: 2,
        top: (PICTURE + 4).next_multiple_of(16),
        rows: PICTURE.div_ceil(2).div_ceil(2).next_multiple_of(2),
    };
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    let mut encoder = Encoder::new(
        Arc::clone(&device),
        0,
        Config {
            width: PICTURE,
            height: PICTURE,
            frame_rate: FRAME_RATE,
            max_frame_rate: FRAME_RATE,
            bitrate: STREAMING_BITRATE.into(),
            rate_control: RateControl::default(),
            quality_level: 0,
            codec,
            bit_depth: BitDepth::Eight,
            alpha_band: Some(band),
            qp_ramp: false,
        },
    )
    .expect("the encoder supports this configuration");
    let mut upload = Upload::new(&device, EYE, EYE, vk::Format::R8G8B8A8_UNORM);
    for (index, pixel) in upload
        .pixels()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let index = u32::try_from(index).expect("the image has fewer than 2^32 pixels");
        let alpha = alpha_of(index % EYE, index / EYE);
        *pixel = [alpha, alpha, alpha, alpha];
    }
    upload.copy();
    let mut stream = Vec::new();
    for _ in 0..FRAMES {
        let input = InputImage {
            foveation: Some(foveation),
            alpha: true,
            qp_ramp: None,
            ..upload.input()
        };
        // SAFETY: the upload image is live, in SHADER_READ_ONLY_OPTIMAL with its format and
        // size, owned by the compute family, and written by a copy that has completed.
        let frame = unsafe { encoder.encode(&input) }.expect("encoding a frame succeeds");
        stream.extend_from_slice(&frame.data);
    }
    let path = std::env::temp_dir().join(format!(
        "kestrel-encode-foveated-alpha-{}.{}",
        std::process::id(),
        if codec == Codec::Av1 { "obu" } else { "h265" },
    ));
    std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
    let width = PICTURE as usize;
    let last = last_luma(&path, codec, width, (band.top + band.rows) as usize, FRAMES);
    std::fs::remove_file(&path).expect("the temporary stream can be removed");

    let colour = |x: u32, y: u32| u32::from(last[y as usize * width + x as usize]);
    let expected = |texel_x: u32, texel_y: u32| {
        let block = (0..2).flat_map(|dy| (0..2).map(move |dx| (dx, dy)));
        let sum: u32 = block
            .map(|(dx, dy)| {
                colour(
                    (texel_x * 2 + dx).min(PICTURE - 1),
                    (texel_y * 2 + dy).min(PICTURE - 1),
                )
            })
            .sum();
        (sum + 2) / 4
    };
    let (mean_error, largest_error) = band_error(&last, width, band, PICTURE, expected);
    println!("foveated alpha band: mean error {mean_error:.2}, largest {largest_error}");
    assert!(
        mean_error < 3.0,
        "the band's mean error against the colour is {mean_error:.2} codes"
    );
}

#[test]
#[ignore = "needs a GPU with Vulkan Video AV1 encode and ffmpeg; run with --run-ignored only"]
fn encodes_an_av1_picture_larger_than_one_tile() {
    // A 2704-pixel eye with its alpha band is coded at 2704x3396: 43 by 54 superblocks, more
    // than one tile holds.
    const SIZE: u32 = 2704;
    const FRAMES: usize = 10;
    let band = AlphaBand {
        scale: 2,
        top: (SIZE + 4).next_multiple_of(16),
        rows: SIZE.div_ceil(2).div_ceil(2).next_multiple_of(2),
    };
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let device = Device::new().expect("a Vulkan device with AV1 encode");
        let mut encoder = Encoder::new(
            Arc::clone(&device),
            0,
            Config {
                width: SIZE,
                height: SIZE,
                frame_rate: FRAME_RATE,
                max_frame_rate: FRAME_RATE,
                bitrate: STREAMING_BITRATE.into(),
                rate_control: RateControl::default(),
                quality_level: 0,
                codec: Codec::Av1,
                bit_depth,
                alpha_band: Some(band),
                qp_ramp: false,
            },
        )
        .expect("the encoder supports this configuration");
        let mut upload = Upload::new(&device, SIZE, SIZE, vk::Format::R8G8B8A8_UNORM);
        for (index, pixel) in upload
            .pixels()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            let index = u32::try_from(index).expect("the image has fewer than 2^32 pixels");
            let shade = u8::try_from((index % SIZE + index / SIZE) / 22).expect("below 256");
            *pixel = [shade, 255 - shade, shade / 2, 255];
        }
        upload.copy();
        let mut stream = Vec::new();
        for _ in 0..FRAMES {
            let input = InputImage {
                alpha: true,
                qp_ramp: None,
                ..upload.input()
            };
            // SAFETY: the upload image is live, in SHADER_READ_ONLY_OPTIMAL with its format
            // and size, owned by the compute family, and written by a copy that has completed.
            let frame = unsafe { encoder.encode(&input) }.expect("encoding a frame succeeds");
            stream.extend_from_slice(&frame.data);
        }
        let path = std::env::temp_dir().join(format!(
            "kestrel-encode-av1-tiles-{bit_depth:?}-{}.obu",
            std::process::id(),
        ));
        std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
        let height = (band.top + band.rows) as usize;
        last_luma(&path, Codec::Av1, SIZE as usize, height, FRAMES);
        std::fs::remove_file(&path).expect("the temporary stream can be removed");
    }
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn a_qp_ramp_moves_bits_to_its_region() {
    qp_ramp(Codec::H265);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video AV1 encode and ffmpeg; run with --run-ignored only"]
fn a_qp_ramp_moves_bits_to_its_region_in_av1() {
    qp_ramp(Codec::Av1);
}

fn qp_ramp(codec: Codec) {
    // A bitrate the content fills, so that the region gains only what rate control moves
    // to it.
    let case = Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: FRAME_RATE as usize,
        bitrate: 2_000_000,
        codec,
        ..Case::STREAMING
    };
    let ramp = QpRamp {
        center: [0.5, 0.5],
        reach: [0.15, 0.15],
        length: 0.25,
        most: 10,
    };
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    assert!(
        device.quantization_map(),
        "the GPU takes no quantization maps"
    );
    let canvas = Canvas::new(case);
    // The region's middle, and the top left corner, which has no offset.
    let crops = [",crop=512:512:660:704", ",crop=256:256:0:0"];
    let [plain, ramped] = [None, Some(ramp)].map(|qp_ramp| {
        let mut encoder = Encoder::new(
            Arc::clone(&device),
            0,
            Config {
                width: case.width,
                height: case.height,
                frame_rate: FRAME_RATE,
                max_frame_rate: FRAME_RATE,
                bitrate: case.bitrate.into(),
                rate_control: case.rate_control,
                quality_level: case.quality_level,
                codec: case.codec,
                bit_depth: case.bit_depth,
                alpha_band: None,
                qp_ramp: true,
            },
        )
        .expect("the encoder takes QP offsets");
        let mut upload = Upload::new(&device, case.width, case.height, case.format);
        let mut stream = Vec::new();
        for index in 0..case.frames {
            canvas.upload(&mut upload, index);
            let input = InputImage {
                qp_ramp,
                ..upload.input()
            };
            // SAFETY: the upload image is live, in SHADER_READ_ONLY_OPTIMAL with the case's
            // format and size, owned by the compute family, and written by a copy that has
            // completed.
            let frame = unsafe { encoder.encode(&input) }.expect("encoding a frame succeeds");
            stream.extend_from_slice(&frame.data);
        }
        let path = std::env::temp_dir().join(format!(
            "kestrel-encode-qp-ramp-{}-{}.{}",
            std::process::id(),
            qp_ramp.is_some(),
            case.extension()
        ));
        std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
        check_decode(&path, case, case.frames);
        let scores =
            crops.map(|crop| psnr(&path, &canvas, case, 0..case.frames, [crop, crop]).mean);
        std::fs::remove_file(&path).expect("the temporary stream can be removed");
        (scores, stream.len())
    });
    println!(
        "without a ramp: region and corner {:?} dB, {} bytes",
        plain.0, plain.1
    );
    println!(
        "with a ramp: region and corner {:?} dB, {} bytes",
        ramped.0, ramped.1
    );
    assert!(
        ramped.0[0] >= plain.0[0] + 1.0,
        "the region's PSNR rose from {:.2} to only {:.2} dB",
        plain.0[0],
        ramped.0[0]
    );
    // RADV's AV1 rate control does not hold this bitrate, with or without a ramp.
    assert!(
        codec == Codec::Av1 || ramped.1 * 20 <= plain.1 * 21,
        "the stream grew from {} to {} bytes",
        plain.1,
        ramped.1
    );
}

/// The mean and largest difference between the alpha band in `luma` and `expected` alpha
/// texels, for a picture `size` pixels square in rows `width` wide.
fn band_error(
    luma: &[u8],
    width: usize,
    band: AlphaBand,
    size: u32,
    expected: impl Fn(u32, u32) -> u32,
) -> (f64, u32) {
    let strip_width = size / band.scale;
    let mut largest_error = 0;
    let mut error_sum = 0;
    let mut texels = 0;
    for row in 0..band.rows {
        for column in 0..strip_width * band.scale {
            let strip = column / strip_width;
            let (texel_x, texel_y) = (column % strip_width, strip * band.rows + row);
            if texel_y >= size.div_ceil(band.scale) {
                continue;
            }
            let decoded = u32::from(luma[(band.top + row) as usize * width + column as usize]);
            let error = decoded.abs_diff(expected(texel_x, texel_y));
            largest_error = largest_error.max(error);
            error_sum += error;
            texels += 1;
        }
    }
    (f64::from(error_sum) / f64::from(texels), largest_error)
}

/// The luma plane of the last of `frames` 8-bit pictures of `width` by `height` in the `codec`
/// stream at `path`.
fn last_luma(path: &Path, codec: Codec, width: usize, height: usize, frames: usize) -> Vec<u8> {
    let decoder: &[&str] = match codec {
        Codec::H265 => &[],
        Codec::Av1 => &["-c:v", "libdav1d"],
    };
    let output = Command::new("ffmpeg")
        .args(["-v", "error"])
        .args(decoder)
        .arg("-i")
        .arg(path)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
        .output()
        .expect("ffmpeg runs; it is in the Nix dev shell");
    assert!(output.status.success(), "ffmpeg failed: {output:?}");
    let frame_len = width * height * 3 / 2;
    assert_eq!(
        output.stdout.len(),
        frame_len * frames,
        "decoded picture size"
    );
    output.stdout[frame_len * (frames - 1)..][..width * height].to_vec()
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn holds_a_constrained_bitrate() {
    run(Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        bitrate: 2_000_000,
        min_bitrate_fraction: 0.9,
        min_mean_psnr_db: 30.0,
        min_frame_psnr_db: 25.0,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn recovers_from_an_older_frame() {
    recovers_from_an_older_frame_in(Codec::H265);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video AV1 encode and ffmpeg; run with --run-ignored only"]
fn recovers_from_an_older_frame_in_av1() {
    recovers_from_an_older_frame_in(Codec::Av1);
}

fn recovers_from_an_older_frame_in(codec: Codec) {
    let case = Case {
        width: 2160,
        height: 2160,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: FRAME_RATE as usize,
        codec,
        ..Case::STREAMING
    };
    // Frames 18 and 19 are lost, and the client asks to recover from 17. Later it asks for
    // frame 2, which the encoder no longer holds.
    let lost = 18..20;
    let (recovery, stale) = (20, 60);
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    let mut encoder = Encoder::new(
        Arc::clone(&device),
        0,
        Config {
            width: case.width,
            height: case.height,
            frame_rate: FRAME_RATE,
            max_frame_rate: FRAME_RATE,
            bitrate: case.bitrate.into(),
            rate_control: case.rate_control,
            quality_level: case.quality_level,
            codec: case.codec,
            bit_depth: case.bit_depth,
            alpha_band: None,
            qp_ramp: false,
        },
    )
    .expect("the encoder supports this configuration");
    let canvas = Canvas::new(case);
    let mut upload = Upload::new(&device, case.width, case.height, case.format);
    let mut frames = Vec::with_capacity(case.frames);
    for index in 0..case.frames {
        canvas.upload(&mut upload, index);
        if index == recovery {
            assert!(encoder.holds(17));
            encoder.request_recovery(17);
        }
        if index == stale {
            assert!(!encoder.holds(2));
            encoder.request_recovery(2);
        }
        // SAFETY: as in `encode_stream`.
        let frame = unsafe { encoder.encode(&upload.input()) }.expect("encoding a frame succeeds");
        assert_eq!(frame.number, index as u64);
        frames.push(frame);
    }

    for (index, frame) in frames.iter().enumerate() {
        let expected = match index {
            0 | 60 => None,
            20 => Some(17),
            _ => Some(index as u64 - 1),
        };
        assert_eq!(frame.reference, expected, "frame {index}");
        let frame_type = if expected.is_some() {
            FrameType::P
        } else {
            FrameType::Idr
        };
        assert_eq!(frame.frame_type, frame_type, "frame {index}");
    }
    // A decoder recovering from 17 never had 18 and 19, so the encoder dropped them.
    assert!(!encoder.holds(19));

    let decoded: Vec<usize> = (0..case.frames)
        .filter(|index| !lost.contains(index))
        .collect();
    let path = std::env::temp_dir().join(format!(
        "kestrel-encode-recovery-{}.{}",
        std::process::id(),
        case.extension()
    ));
    let stream: Vec<u8> = decoded
        .iter()
        .flat_map(|&index| frames[index].data.iter().copied())
        .collect();
    std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
    check_decode(&path, case, decoded.len());
    let psnr = psnr(&path, &canvas, case, decoded.into_iter(), WHOLE);
    std::fs::remove_file(&path).expect("the temporary stream can be removed");
    println!(
        "recovery frame {} B, the frame it references {} B, the next two {} and {} B, \
         IDR frames {} and {} B\n  {}",
        frames[recovery].data.len(),
        frames[17].data.len(),
        frames[recovery + 1].data.len(),
        frames[recovery + 2].data.len(),
        frames[0].data.len(),
        frames[stale].data.len(),
        psnr.planes
    );
    assert!(
        psnr.min_frame >= case.min_frame_psnr_db,
        "lowest frame PSNR {:.2} dB is below {} dB",
        psnr.min_frame,
        case.min_frame_psnr_db
    );
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn follows_a_bitrate_change_without_a_keyframe() {
    let case = Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        ..Case::STREAMING
    };
    let (high, low): (u32, u32) = (case.bitrate, 2_000_000);
    let (lower_at, raise_at) = (FRAME_RATE as usize, 2 * FRAME_RATE as usize);
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    let mut encoder = Encoder::new(
        Arc::clone(&device),
        0,
        Config {
            width: case.width,
            height: case.height,
            frame_rate: FRAME_RATE,
            max_frame_rate: FRAME_RATE,
            bitrate: high.into(),
            codec: Codec::H265,
            bit_depth: BitDepth::Eight,
            rate_control: RateControl::default(),
            quality_level: 0,
            alpha_band: None,
            qp_ramp: false,
        },
    )
    .expect("the encoder supports this configuration");
    let canvas = Canvas::new(case);
    let mut upload = Upload::new(&device, case.width, case.height, case.format);
    let mut frames = Vec::with_capacity(case.frames);
    for index in 0..case.frames {
        canvas.upload(&mut upload, index);
        if index == lower_at {
            encoder.set_bitrate(low.into());
        }
        if index == raise_at {
            encoder.set_bitrate(u64::MAX);
            assert_eq!(encoder.config().bitrate, u64::from(high));
        }
        // SAFETY: as in `encode_stream`.
        let frame = unsafe { encoder.encode(&upload.input()) }.expect("encoding a frame succeeds");
        frames.push(frame);
    }

    for (index, frame) in frames.iter().enumerate() {
        let expected = if index == 0 {
            FrameType::Idr
        } else {
            FrameType::P
        };
        assert_eq!(frame.frame_type, expected, "frame {index}");
    }
    // Rate control needs a few frames to drain what the higher rate allowed.
    let settled = 10;
    let before = achieved_bitrate(&frames[settled..lower_at]);
    let lowered = achieved_bitrate(&frames[lower_at + settled..raise_at]);
    let raised = achieved_bitrate(&frames[raise_at + settled..]);
    println!(
        "{:.2} Mbit/s at {} Mbit/s, {:.2} at {} and {:.2} after raising it again",
        before / 1e6,
        high / 1_000_000,
        lowered / 1e6,
        low / 1_000_000,
        raised / 1e6
    );
    assert!(
        lowered <= 1.05 * f64::from(low),
        "{lowered:.0} bit/s at a target of {low}"
    );
    assert!(before > 1.5 * lowered && raised > 1.5 * lowered);

    let path = std::env::temp_dir().join(format!(
        "kestrel-encode-bitrate-change-{}.h265",
        std::process::id()
    ));
    let stream: Vec<u8> = frames
        .iter()
        .flat_map(|frame| frame.data.iter().copied())
        .collect();
    std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
    check_decode(&path, case, case.frames);
    let psnr = psnr(&path, &canvas, case, 0..case.frames, WHOLE);
    std::fs::remove_file(&path).expect("the temporary stream can be removed");
    println!("  {}", psnr.planes);
    assert!(
        psnr.min_frame >= 25.0,
        "lowest frame PSNR {:.2} dB",
        psnr.min_frame
    );
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn keeps_the_quality_level_and_vbr_through_a_bitrate_change() {
    let case = Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        ..Case::STREAMING
    };
    let (high, low): (u32, u32) = (case.bitrate, 10_000_000);
    let (lower_at, raise_at) = (FRAME_RATE as usize, 2 * FRAME_RATE as usize);
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    let vbr = RateControl {
        mode: RateControlMode::Vbr { peak_percent: 200 },
        buffer_frames: 2,
    };
    let encode = |rate_control, quality_level| {
        encode_noise(
            &device,
            case,
            Config {
                width: case.width,
                height: case.height,
                frame_rate: FRAME_RATE,
                max_frame_rate: FRAME_RATE,
                bitrate: high.into(),
                codec: Codec::H265,
                bit_depth: BitDepth::Eight,
                rate_control,
                quality_level,
                alpha_band: None,
                qp_ramp: false,
            },
            |index| {
                if index == lower_at {
                    Some(low.into())
                } else if index == raise_at {
                    Some(high.into())
                } else {
                    None
                }
            },
        )
    };
    let default = encode(RateControl::default(), 0);
    let high_quality = encode(RateControl::default(), 3);
    let variable = encode(vbr, 0);

    let lowered = lower_at + 10..raise_at;
    let mean_gpu_ms = |frames: &[EncodedFrame]| {
        let total: f64 = frames[lowered.clone()]
            .iter()
            .map(|frame| {
                frame
                    .timing
                    .gpu_encode
                    .expect("the encode queue writes timestamps")
                    .as_secs_f64()
            })
            .sum();
        total * 1000.0 / as_f64(lowered.len())
    };
    let largest = |frames: &[EncodedFrame]| {
        frames[lowered.clone()]
            .iter()
            .map(|frame| frame.data.len())
            .max()
            .unwrap_or(0)
    };
    let (default_ms, high_quality_ms) = (mean_gpu_ms(&default), mean_gpu_ms(&high_quality));
    let (default_largest, variable_largest) = (largest(&default), largest(&variable));
    println!(
        "at {} Mbit/s after lowering it: GPU encode {high_quality_ms:.2} ms at quality level \
         3, {default_ms:.2} ms at 0; largest frame {variable_largest} B with VBR, \
         {default_largest} B with CBR",
        low / 1_000_000
    );
    // RADV's high quality preset takes several times as long as its speed preset, and VBR lets
    // single frames exceed the per-frame share that CBR holds them near.
    assert!(
        high_quality_ms > 2.0 * default_ms,
        "quality level 3 took {high_quality_ms:.2} ms per frame, level 0 {default_ms:.2} ms"
    );
    assert!(
        as_f64(variable_largest) > 1.5 * as_f64(default_largest),
        "the largest VBR frame is {variable_largest} B, the largest CBR frame {default_largest} B"
    );

    for (name, frames) in [("quality-level", &high_quality), ("vbr", &variable)] {
        assert!(
            frames[1..]
                .iter()
                .all(|frame| frame.frame_type == FrameType::P)
        );
        let path = std::env::temp_dir().join(format!(
            "kestrel-encode-{name}-bitrate-change-{}.h265",
            std::process::id()
        ));
        let stream: Vec<u8> = frames
            .iter()
            .flat_map(|frame| frame.data.iter().copied())
            .collect();
        std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
        check_decode(&path, case, case.frames);
        std::fs::remove_file(&path).expect("the temporary stream can be removed");
    }
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn follows_a_frame_rate_change_without_a_keyframe() {
    let case = Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 2 * FRAME_RATE as usize,
        ..Case::STREAMING
    };
    // Low enough that the test content fills every frame's share.
    let bitrate: u32 = 2_000_000;
    let faster = FRAME_RATE * 4 / 3;
    let change_at = FRAME_RATE as usize;
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    let mut encoder = Encoder::new(
        Arc::clone(&device),
        0,
        Config {
            width: case.width,
            height: case.height,
            frame_rate: FRAME_RATE,
            max_frame_rate: faster,
            bitrate: bitrate.into(),
            codec: Codec::H265,
            bit_depth: BitDepth::Eight,
            rate_control: RateControl::default(),
            quality_level: 0,
            alpha_band: None,
            qp_ramp: false,
        },
    )
    .expect("the encoder supports this configuration");
    let canvas = Canvas::new(case);
    let mut upload = Upload::new(&device, case.width, case.height, case.format);
    let mut frames = Vec::with_capacity(case.frames);
    for index in 0..case.frames {
        canvas.upload(&mut upload, index);
        if index == change_at {
            encoder.set_frame_rate(faster);
        }
        // SAFETY: as in `encode_stream`.
        let frame = unsafe { encoder.encode(&upload.input()) }.expect("encoding a frame succeeds");
        frames.push(frame);
    }
    assert!(
        frames[1..]
            .iter()
            .all(|frame| frame.frame_type == FrameType::P)
    );

    let settled = 10;
    let mean_bytes = |frames: &[EncodedFrame]| {
        let bytes: usize = frames.iter().map(|frame| frame.data.len()).sum();
        as_f64(bytes) / as_f64(frames.len())
    };
    let before = mean_bytes(&frames[settled..change_at]);
    let after = mean_bytes(&frames[change_at + settled..]);
    let share = after / before;
    println!(
        "{before:.0} B per frame at {FRAME_RATE} Hz, {after:.0} B at {faster} Hz ({share:.3})"
    );
    let expected = f64::from(FRAME_RATE) / f64::from(faster);
    assert!(
        (share - expected).abs() < 0.1,
        "frames shrank to {share:.3} of their size, not {expected:.3}"
    );

    let path = std::env::temp_dir().join(format!(
        "kestrel-encode-frame-rate-change-{}.h265",
        std::process::id()
    ));
    let stream: Vec<u8> = frames
        .iter()
        .flat_map(|frame| frame.data.iter().copied())
        .collect();
    std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");
    check_decode(&path, case, case.frames);
    std::fs::remove_file(&path).expect("the temporary stream can be removed");
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_on_a_device_from_raw_handles() {
    let owner = Device::new().expect("a Vulkan device with H.265 encode");
    let lock = Arc::new(CountingLock::default());
    let (_entry, device) = wrap_in_raw_device(&owner, &lock);
    let case = Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: FRAME_RATE as usize / 3,
        ..Case::STREAMING
    };
    run_on(&device, case);
    // Each frame submits an upload, a conversion and an encode.
    assert_eq!(lock.count.load(Ordering::Relaxed), 3 * case.frames);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_both_eyes_at_once() {
    let owner = Device::new().expect("a Vulkan device with H.265 encode");
    let lock = Arc::new(CountingLock::default());
    let (_entry, device) = wrap_in_raw_device(&owner, &lock);
    let case = Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: FRAME_RATE as usize / 3,
        ..Case::STREAMING
    };
    let queues = device.encode_queues().len();
    let eyes: Vec<_> = thread::scope(|scope| {
        let threads: Vec<_> = (0..2)
            .map(|eye| {
                let device = &device;
                scope.spawn(move || encode_stream(device, eye % queues, case, &Canvas::new(case)))
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| thread.join().expect("the eye's thread finishes"))
            .collect()
    });
    for frames in &eyes {
        check_frames(frames, case.frames / 2, case.codec);
    }
    assert_eq!(lock.count.load(Ordering::Relaxed), 2 * 3 * case.frames);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn rejects_what_the_device_cannot_use() {
    let owner = Device::new().expect("a Vulkan device with H.265 encode");
    let lock = Arc::new(CountingLock::default());
    let (_entry, old_instance) = wrap_in_raw_device_with(&owner, &lock, vk::API_VERSION_1_0);
    assert!(matches!(old_instance, Err(Error::Unsupported(_))));

    let config = Config {
        width: u32::MAX - 1,
        height: 1920,
        frame_rate: FRAME_RATE,
        max_frame_rate: FRAME_RATE,
        bitrate: STREAMING_BITRATE.into(),
        codec: Codec::H265,
        bit_depth: BitDepth::Eight,
        rate_control: RateControl::default(),
        quality_level: 0,
        alpha_band: None,
        qp_ramp: false,
    };
    assert!(matches!(
        Encoder::new(Arc::clone(&owner), 0, config),
        Err(Error::Unsupported(_))
    ));
    let queues = owner.encode_queues().len();
    assert!(matches!(
        Encoder::new(
            Arc::clone(&owner),
            queues,
            Config {
                width: 1832,
                ..config
            }
        ),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn the_limits_say_which_sizes_an_encoder_takes() {
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    // SAFETY: loads the system Vulkan loader.
    let entry = unsafe { ash::Entry::load() }.expect("the Vulkan loader loads");
    // SAFETY: the instance and physical device are the live device's.
    let limits = unsafe { Limits::probe(&entry, device.instance(), device.physical_device()) }
        .expect("the device encodes H.265");
    // RADV on the RX 9070 XT encodes Main 10, and AV1 at both bit depths.
    assert!(limits.ten_bit());
    assert!(limits.av1() && limits.av1_ten_bit());
    let bitrate = u64::from(STREAMING_BITRATE);
    let largest = |rate| {
        limits
            .largest(4320, 4320, rate, bitrate)
            .expect("a size fits")
    };
    let encoder = |(width, height), frame_rate| {
        Encoder::new(
            Arc::clone(&device),
            0,
            Config {
                width,
                height,
                frame_rate,
                max_frame_rate: frame_rate,
                bitrate,
                codec: Codec::H265,
                bit_depth: BitDepth::Eight,
                rate_control: RateControl::default(),
                quality_level: 0,
                alpha_band: None,
                qp_ramp: false,
            },
        )
    };
    for frame_rate in [90, 120, 144] {
        let (width, height) = largest(frame_rate);
        println!("largest at {frame_rate} Hz: {width}x{height}");
        encoder((width, height), frame_rate).expect("the largest size encodes");
        if (width, height) != (4320, 4320) {
            assert!(matches!(
                encoder((width + 64, height + 64), frame_rate),
                Err(Error::Unsupported(_))
            ));
        }
    }
    // kestrel-session's defaults for the Steam Frame's panel at 144 Hz, and the most the
    // bitrate setting takes.
    for bitrate in [96_000_000, 200_000_000] {
        assert!(limits.allows(2160, 2160, 144, bitrate), "{bitrate}");
        Encoder::new(
            Arc::clone(&device),
            0,
            Config {
                width: 2160,
                height: 2160,
                frame_rate: 144,
                max_frame_rate: 144,
                bitrate,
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
        )
        .expect("the session's defaults encode");
    }
}

/// Counts queue submissions.
#[derive(Default)]
struct CountingLock {
    lock: Mutex<()>,
    count: AtomicUsize,
}

impl QueueLock for CountingLock {
    fn with_queue(&self, access: &mut dyn FnMut()) {
        self.count.fetch_add(1, Ordering::Relaxed);
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        access();
    }
}

/// Wraps the handles of `owner` in a device that submits under `lock`. The loader entry must
/// outlive the device.
fn wrap_in_raw_device(owner: &Device, lock: &Arc<CountingLock>) -> (ash::Entry, Arc<Device>) {
    let (entry, device) = wrap_in_raw_device_with(owner, lock, vk::API_VERSION_1_3);
    (entry, device.expect("the handles form a usable device"))
}

fn wrap_in_raw_device_with(
    owner: &Device,
    lock: &Arc<CountingLock>,
    instance_api_version: u32,
) -> (ash::Entry, Result<Arc<Device>, Error>) {
    // SAFETY: loads the system Vulkan loader.
    let entry = unsafe { ash::Entry::load() }.expect("the Vulkan loader loads");
    let with_lock = |queue: &Queue| Queue {
        lock: Arc::clone(lock) as Arc<dyn QueueLock>,
        ..queue.clone()
    };
    let raw = RawDevice {
        get_instance_proc_addr: entry.static_fn().get_instance_proc_addr,
        instance: owner.instance().handle(),
        instance_api_version,
        physical_device: owner.physical_device(),
        device: owner.device().handle(),
        compute_queue: with_lock(owner.compute_queue()),
        encode_queues: owner.encode_queues().iter().map(with_lock).collect(),
        av1: owner.av1(),
        quantization_map: owner.quantization_map(),
    };
    // SAFETY: the handles belong to `owner`, which outlives the returned device in the tests,
    // and every submission to them goes through `lock`.
    let device = unsafe { Device::from_raw(raw) };
    (entry, device)
}

#[derive(Clone, Copy)]
struct Case {
    width: u32,
    height: u32,
    format: vk::Format,
    frames: usize,
    bitrate: u32,
    /// The stream must use at least this fraction of the bitrate, for cases where rate
    /// control and not the content limits it.
    min_bitrate_fraction: f64,
    /// Mean PSNR over all frames and planes, and the lowest per-frame PSNR, that a correct
    /// conversion and encode reach on this content at this bitrate. A wrong matrix or range
    /// drops both well below.
    min_mean_psnr_db: f64,
    min_frame_psnr_db: f64,
    rate_control: RateControl,
    quality_level: u32,
    codec: Codec,
    bit_depth: BitDepth,
}

impl Case {
    const STREAMING: Self = Self {
        width: 0,
        height: 0,
        format: vk::Format::UNDEFINED,
        frames: 0,
        bitrate: STREAMING_BITRATE,
        min_bitrate_fraction: 0.0,
        min_mean_psnr_db: 40.0,
        min_frame_psnr_db: 35.0,
        rate_control: RateControl {
            mode: RateControlMode::Cbr,
            buffer_frames: 1,
        },
        quality_level: 0,
        codec: Codec::H265,
        bit_depth: BitDepth::Eight,
    };

    fn size(self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    /// The file extension from which ffmpeg picks the demuxer.
    fn extension(self) -> &'static str {
        match self.codec {
            Codec::H265 => "h265",
            Codec::Av1 => "obu",
        }
    }

    /// ffmpeg's options for the decoder. Its own AV1 decoder needs a hardware decoder.
    fn decoder(self) -> &'static [&'static str] {
        match self.codec {
            Codec::H265 => &[],
            Codec::Av1 => &["-c:v", "libdav1d"],
        }
    }

    /// Bytes per frame at the target bitrate.
    fn frame_budget(self) -> f64 {
        f64::from(self.bitrate) / 8.0 / f64::from(FRAME_RATE)
    }
}

fn run(case: Case) {
    run_on(
        &Device::new().expect("a Vulkan device with H.265 encode"),
        case,
    );
}

/// Encodes `case.frames` frames of `canvas` on queue `encode_queue`, requesting an IDR frame
/// halfway.
fn encode_stream(
    device: &Arc<Device>,
    encode_queue: usize,
    case: Case,
    canvas: &Canvas,
) -> Vec<EncodedFrame> {
    let mut encoder = Encoder::new(
        Arc::clone(device),
        encode_queue,
        Config {
            width: case.width,
            height: case.height,
            frame_rate: FRAME_RATE,
            max_frame_rate: FRAME_RATE,
            bitrate: case.bitrate.into(),
            rate_control: case.rate_control,
            quality_level: case.quality_level,
            codec: case.codec,
            bit_depth: case.bit_depth,
            alpha_band: None,
            qp_ramp: false,
        },
    )
    .expect("the encoder supports this configuration");
    let mut upload = Upload::new(device, case.width, case.height, case.format);

    let mut frames = Vec::with_capacity(case.frames);
    for index in 0..case.frames {
        canvas.upload(&mut upload, index);
        if index == case.frames / 2 {
            encoder.request_idr();
        }
        // SAFETY: the upload image is live, in SHADER_READ_ONLY_OPTIMAL with the case's format
        // and size, owned by the compute family, and written by a copy that has completed.
        let frame = unsafe { encoder.encode(&upload.input()) }.expect("encoding a frame succeeds");
        frames.push(frame);
    }
    frames
}

fn run_on(device: &Arc<Device>, case: Case) {
    let canvas = Canvas::new(case);
    let idr_frame = case.frames / 2;
    let frames = encode_stream(device, 0, case, &canvas);

    check_frames(&frames, idr_frame, case.codec);

    let path = std::env::temp_dir().join(format!(
        "kestrel-encode-{}x{}-{:?}-{:?}-{:?}-{}.{}",
        case.width,
        case.height,
        case.format,
        case.codec,
        case.bit_depth,
        std::process::id(),
        case.extension()
    ));
    let stream: Vec<u8> = frames
        .iter()
        .flat_map(|frame| frame.data.iter().copied())
        .collect();
    std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");

    check_decode(&path, case, case.frames);
    let psnr = psnr(&path, &canvas, case, 0..case.frames, WHOLE);
    report(case, &frames, &psnr);
    std::fs::remove_file(&path).expect("the temporary stream can be removed");

    assert!(
        psnr.mean >= case.min_mean_psnr_db,
        "mean PSNR {:.2} dB is below {} dB",
        psnr.mean,
        case.min_mean_psnr_db
    );
    assert!(
        psnr.min_frame >= case.min_frame_psnr_db,
        "lowest frame PSNR {:.2} dB is below {} dB",
        psnr.min_frame,
        case.min_frame_psnr_db
    );
    let bitrate = achieved_bitrate(&frames);
    let target = f64::from(case.bitrate);
    assert!(
        (case.min_bitrate_fraction * target..=1.05 * target).contains(&bitrate),
        "achieved {bitrate:.0} bit/s for a target of {target} bit/s"
    );
    let largest_p = largest_p_frame(&frames);
    assert!(
        as_f64(largest_p) <= 2.0 * case.frame_budget(),
        "a P frame of {largest_p} B exceeds twice the per-frame budget"
    );
}

/// Checks that frames are IDR at the start and at `idr_frame` and P otherwise.
fn check_frames(frames: &[EncodedFrame], idr_frame: usize, codec: Codec) {
    for (index, frame) in frames.iter().enumerate() {
        let expected = if index == 0 || index == idr_frame {
            FrameType::Idr
        } else {
            FrameType::P
        };
        assert_eq!(frame.frame_type, expected, "frame {index}");
        match codec {
            Codec::H265 => check_nal_units(&frame.data, expected, index),
            Codec::Av1 => check_obus(&frame.data, expected, index),
        }
    }
}

/// Checks that a temporal unit starts with a temporal delimiter, followed by the sequence
/// header (OBU type 1) in a key frame and by the frame (OBU type 6) in a P frame.
fn check_obus(data: &[u8], frame_type: FrameType, index: usize) {
    let [0x12, 0x00, header, ..] = data else {
        panic!("frame {index} does not start with a temporal delimiter");
    };
    let obu_type = (header >> 3) & 0x0f;
    let expected = match frame_type {
        FrameType::Idr => 1,
        FrameType::P => 6,
    };
    assert_eq!(
        obu_type, expected,
        "frame {index} starts with OBU {obu_type}"
    );
}

/// Checks Annex B framing and the first NAL unit type: VPS (32) on IDR frames, a slice
/// segment (below 32) on P frames.
fn check_nal_units(data: &[u8], frame_type: FrameType, index: usize) {
    let header = match data {
        [0, 0, 0, 1, header, ..] | [0, 0, 1, header, ..] => *header,
        _ => panic!("frame {index} does not start with an Annex B start code"),
    };
    let nal_type = (header >> 1) & 0x3f;
    match frame_type {
        FrameType::Idr => assert_eq!(nal_type, 32, "frame {index} starts with NAL {nal_type}"),
        FrameType::P => assert!(nal_type < 32, "frame {index} starts with NAL {nal_type}"),
    }
}

fn check_decode(path: &Path, case: Case, frames: usize) {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-xerror"])
        .args(case.decoder())
        .arg("-i")
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg runs; it is in the Nix dev shell");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && errors.trim().is_empty(),
        "ffmpeg failed to decode the stream: {errors}"
    );

    let output = Command::new("ffprobe")
        .args(["-v", "error"])
        .args(case.decoder())
        .args(["-count_frames", "-select_streams", "v:0"])
        .args([
            "-show_entries",
            "stream=codec_name,profile,width,height,color_range,nb_read_frames",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe runs; it is in the Nix dev shell");
    assert!(output.status.success(), "ffprobe failed");
    let fields = String::from_utf8_lossy(&output.stdout);
    let field = |name: &str| {
        fields
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_else(|| panic!("ffprobe reported no {name}: {fields}"))
            .to_owned()
    };
    let (codec_name, profile) = match (case.codec, case.bit_depth) {
        (Codec::H265, BitDepth::Eight) => ("hevc", "Main"),
        (Codec::H265, BitDepth::Ten) => ("hevc", "Main 10"),
        (Codec::Av1, _) => ("av1", "Main"),
    };
    assert_eq!(field("codec_name"), codec_name);
    assert_eq!(field("profile"), profile);
    assert_eq!(field("width"), case.width.to_string());
    assert_eq!(field("height"), case.height.to_string());
    assert_eq!(field("color_range"), "pc");
    assert_eq!(field("nb_read_frames"), frames.to_string());
}

struct Psnr {
    mean: f64,
    min_frame: f64,
    planes: String,
}

/// Filters that [`psnr`] applies to the decoded and the reference frames before comparing
/// them, such as crops. Empty strings compare whole frames.
const WHOLE: [&str; 2] = ["", ""];

/// Runs ffmpeg's psnr filter between the decoded stream and the reference frames at
/// `indices`, which are streamed to it on stdin, after the filters in `crops`.
fn psnr(
    path: &Path,
    canvas: &Canvas,
    case: Case,
    indices: impl ExactSizeIterator<Item = usize> + Send,
    crops: [&str; 2],
) -> Psnr {
    let frames = indices.len();
    let stats = path.with_extension("psnr");
    let size = format!("{}x{}", case.width, case.height);
    let rate = FRAME_RATE.to_string();
    // Both inputs get frame-index timestamps in one time base so psnr pairs frame n with frame
    // n; the raw H.265 demuxer otherwise uses a 1/1200000 time base that drifts against the
    // reference. setparams gives both the stream's range and matrix, so ffmpeg compares the
    // planes as they are instead of converting the reference through RGB.
    let filter = format!(
        "[0:v]settb=1/{FRAME_RATE},setpts=N,setparams=range=pc:colorspace=bt709{}[decoded];\
         [1:v]settb=1/{FRAME_RATE},setpts=N,setparams=range=pc:colorspace=bt709{}[reference];\
         [decoded][reference]psnr=stats_file={}",
        crops[0],
        crops[1],
        stats.display()
    );
    let mut child = Command::new("ffmpeg")
        .args(["-v", "info", "-nostats", "-framerate", &rate])
        .args(case.decoder())
        .arg("-i")
        .arg(path)
        .args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            raw_pix_fmt(case.bit_depth),
            "-s",
            &size,
        ])
        .args(["-framerate", &rate, "-i", "pipe:0"])
        .args(["-lavfi", &filter, "-f", "null", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ffmpeg runs; it is in the Nix dev shell");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let output = std::thread::scope(|scope| {
        scope.spawn(move || {
            for index in indices {
                stdin
                    .write_all(&canvas.reference_yuv(index))
                    .expect("ffmpeg reads the reference frames");
            }
        });
        child.wait_with_output().expect("ffmpeg finishes")
    });
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "ffmpeg psnr failed: {log}");

    let summary = log
        .lines()
        .find_map(|line| Some(&line[line.find("PSNR y:")?..]))
        .unwrap_or_else(|| panic!("no PSNR summary in ffmpeg output: {log}"))
        .to_owned();
    let value = |name: &str| -> f64 {
        summary
            .split_whitespace()
            .find_map(|field| field.strip_prefix(name)?.strip_prefix(':'))
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("no {name} in `{summary}`"))
    };
    let frame_count = std::fs::read_to_string(&stats)
        .expect("ffmpeg wrote the stats file")
        .lines()
        .count();
    std::fs::remove_file(&stats).expect("the stats file can be removed");
    assert_eq!(frame_count, frames, "psnr compared every frame");
    Psnr {
        mean: value("average"),
        min_frame: value("min"),
        planes: summary,
    }
}

fn achieved_bitrate(frames: &[EncodedFrame]) -> f64 {
    let bytes: usize = frames.iter().map(|frame| frame.data.len()).sum();
    as_f64(bytes) * 8.0 * f64::from(FRAME_RATE) / as_f64(frames.len())
}

fn largest_p_frame(frames: &[EncodedFrame]) -> usize {
    frames
        .iter()
        .filter(|frame| frame.frame_type == FrameType::P)
        .map(|frame| frame.data.len())
        .max()
        .unwrap_or(0)
}

fn as_f64(value: usize) -> f64 {
    f64::from(u32::try_from(value).expect("test counts fit in u32"))
}

fn report(case: Case, frames: &[EncodedFrame], psnr: &Psnr) {
    let stats = |pick: fn(&EncodedFrame) -> Option<Duration>| {
        let mut values: Vec<f64> = frames
            .iter()
            .filter_map(pick)
            .map(|duration| duration.as_secs_f64() * 1000.0)
            .collect();
        if values.is_empty() {
            return "unavailable".to_owned();
        }
        values.sort_by(f64::total_cmp);
        let mean = values.iter().sum::<f64>() / as_f64(values.len());
        let percentile = |percent: usize| values[(values.len() - 1) * percent / 100];
        format!(
            "mean {mean:.2} ms, p50 {:.2}, p99 {:.2}, max {:.2}",
            percentile(50),
            percentile(99),
            percentile(100)
        )
    };
    let idr_sizes: Vec<_> = frames
        .iter()
        .filter(|frame| frame.frame_type == FrameType::Idr)
        .map(|frame| frame.data.len())
        .collect();
    println!(
        "{}x{} {:?} {:?}, {} frames at {FRAME_RATE} Hz, target {} bit/s\n  \
         encode call:  {}\n  gpu convert:  {}\n  gpu encode:   {}\n  \
         achieved {:.0} bit/s; IDR sizes {idr_sizes:?} B; largest P {} B \
         (budget {:.0} B per frame)\n  {}",
        case.width,
        case.height,
        case.format,
        case.bit_depth,
        case.frames,
        case.bitrate,
        stats(|frame| Some(frame.timing.total)),
        stats(|frame| frame.timing.gpu_convert),
        stats(|frame| frame.timing.gpu_encode),
        achieved_bitrate(frames),
        largest_p_frame(frames),
        case.frame_budget(),
        psnr.planes,
    );
}

/// A large test image. Each frame is a window into it that moves by [`PAN`] per frame, so the
/// reference conversion is computed once for the whole canvas.
struct Canvas {
    width: usize,
    /// Pixels in the channel order of the input format.
    pixels: Vec<u8>,
    /// The whole canvas as planar YUV 4:2:0 codes at the case's bit depth.
    yuv: Vec<u16>,
    case: Case,
}

impl Canvas {
    fn new(case: Case) -> Self {
        let (case_width, case_height) = case.size();
        let width = case_width + PAN.0 * case.frames;
        let height = case_height + PAN.1 * case.frames;
        let mut rgba = vec![0; width * height * 4];
        for (y, row) in (0..).zip(rgba.chunks_exact_mut(width * 4)) {
            for (x, pixel) in (0..).zip(row.as_chunks_mut::<4>().0) {
                *pixel = pattern(x, y);
            }
        }

        let yuv = yuv420_codes(&rgba, width, height, case.bit_depth);
        if matches!(
            case.format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
        ) {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Self {
            width,
            pixels: rgba,
            yuv,
            case,
        }
    }

    fn origin(index: usize) -> (usize, usize) {
        (PAN.0 * index, PAN.1 * index)
    }

    /// Fills `upload` with frame `index`.
    fn upload(&self, upload: &mut Upload, index: usize) {
        let (x0, y0) = Self::origin(index);
        let row_bytes = self.case.size().0 * 4;
        for (row, out_row) in upload.pixels().chunks_exact_mut(row_bytes).enumerate() {
            let start = ((y0 + row) * self.width + x0) * 4;
            out_row.copy_from_slice(&self.pixels[start..start + row_bytes]);
        }
        upload.copy();
    }

    /// The frame as raw planar YUV 4:2:0, BT.709 full range, at the case's bit depth.
    fn reference_yuv(&self, index: usize) -> Vec<u8> {
        let (x0, y0) = Self::origin(index);
        let (width, height) = self.case.size();
        let mut yuv = Vec::with_capacity(width * height * 3 / 2);
        for row in 0..height {
            let start = (y0 + row) * self.width + x0;
            yuv.extend_from_slice(&self.yuv[start..start + width]);
        }
        let luma_size = self.yuv.len() * 2 / 3;
        for plane in [luma_size, luma_size * 5 / 4] {
            for row in 0..height / 2 {
                let start = plane + (y0 / 2 + row) * (self.width / 2) + x0 / 2;
                yuv.extend_from_slice(&self.yuv[start..start + width / 2]);
            }
        }
        to_bytes(&yuv, self.case.bit_depth)
    }
}

/// Encodes `case.frames` frames of [`fill_with_noise`], setting the bitrate `bitrate_at` names
/// before a frame.
fn encode_noise(
    device: &Arc<Device>,
    case: Case,
    config: Config,
    bitrate_at: impl Fn(usize) -> Option<u64>,
) -> Vec<EncodedFrame> {
    let mut encoder = Encoder::new(Arc::clone(device), 0, config)
        .expect("the encoder supports this configuration");
    let mut upload = Upload::new(device, case.width, case.height, case.format);
    let mut frames = Vec::with_capacity(case.frames);
    for index in 0..case.frames {
        fill_with_noise(upload.pixels(), case.width as usize, index);
        upload.copy();
        if let Some(bitrate) = bitrate_at(index) {
            encoder.set_bitrate(bitrate);
        }
        // SAFETY: as in `encode_stream`.
        let frame = unsafe { encoder.encode(&upload.input()) }.expect("encoding a frame succeeds");
        frames.push(frame);
    }
    frames
}

/// Fills RGBA rows `width` pixels wide with hashed noise over moving bars, which changes every
/// frame and needs more than any streaming bitrate, so rate control alone sets frame sizes.
fn fill_with_noise(pixels: &mut [u8], width: usize, index: usize) {
    for (offset, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (offset % width, offset / width);
        let hash = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ (index * 977))
            .wrapping_mul(2_246_822_519);
        let noise = hash.to_le_bytes()[2];
        let bar = if ((x + 3 * index) / 9 + y / 11).is_multiple_of(2) {
            200
        } else {
            0
        };
        *pixel = [noise, bar, noise / 2 + bar / 3, 255];
    }
}

/// Smooth gradients, soft rings and a checkerboard with hard edges.
fn pattern(x: u32, y: u32) -> [u8; 4] {
    let (fx, fy) = (f64::from(x), f64::from(y));
    let rings = ((fx - 900.0).hypot(fy - 700.0) / 23.0).sin();
    let checker = (x / 48 + y / 48).is_multiple_of(2);
    let red = 0.5 + 0.35 * (fx / 211.0).sin() + 0.1 * rings;
    let green = 0.5 + 0.3 * (fy / 157.0 + fx / 401.0).cos();
    let blue = if checker { 0.8 } else { 0.25 } + 0.1 * rings;
    [to_u8(red), to_u8(green), to_u8(blue), 255]
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=255 first"
)]
fn to_u8(value: f64) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}
