//! The byte layout of one video frame before it is split into shards.

use bitflags::bitflags;
pub use kestrel_foveation::{Axis, Foveation};

use crate::codec::{FieldReader, FieldValue, FieldWriter, Put, Reader};
use crate::error::{DecodeError, EncodeError};
use crate::types::{Fov, Pose};

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct FrameFlags: u8 {
        /// The frame decodes without earlier frames (IDR).
        const KEYFRAME = 1 << 0;
        /// The app ended the frame with `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND`,
        /// so the picture's alpha band holds its alpha. From minor version 8.
        const ALPHA_BLEND = 1 << 1;
        /// Stamp the headset diagnostic tear-probe strip before `xrEndFrame`.
        const TEAR_PROBE = 1 << 7;
    }
}

impl FieldValue for FrameFlags {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        u8::decode(value).map(Self::from_bits_retain)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u8(self.bits());
    }
}

/// The foveation record: the center, the scale and the band of the x and y axes, `f32` each.
/// A longer value carries fields of a later minor version, which are ignored.
impl FieldValue for Foveation {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        let [center_x, center_y, scale_x, scale_y, fovea_x, fovea_y] = Reader::new(value).f32s()?;
        let foveation = Self {
            x: Axis {
                center: center_x,
                scale: scale_x,
                fovea: fovea_x,
            },
            y: Axis {
                center: center_y,
                scale: scale_y,
                fovea: fovea_y,
            },
        };
        if foveation.is_valid() {
            Ok(foveation)
        } else {
            Err(DecodeError::InvalidValue {
                what: "foveation",
                value: u64::from(scale_x.to_bits()),
            })
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_f32s(&[
            self.x.center,
            self.y.center,
            self.x.scale,
            self.y.scale,
            self.x.fovea,
            self.y.fovea,
        ]);
    }
}

/// What the client needs to present one eye's frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameMetadata {
    /// Predicted display time the frame was rendered for, as headset `XrTime`.
    pub display_time: i64,
    /// Eye pose the frame was rendered with.
    pub view_pose: Pose,
    pub fov: Fov,
    pub flags: FrameFlags,
    /// The frame this one is predicted from, from minor version 2. Without
    /// it, a frame that is not a keyframe references the frame before it.
    pub reference: Option<u32>,
    /// The warp from the eye image to the encoded picture, from minor
    /// version 6. Without it, the picture is the eye image, scaled
    /// uniformly if it is smaller.
    pub foveation: Option<Foveation>,
}

impl FrameMetadata {
    const DISPLAY_TIME: u16 = 1;
    const VIEW_POSE: u16 = 2;
    const FOV: u16 = 3;
    const FLAGS: u16 = 4;
    const REFERENCE: u16 = 5;
    const FOVEATION: u16 = 6;
    /// Four records with 4-byte headers and 8, 28, 16 and 1 value bytes.
    const REQUIRED_LEN: usize = 4 * 4 + 8 + Pose::LEN + 16 + 1;
    /// The reference record, 4 header and 4 value bytes.
    const REFERENCE_LEN: usize = 4 + 4;
    /// The foveation record, 4 header and 24 value bytes.
    const FOVEATION_LEN: usize = 4 + 24;

    fn encoded_len(&self) -> usize {
        Self::REQUIRED_LEN
            + self.reference.map_or(0, |_| Self::REFERENCE_LEN)
            + self.foveation.map_or(0, |_| Self::FOVEATION_LEN)
    }

    /// The frame this one references, or `None` for a keyframe.
    #[must_use]
    pub fn reference_of(&self, frame_index: u32) -> Option<u32> {
        if self.flags.contains(FrameFlags::KEYFRAME) {
            None
        } else {
            Some(
                self.reference
                    .unwrap_or_else(|| frame_index.wrapping_sub(1)),
            )
        }
    }

    fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let mut fields = FieldWriter::new(out);
        fields.put(Self::DISPLAY_TIME, &self.display_time)?;
        fields.put(Self::VIEW_POSE, &self.view_pose)?;
        fields.put(Self::FOV, &self.fov)?;
        fields.put(Self::FLAGS, &self.flags)?;
        fields.put_opt(Self::REFERENCE, self.reference.as_ref())?;
        fields.put_opt(Self::FOVEATION, self.foveation.as_ref())
    }

    fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        let fields = FieldReader::new(body)?;
        Ok(Self {
            display_time: fields.required(Self::DISPLAY_TIME)?,
            view_pose: fields.required(Self::VIEW_POSE)?,
            fov: fields.required(Self::FOV)?,
            flags: fields.required(Self::FLAGS)?,
            reference: fields.optional(Self::REFERENCE)?,
            foveation: fields.optional(Self::FOVEATION)?,
        })
    }
}

