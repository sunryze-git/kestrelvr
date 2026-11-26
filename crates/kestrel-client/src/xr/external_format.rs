//! How the renderer samples Android hardware buffers, chosen from what
//! `vkGetAndroidHardwareBufferPropertiesANDROID` reports. Nothing here calls
//! an Android API, so it is tested on the host.

use ash::vk;

use super::Error;
use super::foreign;

/// The `Y'CbCr` conversion and filter for pictures of one buffer format.
/// Buffers with equal `Sampling` share a conversion, sampler and pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sampling {
    /// The Vulkan format, `UNDEFINED` for a format only the driver knows.
    pub format: vk::Format,
    /// The driver's external format where `format` is `UNDEFINED`, else 0.
    pub external_format: u64,
    /// The R, G, B and A swizzles of the conversion.
    pub components: [vk::ComponentSwizzle; 4],
    pub x_chroma_offset: vk::ChromaLocation,
    pub y_chroma_offset: vk::ChromaLocation,
    /// The chroma filter, and the sampler's minification and magnification
    /// filter.
    pub filter: vk::Filter,
}

impl Sampling {
    /// The sampling for buffers with `properties`. The model and range are
    /// always BT.709 full range, which the KestrelVR encoder writes
    /// (docs/encode.md, "Colour"). The Quest 3 suggests narrow range
    /// (docs/quest.md, "YCbCr range"). The components and chroma offsets are
    /// the suggested ones where the format supports them. The filter is
    /// linear where the format supports it.
    pub fn new(
        properties: &vk::AndroidHardwareBufferFormatPropertiesANDROID<'_>,
    ) -> Result<Self, Error> {
        let features = properties.format_features;
        let external_format = if properties.format == vk::Format::UNDEFINED {
            if properties.external_format == 0 {
                return Err(Error::Unsupported(
                    "the headset GPU reports neither a Vulkan format nor an external format for \
                     a decoded hardware buffer"
                        .to_owned(),
                ));
            }
            properties.external_format
        } else {
            0
        };
        if !features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE) {
            return Err(Error::Unsupported(format!(
                "the headset GPU cannot sample decoded hardware buffers of format {:?}, external \
                 format {:#x} (format features {features:?})",
                properties.format, properties.external_format
            )));
        }
        let chroma_offset = |suggested| {
            chroma_offset(suggested, features).ok_or_else(|| {
                Error::Unsupported(format!(
                    "the headset GPU cannot sample decoded hardware buffers of external format \
                     {:#x} through a Y'CbCr conversion (format features {features:?})",
                    properties.external_format
                ))
            })
        };
        let x_chroma_offset = chroma_offset(properties.suggested_x_chroma_offset)?;
        let y_chroma_offset = chroma_offset(properties.suggested_y_chroma_offset)?;
        let filter = if features
            .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER)
        {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        };
        let mapping = properties.sampler_ycbcr_conversion_components;
        Ok(Self {
            format: properties.format,
            external_format,
            components: [mapping.r, mapping.g, mapping.b, mapping.a],
            x_chroma_offset,
            y_chroma_offset,
            filter,
        })
    }

    pub fn component_mapping(&self) -> vk::ComponentMapping {
        let [r, g, b, a] = self.components;
        vk::ComponentMapping { r, g, b, a }
    }
}

/// `suggested` if `features` allow it, else the midpoint or cosited
/// position, whichever they allow, in that order.
fn chroma_offset(
    suggested: vk::ChromaLocation,
    features: vk::FormatFeatureFlags,
) -> Option<vk::ChromaLocation> {
    let supported = |location| match location {
        vk::ChromaLocation::MIDPOINT => {
            features.contains(vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES)
        }
        vk::ChromaLocation::COSITED_EVEN => {
            features.contains(vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES)
        }
        _ => false,
    };
    [
        suggested,
        vk::ChromaLocation::MIDPOINT,
        vk::ChromaLocation::COSITED_EVEN,
    ]
    .into_iter()
    .find(|&location| supported(location))
}

/// Whether an import or pipeline of `sampling`, last used in draw
/// `last_used`, is kept after draw `now`, which sampled hardware buffers of
/// `sampled`. Besides going idle, it goes once a draw samples hardware
/// buffers and none of them has its sampling, as after the stream changes
/// from 8-bit to 10-bit. A draw without hardware buffers, such as one with
/// no pictures yet, keeps everything that is not idle.
pub(crate) fn is_kept(last_used: u64, now: u64, sampling: &Sampling, sampled: &[Sampling]) -> bool {
    let replaced = !sampled.is_empty() && !sampled.contains(sampling);
    !replaced && !foreign::is_idle(last_used, now)
}

