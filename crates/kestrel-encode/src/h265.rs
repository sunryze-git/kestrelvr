//! H.265 syntax the encoder sets: parameter sets and per-picture headers for a low-delay
//! stream where every P picture references one earlier picture.

use std::ptr;

use ash::vk::{self, native};

use crate::caps::BitDepth;
use crate::encoder::FrameType;
use crate::zeroed::{Zeroed, impl_zeroed};

/// Marks an unused entry in a reference picture list.
const NO_REFERENCE_PICTURE: u8 = 0xFF;

/// log2 of the minimum luma coding block size, 8x8.
pub(crate) const MIN_CB_LOG2: u32 = 3;

/// POC LSBs in slice headers: they wrap every 256 pictures.
pub(crate) const POC_LSB_BITS: u8 = 8;

impl_zeroed!(
    native::StdVideoH265ProfileTierLevel,
    native::StdVideoH265DecPicBufMgr,
    native::StdVideoH265SequenceParameterSetVui,
    native::StdVideoH265VideoParameterSet,
    native::StdVideoH265SequenceParameterSet,
    native::StdVideoH265PictureParameterSet,
    native::StdVideoH265ShortTermRefPicSet,
    native::StdVideoEncodeH265PictureInfo,
    native::StdVideoEncodeH265SliceSegmentHeader,
    native::StdVideoEncodeH265ReferenceListsInfo,
    native::StdVideoEncodeH265ReferenceInfo,
);

fn picture_type(frame_type: FrameType) -> native::StdVideoH265PictureType {
    match frame_type {
        FrameType::Idr => native::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_IDR,
        FrameType::P => native::StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_P,
    }
}

/// log2 of the coding block sizes, from the encoder's capabilities.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BlockSizes {
    ctb: u32,
    min_transform: u32,
    max_transform: u32,
}

impl BlockSizes {
    /// Picks the largest coding tree block and the full transform size range the encoder
    /// supports. Returns `None` if the capabilities list no sizes.
    pub(crate) fn from_capabilities(caps: &vk::VideoEncodeH265CapabilitiesKHR<'_>) -> Option<Self> {
        let ctb_sizes = caps.ctb_sizes.as_raw();
        let tb_sizes = caps.transform_block_sizes.as_raw();
        if ctb_sizes == 0 || tb_sizes == 0 {
            return None;
        }
        // Bit n of `ctbSizes` is a 16 << n CTB; bit n of `transformBlockSizes` a 4 << n block.
        Some(Self {
            ctb: 4 + highest_bit(ctb_sizes),
            min_transform: 2 + tb_sizes.trailing_zeros(),
            max_transform: 2 + highest_bit(tb_sizes),
        })
    }
}

fn highest_bit(value: u32) -> u32 {
    u32::BITS - 1 - value.leading_zeros()
}

/// H.265 levels from 5 up, with their limits from Rec. ITU-T H.265 tables A.8 and A.9:
/// `level_idc`, `MaxLumaPs`, `MaxLumaSr` and the high tier `MaxBR` in kbit/s.
const LEVELS: [(native::StdVideoH265LevelIdc, u64, u64, u64); 6] = [
    (
        native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_0,
        8_912_896,
        267_386_880,
        100_000,
    ),
    (
        native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_1,
        8_912_896,
        534_773_760,
        160_000,
    ),
    (
        native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_2,
        8_912_896,
        1_069_547_520,
        240_000,
    ),
    (
        native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_0,
        35_651_584,
        1_069_547_520,
        240_000,
    ),
    (
        native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_1,
        35_651_584,
        2_139_095_040,
        480_000,
    ),
    (
        native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_2,
        35_651_584,
        4_278_190_080,
        800_000,
    ),
];

/// The lowest high tier level, from 5 up, that allows the coded size, frame rate and bitrate.
///
/// Levels below 5 are not considered: VR eye sizes and bitrates exceed them, and the high tier
/// is needed above 40 Mbit/s at level 5.1. WiVRn makes the same choice for the same headsets.
pub(crate) fn level_idc(
    coded: vk::Extent2D,
    frame_rate: u32,
    bitrate: u64,
) -> Option<native::StdVideoH265LevelIdc> {
    let luma_ps = u64::from(coded.width) * u64::from(coded.height);
    let luma_sr = luma_ps * u64::from(frame_rate);
    let max_side = u64::from(coded.width.max(coded.height));
    LEVELS
        .iter()
        .find(|(_, max_luma_ps, max_luma_sr, max_br_kbps)| {
            luma_ps <= *max_luma_ps
                && max_side * max_side <= max_luma_ps * 8
                && luma_sr <= *max_luma_sr
                // CpbBrVclFactor is 1000 for the Main and Main 10 profiles.
                && bitrate <= max_br_kbps * 1000
        })
        .map(|(level, ..)| *level)
}

