//! Just enough of an H.265 sequence parameter set (H.265 section 7.3.2.2)
//! to find the visible size of the pictures it describes.

use crate::annexb::find_start_code;

/// NAL unit type of a sequence parameter set.
const SPS: u8 = 33;

/// First non-VCL NAL unit type in H.265 (types 0..32 are coded slices).
const FIRST_NON_VCL: u8 = 32;

/// The visible size of the first sequence parameter set in an access unit:
/// the coded size less the conformance window.
pub fn visible_size(data: &[u8]) -> Option<(u32, u32)> {
    let mut offset = 0;
    while let Some(rel) = find_start_code(&data[offset..]) {
        let nal_start = offset + rel + 3;
        let &header = data.get(nal_start)?;
        let nal_type = (header >> 1) & 0x3f;
        if nal_type == SPS {
            let nal_end =
                find_start_code(&data[nal_start..]).map_or(data.len(), |next| nal_start + next);
            return parse_sps(&data[nal_start..nal_end]);
        }
        // In an H.265 access unit (section 7.4.2.4.4), parameter sets precede
        // the first VCL slice, so no SPS follows once slice data begins.
        if nal_type < FIRST_NON_VCL {
            return None;
        }
        offset = nal_start;
    }
    None
}

fn parse_sps(sps: &[u8]) -> Option<(u32, u32)> {
    let mut bits = RbspBits::new(sps.get(2..)?);
    // sps_video_parameter_set_id (4 bits), then sps_max_sub_layers_minus1.
    bits.skip(4)?;
    let sub_layers = bits.read(3)? as usize;
    // sps_temporal_id_nesting_flag, then profile_tier_level(1, sub_layers):
    // the general profile (88 bits) and level (8 bits).
    bits.skip(1 + 88 + 8)?;
    let mut present = [(false, false); 7];
    for slot in &mut present[..sub_layers] {
        *slot = (bits.read(1)? == 1, bits.read(1)? == 1);
    }
    if sub_layers > 0 {
        bits.skip(2 * (8 - u32::try_from(sub_layers).ok()?))?;
    }
    for &(profile, level) in &present[..sub_layers] {
        bits.skip(if profile { 88 } else { 0 } + if level { 8 } else { 0 })?;
    }
    let _sps_id = bits.exp_golomb()?;
    let chroma_format = bits.exp_golomb()?;
    let separate_planes = chroma_format == 3 && bits.read(1)? == 1;
    let width = bits.exp_golomb()?;
    let height = bits.exp_golomb()?;
    if bits.read(1)? == 0 {
        return Some((width, height));
    }
    let (sub_width, sub_height): (u32, u32) = match chroma_format {
        1 if !separate_planes => (2, 2),
        2 if !separate_planes => (2, 1),
        _ => (1, 1),
    };
    let [left, right, top, bottom] = [
        bits.exp_golomb()?,
        bits.exp_golomb()?,
        bits.exp_golomb()?,
        bits.exp_golomb()?,
    ];
    Some((
        width.checked_sub(sub_width.checked_mul(left.checked_add(right)?)?)?,
        height.checked_sub(sub_height.checked_mul(top.checked_add(bottom)?)?)?,
    ))
}

/// A big-endian bit reader that removes emulation prevention (`00 00 03`) on
/// the fly without allocating an RBSP copy.
struct RbspBits<'a> {
    payload: &'a [u8],
    byte_index: usize,
    zeros: u32,
    current: u8,
    bits_left: u8,
}

impl<'a> RbspBits<'a> {
    fn new(payload: &'a [u8]) -> Self {
        Self {
            payload,
            byte_index: 0,
            zeros: 0,
            current: 0,
            bits_left: 0,
        }
    }

    fn next_byte(&mut self) -> Option<u8> {
        while let Some(&byte) = self.payload.get(self.byte_index) {
            self.byte_index += 1;
            if self.zeros >= 2 && byte == 3 {
                self.zeros = 0;
                continue;
            }
            self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
            return Some(byte);
        }
        None
    }

