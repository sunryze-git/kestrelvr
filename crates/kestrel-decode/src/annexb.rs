/// Whether an H.264 access unit holds an IDR slice (NAL type 5).
pub fn contains_h264_idr(data: &[u8]) -> bool {
    nal_headers(data).any(|header| header & 0x1f == 5)
}

/// Whether an H.265 access unit holds an IRAP picture (NAL types 16 to 21).
pub fn contains_h265_irap(data: &[u8]) -> bool {
    nal_headers(data).any(|header| (16..=21).contains(&((header >> 1) & 0x3f)))
}

/// First header byte of every NAL unit, found by its `00 00 01` start code.
fn nal_headers(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    data.windows(4)
        .filter(|window| window[..3] == [0, 0, 1])
        .map(|window| window[3])
}

#[cfg(test)]
mod tests {
    use crate::{Codec, contains_keyframe};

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
}
