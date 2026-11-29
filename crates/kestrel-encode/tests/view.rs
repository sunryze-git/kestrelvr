//! Scales crops of an uploaded pattern with the VR View pass and checks the `BGRx` rows it
//! writes.
//!
//! These tests need a GPU with Vulkan Video H.265 encode, which `Device::new` looks for, so they
//! are ignored by default. Run them with
//! `cargo nextest run -p kestrel-encode --run-ignored only --no-capture --test-threads 1 -E 'binary(view)'`.

#[allow(dead_code, reason = "the YUV helpers serve the encode tests")]
mod support;

use std::{sync::Arc, time::Duration};

use ash::vk;
use kestrel_encode::{Device, ViewBuffer, ViewCrop, ViewScaler, ViewSource};
use support::Upload;

const SOURCE: vk::Extent2D = vk::Extent2D {
    width: 64,
    height: 48,
};
const TIMEOUT: Duration = Duration::from_secs(1);

/// An RGBA pattern in which every texel differs from its neighbours.
fn pattern() -> Vec<u8> {
    let mut rgba = Vec::new();
    for y in 0..SOURCE.height {
        for x in 0..SOURCE.width {
            let [x, y] = [x, y].map(|value| u8::try_from(value).expect("the pattern is small"));
            rgba.extend_from_slice(&[
                x.wrapping_mul(4).wrapping_add(y),
                y.wrapping_mul(5).wrapping_add(x.wrapping_mul(3)),
                x.wrapping_mul(y),
                128,
            ]);
        }
    }
    rgba
}

fn srgb_to_linear(code: u8) -> f64 {
    let value = f64::from(code) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(linear: f64) -> f64 {
    let value = if linear < 0.003_130_8 {
        12.92 * linear
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    };
    value * 255.0
}

/// Scales `crop` of the pattern uploaded as `format` to `output` and returns the `BGRx` rows.
fn scale(
    device: &Arc<Device>,
    scaler: &mut ViewScaler,
    format: vk::Format,
    crop: ViewCrop,
    output: vk::Extent2D,
) -> Vec<u8> {
    let mut upload = Upload::new(device, SOURCE.width, SOURCE.height, format);
    upload.pixels().copy_from_slice(&pattern());
    upload.copy();
    let input = upload.input();
    let source = ViewSource {
        image: input.image,
        format: input.format,
        extent: input.extent,
        array_layer: input.array_layer,
        layout: input.layout,
    };
    let len = u64::from(output.width) * u64::from(output.height) * 4;
    let target = ViewBuffer::new(device, len).expect("the device has host-visible memory");
    // SAFETY: the uploaded image is a sampled RGBA image on the compute queue, its upload has
    // completed, and it and the target outlive the wait below.
    unsafe { scaler.submit(&source, crop, output, &target) }.expect("the pass is submitted");
    scaler.wait(&target, TIMEOUT).expect("the pass completes");
    target.as_ref().to_vec()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "the pattern's sizes are far below f32's integer precision"
)]
fn texel_crop(x: u32, y: u32, width: u32, height: u32) -> ViewCrop {
    ViewCrop {
        x: x as f32 / SOURCE.width as f32,
        y: y as f32 / SOURCE.height as f32,
        width: width as f32 / SOURCE.width as f32,
        height: height as f32 / SOURCE.height as f32,
    }
}

fn copies_a_crop_texel_for_texel(format: vk::Format) {
    let device = Device::new().expect("a GPU with Vulkan Video H.265 encode");
    let mut scaler = ViewScaler::new(&device).expect("the view pipeline is created");
    let (left, top, width, height) = (17, 9, 30, 22);
    let bgrx = scale(
        &device,
        &mut scaler,
        format,
        texel_crop(left, top, width, height),
        vk::Extent2D { width, height },
    );
    let source = pattern();
    let row = SOURCE.width as usize * 4;
    for y in 0..height as usize {
        for x in 0..width as usize {
            let at = (top as usize + y) * row + (left as usize + x) * 4;
            let expected = [source[at + 2], source[at + 1], source[at], 255];
            let got = &bgrx[(y * width as usize + x) * 4..][..4];
            assert_eq!(got, expected, "{format:?} pixel ({x}, {y})");
        }
    }
}

/// Scales the whole pattern down by `factor` on each axis and checks that each output pixel is
/// the mean of its `factor` by `factor` block, in linear light for an sRGB format.
fn averages_blocks(format: vk::Format, factor: usize) {
    let srgb = format == vk::Format::R8G8B8A8_SRGB;
    let device = Device::new().expect("a GPU with Vulkan Video H.265 encode");
    let mut scaler = ViewScaler::new(&device).expect("the view pipeline is created");
    let step = u32::try_from(factor).expect("the factor is small");
    let output = vk::Extent2D {
        width: SOURCE.width / step,
        height: SOURCE.height / step,
    };
    let full = texel_crop(0, 0, SOURCE.width, SOURCE.height);
    let bgrx = scale(&device, &mut scaler, format, full, output);
    // A second pass on the same scaler gives the same result.
    assert_eq!(bgrx, scale(&device, &mut scaler, format, full, output));
    let source = pattern();
    let row = SOURCE.width as usize * 4;
    #[expect(
        clippy::cast_precision_loss,
        reason = "the block has at most 16 texels"
    )]
    let texel_count = (factor * factor) as f64;
    for y in 0..output.height as usize {
        for x in 0..output.width as usize {
            let got = &bgrx[(y * output.width as usize + x) * 4..][..4];
            assert_eq!(got[3], 255, "{format:?} pixel ({x}, {y}) is opaque");
            for channel in 0..3 {
                let texels = (0..factor).flat_map(|dy| {
                    let source = &source;
                    (0..factor).map(move |dx| {
                        source[(factor * y + dy) * row + (factor * x + dx) * 4 + channel]
                    })
                });
                let (expected, tolerance) = if srgb {
                    let linear = texels.map(srgb_to_linear).sum::<f64>();
                    (linear_to_srgb(linear / texel_count), 1.0)
                } else {
                    let sum = texels.map(f64::from).sum::<f64>();
                    (sum / texel_count, 0.5)
                };
                let error = (f64::from(got[2 - channel]) - expected).abs();
                assert!(
                    error <= tolerance + 1e-3,
                    "{format:?} pixel ({x}, {y}) channel {channel} is {} for a mean of {expected}",
                    got[2 - channel]
                );
            }
        }
    }
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode; run with --run-ignored only"]
fn copies_a_unorm_crop_texel_for_texel() {
    copies_a_crop_texel_for_texel(vk::Format::R8G8B8A8_UNORM);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode; run with --run-ignored only"]
fn copies_an_srgb_crop_texel_for_texel() {
    copies_a_crop_texel_for_texel(vk::Format::R8G8B8A8_SRGB);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode; run with --run-ignored only"]
fn averages_unorm_texels_at_half_size() {
    averages_blocks(vk::Format::R8G8B8A8_UNORM, 2);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode; run with --run-ignored only"]
fn averages_srgb_texels_in_linear_light_at_half_size() {
    averages_blocks(vk::Format::R8G8B8A8_SRGB, 2);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode; run with --run-ignored only"]
fn averages_unorm_texels_at_quarter_size() {
    averages_blocks(vk::Format::R8G8B8A8_UNORM, 4);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode; run with --run-ignored only"]
fn averages_srgb_texels_in_linear_light_at_quarter_size() {
    averages_blocks(vk::Format::R8G8B8A8_SRGB, 4);
}