/// Sequence-level syntax. The parameter set structures point into this, so it must stay in
/// place while they are in use.
pub(crate) struct Sequence {
    profile_tier_level: native::StdVideoH265ProfileTierLevel,
    dec_pic_buf_mgr: native::StdVideoH265DecPicBufMgr,
    vui: native::StdVideoH265SequenceParameterSetVui,
    picture: vk::Extent2D,
    coded: vk::Extent2D,
    blocks: BlockSizes,
    depth: BitDepth,
}

impl Sequence {
    pub(crate) fn new(
        picture: vk::Extent2D,
        coded: vk::Extent2D,
        level_idc: native::StdVideoH265LevelIdc,
        blocks: BlockSizes,
        depth: BitDepth,
    ) -> Self {
        let mut profile_tier_level = native::StdVideoH265ProfileTierLevel::zeroed();
        profile_tier_level.flags.set_general_tier_flag(1);
        profile_tier_level
            .flags
            .set_general_progressive_source_flag(1);
        profile_tier_level
            .flags
            .set_general_frame_only_constraint_flag(1);
        profile_tier_level.general_profile_idc = depth.profile_idc();
        profile_tier_level.general_level_idc = level_idc;

        // The current picture and the one it references. A P picture may reference an older
        // picture than the one before it only in a stream that skips the pictures in between,
        // so a decoder never holds more than these two.
        let mut dec_pic_buf_mgr = native::StdVideoH265DecPicBufMgr::zeroed();
        dec_pic_buf_mgr.max_dec_pic_buffering_minus1[0] = 1;

        // BT.709 matrix and primaries, full range, sRGB transfer: the conversion shader encodes
        // the compositor's sRGB values unchanged. Chroma is the mean of each 2x2 block, so it
        // sits at the block centre (chroma_sample_loc_type 1).
        let mut vui = native::StdVideoH265SequenceParameterSetVui::zeroed();
        vui.flags.set_video_signal_type_present_flag(1);
        vui.flags.set_video_full_range_flag(1);
        vui.flags.set_colour_description_present_flag(1);
        vui.flags.set_chroma_loc_info_present_flag(1);
        vui.video_format = 5;
        vui.colour_primaries = 1;
        vui.transfer_characteristics = 13;
        vui.matrix_coeffs = 1;
        vui.chroma_sample_loc_type_top_field = 1;
        vui.chroma_sample_loc_type_bottom_field = 1;

        Self {
            profile_tier_level,
            dec_pic_buf_mgr,
            vui,
            picture,
            coded,
            blocks,
            depth,
        }
    }

    pub(crate) fn vps(&self) -> native::StdVideoH265VideoParameterSet {
        let mut vps = native::StdVideoH265VideoParameterSet::zeroed();
        // WiVRn reports that RADV breaks without temporal ID nesting
        // (server/encoder/video_encoder_vulkan_h265.cpp).
        vps.flags.set_vps_temporal_id_nesting_flag(1);
        vps.pDecPicBufMgr = &raw const self.dec_pic_buf_mgr;
        vps.pProfileTierLevel = &raw const self.profile_tier_level;
        vps
    }

