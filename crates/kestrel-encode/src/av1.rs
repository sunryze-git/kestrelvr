//! AV1 syntax the encoder sets: the sequence header and per-frame settings for a low-delay
//! stream where every inter frame references one earlier frame.
//!
//! Every frame refreshes all eight reference slots, so a decoder holds the last frame it
//! decoded in each of them. An inter frame references slot 0 as `LAST_FRAME`. A decoder that
//! skipped the frames between a recovery frame and its reference therefore still holds the
//! reference there. Order hints are off: frames are shown in coding order, and the tools that
//! need them (compound prediction, skip mode, motion field projection) are not used.

use ash::vk::{self, native};

use crate::caps::BitDepth;
use crate::encoder::FrameType;
use crate::zeroed::{Zeroed, impl_zeroed};

impl_zeroed!(
    native::StdVideoAV1SequenceHeader,
    native::StdVideoAV1ColorConfig,
    native::StdVideoEncodeAV1OperatingPointInfo,
    native::StdVideoEncodeAV1PictureInfo,
    native::StdVideoEncodeAV1ReferenceInfo,
    native::StdVideoAV1Quantization,
    native::StdVideoAV1LoopFilter,
    native::StdVideoAV1CDEF,
    native::StdVideoAV1LoopRestoration,
    native::StdVideoAV1GlobalMotion,
    native::StdVideoAV1TileInfo,
);

/// Superblocks in a tile at most: `MAX_TILE_AREA` of AV1 section 3 over 64x64 superblocks.
const MAX_TILE_AREA_SB: u32 = 4096 * 2304 / (64 * 64);

/// Superblocks across a tile at most: `MAX_TILE_WIDTH` of AV1 section 3.
const MAX_TILE_WIDTH_SB: u32 = 4096 / 64;

/// `primary_ref_frame` value for no primary reference: a frame starts from default CDFs.
const PRIMARY_REF_NONE: u8 = 7;

/// `refresh_frame_flags` that replaces every reference slot with the frame.
const ALL_REFERENCE_SLOTS: u8 = 0xFF;

/// Index of `LAST_FRAME` among a frame's reference names.
const LAST_FRAME: usize = 0;

/// OBU type of a padding OBU.
const OBU_PADDING: u8 = 15;

/// A temporal delimiter OBU with its size field, which starts every temporal unit.
pub(crate) const TEMPORAL_DELIMITER: [u8; 2] = [0x12, 0x00];

/// Quantizer index steps that count as one H.265 QP step in a [`QpRamp`](crate::QpRamp)
/// (results/qp-ramp.md).
pub(crate) const Q_INDEX_PER_QP: i16 = 6;

/// AV1 levels from 5.0 up, with their limits from the AV1 specification, annex A.3:
/// `MaxPicSize`, `MaxHSize`, `MaxVSize`, `MaxDisplayRate`, `MaxDecodeRate` and the high tier
/// `HighMbps`.
const LEVELS: [(native::StdVideoAV1Level, u64, u32, u32, u64, u64, u64); 8] = [
    (
        native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_0,
        8_912_896,
        8192,
        4352,
        267_386_880,
        273_715_200,
        100,
    ),
    (
        native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_1,
        8_912_896,
        8192,
        4352,
        534_773_760,
        547_430_400,
        160,
    ),
    (
        native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_2,
        8_912_896,
        8192,
        4352,
        1_069_547_520,
        1_094_860_800,
        240,
    ),
    (
        native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_3,
        8_912_896,
        8192,
        4352,
        1_069_547_520,
        1_176_502_272,
        240,
    ),
    (
        native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_6_0,
        35_651_584,
        16384,
        8704,
        1_069_547_520,
        1_176_502_272,
        240,
    ),
    (
        native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_6_1,
        35_651_584,
        16384,
        8704,
        2_139_095_040,
        2_189_721_600,
        480,
    ),
    (
        native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_6_2,
        35_651_584,
        16384,
        8704,
        4_278_190_080,
        4_379_443_200,
        800,
    ),
    (
        native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_6_3,
        35_651_584,
        16384,
        8704,
        4_278_190_080,
        4_706_009_088,
        800,
    ),
];

