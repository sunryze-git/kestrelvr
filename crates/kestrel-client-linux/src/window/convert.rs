//! NV12 to RGB on the CPU, scaled to the window as it converts, so the cost
//! follows the window size rather than the stream size. A foveated picture
//! is sampled back through the inverse of its warp.

use kestrel_decode::Nv12Planes;
use kestrel_proto::frame::{Axis, Foveation};
use rayon::prelude::*;

/// BT.709 full range, the colour space `kestrel-encode` signals (encode.md),
/// as 16.16 fixed point.
const CR_TO_R: i32 = 103_206;
const CB_TO_G: i32 = 12_275;
const CR_TO_G: i32 = 30_677;
const CB_TO_B: i32 = 121_608;

/// A source picture and the size it is shown at.
#[derive(Debug, Clone, Copy)]
pub struct Scale {
    pub source: (usize, usize),
    pub target: (usize, usize),
    /// The warp the picture was encoded through.
    pub foveation: Option<Foveation>,
}

impl Scale {
    /// The eye size a picture of `source` size was warped from, or `source`
    /// if it is not foveated.
    #[must_use]
    pub fn eye_size(source: (usize, usize), foveation: Option<&Foveation>) -> (usize, usize) {
        let unscaled = |len: usize, axis: &Axis| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "picture sizes are far below 2^24 and scales are above 0"
            )]
            let len = (len as f32 / axis.scale).round() as usize;
            len
        };
        foveation.map_or(source, |foveation| {
            (
                unscaled(source.0, &foveation.x),
                unscaled(source.1, &foveation.y),
            )
        })
    }
}

/// Writes `planes`, scaled per `scale`, into `out` as `0x00RRGGBB` rows of
/// `scale.target.0` pixels. Each output pixel averages a 2x2 luma block
/// around its source position, which keeps thin lines from vanishing when
/// a 1832-pixel eye is shown a few hundred pixels wide.
pub fn nv12_to_rgb(planes: &Nv12Planes, scale: Scale, out: &mut [u32]) {
    let (width, height) = scale.target;
    let (source_width, source_height) = scale.source;
    if width == 0 || height == 0 || source_width < 2 || source_height < 2 {
        return;
    }
    let rows = source_pixels(
        height,
        source_height,
        scale.foveation.as_ref().map(|warp| &warp.y),
    );
    let columns = source_pixels(
        width,
        source_width,
        scale.foveation.as_ref().map(|warp| &warp.x),
    );
    out[..width * height]
        .par_chunks_exact_mut(width)
        .zip(rows)
        .for_each(|(row, source_y)| convert_row(planes, &columns, source_y, row));
}

/// For each of `target` pixels along an axis, the first of the two source
/// pixels it averages, through the inverse of `warp` if there is one.
fn source_pixels(target: usize, source: usize, warp: Option<&Axis>) -> Vec<usize> {
    (0..target)
        .map(|pixel| {
            let first = warp.map_or(pixel * source / target, |axis| {
                // The pair of source pixels centred nearest the position.
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    clippy::cast_precision_loss,
                    reason = "positions lie within pictures of a few thousand pixels"
                )]
                let first = (axis.encoded_of((pixel as f32 + 0.5) / target as f32) * source as f32
                    - 1.0)
                    .round()
                    .max(0.0) as usize;
                first
            });
            first.min(source - 2)
        })
        .collect()
}

fn convert_row(planes: &Nv12Planes, columns: &[usize], source_y: usize, row: &mut [u32]) {
    let luma = &planes.y[source_y * planes.y_stride..];
    let luma_below = &planes.y[(source_y + 1) * planes.y_stride..];
    let chroma = &planes.uv[source_y / 2 * planes.uv_stride..];
    for (&x, pixel) in columns.iter().zip(row.iter_mut()) {
        let y = (u32::from(luma[x])
            + u32::from(luma[x + 1])
            + u32::from(luma_below[x])
            + u32::from(luma_below[x + 1])
            + 2)
            / 4;
        let chroma_x = x & !1;
        let cb = i32::from(chroma[chroma_x]) - 128;
        let cr = i32::from(chroma[chroma_x + 1]) - 128;
        let y = i32::try_from(y).unwrap_or(255) << 16;
        let red = channel(y + CR_TO_R * cr);
        let green = channel(y - CB_TO_G * cb - CR_TO_G * cr);
        let blue = channel(y + CB_TO_B * cb);
        *pixel = red << 16 | green << 8 | blue;
    }
}

