//! Planar YUV to NV12 and P010 conversion helpers, shared by the `FFmpeg`
//! backend and benchmarks.

use crate::{Nv12Planes, P010Planes};

/// Planar 4:2:0 source buffers (`Y`, `Cb`, `Cr`) with strides and dimensions.
#[derive(Debug, Clone, Copy)]
pub struct PlanarSource<'a> {
    pub y: &'a [u8],
    pub y_stride: usize,
    pub u: &'a [u8],
    pub u_stride: usize,
    pub v: &'a [u8],
    pub v_stride: usize,
    pub width: usize,
    pub chroma_width: usize,
    pub height: usize,
}

/// Copies `src` into `dst` without reallocating or clearing when `dst` already
/// has the exact length.
#[inline]
pub(crate) fn copy_plane(src: &[u8], dst: &mut Vec<u8>) {
    if dst.len() == src.len() {
        dst.copy_from_slice(src);
    } else {
        dst.clear();
        dst.extend_from_slice(src);
    }
}

/// Ensures `dst.len() == len` without zero-filling an already-sized recycled
/// buffer.
#[inline]
fn ensure_len(dst: &mut Vec<u8>, len: usize) {
    if dst.len() != len {
        if dst.is_empty() && dst.capacity() == 0 {
            *dst = vec![0; len];
        } else {
            dst.resize(len, 0);
        }
    }
}

#[inline]
fn interleave_u8_row(u: &[u8], v: &[u8], out: &mut [u8]) {
    let (u_chunks, u_rem) = u.as_chunks::<16>();
    let (v_chunks, v_rem) = v.as_chunks::<16>();
    let (out_chunks, out_rem) = out.as_chunks_mut::<32>();
    for ((dst, uc), vc) in out_chunks.iter_mut().zip(u_chunks).zip(v_chunks) {
        for i in 0..16 {
            dst[2 * i] = uc[i];
            dst[2 * i + 1] = vc[i];
        }
    }
    for ((pair, &cb), &cr) in out_rem
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(u_rem)
        .zip(v_rem)
    {
        *pair = [cb, cr];
    }
}

#[inline]
fn shift_u16_le_row(src: &[u8], out: &mut [u8]) {
    for (dst, sample) in out
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<2>().0)
    {
        *dst = (u16::from_le_bytes(*sample) << 6).to_le_bytes();
    }
}

#[inline]
fn interleave_p010_row(u: &[u8], v: &[u8], out: &mut [u8]) {
    for ((pair, cb), cr) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(u.as_chunks::<2>().0)
        .zip(v.as_chunks::<2>().0)
    {
        let cb = (u16::from_le_bytes(*cb) << 6).to_le_bytes();
        let cr = (u16::from_le_bytes(*cr) << 6).to_le_bytes();
        *pair = [cb[0], cb[1], cr[0], cr[1]];
    }
}

/// Copies planar 8-bit 4:2:0 planes into interleaved NV12 `planes`, reusing
/// their buffers without zero-filling recycled storage.
pub(crate) fn fill_nv12_from_yuv420p(src: &PlanarSource<'_>, planes: &mut Nv12Planes) {
    let chroma_height = src.height.div_ceil(2);
    planes.y_stride = src.y_stride;
    copy_plane(&src.y[..src.y_stride * src.height], &mut planes.y);
    planes.uv_stride = src.chroma_width * 2;
    ensure_len(&mut planes.uv, planes.uv_stride * chroma_height);
    if planes.uv_stride == 0 {
        return;
    }
    if src.u_stride == src.chroma_width && src.v_stride == src.chroma_width {
        let len = src.chroma_width * chroma_height;
        interleave_u8_row(&src.u[..len], &src.v[..len], &mut planes.uv);
    } else {
        for (row, uv_row) in planes.uv.chunks_exact_mut(planes.uv_stride).enumerate() {
            let u_row = &src.u[row * src.u_stride..][..src.chroma_width];
            let v_row = &src.v[row * src.v_stride..][..src.chroma_width];
            interleave_u8_row(u_row, v_row, uv_row);
        }
    }
}