    pub(crate) fn sps(&self) -> native::StdVideoH265SequenceParameterSet {
        let blocks = self.blocks;
        let mut sps = native::StdVideoH265SequenceParameterSet::zeroed();
        sps.flags.set_sps_temporal_id_nesting_flag(1);
        sps.flags.set_vui_parameters_present_flag(1);
        sps.flags.set_amp_enabled_flag(1);
        sps.flags.set_strong_intra_smoothing_enabled_flag(1);
        sps.chroma_format_idc =
            native::StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_420;
        sps.bit_depth_luma_minus8 = self.depth.minus8();
        sps.bit_depth_chroma_minus8 = self.depth.minus8();
        sps.pic_width_in_luma_samples = self.coded.width;
        sps.pic_height_in_luma_samples = self.coded.height;
        sps.log2_max_pic_order_cnt_lsb_minus4 = POC_LSB_BITS - 4;
        sps.log2_min_luma_coding_block_size_minus3 = to_u8(MIN_CB_LOG2 - 3);
        sps.log2_diff_max_min_luma_coding_block_size = to_u8(blocks.ctb - MIN_CB_LOG2);
        sps.log2_min_luma_transform_block_size_minus2 = to_u8(blocks.min_transform - 2);
        sps.log2_diff_max_min_luma_transform_block_size =
            to_u8(blocks.max_transform - blocks.min_transform);
        let hierarchy_depth = to_u8(blocks.ctb - blocks.min_transform);
        sps.max_transform_hierarchy_depth_inter = hierarchy_depth;
        sps.max_transform_hierarchy_depth_intra = hierarchy_depth;
        // Offsets count chroma samples, two luma samples each in 4:2:0.
        let crop_right = (self.coded.width - self.picture.width) / 2;
        let crop_bottom = (self.coded.height - self.picture.height) / 2;
        if crop_right > 0 || crop_bottom > 0 {
            sps.flags.set_conformance_window_flag(1);
            sps.conf_win_right_offset = crop_right;
            sps.conf_win_bottom_offset = crop_bottom;
        }
        sps.pProfileTierLevel = &raw const self.profile_tier_level;
        sps.pDecPicBufMgr = &raw const self.dec_pic_buf_mgr;
        sps.pSequenceParameterSetVui = &raw const self.vui;
        sps
    }
}

pub(crate) fn pps() -> native::StdVideoH265PictureParameterSet {
    let mut pps = native::StdVideoH265PictureParameterSet::zeroed();
    // Rate control adjusts QP per coding unit.
    pps.flags.set_cu_qp_delta_enabled_flag(1);
    pps
}

fn to_u8(value: u32) -> u8 {
    u8::try_from(value).expect("H.265 block size logarithms are below 8")
}

/// Per-picture syntax for one frame. The structures point into each other, so the value must
/// stay in place while the encode command is recorded.
pub(crate) struct Picture {
    pub info: native::StdVideoEncodeH265PictureInfo,
    pub slice_header: native::StdVideoEncodeH265SliceSegmentHeader,
    pub reference: native::StdVideoEncodeH265ReferenceInfo,
    reference_lists: native::StdVideoEncodeH265ReferenceListsInfo,
    short_term_rps: native::StdVideoH265ShortTermRefPicSet,
}

impl Picture {
    /// Syntax for a picture with the given order count. A P picture references one picture,
    /// given as its DPB slot and order count, which must be lower than `poc`. That picture is
    /// its whole reference picture set, so a decoder drops every other picture it holds.
    pub(crate) fn new(frame_type: FrameType, poc: i32, reference: Option<(u8, i32)>) -> Self {
        let mut reference_lists = native::StdVideoEncodeH265ReferenceListsInfo::zeroed();
        reference_lists.RefPicList0 = [NO_REFERENCE_PICTURE; 15];
        reference_lists.RefPicList1 = [NO_REFERENCE_PICTURE; 15];

        let mut short_term_rps = native::StdVideoH265ShortTermRefPicSet::zeroed();
        if let Some((slot, reference_poc)) = reference {
            reference_lists.RefPicList0[0] = slot;
            short_term_rps.num_negative_pics = 1;
            short_term_rps.used_by_curr_pic_s0_flag = 1;
            short_term_rps.delta_poc_s0_minus1[0] = u16::try_from(poc - reference_poc - 1)
                .expect("a reference precedes its picture by less than 2^16");
        }

        let mut slice_header = native::StdVideoEncodeH265SliceSegmentHeader::zeroed();
        slice_header.flags.set_first_slice_segment_in_pic_flag(1);
        slice_header.MaxNumMergeCand = 5;
        slice_header.slice_type = match frame_type {
            FrameType::Idr => native::StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_I,
            FrameType::P => native::StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_P,
        };

        let mut info = native::StdVideoEncodeH265PictureInfo::zeroed();
        info.flags.set_is_reference(1);
        info.flags.set_pic_output_flag(1);
        if frame_type == FrameType::Idr {
            info.flags.set_IrapPicFlag(1);
            info.flags.set_no_output_of_prior_pics_flag(1);
        }
        info.pic_type = picture_type(frame_type);
        info.PicOrderCntVal = poc;

        Self {
            info,
            slice_header,
            reference: reference_info(frame_type, poc),
            reference_lists,
            short_term_rps,
        }
    }

