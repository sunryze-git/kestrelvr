use std::{ffi::c_void, ptr};

use ash::khr;
use ash::vk::{self, TaggedStructure as _, native};

use tracing::debug;

use crate::{
    device::{self, Device},
    error::{Error, VkResultExt as _},
};

/// The coding format of the encoded stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Codec {
    /// H.265 Main or Main 10.
    #[default]
    H265,
    /// AV1 Main profile.
    Av1,
}

impl Codec {
    pub(crate) fn operation(self) -> vk::VideoCodecOperationFlagsKHR {
        match self {
            Self::H265 => vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
            Self::Av1 => vk::VideoCodecOperationFlagsKHR::ENCODE_AV1,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::H265 => "H.265",
            Self::Av1 => "AV1",
        }
    }
}

/// The bit depth of the encoded stream's samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BitDepth {
    /// 8-bit samples from NV12 input pictures: H.265 Main or AV1 Main.
    #[default]
    Eight,
    /// 10-bit samples from P010 input pictures, the top bits of 16: H.265 Main 10 or AV1 Main.
    Ten,
}

impl BitDepth {
    /// The format of the encoder's input picture.
    pub(crate) fn picture_format(self) -> vk::Format {
        match self {
            Self::Eight => vk::Format::G8_B8R8_2PLANE_420_UNORM,
            Self::Ten => vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
        }
    }

    /// The formats of the luma and chroma plane views the conversion shader writes. The
    /// 10-bit planes are written through 16-bit UNORM views, which have storage support where
    /// the `X6` formats may not, and the shader keeps the low 6 bits zero.
    pub(crate) fn plane_formats(self) -> [vk::Format; 2] {
        match self {
            Self::Eight => [vk::Format::R8_UNORM, vk::Format::R8G8_UNORM],
            Self::Ten => [vk::Format::R16_UNORM, vk::Format::R16G16_UNORM],
        }
    }

    fn component_depth(self) -> vk::VideoComponentBitDepthFlagsKHR {
        match self {
            Self::Eight => vk::VideoComponentBitDepthFlagsKHR::TYPE_8,
            Self::Ten => vk::VideoComponentBitDepthFlagsKHR::TYPE_10,
        }
    }

    pub(crate) fn profile_idc(self) -> native::StdVideoH265ProfileIdc {
        match self {
            Self::Eight => native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN,
            Self::Ten => native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10,
        }
    }

    /// `bit_depth_luma_minus8` and `bit_depth_chroma_minus8` of the SPS.
    pub(crate) fn minus8(self) -> u8 {
        match self {
            Self::Eight => 0,
            Self::Ten => 2,
        }
    }

    pub(crate) fn bits(self) -> u8 {
        8 + self.minus8()
    }

    pub(crate) fn input_name(self) -> &'static str {
        match self {
            Self::Eight => "NV12",
            Self::Ten => "P010",
        }
    }
}

/// A 4:2:0 encode profile of one codec at one bit depth, tuned for low-latency streaming of
/// rendered content.
pub(crate) struct Profile {
    // Boxed so the pNext pointers between the parts stay valid when the profile moves.
    chain: Box<ProfileChain>,
}

struct ProfileChain {
    codec: Codec,
    depth: BitDepth,
    info: vk::VideoProfileInfoKHR<'static>,
    h265: vk::VideoEncodeH265ProfileInfoKHR<'static>,
    av1: vk::VideoEncodeAV1ProfileInfoKHR<'static>,
    usage: vk::VideoEncodeUsageInfoKHR<'static>,
}

