use std::{
    collections::BTreeSet,
    ffi::{CStr, CString},
};

use anyhow::{Context, Result, bail};
use ash::vk::{self, TaggedStructure as _};
use serde::Serialize;

use crate::report::Section;

/// Device extensions the client needs to import V4L2 dmabufs as sampled YCbCr images.
const CLIENT_EXTENSIONS: [&CStr; 5] = [
    ash::khr::external_memory_fd::NAME,
    ash::ext::external_memory_dma_buf::NAME,
    ash::ext::image_drm_format_modifier::NAME,
    ash::ext::queue_family_foreign::NAME,
    ash::khr::sampler_ycbcr_conversion::NAME,
];

const DECODE_CODECS: [(vk::VideoCodecOperationFlagsKHR, &str); 4] = [
    (vk::VideoCodecOperationFlagsKHR::DECODE_H264, "h264"),
    (vk::VideoCodecOperationFlagsKHR::DECODE_H265, "h265"),
    (vk::VideoCodecOperationFlagsKHR::DECODE_AV1, "av1"),
    (vk::VideoCodecOperationFlagsKHR::DECODE_VP9, "vp9"),
];

#[derive(Debug, Serialize)]
pub struct VulkanReport {
    pub loader_version: String,
    pub devices: Vec<PhysicalDevice>,
}

#[derive(Debug, Serialize)]
pub struct PhysicalDevice {
    pub name: String,
    pub device_type: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub api_version: String,
    pub driver: Section<Driver>,
    pub client_extensions: Vec<ExtensionSupport>,
    pub sampler_ycbcr_conversion: bool,
    pub video_decode_queues: Section<Vec<VideoDecodeQueue>>,
}

#[derive(Debug, Serialize)]
pub struct Driver {
    pub id: String,
    pub name: String,
    pub info: String,
}

#[derive(Debug, Serialize)]
pub struct ExtensionSupport {
    pub name: String,
    pub supported: bool,
}

#[derive(Debug, Serialize)]
pub struct VideoDecodeQueue {
    pub family_index: u32,
    pub queue_count: u32,
    pub codecs: Vec<&'static str>,
}

pub fn probe() -> Result<VulkanReport> {
    // SAFETY: loads the system Vulkan loader.
    let entry = unsafe { ash::Entry::load() }.context("cannot load libvulkan.so.1")?;
    // SAFETY: `entry` holds a loaded Vulkan loader.
    let loader_version =
        unsafe { entry.try_enumerate_instance_version() }?.unwrap_or(vk::API_VERSION_1_0);
    if loader_version < vk::API_VERSION_1_1 {
        bail!(
            "Vulkan loader {} is older than 1.1",
            version_string(loader_version)
        );
    }

    // 1.2 covers `VkPhysicalDeviceDriverProperties`. Loaders from 1.1 on accept versions above
    // what the driver supports.
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"kestrel-probe")
        .api_version(vk::API_VERSION_1_2);
    let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    // SAFETY: `create_info` and what it points to live until the call returns.
    let instance = unsafe { entry.create_instance(&create_info, None) }
        .context("cannot create a Vulkan instance")?;
    let devices = physical_devices(&instance);
    // SAFETY: nothing created from the instance is still alive.
    unsafe { instance.destroy_instance(None) };

    Ok(VulkanReport {
        loader_version: version_string(loader_version),
        devices: devices?,
    })
}

fn physical_devices(instance: &ash::Instance) -> Result<Vec<PhysicalDevice>> {
    // SAFETY: `instance` is live.
    let handles = unsafe { instance.enumerate_physical_devices() }?;
    handles
        .into_iter()
        .map(|handle| physical_device(instance, handle))
        .collect()
}

