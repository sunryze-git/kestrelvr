//! The picture sizes the device's H.265 encoder takes, before an encoder exists.

use ash::khr;
use ash::vk::{self, native};

use crate::caps::{self, BitDepth, Capabilities, Profile};
use crate::error::Error;
use crate::h265;

/// What the device's H.265 encoder takes: the coded sizes, the alignment a picture is rounded up
/// to, the highest level, the most bitrate, the number of quality levels and whether it encodes
/// Main 10.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub(crate) min_coded: vk::Extent2D,
    pub(crate) max_coded: vk::Extent2D,
    pub(crate) alignment: vk::Extent2D,
    pub(crate) max_level_idc: native::StdVideoH265LevelIdc,
    pub(crate) max_bitrate: u64,
    pub(crate) max_quality_levels: u32,
    pub(crate) ten_bit: bool,
}

impl Limits {
    /// Asks the driver what `physical_device` encodes with the encoder's 8-bit H.265 profile,
    /// and whether it also takes the encoder's Main 10 profile and input pictures with the same
    /// limits.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if the device cannot encode the profile.
    ///
    /// # Safety
    ///
    /// `instance` must be a live instance of `entry` with Vulkan 1.3 or `VK_KHR_video_queue`,
    /// and `physical_device` one of its devices.
    pub unsafe fn probe(
        entry: &ash::Entry,
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
    ) -> Result<Self, Error> {
        let video_queue = khr::video_queue::Instance::load(entry, instance);
        let profile = Profile::new(BitDepth::Eight);
        let (video, encode, h265) =
            caps::video_capabilities(&video_queue, physical_device, &profile)?;
        let limits = Self::from_parts(&video, &encode, &h265, false);
        let ten_bit_profile = Profile::new(BitDepth::Ten);
        let ten_bit = caps::video_capabilities(&video_queue, physical_device, &ten_bit_profile)
            .and_then(|(video, encode, h265)| {
                if Self::from_parts(&video, &encode, &h265, false) != limits {
                    return Err(Error::Unsupported(
                        "Main 10 has other limits than Main".into(),
                    ));
                }
                caps::check_input(&video_queue, instance, physical_device, &ten_bit_profile)
            })
            .inspect_err(|error| tracing::debug!("no 10-bit encoding: {error}"))
            .is_ok();
        Ok(Self { ten_bit, ..limits })
    }

    pub(crate) fn from_capabilities(caps: &Capabilities) -> Self {
        Self::from_parts(&caps.video, &caps.encode, &caps.h265, false)
    }

    fn from_parts(
        video: &vk::VideoCapabilitiesKHR<'_>,
        encode: &vk::VideoEncodeCapabilitiesKHR<'_>,
        h265: &vk::VideoEncodeH265CapabilitiesKHR<'_>,
        ten_bit: bool,
    ) -> Self {
        let min_cb_size = 1 << h265::MIN_CB_LOG2;
        Self {
            min_coded: video.min_coded_extent,
            max_coded: video.max_coded_extent,
            alignment: vk::Extent2D {
                width: min_cb_size
                    .max(video.picture_access_granularity.width)
                    .max(encode.encode_input_picture_granularity.width),
                height: min_cb_size
                    .max(video.picture_access_granularity.height)
                    .max(encode.encode_input_picture_granularity.height),
            },
            max_level_idc: h265.max_level_idc,
            max_bitrate: encode.max_bitrate,
            max_quality_levels: encode.max_quality_levels,
            ten_bit,
        }
    }

    /// Whether the encoder takes [`BitDepth::Ten`].
    #[must_use]
    pub fn ten_bit(&self) -> bool {
        self.ten_bit
    }

    /// The highest encode quality level the driver offers.
    #[must_use]
    pub fn highest_quality_level(&self) -> u32 {
        self.max_quality_levels.saturating_sub(1)
    }

    /// The coded size of a `width` by `height` picture, rounded up to the alignment, if the
    /// encoder takes it.
    pub(crate) fn coded(&self, width: u32, height: u32) -> Option<vk::Extent2D> {
        let coded = vk::Extent2D {
            width: width.checked_next_multiple_of(self.alignment.width)?,
            height: height.checked_next_multiple_of(self.alignment.height)?,
        };
        (coded.width >= self.min_coded.width
            && coded.height >= self.min_coded.height
            && coded.width <= self.max_coded.width
            && coded.height <= self.max_coded.height)
            .then_some(coded)
    }

    /// The lowest level up to the driver's highest that allows `coded` at `frame_rate` and
    /// `bitrate`, with the bitrate clamped to the driver's maximum.
    pub(crate) fn level(
        &self,
        coded: vk::Extent2D,
        frame_rate: u32,
        bitrate: u64,
    ) -> Option<native::StdVideoH265LevelIdc> {
        h265::level_idc(coded, frame_rate, bitrate.min(self.max_bitrate))
            .filter(|level| *level <= self.max_level_idc)
    }

    /// The level for `coded` at `bitrate` and frame rates from `frame_rate` up to
    /// `max_frame_rate`: the lowest that allows `max_frame_rate`, or else the driver's highest if
    /// that allows `frame_rate`.
    pub(crate) fn level_up_to(
        &self,
        coded: vk::Extent2D,
        frame_rate: u32,
        max_frame_rate: u32,
        bitrate: u64,
    ) -> Option<native::StdVideoH265LevelIdc> {
        self.level(coded, frame_rate.max(max_frame_rate), bitrate)
            .or_else(|| {
                self.level(coded, frame_rate, bitrate)
                    .map(|_| self.max_level_idc)
            })
    }