/// The lowest high tier level, from 5.0 up, that allows the frame size, frame rate and
/// bitrate. Levels below 5.0 are left out, as for H.265.
pub(crate) fn level(
    frame: vk::Extent2D,
    frame_rate: u32,
    bitrate: u64,
) -> Option<native::StdVideoAV1Level> {
    let picture_size = u64::from(frame.width) * u64::from(frame.height);
    let sample_rate = picture_size * u64::from(frame_rate);
    LEVELS
        .iter()
        .find(
            |(
                _,
                max_picture_size,
                max_width,
                max_height,
                max_display_rate,
                max_decode_rate,
                mbps,
            )| {
                picture_size <= *max_picture_size
                    && frame.width <= *max_width
                    && frame.height <= *max_height
                    && sample_rate <= *max_display_rate
                    && sample_rate <= *max_decode_rate
                    // BitrateProfileFactor is 1 for the Main profile.
                    && bitrate <= mbps * 1_000_000
            },
        )
        .map(|(level, ..)| *level)
}

/// The level for `frame` at `bitrate` and frame rates from `frame_rate` up to `max_frame_rate`:
/// the lowest that allows `max_frame_rate`, or else `max_level` if that allows `frame_rate`.
pub(crate) fn level_up_to(
    frame: vk::Extent2D,
    frame_rate: u32,
    max_frame_rate: u32,
    bitrate: u64,
    max_level: native::StdVideoAV1Level,
) -> Option<native::StdVideoAV1Level> {
    let allowed = |rate| level(frame, rate, bitrate).filter(|level| *level <= max_level);
    allowed(frame_rate.max(max_frame_rate)).or_else(|| allowed(frame_rate).map(|_| max_level))
}

/// Sequence-level syntax. The header points into this, so it must stay in place while the
/// header is in use.
pub(crate) struct Sequence {
    frame: vk::Extent2D,
    color: native::StdVideoAV1ColorConfig,
    operating_point: native::StdVideoEncodeAV1OperatingPointInfo,
}

impl Sequence {
    pub(crate) fn new(
        frame: vk::Extent2D,
        level: native::StdVideoAV1Level,
        depth: BitDepth,
    ) -> Self {
        // BT.709 matrix and primaries, full range, sRGB transfer: the conversion shader encodes
        // the compositor's sRGB values unchanged. AV1 cannot signal chroma at the centre of each
        // 2x2 block, where the shader puts it, so the position is left unknown.
        let mut color = native::StdVideoAV1ColorConfig::zeroed();
        color.flags.set_color_description_present_flag(1);
        color.flags.set_color_range(1);
        color.BitDepth = depth.bits();
        color.subsampling_x = 1;
        color.subsampling_y = 1;
        color.color_primaries =
            native::StdVideoAV1ColorPrimaries_STD_VIDEO_AV1_COLOR_PRIMARIES_BT_709;
        color.transfer_characteristics =
            native::StdVideoAV1TransferCharacteristics_STD_VIDEO_AV1_TRANSFER_CHARACTERISTICS_SRGB;
        color.matrix_coefficients =
            native::StdVideoAV1MatrixCoefficients_STD_VIDEO_AV1_MATRIX_COEFFICIENTS_BT_709;
        color.chroma_sample_position =
            native::StdVideoAV1ChromaSamplePosition_STD_VIDEO_AV1_CHROMA_SAMPLE_POSITION_UNKNOWN;

        let mut operating_point = native::StdVideoEncodeAV1OperatingPointInfo::zeroed();
        operating_point.seq_level_idx = to_u8(level);
        operating_point.seq_tier = 1;

        Self {
            frame,
            color,
            operating_point,
        }
    }

