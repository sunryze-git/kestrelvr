//! NV12 or P010 to RGB on the CPU, scaled to the window as it converts, so
//! the cost follows the window size rather than the stream size. A foveated
//! picture is sampled back through the inverse of its warp.

use kestrel_decode::{FrameStorage, Nv12Planes, P010Planes};
use kestrel_proto::frame::{Axis, Foveation};
use rayon::prelude::*;

/// BT.709 full range, the colour space `kestrel-encode` signals (encode.md),
/// as 16.16 fixed point.
const CR_TO_R: i32 = 103_206;
const CB_TO_G: i32 = 12_275;
const CR_TO_G: i32 = 30_677;
const CB_TO_B: i32 = 121_608;

/// A decoded picture's planes in system memory.
#[derive(Debug, Clone, Copy)]
pub enum CpuPlanes<'a> {
    Nv12(&'a Nv12Planes),
    P010(&'a P010Planes),
}

impl<'a> CpuPlanes<'a> {
    /// The planes of `storage`, if it is in system memory.
    #[must_use]
    pub fn of(storage: &'a FrameStorage) -> Option<Self> {
        match storage {
            FrameStorage::Cpu(planes) => Some(Self::Nv12(planes)),
            FrameStorage::CpuP010(planes) => Some(Self::P010(planes)),
            _ => None,
        }
    }

    /// The largest code: 255 or 1023.
    pub fn max(self) -> i64 {
        match self {
            Self::Nv12(_) => 255,
            Self::P010(_) => 1023,
        }
    }

    /// The code of luma sample `x` in row `y`.
    pub fn luma(self, x: usize, y: usize) -> u32 {
        match self {
            Self::Nv12(planes) => u32::from(planes.y[y * planes.y_stride + x]),
            Self::P010(planes) => p010_sample(&planes.y, y * planes.y_stride + 2 * x),
        }
    }

    /// The Cb and Cr codes of the chroma sample at luma column `x`, which is
    /// even, in chroma row `y`.
    fn chroma(self, x: usize, y: usize) -> (u32, u32) {
        match self {
            Self::Nv12(planes) => {
                let at = y * planes.uv_stride + x;
                (u32::from(planes.uv[at]), u32::from(planes.uv[at + 1]))
            }
            Self::P010(planes) => {
                let at = y * planes.uv_stride + 2 * x;
                (p010_sample(&planes.uv, at), p010_sample(&planes.uv, at + 2))
            }
        }
    }
}

/// The 10-bit code in the top bits of the little-endian sample at `at`.
fn p010_sample(plane: &[u8], at: usize) -> u32 {
    u32::from(u16::from_le_bytes([plane[at], plane[at + 1]]) >> 6)
}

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
pub fn to_rgb(planes: CpuPlanes<'_>, scale: Scale, out: &mut [u32]) {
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

fn convert_row(planes: CpuPlanes<'_>, columns: &[usize], source_y: usize, row: &mut [u32]) {
    let max = planes.max();
    // A code in 16.16 fixed point on the 8-bit scale.
    let fixed = |code: i64| ((code * 255) << 16) / max;
    for (&x, pixel) in columns.iter().zip(row.iter_mut()) {
        let luma_sum = planes.luma(x, source_y)
            + planes.luma(x + 1, source_y)
            + planes.luma(x, source_y + 1)
            + planes.luma(x + 1, source_y + 1);
        let (cb, cr) = planes.chroma(x & !1, source_y / 2);
        let y = fixed(i64::from(luma_sum)) / 4;
        let cb = fixed(i64::from(cb) - (max + 1) / 2);
        let cr = fixed(i64::from(cr) - (max + 1) / 2);
        let red = channel(y + ((i64::from(CR_TO_R) * cr) >> 16));
        let green = channel(y - ((i64::from(CB_TO_G) * cb + i64::from(CR_TO_G) * cr) >> 16));
        let blue = channel(y + ((i64::from(CB_TO_B) * cb) >> 16));
        *pixel = red << 16 | green << 8 | blue;
    }
}

fn channel(fixed: i64) -> u32 {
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

    /// `planes` as P010 of the same colours: each code scaled to 10 bits,
    /// around 512 for chroma, and moved into the top bits.
    fn as_p010(planes: &Nv12Planes) -> P010Planes {
        let samples = |plane: &[u8], offset: f64| {
            plane
                .iter()
                .flat_map(|&code| {
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "the codes lie in 0..=1023"
                    )]
                    let code =
                        ((f64::from(code) - offset) * 1023.0 / 255.0 + offset * 4.0).round() as u16;
                    (code << 6).to_le_bytes()
                })
                .collect()
        };
        P010Planes {
            y: samples(&planes.y, 0.0),
            uv: samples(&planes.uv, 128.0),
            y_stride: 2 * planes.y_stride,
            uv_stride: 2 * planes.uv_stride,
        }
    }

    fn convert(planes: &Nv12Planes, source: (usize, usize), target: (usize, usize)) -> Vec<u32> {
        let mut out = vec![0; target.0 * target.1];
        to_rgb(
            CpuPlanes::Nv12(planes),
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
    fn converts_p010_like_the_same_colours_in_nv12() {
        for (y, cb, cr) in [
            (128, 128, 128),
            (255, 128, 128),
            (54, 99, 255),
            (20, 200, 60),
        ] {
            let nv12 = uniform(4, 4, y, cb, cr);
            let p010 = as_p010(&nv12);
            let mut out = vec![0; 4];
            to_rgb(
                CpuPlanes::P010(&p010),
                Scale {
                    source: (4, 4),
                    target: (2, 2),
                    foveation: None,
                },
                &mut out,
            );
            let expected = convert(&nv12, (4, 4), (2, 2));
            for (got, expected) in out.iter().zip(&expected) {
                for shift in [0, 8, 16] {
                    let (got, expected) = (got >> shift & 0xff, expected >> shift & 0xff);
                    assert!(
                        got.abs_diff(expected) <= 1,
                        "{got} {expected} for {y} {cb} {cr}"
                    );
                }
            }
        }
        // A 10-bit step between two 8-bit codes shows between them.
        let mut grey = as_p010(&uniform(4, 4, 128, 128, 128));
        for sample in grey.y.as_chunks_mut::<2>().0 {
            *sample = (514_u16 << 6).to_le_bytes();
        }
        let mut out = vec![0; 1];
        to_rgb(
            CpuPlanes::P010(&grey),
            Scale {
                source: (4, 4),
                target: (1, 1),
                foveation: None,
            },
            &mut out,
        );
        assert_eq!(out[0], 0x0080_8080);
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
        to_rgb(
            CpuPlanes::Nv12(&planes),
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