/// The rows below a picture that carry its alpha (section 5.3), for a picture of a width
/// and height and an alpha scale from `Settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AlphaBand {
    /// The alpha image has a texel for each `scale` by `scale` block of the picture.
    pub scale: u32,
    /// The band's first row, at least four rows below the picture and a multiple of 16.
    pub top: u32,
    /// Rows of each of the `scale` strips the alpha image is cut into, even.
    pub rows: u32,
    /// Texels across each strip: the alpha image's width.
    pub strip_width: u32,
    /// Rows of the alpha image.
    pub alpha_height: u32,
}

impl AlphaBand {
    /// The scale the server uses: half the picture's resolution.
    pub const DEFAULT_SCALE: u8 = 2;

    /// The band below a `width` by `height` picture, or `None` for a scale other than 2 or 4
    /// or an empty picture.
    #[must_use]
    pub fn new(scale: u8, width: u32, height: u32) -> Option<Self> {
        let scale = u32::from(scale);
        if !matches!(scale, 2 | 4) || width < scale || height == 0 {
            return None;
        }
        let alpha_height = height.div_ceil(scale);
        Some(Self {
            scale,
            top: (height + 4).next_multiple_of(16),
            rows: alpha_height.div_ceil(scale).next_multiple_of(2),
            strip_width: width / scale,
            alpha_height,
        })
    }

    /// Height of the picture with the band.
    #[must_use]
    pub fn picture_height(&self) -> u32 {
        self.top + self.rows
    }
}

/// The fixed start of a frame payload. It lies in the first data shard of
/// block 0, so the receiver learns the block count from that shard alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FramePrefix {
    /// Payload length in bytes, prefix included. Bytes past it are padding.
    pub frame_len: u32,
    pub block_count: u8,
}

impl FramePrefix {
    pub const LEN: usize = 7;

    /// Reads the prefix from the start of a frame payload or its first shard.
    ///
    /// # Errors
    ///
    /// Fails if `buf` is shorter than the prefix or the prefix declares zero
    /// blocks.
    pub fn decode(buf: &[u8]) -> Result<Self, DecodeError> {
        Self::read(&mut Reader::new(buf))
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let frame_len = reader.u32()?;
        let block_count = reader.u8()?;
        if block_count == 0 {
            return Err(DecodeError::InvalidValue {
                what: "block count",
                value: 0,
            });
        }
        Ok(Self {
            frame_len,
            block_count,
        })
    }
}

/// A reassembled frame: metadata plus the encoded bitstream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FramePayload<'a> {
    /// Number of FEC blocks the frame is sent in, at least 1.
    pub block_count: u8,
    pub metadata: FrameMetadata,
    pub bitstream: &'a [u8],
}