impl Profile {
    pub(crate) fn new(codec: Codec, depth: BitDepth) -> Self {
        let mut chain = Box::new(ProfileChain {
            codec,
            depth,
            info: vk::VideoProfileInfoKHR::default()
                .video_codec_operation(codec.operation())
                .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
                .luma_bit_depth(depth.component_depth())
                .chroma_bit_depth(depth.component_depth()),
            h265: vk::VideoEncodeH265ProfileInfoKHR::default().std_profile_idc(depth.profile_idc()),
            av1: vk::VideoEncodeAV1ProfileInfoKHR::default()
                .std_profile(native::StdVideoAV1Profile_STD_VIDEO_AV1_PROFILE_MAIN),
            usage: vk::VideoEncodeUsageInfoKHR::default()
                .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
                .video_content_hints(vk::VideoEncodeContentFlagsKHR::RENDERED)
                .tuning_mode(vk::VideoEncodeTuningModeKHR::ULTRA_LOW_LATENCY),
        });
        let usage = ptr::from_ref(&chain.usage).cast::<c_void>();
        chain.info.p_next = match codec {
            Codec::H265 => {
                chain.h265.p_next = usage;
                ptr::from_ref(&chain.h265).cast::<c_void>()
            }
            Codec::Av1 => {
                chain.av1.p_next = usage;
                ptr::from_ref(&chain.av1).cast::<c_void>()
            }
        };
        Self { chain }
    }

    pub(crate) fn codec(&self) -> Codec {
        self.chain.codec
    }

    pub(crate) fn depth(&self) -> BitDepth {
        self.chain.depth
    }

    pub(crate) fn name(&self) -> String {
        let profile = match (self.codec(), self.depth()) {
            (Codec::H265, BitDepth::Ten) => "Main 10",
            _ => "Main",
        };
        format!(
            "{} {profile} {}-bit 4:2:0",
            self.codec().name(),
            self.depth().bits()
        )
    }

    pub(crate) fn info(&self) -> &vk::VideoProfileInfoKHR<'_> {
        &self.chain.info
    }

    pub(crate) fn list(&self) -> vk::VideoProfileListInfoKHR<'_> {
        vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(&self.chain.info))
    }
}