fn physical_device(instance: &ash::Instance, handle: vk::PhysicalDevice) -> Result<PhysicalDevice> {
    // SAFETY: `handle` was enumerated from `instance`.
    let properties = unsafe { instance.get_physical_device_properties(handle) };
    // SAFETY: as above.
    let extensions: BTreeSet<CString> =
        unsafe { instance.enumerate_device_extension_properties(handle) }?
            .iter()
            .filter_map(|ext| ext.extension_name_as_c_str().ok())
            .map(CStr::to_owned)
            .collect();
    let api_version = properties.api_version;

    let driver = if api_version >= vk::API_VERSION_1_2
        || extensions.contains(ash::khr::driver_properties::NAME)
    {
        Section::Available(driver(instance, handle))
    } else {
        Section::Unavailable {
            unavailable: "needs Vulkan 1.2 or VK_KHR_driver_properties".to_owned(),
        }
    };

    let video_decode_queues = if extensions.contains(ash::khr::video_queue::NAME) {
        Section::Available(video_decode_queues(instance, handle))
    } else {
        Section::Unavailable {
            unavailable: "device lacks VK_KHR_video_queue".to_owned(),
        }
    };

    Ok(PhysicalDevice {
        name: c_string(properties.device_name_as_c_str()),
        device_type: format!("{:?}", properties.device_type),
        vendor_id: properties.vendor_id,
        device_id: properties.device_id,
        api_version: version_string(api_version),
        driver,
        client_extensions: CLIENT_EXTENSIONS
            .iter()
            .map(|name| ExtensionSupport {
                name: name.to_string_lossy().into_owned(),
                supported: extensions.contains(*name),
            })
            .collect(),
        sampler_ycbcr_conversion: (api_version >= vk::API_VERSION_1_1
            || extensions.contains(ash::khr::sampler_ycbcr_conversion::NAME))
            && sampler_ycbcr_conversion(instance, handle),
        video_decode_queues,
    })
}

fn driver(instance: &ash::Instance, handle: vk::PhysicalDevice) -> Driver {
    let mut driver = vk::PhysicalDeviceDriverProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push(&mut driver);
    // SAFETY: the caller checked that the device supports `VkPhysicalDeviceDriverProperties`.
    unsafe { instance.get_physical_device_properties2(handle, &mut properties) };
    Driver {
        id: format!("{:?}", driver.driver_id),
        name: c_string(driver.driver_name_as_c_str()),
        info: c_string(driver.driver_info_as_c_str()),
    }
}

fn sampler_ycbcr_conversion(instance: &ash::Instance, handle: vk::PhysicalDevice) -> bool {
    let mut ycbcr = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default();
    let mut features = vk::PhysicalDeviceFeatures2::default().push(&mut ycbcr);
    // SAFETY: the caller checked that the device supports Vulkan 1.1 or the extension.
    unsafe { instance.get_physical_device_features2(handle, &mut features) };
    ycbcr.sampler_ycbcr_conversion == vk::TRUE
}

fn video_decode_queues(
    instance: &ash::Instance,
    handle: vk::PhysicalDevice,
) -> Vec<VideoDecodeQueue> {
    // SAFETY: `handle` was enumerated from `instance`.
    let count = unsafe { instance.get_physical_device_queue_family_properties2_len(handle) };
    let mut video = vec![vk::QueueFamilyVideoPropertiesKHR::default(); count];
    let mut families: Vec<_> = video
        .iter_mut()
        .map(|video| vk::QueueFamilyProperties2::default().push(video))
        .collect();
    // SAFETY: the caller checked for VK_KHR_video_queue, which defines the chained structure.
    unsafe { instance.get_physical_device_queue_family_properties2(handle, &mut families) };
    let flags: Vec<_> = families
        .iter()
        .map(|family| family.queue_family_properties)
        .collect();
    drop(families);

    flags
        .iter()
        .zip(&video)
        .zip(0..)
        .filter(|((family, _), _)| {
            family
                .queue_flags
                .contains(vk::QueueFlags::VIDEO_DECODE_KHR)
        })
        .map(|((family, video), family_index)| VideoDecodeQueue {
            family_index,
            queue_count: family.queue_count,
            codecs: DECODE_CODECS
                .iter()
                .filter(|(flag, _)| video.video_codec_operations.contains(*flag))
                .map(|(_, name)| *name)
                .collect(),
        })
        .collect()
}

fn version_string(version: u32) -> String {
    format!(
        "{}.{}.{}",
        vk::api_version_major(version),
        vk::api_version_minor(version),
        vk::api_version_patch(version)
    )
}

fn c_string<E>(value: Result<&CStr, E>) -> String {
    value.map_or_default(|value| value.to_string_lossy().into_owned())
}
