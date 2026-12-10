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

/// Copies planar 8-bit 4:2:0 planes into interleaved NV12 `planes`, reusing
/// their buffers.
pub(crate) fn fill_nv12_from_yuv420p(src: &PlanarSource<'_>, planes: &mut Nv12Planes) {
    let chroma_height = src.height.div_ceil(2);
    planes.y_stride = src.y_stride;
    planes.y.clear();
    planes
        .y
        .extend_from_slice(&src.y[..src.y_stride * src.height]);
    planes.uv_stride = src.chroma_width * 2;
    planes.uv.clear();
    planes.uv.resize(planes.uv_stride * chroma_height, 0);
    for (row, uv_row) in planes.uv.chunks_exact_mut(planes.uv_stride).enumerate() {
        let u_row = &src.u[row * src.u_stride..][..src.chroma_width];
        let v_row = &src.v[row * src.v_stride..][..src.chroma_width];
        for ((pair, &cb), &cr) in uv_row
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(u_row)
            .zip(v_row)
        {
            pair.copy_from_slice(&[cb, cr]);
        }
    }
}

/// Copies planar 10-bit 4:2:0 planes (`YUV420P10LE`) into P010 `planes`,
/// shifting samples into the top 10 bits and interleaving chroma.
pub(crate) fn fill_p010_from_yuv420p10le(src: &PlanarSource<'_>, planes: &mut P010Planes) {
    let chroma_height = src.height.div_ceil(2);
    let to_p010 = |sample: &[u8; 2]| (u16::from_le_bytes(*sample) << 6).to_le_bytes();
    planes.y_stride = src.width * 2;
    planes.y.clear();
    planes.y.resize(planes.y_stride * src.height, 0);
    for (row, y_row) in planes.y.chunks_exact_mut(planes.y_stride).enumerate() {
        let source = &src.y[row * src.y_stride..][..src.width * 2];
        for (out, sample) in y_row
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(source.as_chunks::<2>().0)
        {
            *out = to_p010(sample);
        }
    }
    planes.uv_stride = src.chroma_width * 4;
    planes.uv.clear();
    planes.uv.resize(planes.uv_stride * chroma_height, 0);
    for (row, uv_row) in planes.uv.chunks_exact_mut(planes.uv_stride).enumerate() {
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
}