/// Copies planar 10-bit 4:2:0 planes (`YUV420P10LE`) into P010 `planes`,
/// shifting samples into the top 10 bits and interleaving chroma.
pub(crate) fn fill_p010_from_yuv420p10le(src: &PlanarSource<'_>, planes: &mut P010Planes) {
    let chroma_height = src.height.div_ceil(2);
    let y_row_bytes = src.width * 2;
    planes.y_stride = y_row_bytes;
    ensure_len(&mut planes.y, y_row_bytes * src.height);
    if y_row_bytes > 0 {
        if src.y_stride == y_row_bytes {
            shift_u16_le_row(&src.y[..y_row_bytes * src.height], &mut planes.y);
        } else {
            for (row, y_row) in planes.y.chunks_exact_mut(y_row_bytes).enumerate() {
                let source = &src.y[row * src.y_stride..][..y_row_bytes];
                shift_u16_le_row(source, y_row);
            }
        }
    }

    let chroma_bytes = src.chroma_width * 2;
    planes.uv_stride = src.chroma_width * 4;
    ensure_len(&mut planes.uv, planes.uv_stride * chroma_height);
    if planes.uv_stride == 0 {
        return;
    }
    if src.u_stride == chroma_bytes && src.v_stride == chroma_bytes {
        let len = chroma_bytes * chroma_height;
        interleave_p010_row(&src.u[..len], &src.v[..len], &mut planes.uv);
    } else {
        for (row, uv_row) in planes.uv.chunks_exact_mut(planes.uv_stride).enumerate() {
            let u_row = &src.u[row * src.u_stride..][..chroma_bytes];
            let v_row = &src.v[row * src.v_stride..][..chroma_bytes];
            interleave_p010_row(u_row, v_row, uv_row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scalar_nv12(src: &PlanarSource<'_>) -> Nv12Planes {
        let chroma_height = src.height.div_ceil(2);
        let y = src.y[..src.y_stride * src.height].to_vec();
        let uv_stride = src.chroma_width * 2;
        let mut uv = vec![0u8; uv_stride * chroma_height];
        for (row, uv_row) in uv.chunks_exact_mut(uv_stride).enumerate() {
            let u_row = &src.u[row * src.u_stride..][..src.chroma_width];
            let v_row = &src.v[row * src.v_stride..][..src.chroma_width];
            for ((pair, &cb), &cr) in uv_row
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(u_row)
                .zip(v_row)
            {
                *pair = [cb, cr];
            }
        }
        Nv12Planes {
            y,
            uv,
            y_stride: src.y_stride,
            uv_stride,
        }
    }

    fn scalar_p010(src: &PlanarSource<'_>) -> P010Planes {
        let chroma_height = src.height.div_ceil(2);
        let to_p010 = |sample: &[u8; 2]| (u16::from_le_bytes(*sample) << 6).to_le_bytes();
        let y_stride = src.width * 2;
        let mut y = vec![0u8; y_stride * src.height];
        for (row, y_row) in y.chunks_exact_mut(y_stride).enumerate() {
            let source = &src.y[row * src.y_stride..][..y_stride];
            for (out, sample) in y_row
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(source.as_chunks::<2>().0)
            {
                *out = to_p010(sample);
            }
        }
        let uv_stride = src.chroma_width * 4;
        let mut uv = vec![0u8; uv_stride * chroma_height];
        for (row, uv_row) in uv.chunks_exact_mut(uv_stride).enumerate() {
            let u_row = &src.u[row * src.u_stride..][..src.chroma_width * 2];
            let v_row = &src.v[row * src.v_stride..][..src.chroma_width * 2];
            for ((pair, cb), cr) in uv_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(u_row.as_chunks::<2>().0)
                .zip(v_row.as_chunks::<2>().0)
            {
                let [cb, cr] = [to_p010(cb), to_p010(cr)];
                *pair = [cb[0], cb[1], cr[0], cr[1]];
            }
        }
        P010Planes {
            y,
            uv,
            y_stride,
            uv_stride,
        }
    }

    #[test]
    fn nv12_matches_scalar_across_widths_strides_and_recycled_buffers() {
        let mut reused = Nv12Planes::default();
        for (width, height, pad) in [
            (2, 2, 0),
            (14, 6, 0),
            (30, 8, 5),
            (34, 10, 0),
            (66, 12, 16),
            (130, 14, 13),
            (14, 6, 3),
        ] {
            let chroma_width = width / 2;
            let chroma_height = height / 2;
            let y_stride = width + pad;
            let c_stride = chroma_width + pad;
            let y: Vec<u8> = (0..y_stride * height)
                .map(|i: usize| i.wrapping_mul(31).to_le_bytes()[0])
                .collect();
            let u: Vec<u8> = (0..c_stride * chroma_height)
                .map(|i: usize| i.wrapping_mul(17).to_le_bytes()[0])
                .collect();
            let v: Vec<u8> = (0..c_stride * chroma_height)
                .map(|i: usize| i.wrapping_mul(29).to_le_bytes()[0])
                .collect();
            let src = PlanarSource {
                y: &y,
                y_stride,
                u: &u,
                u_stride: c_stride,
                v: &v,
                v_stride: c_stride,
                width,
                chroma_width,
                height,
            };
            let expected = scalar_nv12(&src);

            // Fresh buffer.
            let mut got = Nv12Planes::default();
            fill_nv12_from_yuv420p(&src, &mut got);
            assert_eq!(got, expected, "fresh {width}x{height} pad={pad}");

            // Recycled buffer pre-filled with sentinel bytes.
            got.y.fill(0xff);
            got.uv.fill(0xff);
            fill_nv12_from_yuv420p(&src, &mut got);
            assert_eq!(got, expected, "recycled {width}x{height} pad={pad}");

            // Reused across growing and shrinking frame sizes.
            reused.y.fill(0xee);
            reused.uv.fill(0xee);
            fill_nv12_from_yuv420p(&src, &mut reused);
            assert_eq!(reused, expected, "reused {width}x{height} pad={pad}");
        }
    }

    #[test]
    fn p010_matches_scalar_across_widths_strides_and_recycled_buffers() {
        let mut reused = P010Planes::default();
        for (width, height, pad) in [
            (2, 2, 0),
            (14, 6, 0),
            (18, 8, 8),
            (32, 10, 0),
            (34, 12, 12),
            (130, 14, 16),
            (14, 6, 4),
        ] {
            let chroma_width = width / 2;
            let chroma_height = height / 2;
            let y_stride = width * 2 + pad;
            let c_stride = chroma_width * 2 + pad;
            let y: Vec<u8> = (0..y_stride * height)
                .map(|i: usize| i.wrapping_mul(37).to_le_bytes()[0])
                .collect();
            let u: Vec<u8> = (0..c_stride * chroma_height)
                .map(|i: usize| i.wrapping_mul(19).to_le_bytes()[0])
                .collect();
            let v: Vec<u8> = (0..c_stride * chroma_height)
                .map(|i: usize| i.wrapping_mul(23).to_le_bytes()[0])
                .collect();
            let src = PlanarSource {
                y: &y,
                y_stride,
                u: &u,
                u_stride: c_stride,
                v: &v,
                v_stride: c_stride,
                width,
                chroma_width,
                height,
            };
            let expected = scalar_p010(&src);

            let mut got = P010Planes::default();
            fill_p010_from_yuv420p10le(&src, &mut got);
            assert_eq!(got, expected, "fresh {width}x{height} pad={pad}");

            got.y.fill(0xff);
            got.uv.fill(0xff);
            fill_p010_from_yuv420p10le(&src, &mut got);
            assert_eq!(got, expected, "recycled {width}x{height} pad={pad}");

            reused.y.fill(0xee);
            reused.uv.fill(0xee);
            fill_p010_from_yuv420p10le(&src, &mut reused);
            assert_eq!(reused, expected, "reused {width}x{height} pad={pad}");
        }
    }
}