    /// The sequence header. Every optional coding tool is off, as AMD's own encoder sets them
    /// (`radeon_bs_av1_seq` in Mesa's `radeon_bitstream.c`), and CDEF is off, as ffmpeg's
    /// `av1_vulkan` encoder sets it: RADV passes the frame's CDEF strengths to the hardware
    /// instead of choosing them.
    pub(crate) fn header(&self) -> native::StdVideoAV1SequenceHeader {
        let mut header = native::StdVideoAV1SequenceHeader::zeroed();
        header.seq_profile = native::StdVideoAV1Profile_STD_VIDEO_AV1_PROFILE_MAIN;
        header.frame_width_bits_minus_1 = bits_minus_1(self.frame.width);
        header.frame_height_bits_minus_1 = bits_minus_1(self.frame.height);
        header.max_frame_width_minus_1 = to_u16(self.frame.width - 1);
        header.max_frame_height_minus_1 = to_u16(self.frame.height - 1);
        header.pColorConfig = &raw const self.color;
        header
    }

    pub(crate) fn operating_point(&self) -> &native::StdVideoEncodeAV1OperatingPointInfo {
        &self.operating_point
    }
}

/// `frame_width_bits_minus_1` or `frame_height_bits_minus_1` for a side of `length`.
fn bits_minus_1(length: u32) -> u8 {
    let bits = (length - 1).bit_width().max(1);
    to_u8(bits - 1)
}

fn to_u8(value: u32) -> u8 {
    u8::try_from(value).expect("AV1 levels and side lengths in bits are below 256")
}

fn to_u16(value: u32) -> u16 {
    u16::try_from(value).expect("AV1 frame sides are at most 65536")
}

/// Per-frame syntax for one frame. The structures point into each other, so the value must
/// stay in place while the encode command is recorded.
pub(crate) struct Picture {
    pub info: native::StdVideoEncodeAV1PictureInfo,
    pub reference: native::StdVideoEncodeAV1ReferenceInfo,
    quantization: native::StdVideoAV1Quantization,
    loop_filter: native::StdVideoAV1LoopFilter,
    cdef: native::StdVideoAV1CDEF,
    loop_restoration: native::StdVideoAV1LoopRestoration,
    global_motion: native::StdVideoAV1GlobalMotion,
    tile_info: Option<native::StdVideoAV1TileInfo>,
}

impl Picture {
    /// Syntax for a key frame, or an inter frame that predicts from `LAST_FRAME` and loads its
    /// entropy coding state from it, for a frame of `coded` size.
    pub(crate) fn new(frame_type: FrameType, coded: vk::Extent2D) -> Self {
        let mut info = native::StdVideoEncodeAV1PictureInfo::zeroed();
        info.flags.set_show_frame(1);
        info.flags
            .set_showable_frame(u32::from(frame_type == FrameType::P));
        info.frame_type = std_frame_type(frame_type);
        info.refresh_frame_flags = ALL_REFERENCE_SLOTS;
        info.primary_ref_frame = match frame_type {
            FrameType::Idr => PRIMARY_REF_NONE,
            FrameType::P => 0,
        };
        info.interpolation_filter =
            native::StdVideoAV1InterpolationFilter_STD_VIDEO_AV1_INTERPOLATION_FILTER_EIGHTTAP;
        info.TxMode = native::StdVideoAV1TxMode_STD_VIDEO_AV1_TX_MODE_SELECT;
        Self {
            info,
            reference: reference_info(frame_type),
            quantization: Zeroed::zeroed(),
            loop_filter: Zeroed::zeroed(),
            cdef: Zeroed::zeroed(),
            loop_restoration: Zeroed::zeroed(),
            global_motion: Zeroed::zeroed(),
            tile_info: tile_info(coded),
        }
    }

    /// Points the picture info at its parts. Call after the value has reached its final place.
    /// Segmentation stays null, as the AV1 encode extension requires.
    pub(crate) fn link(&mut self) {
        self.info.pQuantization = &raw const self.quantization;
        self.info.pLoopFilter = &raw const self.loop_filter;
        self.info.pCDEF = &raw const self.cdef;
        self.info.pLoopRestoration = &raw const self.loop_restoration;
        self.info.pGlobalMotion = &raw const self.global_motion;
        if let Some(tile_info) = &self.tile_info {
            self.info.pTileInfo = tile_info;
        }
    }