fn channel(fixed: i32) -> u32 {
    u32::try_from((fixed + (1 << 15)) >> 16)
        .unwrap_or(0)
        .min(255)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uniform(width: usize, height: usize, y: u8, cb: u8, cr: u8) -> Nv12Planes {
        Nv12Planes {
            y: vec![y; width * height],
            uv: [cb, cr].repeat(width / 2 * height / 2),
            y_stride: width,
            uv_stride: width,
        }
    }

    fn convert(planes: &Nv12Planes, source: (usize, usize), target: (usize, usize)) -> Vec<u32> {
        let mut out = vec![0; target.0 * target.1];
        nv12_to_rgb(
            planes,
            Scale {
                source,
                target,
                foveation: None,
            },
            &mut out,
        );
        out
    }

    #[test]
    fn converts_bt709_full_range() {
        // Grey stays grey, and full-range white is 255.
        assert!(
            convert(&uniform(4, 4, 128, 128, 128), (4, 4), (2, 2))
                .iter()
                .all(|&pixel| pixel == 0x0080_8080)
        );
        assert!(
            convert(&uniform(4, 4, 255, 128, 128), (4, 4), (2, 2))
                .iter()
                .all(|&pixel| pixel == 0x00ff_ffff)
        );
        // Pure BT.709 red is Y 54, Cb 99, Cr 255 in full range.
        let red = convert(&uniform(4, 4, 54, 99, 255), (4, 4), (1, 1))[0];
        assert!(
            red >> 16 >= 250 && red >> 8 & 0xff <= 3 && red & 0xff <= 3,
            "{red:06x}"
        );
    }

    #[test]
    fn undoes_the_foveation_warp() {
        // The halves meet in the middle of the picture, which the warp took
        // from left of the middle of the eye.
        let axis = Axis {
            center: 0.3,
            scale: 0.5,
            fovea: 0.05,
        };
        let foveation = Foveation {
            x: axis,
            y: Axis::IDENTITY,
        };
        let (width, height) = (128, 8);
        let mut planes = uniform(width, height, 0, 128, 128);
        for row in planes.y.chunks_exact_mut(width) {
            row[width / 2..].fill(255);
        }
        let eye = Scale::eye_size((width, height), Some(&foveation));
        assert_eq!(eye, (256, 8));
        let mut out = vec![0; eye.0 * eye.1];
        nv12_to_rgb(
            &planes,
            Scale {
                source: (width, height),
                target: eye,
                foveation: Some(foveation),
            },
            &mut out,
        );
        let edge = out[..eye.0]
            .iter()
            .position(|&pixel| pixel != 0)
            .expect("an edge");
        #[expect(clippy::cast_precision_loss, reason = "positions below 256")]
        let edge = edge as f32 / 256.0;
        let expected = foveation.x.source_of(0.5);
        assert!((edge - expected).abs() < 2.0 / 256.0, "{edge} {expected}");
        assert!(expected < 0.45);
    }

    #[test]
    fn scales_to_the_target_and_keeps_halves_apart() {
        let (width, height) = (64, 32);
        let mut planes = uniform(width, height, 0, 128, 128);
        for row in planes.y.chunks_exact_mut(width) {
            row[width / 2..].fill(255);
        }
        let out = convert(&planes, (width, height), (16, 9));
        for row in out.as_chunks::<16>().0 {
            assert!(row[..7].iter().all(|&pixel| pixel == 0));
            assert!(row[9..].iter().all(|&pixel| pixel == 0x00ff_ffff));
        }
    }
}