/// The capabilities of one codec.
#[derive(Clone, Copy)]
pub(crate) enum CodecCapabilities {
    H265(vk::VideoEncodeH265CapabilitiesKHR<'static>),
    Av1(vk::VideoEncodeAV1CapabilitiesKHR<'static>),
}

/// What the device supports for [`Profile`].
pub(crate) struct Capabilities {
    pub video: vk::VideoCapabilitiesKHR<'static>,
    pub encode: vk::VideoEncodeCapabilitiesKHR<'static>,
    pub codec: CodecCapabilities,
    pub dpb_format: vk::VideoFormatPropertiesKHR<'static>,
    /// The map of per-block QP offsets the encoder takes, if any.
    pub quantization_map: Option<QuantizationMap>,
    /// The encode queue can report a failed encode through query result status.
    pub result_status: bool,
    /// Both queues can write timestamps.
    pub timestamps: bool,
}

impl Capabilities {
    pub(crate) fn probe(
        device: &Device,
        encode_family_index: u32,
        profile: &Profile,
    ) -> Result<Self, Error> {
        let (video, encode, codec, max_drop) = video_capabilities(
            &device.video_queue_instance,
            device.physical_device(),
            profile,
            device.quantization_map(),
        )?;

        let (video_queue, physical_device) =
            (&device.video_queue_instance, device.physical_device());
        check_input(video_queue, device.instance(), physical_device, profile)?;
        let dpb_format = video_format_properties(
            video_queue,
            physical_device,
            profile,
            vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
        )?
        .into_iter()
        .next()
        .ok_or_else(|| {
            Error::Unsupported("the encoder offers no reference picture format".into())
        })?;

        let quantization_map =
            quantization_map(video_queue, physical_device, profile, &encode, max_drop)?;

        let families = device::queue_families(device.instance(), device.physical_device());
        let compute_family = &families[device.compute_queue().family_index as usize];
        let encode_family = &families[encode_family_index as usize];

        Ok(Self {
            video,
            encode,
            codec,
            dpb_format,
            quantization_map,
            result_status: encode_family.result_status,
            timestamps: compute_family.timestamp_valid_bits > 0
                && encode_family.timestamp_valid_bits > 0,
        })
    }

    /// Checks what the encoder needs regardless of configuration.
    pub(crate) fn check(&self) -> Result<(), Error> {
        if self.video.max_dpb_slots < 2 || self.video.max_active_reference_pictures < 1 {
            return Err(Error::Unsupported(format!(
                "the encoder needs 2 reference picture slots and 1 active reference; the driver \
                 offers {} and {}",
                self.video.max_dpb_slots, self.video.max_active_reference_pictures
            )));
        }
        if !self
            .encode
            .rate_control_modes
            .contains(vk::VideoEncodeRateControlModeFlagsKHR::CBR)
        {
            return Err(Error::Unsupported(format!(
                "the driver has no CBR rate control (modes: {:?})",
                self.encode.rate_control_modes
            )));
        }
        // Seen in drivers that list CBR and VBR without a usable limit. A rate control layer
        // needs averageBitrate <= maxBitrate, so CBR cannot be configured.
        if self.encode.max_bitrate == 0 {
            return Err(Error::Unsupported(
                "the driver lists CBR rate control but reports a maximum bitrate of 0".into(),
            ));
        }
        let feedback = vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BUFFER_OFFSET
            | vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BYTES_WRITTEN;
        if !self
            .encode
            .supported_encode_feedback_flags
            .contains(feedback)
        {
            return Err(Error::Unsupported(format!(
                "the driver cannot report bitstream offset and size (feedback flags: {:?})",
                self.encode.supported_encode_feedback_flags
            )));
        }
        Ok(())
    }
}

/// A map of per-block QP offsets as the encoder takes it: an image with one signed 16-bit
/// texel per block, in linear tiling so that the host writes it.
#[derive(Clone, Copy)]
pub(crate) struct QuantizationMap {
    pub format: vk::VideoFormatPropertiesKHR<'static>,
    /// The size of the block one texel stands for.
    pub texel_size: vk::Extent2D,
    /// How far below rate control's an offset may go: in QP steps for H.265, in steps of the
    /// quantizer index for AV1.
    pub max_drop: i16,
}

/// The format of QP offset maps for `profile` that the host can write, if the driver has one:
/// `encode` and `max_drop` are what [`video_capabilities`] returned for the profile.
pub(crate) fn quantization_map(
    video_queue: &khr::video_queue::Instance,
    physical_device: vk::PhysicalDevice,
    profile: &Profile,
    encode: &vk::VideoEncodeCapabilitiesKHR<'_>,
    max_drop: Option<i32>,
) -> Result<Option<QuantizationMap>, Error> {
    let delta_maps = vk::VideoEncodeCapabilityFlagsKHR::QUANTIZATION_DELTA_MAP;
    let Some(max_drop) = max_drop.filter(|_| encode.flags.contains(delta_maps)) else {
        return Ok(None);
    };
    let mut profiles = profile.list();
    let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
        .image_usage(vk::ImageUsageFlags::VIDEO_ENCODE_QUANTIZATION_DELTA_MAP_KHR)
        .push(&mut profiles);
    // SAFETY: `info` and the profile it points to are valid.
    let count = unsafe {
        video_queue.get_physical_device_video_format_properties_len(physical_device, &info)
    }
    .call("vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
    let mut maps = vec![vk::VideoFormatQuantizationMapPropertiesKHR::default(); count];
    let mut formats: Vec<_> = maps
        .iter_mut()
        .map(|map| vk::VideoFormatPropertiesKHR {
            p_next: ptr::from_mut(map).cast::<c_void>(),
            ..Default::default()
        })
        .collect();
    // SAFETY: as above, with `count` output elements, each chained to its own live structure.
    unsafe {
        video_queue.get_physical_device_video_format_properties(
            physical_device,
            &info,
            &mut formats,
        )
    }
    .call("vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
    Ok(formats
        .into_iter()
        .zip(&maps)
        .find(|(format, _)| {
            format.format == vk::Format::R16_SINT && format.image_tiling == vk::ImageTiling::LINEAR
        })
        .map(|(format, map)| QuantizationMap {
            format: vk::VideoFormatPropertiesKHR {
                p_next: ptr::null_mut(),
                ..format
            },
            texel_size: map.quantization_map_texel_size,
            max_drop: i16::try_from(max_drop.max(0)).unwrap_or(i16::MAX),
        }))
}

/// The video, encode and codec capabilities of `physical_device` for `profile`, and with
/// `quantization_maps`, how far below rate control's a quantization map's offsets may go, in
/// the codec's steps.
pub(crate) fn video_capabilities(
    video_queue: &khr::video_queue::Instance,
    physical_device: vk::PhysicalDevice,
    profile: &Profile,
    quantization_maps: bool,
) -> Result<
    (
        vk::VideoCapabilitiesKHR<'static>,
        vk::VideoEncodeCapabilitiesKHR<'static>,
        CodecCapabilities,
        Option<i32>,
    ),
    Error,
> {
    // The chain is linked through raw pointers so the results keep no borrow and can be
    // stored; the links are cleared once the call returns.
    let mut h265 = vk::VideoEncodeH265CapabilitiesKHR::default();
    let mut av1 = vk::VideoEncodeAV1CapabilitiesKHR::default();
    let mut h265_map = vk::VideoEncodeH265QuantizationMapCapabilitiesKHR::default();
    let mut av1_map = vk::VideoEncodeAV1QuantizationMapCapabilitiesKHR::default();
    let mut encode = vk::VideoEncodeCapabilitiesKHR::default();
    let mut video = vk::VideoCapabilitiesKHR::default();
    if quantization_maps {
        h265.p_next = ptr::from_mut(&mut h265_map).cast::<c_void>();
        av1.p_next = ptr::from_mut(&mut av1_map).cast::<c_void>();
    }
    encode.p_next = match profile.codec() {
        Codec::H265 => ptr::from_mut(&mut h265).cast::<c_void>(),
        Codec::Av1 => ptr::from_mut(&mut av1).cast::<c_void>(),
    };
    video.p_next = ptr::from_mut(&mut encode).cast::<c_void>();
    // SAFETY: the profile is valid and the output chain points to live structures.
    let result = unsafe {
        video_queue.get_physical_device_video_capabilities(
            physical_device,
            profile.info(),
            &mut video,
        )
    };
    video.p_next = ptr::null_mut();
    encode.p_next = ptr::null_mut();
    h265.p_next = ptr::null_mut();
    av1.p_next = ptr::null_mut();
    result.map_err(|result| {
        Error::Unsupported(format!(
            "the GPU cannot encode {} (vkGetPhysicalDeviceVideoCapabilitiesKHR returned {result})",
            profile.name()
        ))
    })?;
    let (codec, max_drop) = match profile.codec() {
        Codec::H265 => (CodecCapabilities::H265(h265), -h265_map.min_qp_delta),
        Codec::Av1 => (CodecCapabilities::Av1(av1), -av1_map.min_q_index_delta),
    };
    Ok((video, encode, codec, quantization_maps.then_some(max_drop)))
}

/// Logs the settings the driver prefers at `quality_level`. The encoder uses none of them, as
/// the stream fixes each one: keyframes come on request instead of with a GOP, other frames
/// reference one frame, and rate control is CBR or VBR. Their rate control flags are not
/// used either: on RADV they are `ATTEMPT_HRD_COMPLIANCE`, with which a change of rate control
/// resets it, and the bitrate changes during a stream.
pub(crate) fn log_quality_level(
    device: &Device,
    profile: &Profile,
    quality_level: u32,
) -> Result<(), Error> {
    let info = vk::PhysicalDeviceVideoEncodeQualityLevelInfoKHR::default()
        .video_profile(profile.info())
        .quality_level(quality_level);
    let mut h265 = vk::VideoEncodeH265QualityLevelPropertiesKHR::default();
    let mut av1 = vk::VideoEncodeAV1QualityLevelPropertiesKHR::default();
    let properties = vk::VideoEncodeQualityLevelPropertiesKHR::default();
    let mut properties = match profile.codec() {
        Codec::H265 => properties.push(&mut h265),
        Codec::Av1 => properties.push(&mut av1),
    };
    // SAFETY: the profile is valid and the output chain points to live structures.
    unsafe {
        device
            .video_encode_queue_instance
            .get_physical_device_video_encode_quality_level_properties(
                device.physical_device(),
                &info,
                &mut properties,
            )
    }
    .call("vkGetPhysicalDeviceVideoEncodeQualityLevelPropertiesKHR")?;
    let (mode, layers) = (
        properties.preferred_rate_control_mode,
        properties.preferred_rate_control_layer_count,
    );
    match profile.codec() {
        Codec::H265 => debug!(
            quality_level,
            ?mode,
            layers,
            flags = ?h265.preferred_rate_control_flags,
            gop_frames = h265.preferred_gop_frame_count,
            idr_period = h265.preferred_idr_period,
            b_frames = h265.preferred_consecutive_b_frame_count,
            sub_layers = h265.preferred_sub_layer_count,
            l0_references = h265.preferred_max_l0_reference_count,
            "driver's preferred settings for the quality level"
        ),
        Codec::Av1 => debug!(
            quality_level,
            ?mode,
            layers,
            flags = ?av1.preferred_rate_control_flags,
            gop_frames = av1.preferred_gop_frame_count,
            key_frame_period = av1.preferred_key_frame_period,
            bipredictive_frames = av1.preferred_consecutive_bipredictive_frame_count,
            temporal_layers = av1.preferred_temporal_layer_count,
            single_references = av1.preferred_max_single_reference_count,
            "driver's preferred settings for the quality level"
        ),
    }
    Ok(())
}

/// Checks that the encoder takes input pictures of `profile`'s format and that the conversion
/// shader can write them.
pub(crate) fn check_input(
    video_queue: &khr::video_queue::Instance,
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    profile: &Profile,
) -> Result<(), Error> {
    let input_formats: Vec<_> = video_format_properties(
        video_queue,
        physical_device,
        profile,
        vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR,
    )?
    .iter()
    .map(|properties| properties.format)
    .collect();
    let depth = profile.depth();
    if !input_formats.contains(&depth.picture_format()) {
        return Err(Error::Unsupported(format!(
            "the encoder does not accept {} input pictures (offers {input_formats:?})",
            depth.input_name()
        )));
    }
    check_input_image(instance, physical_device, profile)
}

fn video_format_properties(
    video_queue: &khr::video_queue::Instance,
    physical_device: vk::PhysicalDevice,
    profile: &Profile,
    usage: vk::ImageUsageFlags,
) -> Result<Vec<vk::VideoFormatPropertiesKHR<'static>>, Error> {
    let mut profiles = profile.list();
    let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
        .image_usage(usage)
        .push(&mut profiles);
    // SAFETY: `info` and the profile it points to are valid.
    let count = unsafe {
        video_queue.get_physical_device_video_format_properties_len(physical_device, &info)
    }
    .call("vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
    let mut properties = vec![vk::VideoFormatPropertiesKHR::default(); count];
    // SAFETY: as above, with `count` output elements.
    unsafe {
        video_queue.get_physical_device_video_format_properties(
            physical_device,
            &info,
            &mut properties,
        )
    }
    .call("vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
    Ok(properties)
}

/// Checks that the input picture can be written by the conversion shader through per-plane
/// storage views. RADV allows this. WiVRn converts into an intermediate image and copies it on
/// NVIDIA, which does not; that path is not implemented.
fn check_input_image(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    profile: &Profile,
) -> Result<(), Error> {
    let depth = profile.depth();
    let mut profiles = profile.list();
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(depth.picture_format())
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(input_image_usage())
        .flags(input_image_flags())
        .push(&mut profiles);
    let mut properties = vk::ImageFormatProperties2::default();
    // SAFETY: `info` and `properties` are valid structures.
    unsafe {
        instance.get_physical_device_image_format_properties2(
            physical_device,
            &info,
            &mut properties,
        )
    }
    .map_err(|result| {
        Error::Unsupported(format!(
            "the GPU cannot write the encoder's {} input picture from a compute shader \
             ({result}); only GPUs that allow this, such as AMD on RADV, are supported",
            depth.input_name()
        ))
    })
}

pub(crate) fn input_image_usage() -> vk::ImageUsageFlags {
    vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE
}

pub(crate) fn input_image_flags() -> vk::ImageCreateFlags {
    vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE
}