    /// Points the picture info at the reference structures. Call after the value has reached
    /// its final place.
    pub(crate) fn link(&mut self) {
        if self.info.pic_type == picture_type(FrameType::P) {
            self.info.pRefLists = &raw const self.reference_lists;
            self.info.pShortTermRefPicSet = &raw const self.short_term_rps;
        } else {
            self.info.pRefLists = ptr::null();
            self.info.pShortTermRefPicSet = ptr::null();
        }
    }
}

/// NAL unit type of filler data.
const FILLER_DATA_NAL: u8 = 38;

/// Returns whether any of the 32 positions in `a`/`b`/`c` holds `[0, 0, 1]`.
///
/// `(a[i] | b[i] | (c[i] ^ 1)) == 0` holds iff `a[i] == 0 && b[i] == 0 && c[i] == 1`. A
/// fixed-size 32-byte pass lets LLVM emit vector compares and branch once per 32 bytes.
#[inline]
fn has_start_code_32(a: &[u8; 32], b: &[u8; 32], c: &[u8; 32]) -> bool {
    let mut any = false;
    for i in 0..32 {
        any |= (a[i] | b[i] | (c[i] ^ 1)) == 0;
    }
    any
}

/// Returns the byte offset immediately after the first `00 00 01` start code at or after `from`.
fn find_start_code(stream: &[u8], from: usize) -> Option<usize> {
    if stream.len().saturating_sub(from) < 3 {
        return None;
    }

    let mut pos = from;
    while pos + 34 <= stream.len() {
        let s = &stream[pos..pos + 34];
        let a: &[u8; 32] = s[0..32].try_into().expect("34 bytes slice");
        let b: &[u8; 32] = s[1..33].try_into().expect("34 bytes slice");
        let c: &[u8; 32] = s[2..34].try_into().expect("34 bytes slice");
        if has_start_code_32(a, b, c) {
            for i in 0..32 {
                if s[i] == 0 && s[i + 1] == 0 && s[i + 2] == 1 {
                    return Some(pos + i + 3);
                }
            }
        }
        pos += 32;
    }

    while pos + 3 <= stream.len() {
        if stream[pos] == 0 && stream[pos + 1] == 0 && stream[pos + 2] == 1 {
            return Some(pos + 3);
        }
        pos += 1;
    }
    None
}

/// A unit starts at its start code, including the leading zero of a 4-byte one.
#[inline]
fn unit_start(stream: &[u8], header: usize) -> usize {
    if header >= 4 && stream[header - 4] == 0 {
        header - 4
    } else {
        header - 3
    }
}

/// Appends an Annex B byte stream to `out` without its filler data NAL units.
///
/// RADV's CBR rate control pads every picture up to the bitrate with filler data
/// (`enabled_filler_data` in Mesa's `radv_video_enc.c`). Filler carries no picture data, so
/// dropping it leaves a valid stream and keeps the padding off the network.
pub(crate) fn append_without_filler(stream: &[u8], out: &mut Vec<u8>) {
    // Coalesce contiguous non-filler spans so streams without filler copy in one slice.
    let mut copy_from = 0;
    let mut next_header = find_start_code(stream, 0);
    while let Some(header) = next_header {
        let is_filler = stream
            .get(header)
            .is_some_and(|&byte| (byte >> 1) & 0x3f == FILLER_DATA_NAL);
        if is_filler {
            let start = unit_start(stream, header);
            out.extend_from_slice(&stream[copy_from..start]);
            next_header = find_start_code(stream, header + 1);
            let Some(after) = next_header else {
                return;
            };
            copy_from = unit_start(stream, after);
        } else {
            next_header = find_start_code(stream, header);
        }
    }
    out.extend_from_slice(&stream[copy_from..]);
}

