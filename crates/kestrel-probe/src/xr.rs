use std::ffi::c_void;

use anyhow::{Context, Result, bail};
use ash::vk::{self, Handle};
use openxr as xr;
use serde::Serialize;

use crate::report::Section;

#[derive(Debug, Serialize)]
pub struct OpenXrReport {
    pub runtime_name: String,
    pub runtime_version: String,
    pub extensions: Vec<String>,
    pub system: Section<HmdSystem>,
}

#[derive(Debug, Serialize)]
pub struct HmdSystem {
    pub name: String,
    pub vendor_id: u32,
    pub max_layer_count: u32,
    pub max_swapchain_width: u32,
    pub max_swapchain_height: u32,
    pub orientation_tracking: bool,
    pub position_tracking: bool,
    pub view_configurations: Vec<String>,
    pub stereo: Section<StereoViews>,
    pub blend_modes: Section<Vec<String>>,
    pub refresh_rates: Section<RefreshRates>,
}

#[derive(Debug, Serialize)]
pub struct StereoViews {
    pub fov_mutable: bool,
    pub views: Vec<View>,
}

#[derive(Debug, Serialize)]
pub struct View {
    pub recommended_width: u32,
    pub recommended_height: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub recommended_samples: u32,
    pub max_samples: u32,
}

#[derive(Debug, Serialize)]
pub struct RefreshRates {
    pub current: f32,
    pub supported: Vec<f32>,
}

pub fn probe() -> Result<OpenXrReport> {
    // SAFETY: the loader found by the dynamic linker is the Khronos loader or a conformant
    // replacement for it.
    let entry = unsafe { xr::Entry::load(&()) }?;
    let available = entry
        .enumerate_extensions()
        .context("cannot enumerate instance extensions")?;

    let mut enabled = xr::ExtensionSet::default();
    enabled.khr_vulkan_enable2 = available.khr_vulkan_enable2;
    enabled.fb_display_refresh_rate = available.fb_display_refresh_rate;
    let app_info = xr::ApplicationInfo {
        application_name: "kestrel-probe",
        api_version: xr::Version::new(1, 0, 0),
        ..Default::default()
    };
    let instance = entry
        .create_instance(&app_info, &enabled, &[], &())
        .context("cannot create an OpenXR instance")?;
    let properties = instance.properties()?;

    let mut extensions: Vec<String> = available
        .names()
        .into_iter()
        .map(|name| String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name)).into_owned())
        .collect();
    extensions.sort();

    Ok(OpenXrReport {
        runtime_name: properties.runtime_name,
        runtime_version: properties.runtime_version.to_string(),
        extensions,
        system: hmd_system(&instance).into(),
    })
}

fn hmd_system(instance: &xr::Instance) -> Result<HmdSystem> {
    let system = instance
        .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
        .context("no head-mounted display")?;
    let properties = instance.system_properties(system)?;
    let view_configurations = instance
        .enumerate_view_configurations(system)?
        .iter()
        .map(|kind| format!("{kind:?}"))
        .collect();
    let graphics = properties.graphics_properties;
    let tracking = properties.tracking_properties;
    Ok(HmdSystem {
        name: properties.system_name,
        vendor_id: properties.vendor_id,
        max_layer_count: graphics.max_layer_count,
        max_swapchain_width: graphics.max_swapchain_image_width,
        max_swapchain_height: graphics.max_swapchain_image_height,
        orientation_tracking: tracking.orientation_tracking,
        position_tracking: tracking.position_tracking,
        view_configurations,
        stereo: stereo_views(instance, system).into(),
        blend_modes: blend_modes(instance, system).into(),
        refresh_rates: refresh_rates(instance, system).into(),
    })
}

fn stereo_views(instance: &xr::Instance, system: xr::SystemId) -> Result<StereoViews> {
    let kind = xr::ViewConfigurationType::PRIMARY_STEREO;
    let properties = instance.view_configuration_properties(system, kind)?;
    let views = instance
        .enumerate_view_configuration_views(system, kind)?
        .into_iter()
        .map(|view| View {
            recommended_width: view.recommended_image_rect_width,
            recommended_height: view.recommended_image_rect_height,
            max_width: view.max_image_rect_width,
            max_height: view.max_image_rect_height,
            recommended_samples: view.recommended_swapchain_sample_count,
            max_samples: view.max_swapchain_sample_count,
        })
        .collect();
    Ok(StereoViews {
        fov_mutable: properties.fov_mutable,
        views,
    })
}

fn blend_modes(instance: &xr::Instance, system: xr::SystemId) -> Result<Vec<String>> {
    let modes = instance
        .enumerate_environment_blend_modes(system, xr::ViewConfigurationType::PRIMARY_STEREO)?;
    Ok(modes.iter().map(|mode| format!("{mode:?}")).collect())
}