    fn read(&mut self, mut count: u32) -> Option<u32> {
        let mut value = 0u32;
        while count > 0 {
            if self.bits_left == 0 {
                self.current = self.next_byte()?;
                self.bits_left = 8;
            }
            let take = count.min(u32::from(self.bits_left));
            let shift = u32::from(self.bits_left) - take;
            let mask = (1u32 << take) - 1;
            value = (value << take) | ((u32::from(self.current) >> shift) & mask);
            self.bits_left -= u8::try_from(take).ok()?;
            count -= take;
        }
        Some(value)
    }

    fn skip(&mut self, mut count: u32) -> Option<()> {
        while count > 0 {
            if self.bits_left == 0 {
                self.current = self.next_byte()?;
                self.bits_left = 8;
            }
            let take = count.min(u32::from(self.bits_left));
            self.bits_left -= u8::try_from(take).ok()?;
            count -= take;
        }
        Some(())
    }

    /// An unsigned Exp-Golomb value, `ue(v)`.
    fn exp_golomb(&mut self) -> Option<u32> {
        let mut leading_zeros = 0;
        while self.read(1)? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        Some((1 << leading_zeros) - 1 + self.read(leading_zeros)?)
    }
}

#[cfg(test)]
pub mod tests {
    /// The SPS x265 writes for a 2164x2162 picture, coded as 2168x2168.
    pub const CROPPED_SPS: [u8; 45] = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x96, 0xa0, 0x01, 0x0f, 0x20, 0x02, 0x1e, 0x77, 0x26, 0x59, 0x59, 0xa4, 0x93,
        0x2b, 0xc0, 0x5a, 0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x32, 0x10,
    ];

    #[test]
    fn visible_size_takes_off_the_conformance_window() {
        let mut access_unit = vec![0, 0, 0, 1, 0x40, 1, 9, 9, 0, 0, 1];
        access_unit.extend_from_slice(&CROPPED_SPS);
        access_unit.extend_from_slice(&[0, 0, 1, 0x26, 1, 9]);
        assert_eq!(super::visible_size(&access_unit), Some((2164, 2162)));
    }

    #[test]
    fn visible_size_needs_a_whole_sps() {
        let mut access_unit = vec![0, 0, 1];
        access_unit.extend_from_slice(&CROPPED_SPS[..20]);
        assert_eq!(super::visible_size(&access_unit), None);
        assert_eq!(super::visible_size(&[0, 0, 1, 0x26, 1, 9]), None);
    }

    /// An SPS with a 4:2:0 conformance window of `left` and `right` columns.
    fn sps_with_window(left: u32, right: u32) -> Vec<u8> {
        fn exp_golomb(bits: &mut Vec<bool>, value: u32) {
            let coded = u64::from(value) + 1;
            let length = 64 - coded.leading_zeros() as usize;
            bits.extend(std::iter::repeat_n(false, length - 1));
            bits.extend((0..length).rev().map(|bit| coded >> bit & 1 == 1));
        }
        let mut bits = vec![false; 4 + 3 + 1 + 88 + 8];
        for value in [0, 1, 64, 64] {
            exp_golomb(&mut bits, value);
        }
        bits.push(true);
        for value in [left, right, 0, 0] {
            exp_golomb(&mut bits, value);
        }
        bits.push(true);
        let mut sps = vec![0x42, 0x01];
        for chunk in bits.chunks(8) {
            let byte = chunk.iter().enumerate().fold(0u8, |byte, (index, &bit)| {
                byte | u8::from(bit) << (7 - index)
            });
            if sps.len() >= 2 && sps[sps.len() - 2..] == [0, 0] && byte <= 3 {
                sps.push(3);
            }
            sps.push(byte);
        }
        sps
    }

    #[test]
    fn visible_size_reads_a_synthetic_window() {
        let mut access_unit = vec![0, 0, 1];
        access_unit.extend(sps_with_window(2, 4));
        assert_eq!(super::visible_size(&access_unit), Some((52, 64)));
    }

    #[test]
    fn visible_size_rejects_a_window_that_overflows() {
        let mut access_unit = vec![0, 0, 1];
        access_unit.extend(sps_with_window(0x7fff_ffff, 1));
        assert_eq!(super::visible_size(&access_unit), None);
    }
}