    pub(crate) fn prediction_mode(&self) -> vk::VideoEncodeAV1PredictionModeKHR {
        if self.info.frame_type == std_frame_type(FrameType::Idr) {
            vk::VideoEncodeAV1PredictionModeKHR::INTRA_ONLY
        } else {
            vk::VideoEncodeAV1PredictionModeKHR::SINGLE_REFERENCE
        }
    }

    pub(crate) fn rate_control_group(&self) -> vk::VideoEncodeAV1RateControlGroupKHR {
        if self.info.frame_type == std_frame_type(FrameType::Idr) {
            vk::VideoEncodeAV1RateControlGroupKHR::INTRA
        } else {
            vk::VideoEncodeAV1RateControlGroupKHR::PREDICTIVE
        }
    }
}

/// Uniformly spaced tiles for a frame of `coded` size that one tile cannot cover, or `None`
/// where one tile can. With no tile info, RADV (Mesa 26.3.1) codes one tile even where AV1
/// needs more, such as at 2704x3396, and the stream does not decode.
fn tile_info(coded: vk::Extent2D) -> Option<native::StdVideoAV1TileInfo> {
    let (columns, rows) = uniform_tiles(coded);
    if columns == 1 && rows == 1 {
        return None;
    }
    let mut info = native::StdVideoAV1TileInfo::zeroed();
    info.flags.set_uniform_tile_spacing_flag(1);
    info.TileCols = columns;
    info.TileRows = rows;
    // Four-byte tile sizes, which hold any tile.
    info.tile_size_bytes_minus_1 = 3;
    Some(info)
}

/// The fewest uniformly spaced tile columns and rows that keep each tile within AV1's limits
/// on tile width and area (AV1 section 5.9.15 and annex A.3).
fn uniform_tiles(coded: vk::Extent2D) -> (u8, u8) {
    let sb_columns = coded.width.div_ceil(64);
    let sb_rows = coded.height.div_ceil(64);
    let mut columns_log2 = 0;
    while sb_columns.div_ceil(1 << columns_log2) > MAX_TILE_WIDTH_SB {
        columns_log2 += 1;
    }
    let tile_width = sb_columns.div_ceil(1 << columns_log2);
    let mut rows_log2 = 0;
    while tile_width * sb_rows.div_ceil(1 << rows_log2) > MAX_TILE_AREA_SB {
        rows_log2 += 1;
    }
    // Uniform spacing makes tiles of `div_ceil` superblocks, so fewer may remain than the
    // power of two asked for.
    let count = |sbs: u32, log2: u32| {
        u8::try_from(sbs.div_ceil(sbs.div_ceil(1 << log2))).unwrap_or(u8::MAX)
    };
    (count(sb_columns, columns_log2), count(sb_rows, rows_log2))
}

/// The DPB slot of each reference name: `reference_slot` as `LAST_FRAME`, the others unused.
pub(crate) fn reference_name_slots(
    reference_slot: Option<u8>,
) -> [i32; vk::MAX_VIDEO_AV1_REFERENCES_PER_FRAME_KHR] {
    let mut slots = [-1; vk::MAX_VIDEO_AV1_REFERENCES_PER_FRAME_KHR];
    if let Some(slot) = reference_slot {
        slots[LAST_FRAME] = slot.into();
    }
    slots
}

fn std_frame_type(frame_type: FrameType) -> native::StdVideoAV1FrameType {
    match frame_type {
        FrameType::Idr => native::StdVideoAV1FrameType_STD_VIDEO_AV1_FRAME_TYPE_KEY,
        FrameType::P => native::StdVideoAV1FrameType_STD_VIDEO_AV1_FRAME_TYPE_INTER,
    }
}

/// Syntax of a reconstructed frame in a DPB slot.
pub(crate) fn reference_info(frame_type: FrameType) -> native::StdVideoEncodeAV1ReferenceInfo {
    let mut reference = native::StdVideoEncodeAV1ReferenceInfo::zeroed();
    reference.frame_type = std_frame_type(frame_type);
    reference
}