/// `XR_FB_display_refresh_rate` only works on a session, and a session needs a graphics
/// binding, so this creates a Vulkan device for the runtime's chosen GPU.
fn refresh_rates(instance: &xr::Instance, system: xr::SystemId) -> Result<RefreshRates> {
    if instance.exts().fb_display_refresh_rate.is_none() {
        bail!("runtime lacks XR_FB_display_refresh_rate");
    }
    if instance.exts().khr_vulkan_enable2.is_none() {
        bail!("runtime lacks XR_KHR_vulkan_enable2, which the probe needs to create a session");
    }
    let vulkan = SessionVulkan::new(instance, system)?;
    let session_info = xr::vulkan::SessionCreateInfo {
        instance: vulkan.instance.handle().as_raw() as *const c_void,
        physical_device: vulkan.physical_device.as_raw() as *const c_void,
        device: vulkan.device.handle().as_raw() as *const c_void,
        queue_family_index: vulkan.queue_family_index,
        queue_index: 0,
    };
    // SAFETY: the handles are valid and `vulkan` outlives the session, which is declared after
    // it and so dropped first.
    let (session, _, _) = unsafe { instance.create_session::<xr::Vulkan>(system, &session_info) }
        .context("cannot create a session")?;
    Ok(RefreshRates {
        current: session.get_display_refresh_rate()?,
        supported: session.enumerate_display_refresh_rates()?,
    })
}

/// Vulkan instance and device created through `XR_KHR_vulkan_enable2`, destroyed on drop.
struct SessionVulkan {
    _entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    queue_family_index: u32,
}

impl SessionVulkan {
    fn new(xr_instance: &xr::Instance, system: xr::SystemId) -> Result<Self> {
        let requirements = xr_instance.graphics_requirements::<xr::Vulkan>(system)?;
        let version = requirements
            .min_api_version_supported
            .max(xr::Version::new(1, 1, 0));
        let api_version =
            vk::make_api_version(0, version.major().into(), version.minor().into(), 0);

        // SAFETY: loads the system Vulkan loader.
        let entry = unsafe { ash::Entry::load() }.context("cannot load libvulkan.so.1")?;
        // SAFETY: both types are `vkGetInstanceProcAddr` function pointers with the same ABI.
        let get_instance_proc_addr = unsafe {
            std::mem::transmute::<
                vk::PFN_vkGetInstanceProcAddr,
                xr::sys::platform::VkGetInstanceProcAddr,
            >(entry.static_fn().get_instance_proc_addr)
        };

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"kestrel-probe")
            .api_version(api_version);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: `create_info` and what it points to live until the call returns.
        let raw_instance = unsafe {
            xr_instance.create_vulkan_instance(
                system,
                get_instance_proc_addr,
                std::ptr::from_ref(&create_info).cast(),
            )
        }?
        .map_err(vk::Result::from_raw)
        .context("runtime cannot create a Vulkan instance")?;
        // SAFETY: the runtime created this instance with `entry`'s loader.
        let instance = unsafe {
            ash::Instance::load(
                entry.static_fn(),
                vk::Instance::from_raw(raw_instance as u64),
            )
        };

        match Self::with_instance(xr_instance, system, get_instance_proc_addr, &instance) {
            Ok((physical_device, device, queue_family_index)) => Ok(Self {
                _entry: entry,
                instance,
                physical_device,
                device,
                queue_family_index,
            }),
            Err(err) => {
                // SAFETY: nothing else uses the instance.
                unsafe { instance.destroy_instance(None) };
                Err(err)
            }
        }
    }

    fn with_instance(
        xr_instance: &xr::Instance,
        system: xr::SystemId,
        get_instance_proc_addr: xr::sys::platform::VkGetInstanceProcAddr,
        instance: &ash::Instance,
    ) -> Result<(vk::PhysicalDevice, ash::Device, u32)> {
        // SAFETY: `instance` is a live instance created through this runtime.
        let raw_physical_device = unsafe {
            xr_instance.vulkan_graphics_device(system, instance.handle().as_raw() as *const c_void)
        }?;
        let physical_device = vk::PhysicalDevice::from_raw(raw_physical_device as u64);

        // SAFETY: `physical_device` belongs to `instance`.
        let queue_families =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
        let queue_family_index = queue_families
            .iter()
            .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .context("the runtime's GPU has no graphics queue")?;
        let queue_family_index = u32::try_from(queue_family_index)?;

        let queue_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&[1.0])];
        let create_info = vk::DeviceCreateInfo::default().queue_create_infos(&queue_info);
        // SAFETY: `create_info` and what it points to live until the call returns.
        let raw_device = unsafe {
            xr_instance.create_vulkan_device(
                system,
                get_instance_proc_addr,
                raw_physical_device,
                std::ptr::from_ref(&create_info).cast(),
            )
        }?
        .map_err(vk::Result::from_raw)
        .context("runtime cannot create a Vulkan device")?;
        // SAFETY: the runtime created this device on `physical_device`.
        let device = unsafe {
            ash::Device::load(instance.fp_v1_0(), vk::Device::from_raw(raw_device as u64))
        };
        Ok((physical_device, device, queue_family_index))
    }
}

impl Drop for SessionVulkan {
    fn drop(&mut self) {
        // SAFETY: the session that used these objects is gone, and nothing else holds them.
        unsafe {
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
