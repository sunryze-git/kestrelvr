/// Returns the index of the first `00 00 01` start code in `data`.
pub(crate) fn find_start_code(data: &[u8]) -> Option<usize> {
    const CHUNK: usize = 32;
    let last_start = data.len().checked_sub(2)?;
    let mut pos = 0usize;
    while pos + CHUNK <= last_start {
        let a: &[u8; CHUNK] = data[pos..pos + CHUNK]
            .try_into()
            .expect("bounds checked above");
        let b: &[u8; CHUNK] = data[pos + 1..pos + 1 + CHUNK]
            .try_into()
            .expect("bounds checked above");
        let c: &[u8; CHUNK] = data[pos + 2..pos + 2 + CHUNK]
            .try_into()
            .expect("bounds checked above");
        let mut any = 0u8;
        for j in 0..CHUNK {
            // (a | b | (c ^ 1)) == 0 iff a == 0 && b == 0 && c == 1.
            any |= u8::from((a[j] | b[j] | (c[j] ^ 1)) == 0);
        }
        if any != 0 {
            for j in 0..CHUNK {
                if (a[j] | b[j] | (c[j] ^ 1)) == 0 {
                    return Some(pos + j);
                }
            }
        }
        pos += CHUNK;
    }
    (pos..last_start).find(|&i| data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1)
}

/// Whether an H.264 access unit holds an IDR slice (NAL type 5).
pub fn contains_h264_idr(data: &[u8]) -> bool {
    nal_headers(data).any(|header| header & 0x1f == 5)
}

/// Whether an H.265 access unit holds an IRAP picture (NAL types 16 to 21).
pub fn contains_h265_irap(data: &[u8]) -> bool {
    nal_headers(data).any(|header| (16..=21).contains(&((header >> 1) & 0x3f)))
}

/// First header byte of every NAL unit, found by its `00 00 01` start code.
fn nal_headers(mut data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    std::iter::from_fn(move || {
        let start = find_start_code(data)?;
        let header = *data.get(start + 3)?;
        data = &data[start + 3..];
        Some(header)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Codec, contains_keyframe};

    fn scalar_headers(data: &[u8]) -> Vec<u8> {
        data.windows(4)
            .filter(|window| window[..3] == [0, 0, 1])
            .map(|window| window[3])
            .collect()
    }

    #[test]
    fn h264_idr_slice_is_a_keyframe() {
        let access_unit = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x65, 9, 9];
        assert!(contains_keyframe(Codec::H264, &access_unit));
    }

    #[test]
    fn h264_non_idr_slice_is_not() {
        assert!(!contains_keyframe(Codec::H264, &[0, 0, 0, 1, 0x41, 9, 9]));
    }

    #[test]
    fn h265_irap_types_are_keyframes() {
        for nal_type in 16u8..=21 {
            let access_unit = [0, 0, 0, 1, nal_type << 1, 1, 9];
            assert!(
                contains_keyframe(Codec::H265, &access_unit),
                "type {nal_type}"
            );
        }
    }

    #[test]
    fn h265_trail_slice_is_not() {
        assert!(!contains_keyframe(Codec::H265, &[0, 0, 0, 1, 0x02, 1, 9]));
    }

    #[test]
    fn empty_and_garbage_input_are_not() {
        assert!(!contains_keyframe(Codec::H265, &[]));
        assert!(!contains_keyframe(Codec::H264, &[1, 2, 3, 4, 5]));
    }

    #[test]
    fn swar_matches_scalar_at_every_alignment_and_boundary() {
        for len in 0usize..=40 {
            for start in 0..len.saturating_sub(2) {
                let mut buf = vec![0x55u8; len];
                buf[start] = 0;
                buf[start + 1] = 0;
                buf[start + 2] = 1;
                if start + 3 < len {
                    buf[start + 3] = 0x65;
                }
                let expected = buf.windows(3).position(|w| w == [0, 0, 1]);
                assert_eq!(find_start_code(&buf), expected, "len={len}, start={start}");
                assert_eq!(nal_headers(&buf).collect::<Vec<_>>(), scalar_headers(&buf));
            }
        }
    }

    #[test]
    fn swar_matches_scalar_on_dense_zero_one_patterns() {
        let cases: &[&[u8]] = &[
            &[0, 0, 1],
            &[0, 0, 0, 1, 0x65],
            &[0, 0, 1, 0, 0, 1, 0x65],
            &[0, 1, 0, 1, 0, 0, 1, 0x41, 0, 0, 0, 0, 1, 0x65],
            &[0; 32],
            &[1; 32],
            &[0, 0, 3, 0, 0, 3, 0, 1, 0, 0, 1, 0x26, 0, 0, 1],
        ];
        for &case in cases {
            assert_eq!(
                nal_headers(case).collect::<Vec<_>>(),
                scalar_headers(case),
                "case={case:?}"
            );
        }

        // Pseudo-random dense 0/1/2/3 stream spanning many 8-byte words.
        let mut state = 0x9e37_79b9u32;
        let data: Vec<u8> = (0..4096)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                u8::try_from((state >> 28) & 3).expect("2-bit value")
            })
            .collect();
        assert_eq!(
            nal_headers(&data).collect::<Vec<_>>(),
            scalar_headers(&data)
        );
    }
}
