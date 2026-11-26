use std::{ffi::c_void, ptr};

use ash::khr;
use ash::vk::{self, TaggedStructure as _, native};

use tracing::debug;

use crate::{
    device::{self, Device},
    error::{Error, VkResultExt as _},
};

/// The only encoder input format: 8-bit NV12.
pub(crate) const PICTURE_FORMAT: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;

/// The H.265 Main, 8-bit 4:2:0 encode profile, tuned for low-latency streaming of rendered
/// content.
pub(crate) struct Profile {
    // Boxed so the pNext pointers between the parts stay valid when the profile moves.
    chain: Box<ProfileChain>,
}

struct ProfileChain {
    info: vk::VideoProfileInfoKHR<'static>,
    h265: vk::VideoEncodeH265ProfileInfoKHR<'static>,
    usage: vk::VideoEncodeUsageInfoKHR<'static>,
}

impl Profile {
    pub(crate) fn new() -> Self {
        let mut chain = Box::new(ProfileChain {
            info: vk::VideoProfileInfoKHR::default()
                .video_codec_operation(vk::VideoCodecOperationFlagsKHR::ENCODE_H265)
                .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
                .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
                .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8),
            h265: vk::VideoEncodeH265ProfileInfoKHR::default()
                .std_profile_idc(native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN),
            usage: vk::VideoEncodeUsageInfoKHR::default()
                .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
                .video_content_hints(vk::VideoEncodeContentFlagsKHR::RENDERED)
                .tuning_mode(vk::VideoEncodeTuningModeKHR::ULTRA_LOW_LATENCY),
        });
        chain.h265.p_next = ptr::from_ref(&chain.usage).cast::<c_void>();
        chain.info.p_next = ptr::from_ref(&chain.h265).cast::<c_void>();
        Self { chain }
    }

    pub(crate) fn info(&self) -> &vk::VideoProfileInfoKHR<'_> {
        &self.chain.info
    }

    pub(crate) fn list(&self) -> vk::VideoProfileListInfoKHR<'_> {
        vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(&self.chain.info))
    }
}

/// What the device supports for [`Profile`].
pub(crate) struct Capabilities {
    pub video: vk::VideoCapabilitiesKHR<'static>,
    pub encode: vk::VideoEncodeCapabilitiesKHR<'static>,
    pub h265: vk::VideoEncodeH265CapabilitiesKHR<'static>,
    pub dpb_format: vk::VideoFormatPropertiesKHR<'static>,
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
        let (video, encode, h265) = video_capabilities(
            &device.video_queue_instance,
            device.physical_device(),
            profile,
        )?;

        let input_formats: Vec<_> =
            video_format_properties(device, profile, vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR)?
                .iter()
                .map(|properties| properties.format)
                .collect();
        if !input_formats.contains(&PICTURE_FORMAT) {
            return Err(Error::Unsupported(format!(
                "the encoder does not accept NV12 input pictures (offers {input_formats:?})"
            )));
        }
        check_input_image(device, profile)?;
        let dpb_format =
            video_format_properties(device, profile, vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR)?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    Error::Unsupported("the encoder offers no reference picture format".into())
                })?;

        let families = device::queue_families(device.instance(), device.physical_device());
        let compute_family = &families[device.compute_queue().family_index as usize];
        let encode_family = &families[encode_family_index as usize];

        Ok(Self {
            video,
            encode,
            h265,
            dpb_format,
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

/// The video, encode and H.265 capabilities of `physical_device` for `profile`.
pub(crate) fn video_capabilities(
    video_queue: &khr::video_queue::Instance,
    physical_device: vk::PhysicalDevice,
    profile: &Profile,
) -> Result<
    (
        vk::VideoCapabilitiesKHR<'static>,
        vk::VideoEncodeCapabilitiesKHR<'static>,
        vk::VideoEncodeH265CapabilitiesKHR<'static>,
    ),
    Error,
> {
    // The chain is linked through raw pointers so the results keep no borrow and can be
    // stored; the links are cleared once the call returns.
    let mut h265 = vk::VideoEncodeH265CapabilitiesKHR::default();
    let mut encode = vk::VideoEncodeCapabilitiesKHR::default();
    let mut video = vk::VideoCapabilitiesKHR::default();
    encode.p_next = ptr::from_mut(&mut h265).cast::<c_void>();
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
    result.map_err(|result| {
        Error::Unsupported(format!(
            "the GPU cannot encode H.265 Main 8-bit 4:2:0 \
             (vkGetPhysicalDeviceVideoCapabilitiesKHR returned {result})"
        ))
    })?;
    Ok((video, encode, h265))
}

/// Logs the settings the driver prefers at `quality_level`. The encoder uses none of them, as
/// the stream fixes each one: IDR pictures come on request instead of with a GOP, P pictures
/// reference one picture, and rate control is CBR or VBR. Their rate control flags are not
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
    let mut properties = vk::VideoEncodeQualityLevelPropertiesKHR::default().push(&mut h265);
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
    debug!(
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
    );
    Ok(())
}

fn video_format_properties(
    device: &Device,
    profile: &Profile,
    usage: vk::ImageUsageFlags,
) -> Result<Vec<vk::VideoFormatPropertiesKHR<'static>>, Error> {
    let mut profiles = profile.list();
    let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
        .image_usage(usage)
        .push(&mut profiles);
    let instance = &device.video_queue_instance;
    // SAFETY: `info` and the profile it points to are valid.
    let count = unsafe {
        instance.get_physical_device_video_format_properties_len(device.physical_device(), &info)
    }
    .call("vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
    let mut properties = vec![vk::VideoFormatPropertiesKHR::default(); count];
    // SAFETY: as above, with `count` output elements.
    unsafe {
        instance.get_physical_device_video_format_properties(
            device.physical_device(),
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
fn check_input_image(device: &Device, profile: &Profile) -> Result<(), Error> {
    let mut profiles = profile.list();
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(PICTURE_FORMAT)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(input_image_usage())
        .flags(input_image_flags())
        .push(&mut profiles);
    let mut properties = vk::ImageFormatProperties2::default();
    // SAFETY: `info` and `properties` are valid structures.
    unsafe {
        device
            .instance()
            .get_physical_device_image_format_properties2(
                device.physical_device(),
                &info,
                &mut properties,
            )
    }
    .map_err(|result| {
        Error::Unsupported(format!(
            "the GPU cannot write the encoder's NV12 input picture from a compute shader \
             ({result}); only GPUs that allow this, such as AMD on RADV, are supported"
        ))
    })
}

pub(crate) fn input_image_usage() -> vk::ImageUsageFlags {
    vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::STORAGE
}

pub(crate) fn input_image_flags() -> vk::ImageCreateFlags {
    vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE
}