/// Appends a stream of OBUs with size fields to `out` without its padding OBUs, which carry no
/// frame data. A stream that does not parse is appended whole.
pub(crate) fn append_without_padding(stream: &[u8], out: &mut Vec<u8>) {
    // Validate the OBU framing without allocating; if no padding OBU is present, append in one copy.
    let mut offset = 0;
    let mut first_padding = None;
    while offset < stream.len() {
        let Some((obu_type, len)) = next_obu(&stream[offset..]) else {
            out.extend_from_slice(stream);
            return;
        };
        if obu_type == OBU_PADDING && first_padding.is_none() {
            first_padding = Some(offset);
        }
        offset += len;
    }
    let Some(first_padding) = first_padding else {
        out.extend_from_slice(stream);
        return;
    };

    out.extend_from_slice(&stream[..first_padding]);
    let mut copy_from = first_padding;
    let mut cursor = first_padding;
    while cursor < stream.len() {
        let (obu_type, len) = next_obu(&stream[cursor..]).expect("already validated");
        if obu_type == OBU_PADDING {
            out.extend_from_slice(&stream[copy_from..cursor]);
            cursor += len;
            copy_from = cursor;
        } else {
            cursor += len;
        }
    }
    out.extend_from_slice(&stream[copy_from..]);
}

/// Parses one OBU header and size field at the start of `stream`, returning `(obu_type, byte_len)`.
#[inline]
fn next_obu(stream: &[u8]) -> Option<(u8, usize)> {
    let &header = stream.first()?;
    let has_extension = header & 0b100 != 0;
    let has_size = header & 0b10 != 0;
    if !has_size {
        return None;
    }
    let header_len = 1 + usize::from(has_extension);
    let (size, size_len) = leb128(stream.get(header_len..)?)?;
    let end = (header_len + size_len).checked_add(size)?;
    (end <= stream.len()).then_some(((header >> 3) & 0x0f, end))
}