/// The share of a `buffer`-sized image that a `picture`-sized crop at its
/// top left covers, by which the eye shader scales its picture coordinates.
/// The decoder's buffers can be larger than the picture, such as rounded up
/// to whole coding blocks.
pub(crate) fn crop_scale(picture: (u32, u32), buffer: (u32, u32)) -> Result<[f32; 2], Error> {
    let fits = picture.0 > 0 && picture.1 > 0 && picture.0 <= buffer.0 && picture.1 <= buffer.1;
    if !fits {
        return Err(Error::Unsupported(format!(
            "a decoded {}x{} picture does not fit its {}x{} hardware buffer",
            picture.0, picture.1, buffer.0, buffer.1
        )));
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "picture sizes are far below f32's integer precision"
    )]
    let scale = [
        picture.0 as f32 / buffer.0 as f32,
        picture.1 as f32 / buffer.1 as f32,
    ];
    Ok(scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the Quest 3 reported for its 8-bit decoder buffers
    /// (docs/results/quest3-probe.md, "Hardware buffers in Vulkan").
    fn quest3_8bit() -> vk::AndroidHardwareBufferFormatPropertiesANDROID<'static> {
        vk::AndroidHardwareBufferFormatPropertiesANDROID {
            format: vk::Format::UNDEFINED,
            external_format: 0x1fa,
            format_features: vk::FormatFeatureFlags::SAMPLED_IMAGE
                | vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES
                | vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES
                | vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER,
            suggested_ycbcr_model: vk::SamplerYcbcrModelConversion::YCBCR_709,
            suggested_ycbcr_range: vk::SamplerYcbcrRange::ITU_NARROW,
            suggested_x_chroma_offset: vk::ChromaLocation::MIDPOINT,
            suggested_y_chroma_offset: vk::ChromaLocation::MIDPOINT,
            ..Default::default()
        }
    }

    #[test]
    fn external_formats_are_sampled_as_suggested() {
        let sampling = Sampling::new(&quest3_8bit()).expect("sampling");
        assert_eq!(
            sampling,
            Sampling {
                format: vk::Format::UNDEFINED,
                external_format: 0x1fa,
                components: [vk::ComponentSwizzle::IDENTITY; 4],
                x_chroma_offset: vk::ChromaLocation::MIDPOINT,
                y_chroma_offset: vk::ChromaLocation::MIDPOINT,
                filter: vk::Filter::LINEAR,
            }
        );
        assert_eq!(
            sampling.component_mapping().g,
            vk::ComponentSwizzle::IDENTITY
        );
    }

    #[test]
    fn suggestions_the_format_lacks_are_replaced() {
        let mut properties = quest3_8bit();
        properties.format_features =
            vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES;
        properties.suggested_y_chroma_offset = vk::ChromaLocation::COSITED_EVEN;
        let sampling = Sampling::new(&properties).expect("sampling");
        assert_eq!(sampling.x_chroma_offset, vk::ChromaLocation::COSITED_EVEN);
        assert_eq!(sampling.y_chroma_offset, vk::ChromaLocation::COSITED_EVEN);
        assert_eq!(sampling.filter, vk::Filter::NEAREST);

        properties.suggested_x_chroma_offset = vk::ChromaLocation::from_raw(7);
        properties.format_features |= vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES;
        let sampling = Sampling::new(&properties).expect("sampling");
        assert_eq!(sampling.x_chroma_offset, vk::ChromaLocation::MIDPOINT);
        assert_eq!(sampling.y_chroma_offset, vk::ChromaLocation::COSITED_EVEN);
    }

    #[test]
    fn known_formats_need_no_external_format() {
        let mut properties = quest3_8bit();
        properties.format = vk::Format::G8_B8R8_2PLANE_420_UNORM;
        let sampling = Sampling::new(&properties).expect("sampling");
        assert_eq!(sampling.format, vk::Format::G8_B8R8_2PLANE_420_UNORM);
        assert_eq!(sampling.external_format, 0);
    }

    #[test]
    fn unsampleable_buffers_are_refused() {
        let mut properties = quest3_8bit();
        properties.format_features &= !(vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES
            | vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES);
        assert!(Sampling::new(&properties).is_err());

        let mut properties = quest3_8bit();
        properties.format_features = vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES;
        assert!(Sampling::new(&properties).is_err());

        let mut properties = quest3_8bit();
        properties.external_format = 0;
        assert!(Sampling::new(&properties).is_err());
    }

    #[test]
    fn a_new_format_replaces_the_old_once_drawn() {
        let eight_bit = Sampling::new(&quest3_8bit()).expect("sampling");
        let ten_bit = Sampling {
            external_format: 0x28e,
            ..eight_bit
        };
        assert!(is_kept(10, 11, &eight_bit, &[eight_bit]));
        assert!(is_kept(10, 11, &eight_bit, &[]));
        assert!(is_kept(10, 11, &eight_bit, &[ten_bit, eight_bit]));
        assert!(!is_kept(11, 11, &eight_bit, &[ten_bit]));
        assert!(is_kept(11, 11, &ten_bit, &[ten_bit]));
        assert!(!is_kept(10, 11 + foreign::IDLE_DRAWS, &eight_bit, &[]));
    }

    #[test]
    fn crops_scale_picture_coordinates() {
        assert_eq!(
            crop_scale((1680, 1760), (1680, 1760)).ok(),
            Some([1.0, 1.0])
        );
        assert_eq!(
            crop_scale((1920, 1080), (1920, 1088)).ok(),
            Some([1.0, 1080.0 / 1088.0])
        );
        assert!(crop_scale((1688, 1760), (1680, 1760)).is_err());
        assert!(crop_scale((0, 1760), (1680, 1760)).is_err());
    }
}
