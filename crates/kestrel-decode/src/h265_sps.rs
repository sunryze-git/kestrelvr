//! Just enough of an H.265 sequence parameter set (H.265 section 7.3.2.2)
//! to find the visible size of the pictures it describes.

/// NAL unit type of a sequence parameter set.
const SPS: u8 = 33;

/// The visible size of the first sequence parameter set in an access unit:
/// the coded size less the conformance window.
pub fn visible_size(data: &[u8]) -> Option<(u32, u32)> {
    let sps = nal_units(data).find(|unit| unit.first().is_some_and(|&h| (h >> 1) & 0x3f == SPS))?;
    let rbsp = without_emulation_prevention(sps.get(2..)?);
    let mut bits = Bits::new(&rbsp);
    // sps_video_parameter_set_id (4 bits), then sps_max_sub_layers_minus1.
    bits.skip(4)?;
    let sub_layers = bits.read(3)?;
    // sps_temporal_id_nesting_flag, then profile_tier_level(1, sub_layers):
    // the general profile (88 bits) and level (8 bits).
    bits.skip(1 + 88 + 8)?;
    let mut present = Vec::new();
    for _ in 0..sub_layers {
        present.push((bits.read(1)? == 1, bits.read(1)? == 1));
    }
    if sub_layers > 0 {
        bits.skip(2 * (8 - sub_layers))?;
    }
    for (profile, level) in present {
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
    let (sub_width, sub_height) = match chroma_format {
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
        width.checked_sub(sub_width * left.checked_add(right)?)?,
        height.checked_sub(sub_height * top.checked_add(bottom)?)?,
    ))
}

/// Every NAL unit, from its header to the next start code.
fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let starts: Vec<usize> = data
        .windows(3)
        .enumerate()
        .filter(|(_, window)| *window == [0, 0, 1])
        .map(|(index, _)| index + 3)
        .collect();
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&start| start - 3)
        .chain([data.len()])
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .map(move |(start, end)| &data[start..end])
}

/// The RBSP of a NAL unit payload: every `03` that follows `00 00` removed.
fn without_emulation_prevention(payload: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(payload.len());
    let mut zeros = 0;
    for &byte in payload {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        rbsp.push(byte);
    }
    rbsp
}

/// A big-endian bit reader.
struct Bits<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn read(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.position / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.position % 8) & 1);
            self.position += 1;
        }
        Some(value)
    }

    fn skip(&mut self, count: u32) -> Option<()> {
        let end = self.position + count as usize;
        (end <= self.data.len() * 8).then(|| self.position = end)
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
}