/// An unsigned LEB128 value of at most eight bytes, and its length.
fn leb128(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0u64;
    for (index, &byte) in bytes.iter().enumerate().take(8) {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((usize::try_from(value).ok()?, index + 1));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extent(width: u32, height: u32) -> vk::Extent2D {
        vk::Extent2D { width, height }
    }

    #[test]
    fn a_frame_larger_than_one_tile_is_cut_into_uniform_tiles() {
        // 43 superblocks across: 53 rows fit one tile of at most 2304 superblocks, 54 do not.
        assert_eq!(uniform_tiles(extent(2704, 3392)), (1, 1));
        assert!(tile_info(extent(2704, 3392)).is_none());
        assert_eq!(uniform_tiles(extent(2704, 3396)), (1, 2));
        assert_eq!(uniform_tiles(extent(2048, 2540)), (1, 1));
        // 128 superblocks across need two columns of 64, and 68 rows two rows of 34.
        assert_eq!(uniform_tiles(extent(8192, 4352)), (2, 2));
        let info = tile_info(extent(2704, 3396)).expect("two tiles");
        assert_eq!((info.TileCols, info.TileRows), (1, 2));
        assert_eq!(info.flags.uniform_tile_spacing_flag(), 1);
    }

    #[test]
    fn level_follows_sample_rate_and_bitrate() {
        let frame = extent(2160, 2160);
        assert_eq!(
            level(frame, 90, 60_000_000),
            Some(native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_1)
        );
        assert_eq!(
            level(frame, 144, 96_000_000),
            Some(native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_2)
        );
        assert_eq!(
            level(frame, 90, 200_000_000),
            Some(native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_2)
        );
        assert_eq!(
            level(extent(4320, 4320), 90, 60_000_000),
            Some(native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_6_1)
        );
        assert_eq!(level(frame, 90, 1_000_000_000), None);
    }

    #[test]
    fn a_frame_rate_above_the_drivers_level_falls_back_to_it() {
        let max = native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_6_1;
        let frame = extent(4320, 4320);
        assert_eq!(level_up_to(frame, 90, 144, 60_000_000, max), Some(max));
        assert_eq!(level_up_to(frame, 144, 144, 60_000_000, max), None);
        assert_eq!(
            level_up_to(extent(2160, 2160), 90, 144, 60_000_000, max),
            Some(native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_2)
        );
    }

    #[test]
    fn side_lengths_take_the_bits_they_need() {
        assert_eq!(bits_minus_1(2160), 11);
        assert_eq!(bits_minus_1(2048), 10);
        assert_eq!(bits_minus_1(2049), 11);
        assert_eq!(bits_minus_1(1), 0);
        let sequence = Sequence::new(
            extent(1832, 1920),
            native::StdVideoAV1Level_STD_VIDEO_AV1_LEVEL_5_1,
            BitDepth::Ten,
        );
        let header = sequence.header();
        assert_eq!(
            (
                header.max_frame_width_minus_1,
                header.max_frame_height_minus_1
            ),
            (1831, 1919)
        );
        assert_eq!(sequence.color.BitDepth, 10);
        assert_eq!(sequence.operating_point().seq_tier, 1);
    }

    #[test]
    fn every_frame_refreshes_every_slot() {
        for frame_type in [FrameType::Idr, FrameType::P] {
            let picture = Picture::new(frame_type, extent(2160, 2160));
            assert_eq!(picture.info.refresh_frame_flags, 0xFF);
            assert_eq!(picture.info.flags.show_frame(), 1);
        }
        assert_eq!(
            Picture::new(FrameType::Idr, extent(2160, 2160))
                .info
                .primary_ref_frame,
            7
        );
        assert_eq!(
            Picture::new(FrameType::P, extent(2160, 2160))
                .info
                .primary_ref_frame,
            0
        );
        assert_eq!(reference_name_slots(Some(3))[0], 3);
        assert!(
            reference_name_slots(Some(3))[1..]
                .iter()
                .all(|slot| *slot == -1)
        );
    }

    #[test]
    fn drops_padding_only() {
        let frame = [0x32, 0x02, 0xaa, 0xbb];
        let padding = [0x7a, 0x03, 0, 0, 0];
        let stream = [&frame[..], &padding, &frame].concat();
        let mut out = TEMPORAL_DELIMITER.to_vec();
        append_without_padding(&stream, &mut out);
        assert_eq!(out, [&TEMPORAL_DELIMITER[..], &frame, &frame].concat());

        let mut out = Vec::new();
        append_without_padding(&[0x30, 1, 2], &mut out);
        assert_eq!(out, [0x30, 1, 2]);
    }

    #[test]
    fn av1_padding_stripping_handles_fast_path_extensions_and_malformed_streams() {
        // Fast path: no padding OBUs, including an OBU with extension header byte.
        let seq = [0x0a, 0x02, 0x11, 0x22];
        let ext_frame = [0x36, 0x00, 0x03, 0xaa, 0xbb, 0xcc];
        let no_padding = [&seq[..], &ext_frame].concat();
        let mut out = Vec::new();
        append_without_padding(&no_padding, &mut out);
        assert_eq!(out, no_padding);

        // Leading, consecutive, and trailing padding OBUs.
        let pad0 = [0x7a, 0x00];
        let pad_ext = [0x7e, 0x00, 0x02, 0x00, 0x00];
        let mixed = [&pad0[..], &pad_ext, &seq, &pad0, &ext_frame, &pad_ext].concat();
        out.clear();
        append_without_padding(&mixed, &mut out);
        assert_eq!(out, no_padding);

        // Padding followed by a truncated OBU must leave the whole stream untouched.
        let truncated = [&pad0[..], &[0x32, 0x05, 0xaa, 0xbb]].concat();
        out.clear();
        append_without_padding(&truncated, &mut out);
        assert_eq!(out, truncated);

        // Empty stream.
        out.clear();
        append_without_padding(&[], &mut out);
        assert_eq!(out, [] as [u8; 0]);
    }
}
