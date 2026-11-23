//! NV12 to RGB on the CPU, scaled to the window as it converts, so the cost
//! follows the window size rather than the stream size.

use std::num::NonZeroUsize;
use std::thread;

use kestrel_decode::Nv12Planes;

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
    let columns: Vec<usize> = (0..width)
        .map(|x| (x * source_width / width).min(source_width - 2))
        .collect();
    let threads = thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(8);
    let rows_per_thread = height.div_ceil(threads);
    thread::scope(|scope| {
        for (chunk, rows) in out[..width * height]
            .chunks_mut(rows_per_thread * width)
            .enumerate()
        {
            let columns = &columns;
            scope.spawn(move || {
                for (offset, row) in rows.chunks_exact_mut(width).enumerate() {
                    let y = chunk * rows_per_thread + offset;
                    let source_y = (y * source_height / height).min(source_height - 2);
                    convert_row(planes, source_y, columns, row);
                }
            });
        }
    });
}

fn convert_row(planes: &Nv12Planes, source_y: usize, columns: &[usize], row: &mut [u32]) {
    let luma = &planes.y[source_y * planes.y_stride..];
    let luma_below = &planes.y[(source_y + 1) * planes.y_stride..];
    let chroma = &planes.uv[source_y / 2 * planes.uv_stride..];
    for (pixel, &x) in row.iter_mut().zip(columns) {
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
        nv12_to_rgb(planes, Scale { source, target }, &mut out);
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