/// Syntax of a reconstructed picture in a DPB slot.
pub(crate) fn reference_info(
    frame_type: FrameType,
    poc: i32,
) -> native::StdVideoEncodeH265ReferenceInfo {
    let mut reference = native::StdVideoEncodeH265ReferenceInfo::zeroed();
    reference.pic_type = picture_type(frame_type);
    reference.PicOrderCntVal = poc;
    reference
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extent(width: u32, height: u32) -> vk::Extent2D {
        vk::Extent2D { width, height }
    }

    #[test]
    fn level_follows_sample_rate() {
        let quest2 = extent(1856, 1920);
        assert_eq!(
            level_idc(quest2, 90, 50_000_000),
            Some(native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_1)
        );
        let frame = extent(2176, 2160);
        assert_eq!(
            level_idc(frame, 120, 50_000_000),
            Some(native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_2)
        );
        assert_eq!(
            level_idc(extent(1280, 720), 30, 1_000_000),
            Some(native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_0)
        );
    }

    #[test]
    fn level_follows_bitrate_and_size() {
        let quest2 = extent(1856, 1920);
        assert_eq!(
            level_idc(quest2, 90, 200_000_000),
            Some(native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_2)
        );
        assert_eq!(
            level_idc(extent(4096, 4096), 30, 10_000_000),
            Some(native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_0)
        );
        assert_eq!(level_idc(quest2, 90, 1_000_000_000), None);
        assert_eq!(
            level_idc(extent(9000, 64), 30, 1_000_000),
            Some(LEVELS[3].0)
        );
    }

    #[test]
    fn block_sizes_from_capability_bits() {
        let caps = vk::VideoEncodeH265CapabilitiesKHR::default()
            .ctb_sizes(
                vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_32
                    | vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_64,
            )
            .transform_block_sizes(
                vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_4
                    | vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_32,
            );
        let blocks = BlockSizes::from_capabilities(&caps).expect("sizes are listed");
        assert_eq!(
            (blocks.ctb, blocks.min_transform, blocks.max_transform),
            (6, 2, 5)
        );
        assert!(
            BlockSizes::from_capabilities(&vk::VideoEncodeH265CapabilitiesKHR::default()).is_none()
        );
    }

    #[test]
    fn drops_filler_data_only() {
        let idr_slice = [0, 0, 0, 1, 19 << 1, 1, 0xaa, 0x80];
        let filler = [0, 0, 1, 38 << 1, 1, 0xff, 0xff, 0x80];
        let trail_slice = [0, 0, 0, 1, 1 << 1, 1, 0xbb, 0x80];
        let stream = [&idr_slice[..], &filler, &trail_slice, &filler].concat();
        let mut out = vec![0x42];
        append_without_filler(&stream, &mut out);
        assert_eq!(out, [&[0x42][..], &idr_slice, &trail_slice].concat());

        let mut out = Vec::new();
        append_without_filler(&[1, 2, 3], &mut out);
        assert_eq!(out, [1, 2, 3]);
    }

    fn reference_append_without_filler(stream: &[u8], out: &mut Vec<u8>) {
        let mut headers = stream
            .windows(3)
            .enumerate()
            .filter(|(_, window)| *window == [0, 0, 1])
            .map(|(offset, _)| offset + 3)
            .peekable();
        let start_of = |header: usize| {
            if header >= 4 && stream[header - 4] == 0 {
                header - 4
            } else {
                header - 3
            }
        };
        let Some(&first) = headers.peek() else {
            out.extend_from_slice(stream);
            return;
        };
        out.extend_from_slice(&stream[..start_of(first)]);
        while let Some(header) = headers.next() {
            let end = headers.peek().map_or(stream.len(), |&next| start_of(next));
            let nal_type = stream.get(header).map(|byte| (byte >> 1) & 0x3f);
            if nal_type != Some(FILLER_DATA_NAL) {
                out.extend_from_slice(&stream[start_of(header)..end]);
            }
        }
    }

    #[test]
    fn filler_stripping_matches_reference_across_alignments_and_edge_cases() {
        let edge_cases: &[&[u8]] = &[
            &[],
            &[0],
            &[0, 0],
            &[0, 0, 1],
            &[0, 0, 0, 1],
            &[0, 0, 1, 38 << 1],
            &[0, 0, 0, 1, 38 << 1],
            &[0, 0, 0, 0, 1, 38 << 1, 1, 0xff],
            &[0, 0, 1, 0, 0, 1, 38 << 1, 0, 0, 1],
            &[0, 0, 1, 38 << 1, 0, 0, 0, 1, 38 << 1, 0, 0, 1, 2, 1],
            &[0, 0, 1, 1, 0, 1, 1, 0, 0, 1, 38 << 1, 0, 1, 0, 0, 1, 2],
            &[
                0,
                1,
                0,
                0,
                0,
                1,
                2,
                0,
                0,
                1,
                38 << 1,
                0xff,
                0,
                0,
                1,
                38 << 1,
            ],
        ];
        for &case in edge_cases {
            let mut got = Vec::new();
            let mut expected = Vec::new();
            append_without_filler(case, &mut got);
            reference_append_without_filler(case, &mut expected);
            assert_eq!(got, expected, "edge case {case:02x?}");
        }

        // Sweep start codes across every byte offset within a 64-byte window (both 3-byte and
        // 4-byte start codes, filler and non-filler, surrounded by tricky 0x00/0x01 patterns).
        for prefix_len in 0..64 {
            for sc_len in [3_usize, 4] {
                for filler_first in [false, true] {
                    let mut stream = vec![0x01; prefix_len];
                    if prefix_len >= 2 {
                        stream[prefix_len - 1] = 0x00;
                        stream[prefix_len - 2] = 0x01;
                    }
                    let sc: &[u8] = if sc_len == 4 {
                        &[0, 0, 0, 1]
                    } else {
                        &[0, 0, 1]
                    };
                    let first_hdr = if filler_first { 38 << 1 } else { 19 << 1 };
                    stream.extend_from_slice(sc);
                    stream.push(first_hdr);
                    stream.extend_from_slice(&[0x00, 0x01, 0x01, 0x00, 0x00, 0x03, 0xff]);
                    stream.extend_from_slice(&[0, 0, 1, 38 << 1, 1, 0xff, 0x80]);
                    stream.extend_from_slice(&[0, 0, 0, 1, 1 << 1, 1, 0xaa, 0x00, 0x01]);

                    let mut got = vec![0x99];
                    let mut expected = vec![0x99];
                    append_without_filler(&stream, &mut got);
                    reference_append_without_filler(&stream, &mut expected);
                    assert_eq!(
                        got, expected,
                        "prefix={prefix_len} sc={sc_len} filler_first={filler_first}"
                    );
                }
            }
        }

        // Pseudo-random fuzz with heavy 0x00 and 0x01 density.
        let mut state = 0xdead_beef_u32;
        let mut stream = Vec::with_capacity(4096);
        for _ in 0..4096 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let byte = match state & 7 {
                0..=3 => 0x00,
                4..=5 => 0x01,
                6 => 38 << 1,
                _ => state.to_le_bytes()[1],
            };
            stream.push(byte);
        }
        let mut got = Vec::new();
        let mut expected = Vec::new();
        append_without_filler(&stream, &mut got);
        reference_append_without_filler(&stream, &mut expected);
        assert_eq!(got, expected);
    }

    #[test]
    fn conformance_window_crops_padding() {
        let blocks = BlockSizes {
            ctb: 6,
            min_transform: 2,
            max_transform: 5,
        };
        let sequence = Sequence::new(
            extent(1832, 1920),
            extent(1856, 1920),
            LEVELS[1].0,
            blocks,
            BitDepth::Eight,
        );
        let sps = sequence.sps();
        assert_eq!(sps.flags.conformance_window_flag(), 1);
        assert_eq!(
            (sps.conf_win_right_offset, sps.conf_win_bottom_offset),
            (12, 0)
        );
        assert_eq!(sps.max_transform_hierarchy_depth_inter, 4);

        let uncropped = Sequence::new(
            extent(1856, 1920),
            extent(1856, 1920),
            LEVELS[1].0,
            blocks,
            BitDepth::Eight,
        );
        assert_eq!(uncropped.sps().flags.conformance_window_flag(), 0);
    }

    #[test]
    fn main_10_signals_10_bit_samples() {
        let blocks = BlockSizes {
            ctb: 6,
            min_transform: 2,
            max_transform: 5,
        };
        let sequence = Sequence::new(
            extent(2160, 2160),
            extent(2176, 2160),
            LEVELS[1].0,
            blocks,
            BitDepth::Ten,
        );
        let sps = sequence.sps();
        assert_eq!(
            (sps.bit_depth_luma_minus8, sps.bit_depth_chroma_minus8),
            (2, 2)
        );
        assert_eq!(
            sequence.profile_tier_level.general_profile_idc,
            native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10
        );
    }
}