impl<'a> FramePayload<'a> {
    /// Bytes [`encode`](Self::encode) appends: the frame length `F`.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        FramePrefix::LEN + self.metadata.encoded_len() + self.bitstream.len()
    }

    /// Appends the payload. The caller splits it into shards afterwards.
    ///
    /// # Errors
    ///
    /// Fails if the payload exceeds 4 GiB.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let start = out.len();
        out.put_u32(0);
        out.put_u8(self.block_count);
        out.put_u16(0);
        self.metadata.encode(out)?;
        let len = out.len() - start - FramePrefix::LEN;
        let metadata_len = u16::try_from(len).map_err(|_| EncodeError::RecordTooLong { len })?;
        out.extend_from_slice(self.bitstream);
        let frame_len = out.len() - start;
        let Ok(frame_len32) = u32::try_from(frame_len) else {
            out.truncate(start);
            return Err(EncodeError::PayloadTooLarge { len: frame_len });
        };
        out[start..start + 4].copy_from_slice(&frame_len32.to_le_bytes());
        out[start + 5..start + 7].copy_from_slice(&metadata_len.to_le_bytes());
        Ok(())
    }

    /// Parses a reassembled frame, ignoring padding after `frame_len`.
    ///
    /// # Errors
    ///
    /// Fails if `buf` is shorter than the declared lengths or the metadata
    /// is malformed or incomplete.
    pub fn decode(buf: &'a [u8]) -> Result<Self, DecodeError> {
        let prefix = FramePrefix::decode(buf)?;
        let frame = usize::try_from(prefix.frame_len)
            .ok()
            .and_then(|len| buf.get(..len))
            .ok_or(DecodeError::Truncated)?;
        let mut reader = Reader::new(frame);
        FramePrefix::read(&mut reader)?;
        let metadata_len = reader.u16()?;
        let metadata = FrameMetadata::decode(reader.bytes(usize::from(metadata_len))?)?;
        Ok(Self {
            block_count: prefix.block_count,
            metadata,
            bitstream: reader.rest(),
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn the_alpha_band_lies_below_the_picture_at_its_scale() {
        let band = AlphaBand::new(2, 1728, 1766).expect("scale 2 is valid");
        assert_eq!(
            band,
            AlphaBand {
                scale: 2,
                top: 1776,
                rows: 442,
                strip_width: 864,
                alpha_height: 883,
            }
        );
        assert_eq!(band.picture_height(), 2218);
        let quarter = AlphaBand::new(4, 1730, 1760).expect("scale 4 is valid");
        assert_eq!(
            (quarter.top, quarter.rows, quarter.strip_width),
            (1776, 110, 432)
        );
        assert_eq!(AlphaBand::new(3, 1728, 1766), None);
    }
    use crate::codec::put_record;
    use crate::types::strategy;

    fn axis() -> impl Strategy<Value = Axis> {
        (0.01f32..0.99, 0.01f32..=1.0, 0.0f32..=0.5).prop_map(|(center, scale, fovea)| Axis {
            center,
            scale,
            fovea,
        })
    }

    fn metadata() -> impl Strategy<Value = FrameMetadata> {
        (
            any::<i64>(),
            strategy::pose(),
            strategy::fov(),
            any::<u8>().prop_map(FrameFlags::from_bits_retain),
            any::<Option<u32>>(),
            proptest::option::of((axis(), axis()).prop_map(|(x, y)| Foveation { x, y })),
        )
            .prop_map(
                |(display_time, view_pose, fov, flags, reference, foveation)| FrameMetadata {
                    display_time,
                    view_pose,
                    fov,
                    flags,
                    reference,
                    foveation,
                },
            )
    }

    #[test]
    fn prefix_layout() {
        let metadata = FrameMetadata {
            display_time: 0,
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: FrameFlags::KEYFRAME,
            reference: None,
            foveation: None,
        };
        let mut out = Vec::new();
        FramePayload {
            block_count: 3,
            metadata,
            bitstream: &[0xaa; 10],
        }
        .encode(&mut out)
        .unwrap();
        // Four metadata records: 8 + 28 + 16 + 1 value bytes, 4 header bytes each.
        assert_eq!(out[..7], [86, 0, 0, 0, 3, 69, 0]);
        assert_eq!(out.len(), 86);
        assert_eq!(
            FramePrefix::decode(&out),
            Ok(FramePrefix {
                frame_len: 86,
                block_count: 3
            })
        );
    }

    #[test]
    fn reference_is_field_5_and_defaults_to_the_previous_frame() {
        let mut metadata = FrameMetadata {
            display_time: 0,
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: FrameFlags::empty(),
            reference: None,
            foveation: None,
        };
        assert_eq!(metadata.reference_of(0), Some(u32::MAX));
        metadata.reference = Some(3);
        assert_eq!(metadata.reference_of(7), Some(3));
        let mut out = Vec::new();
        metadata.encode(&mut out).unwrap();
        assert_eq!(out[out.len() - 8..], [5, 0, 4, 0, 3, 0, 0, 0]);
        metadata.flags = FrameFlags::KEYFRAME;
        assert_eq!(metadata.reference_of(7), None);
    }

    #[test]
    fn foveation_is_field_6_and_an_older_peer_skips_it() {
        let axis = Axis {
            center: 0.5,
            scale: 0.75,
            fovea: 0.125,
        };
        let metadata = FrameMetadata {
            display_time: 0,
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: FrameFlags::empty(),
            reference: Some(3),
            foveation: Some(Foveation { x: axis, y: axis }),
        };
        let mut out = Vec::new();
        metadata.encode(&mut out).unwrap();
        let record = &out[out.len() - 28..];
        assert_eq!(record[..4], [6, 0, 24, 0]);
        assert_eq!(record[4..8], 0.5f32.to_le_bytes());
        assert_eq!(record[12..16], 0.75f32.to_le_bytes());
        assert_eq!(record[20..24], 0.125f32.to_le_bytes());
        // The record follows what minor version 5 sends, and decoders skip unknown fields.
        let older = FrameMetadata {
            foveation: None,
            ..metadata
        };
        let mut without = Vec::new();
        older.encode(&mut without).unwrap();
        assert_eq!(out[..without.len()], without);
        assert_eq!(FrameMetadata::decode(&without), Ok(older));
        assert_eq!(FrameMetadata::decode(&out), Ok(metadata));
    }

    #[test]
    fn a_longer_foveation_record_is_read_and_a_wrong_one_rejected() {
        let mut value = Vec::new();
        value.put_f32s(&[0.5, 0.5, 0.6, 0.6, 0.1, 0.1, 42.0]);
        let foveation = Foveation::decode(&value).unwrap();
        assert!((foveation.y.scale - 0.6).abs() < f32::EPSILON);
        for wrong in [
            [0.5, 0.5, 0.0, 0.6, 0.1, 0.1],
            [0.5, 0.5, 1.5, 0.6, 0.1, 0.1],
            [1.0, 0.5, 0.6, 0.6, 0.1, 0.1],
            [0.5, f32::NAN, 0.6, 0.6, 0.1, 0.1],
            [0.5, 0.5, 0.6, 0.6, 0.6, 0.1],
        ] {
            let mut value = Vec::new();
            value.put_f32s(&wrong);
            assert!(Foveation::decode(&value).is_err(), "{wrong:?}");
        }
        assert_eq!(Foveation::decode(&value[..20]), Err(DecodeError::Truncated));
    }

    #[test]
    fn zero_blocks_is_rejected() {
        assert!(matches!(
            FramePrefix::decode(&[7, 0, 0, 0, 0, 0, 0]),
            Err(DecodeError::InvalidValue { .. })
        ));
    }

    #[test]
    fn tear_probe_flag_round_trips() {
        assert_eq!(FrameFlags::TEAR_PROBE.bits(), 1 << 7);
        for flags in [
            FrameFlags::TEAR_PROBE,
            FrameFlags::KEYFRAME | FrameFlags::TEAR_PROBE,
            FrameFlags::KEYFRAME | FrameFlags::ALPHA_BLEND | FrameFlags::TEAR_PROBE,
        ] {
            let metadata = FrameMetadata {
                display_time: 123_456,
                view_pose: Pose::default(),
                fov: Fov::default(),
                flags,
                reference: None,
                foveation: None,
            };
            let payload = FramePayload {
                block_count: 1,
                metadata,
                bitstream: &[1, 2, 3],
            };
            let mut out = Vec::new();
            payload.encode(&mut out).unwrap();
            let decoded = FramePayload::decode(&out).unwrap();
            assert_eq!(decoded, payload);
            assert!(decoded.metadata.flags.contains(FrameFlags::TEAR_PROBE));
        }
    }

    proptest! {
        #[test]
        fn round_trip_ignores_padding(
            block_count in 1u8..,
            metadata in metadata(),
            bitstream in proptest::collection::vec(any::<u8>(), 0..256),
            padding in 0usize..64,
        ) {
            let payload = FramePayload { block_count, metadata, bitstream: &bitstream };
            let mut out = Vec::new();
            payload.encode(&mut out).unwrap();
            prop_assert_eq!(out.len(), payload.encoded_len());
            out.resize(out.len() + padding, 0);
            prop_assert_eq!(FramePayload::decode(&out), Ok(payload));
        }

        #[test]
        fn unknown_metadata_fields_are_skipped(
            metadata in metadata(),
            tag in 7u16..,
            value in proptest::collection::vec(any::<u8>(), 0..16),
        ) {
            let mut fields = Vec::new();
            put_record(&mut fields, tag, |out| out.extend_from_slice(&value)).unwrap();
            metadata.encode(&mut fields).unwrap();
            prop_assert_eq!(FrameMetadata::decode(&fields), Ok(metadata));
        }

        #[test]
        fn truncated_payload_is_rejected(metadata in metadata(), cut in 0usize..128) {
            let mut out = Vec::new();
            FramePayload { block_count: 1, metadata, bitstream: &[1, 2, 3] }
                .encode(&mut out)
                .unwrap();
            prop_assert!(FramePayload::decode(&out[..cut.min(out.len() - 1)]).is_err());
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..128)) {
            let _ = FramePayload::decode(&bytes);
        }
    }
}
