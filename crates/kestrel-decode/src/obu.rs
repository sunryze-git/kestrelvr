//! Just enough of the AV1 low-overhead bitstream format (AV1 specification
//! section 5) to find where a decoder can start.

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_FRAME_HEADER: u8 = 3;
const OBU_FRAME: u8 = 6;

/// `frame_type` of a key frame.
const KEY_FRAME: u8 = 0;

/// Whether a temporal unit holds a sequence header followed by a shown key
/// frame.
pub fn starts_sequence(data: &[u8]) -> bool {
    // `Some(reduced_still_picture_header)` once a sequence header was seen.
    let mut sequence = None;
    for (obu_type, payload) in obus(data) {
        match obu_type {
            OBU_SEQUENCE_HEADER => {
                let Some(&first) = payload.first() else {
                    return false;
                };
                // seq_profile (3 bits), still_picture (1 bit), then
                // reduced_still_picture_header.
                sequence = Some(first & 0b0000_1000 != 0);
            }
            OBU_FRAME_HEADER | OBU_FRAME => {
                let Some(reduced) = sequence else {
                    return false;
                };
                // A reduced header implies a shown key frame. Otherwise
                // uncompressed_header() opens with show_existing_frame (1 bit),
                // frame_type (2 bits) and show_frame (1 bit).
                return reduced
                    || payload.first().is_some_and(|&first| {
                        first & 0x80 == 0 && (first >> 5) & 0b11 == KEY_FRAME && first & 0x10 != 0
                    });
            }
            _ => {}
        }
    }
    false
}

/// The type and payload of each OBU, up to the first one that does not fit.
fn obus(mut data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || {
        let (&header, rest) = data.split_first()?;
        let obu_type = (header >> 3) & 0x0f;
        let has_extension = header & 0b100 != 0;
        let has_size = header & 0b10 != 0;
        let rest = if has_extension { rest.get(1..)? } else { rest };
        let (size, rest) = if has_size {
            leb128(rest)?
        } else {
            (rest.len(), rest)
        };
        if size > rest.len() {
            return None;
        }
        let (payload, next) = rest.split_at(size);
        data = next;
        Some((obu_type, payload))
    })
}

/// Reads an unsigned LEB128 value of at most eight bytes.
fn leb128(data: &[u8]) -> Option<(usize, &[u8])> {
    let mut value = 0u64;
    for (index, &byte) in data.iter().enumerate().take(8) {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((usize::try_from(value).ok()?, &data[index + 1..]));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use crate::{Codec, contains_keyframe};

    const TEMPORAL_DELIMITER: [u8; 2] = [0x12, 0x00];
    /// Main profile, not a still picture.
    const SEQUENCE_HEADER: [u8; 4] = [0x0a, 0x02, 0x00, 0x00];

    /// A frame OBU whose header byte has `show_existing_frame`, `frame_type`
    /// and `show_frame` set as given.
    fn frame(show_existing: bool, frame_type: u8, shown: bool) -> [u8; 4] {
        let first = (u8::from(show_existing) << 7) | (frame_type << 5) | (u8::from(shown) << 4);
        [0x32, 0x02, first, 0x00]
    }

    fn keyframe(parts: &[&[u8]]) -> bool {
        let data = parts.concat();
        contains_keyframe(Codec::Av1, &data) && contains_keyframe(Codec::Av1TenBit, &data)
    }

    #[test]
    fn sequence_header_and_shown_key_frame_is_a_keyframe() {
        assert!(keyframe(&[
            &TEMPORAL_DELIMITER,
            &SEQUENCE_HEADER,
            &frame(false, 0, true)
        ]));
    }

    #[test]
    fn key_frame_without_sequence_header_is_not() {
        assert!(!keyframe(&[&TEMPORAL_DELIMITER, &frame(false, 0, true)]));
    }

    #[test]
    fn inter_hidden_and_repeated_frames_are_not() {
        for frame in [
            frame(false, 1, true),
            frame(false, 0, false),
            frame(true, 0, true),
        ] {
            assert!(!keyframe(&[&TEMPORAL_DELIMITER, &SEQUENCE_HEADER, &frame]));
        }
    }

    #[test]
    fn reduced_still_picture_header_is_a_keyframe() {
        let sequence_header = [0x0a, 0x01, 0x18];
        let frame = [0x32, 0x01, 0x00];
        assert!(keyframe(&[&sequence_header, &frame]));
    }

    #[test]
    fn extension_header_and_multi_byte_size_are_skipped() {
        let mut padding = vec![0x7e, 0x00, 0x80, 0x01];
        padding.extend([0; 128]);
        assert!(keyframe(&[
            &padding,
            &SEQUENCE_HEADER,
            &frame(false, 0, true)
        ]));
    }

    #[test]
    fn truncated_and_garbage_input_are_not() {
        assert!(!keyframe(&[&[]]));
        assert!(!keyframe(&[&SEQUENCE_HEADER, &[0x32, 0x05, 0x10]]));
        assert!(!keyframe(&[&[
            0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff
        ]]));
    }
}