    /// Whether the encoder takes `width` by `height` pictures at `frame_rate` and `bitrate`.
    #[must_use]
    pub fn allows(&self, width: u32, height: u32, frame_rate: u32, bitrate: u64) -> bool {
        self.coded(width, height)
            .and_then(|coded| self.level(coded, frame_rate, bitrate))
            .is_some()
    }

    /// The largest size the encoder takes at `frame_rate` and `bitrate` that is at most `width`
    /// by `height`, with even sides, each side scaled by the same share. `None` if not even the
    /// smallest share fits.
    #[must_use]
    pub fn largest(
        &self,
        width: u32,
        height: u32,
        frame_rate: u32,
        bitrate: u64,
    ) -> Option<(u32, u32)> {
        const STEPS: u32 = 1000;
        (1..=STEPS).rev().find_map(|step| {
            let scale = |side: u32| {
                u32::try_from(u64::from(side) * u64::from(step) / u64::from(STEPS))
                    .map_or(0, |scaled| scaled & !1)
            };
            let (scaled_width, scaled_height) = (scale(width), scale(height));
            (scaled_width > 0
                && scaled_height > 0
                && self.allows(scaled_width, scaled_height, frame_rate, bitrate))
            .then_some((scaled_width, scaled_height))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RADV on an RX 9070 XT (Mesa 26.3.1), as `vulkaninfo --show-video-props` lists it.
    const RX_9070_XT: Limits = Limits {
        min_coded: vk::Extent2D {
            width: 384,
            height: 128,
        },
        max_coded: vk::Extent2D {
            width: 8192,
            height: 4352,
        },
        alignment: vk::Extent2D {
            width: 64,
            height: 16,
        },
        max_level_idc: native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_6_1,
        max_bitrate: 1_000_000_000,
        max_quality_levels: 4,
        ten_bit: true,
    };

    const BITRATE: u64 = 50_000_000;

    #[test]
    fn the_steam_frames_panel_fits_at_every_rate() {
        for rate in [72, 90, 120, 144] {
            assert!(RX_9070_XT.allows(2160, 2160, rate, BITRATE), "{rate} Hz");
            assert!(RX_9070_XT.allows(2488, 2488, rate, BITRATE), "{rate} Hz");
        }
    }

    #[test]
    fn level_6_1_holds_twice_the_panel_only_at_lower_rates() {
        // 4352x4320 coded is 18.8 million samples. Level 6.1 allows 2.14 billion a second.
        assert!(RX_9070_XT.allows(4320, 4320, 90, BITRATE));
        assert!(!RX_9070_XT.allows(4320, 4320, 120, BITRATE));
        let (width, height) = RX_9070_XT.largest(4320, 4320, 120, BITRATE).unwrap();
        assert_eq!(width, height);
        assert!(RX_9070_XT.allows(width, height, 120, BITRATE));
        assert!(!RX_9070_XT.allows(width + 64, height + 64, 120, BITRATE));
        let (at_144, _) = RX_9070_XT.largest(4320, 4320, 144, BITRATE).unwrap();
        assert!(at_144 < width);
        assert_eq!(
            RX_9070_XT.largest(2160, 2160, 144, BITRATE),
            Some((2160, 2160))
        );
    }

    #[test]
    fn the_level_allows_the_highest_frame_rate_where_a_level_does() {
        let level = |width, height, max_frame_rate| {
            let coded = RX_9070_XT.coded(width, height).unwrap();
            RX_9070_XT.level_up_to(coded, 90, max_frame_rate, BITRATE)
        };
        // 2176x2160 coded at 90 Hz needs level 5.1 and at 144 Hz level 5.2.
        assert_eq!(
            level(2160, 2160, 90),
            Some(native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_1)
        );
        assert_eq!(
            level(2160, 2160, 144),
            Some(native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_2)
        );
        assert_eq!(level(4320, 4320, 144), Some(RX_9070_XT.max_level_idc));
        assert_eq!(level(8192, 4352, 144), None);
    }

    #[test]
    fn the_steam_frames_panel_keeps_level_5_2_up_to_200_mbit() {
        let coded = RX_9070_XT.coded(2160, 2160).unwrap();
        // The session's default at 144 Hz is 96 Mbit/s. Level 5.2 allows
        // 240 Mbit/s in the high tier.
        for bitrate in [96_000_000, 200_000_000] {
            assert_eq!(
                RX_9070_XT.level_up_to(coded, 90, 144, bitrate),
                Some(native::StdVideoH265LevelIdc_STD_VIDEO_H265_LEVEL_IDC_5_2),
                "{bitrate}"
            );
            assert_eq!(
                RX_9070_XT.largest(2160, 2160, 144, bitrate),
                Some((2160, 2160))
            );
        }
    }

    #[test]
    fn the_coded_height_stops_at_4352() {
        assert!(!RX_9070_XT.allows(2000, 4400, 30, BITRATE));
        let (width, height) = RX_9070_XT.largest(2000, 4400, 30, BITRATE).unwrap();
        assert!(height <= 4352 && width < 2000, "{width}x{height}");
        assert!(width.is_multiple_of(2) && height.is_multiple_of(2));
    }

    #[test]
    fn a_picture_below_the_smallest_coded_size_does_not_fit() {
        assert!(!RX_9070_XT.allows(256, 64, 90, BITRATE));
        assert_eq!(RX_9070_XT.largest(256, 64, 90, BITRATE), None);
    }
}
