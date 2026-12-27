//! The Vulkan 1.3 instance and device the renderer draws with.

use std::ffi::{CStr, c_void};

use ash::vk::{self, Handle as _, TaggedStructure as _};
use openxr as xr;

use super::{Call as _, Error};

/// The renderer samples `Y'CbCr` images (1.1), records with dynamic rendering
/// and uses `vkCmdPipelineBarrier2` (both 1.3).
const API_VERSION: u32 = vk::API_VERSION_1_3;

/// Device extensions for sampling decoded buffers in place: dmabufs on
/// Linux. They are enabled when the GPU has all of them.
#[cfg(target_os = "linux")]
const IMPORT_EXTENSIONS: &[&CStr] = &[
    ash::khr::external_memory_fd::NAME,
    ash::ext::external_memory_dma_buf::NAME,
    ash::ext::image_drm_format_modifier::NAME,
    ash::ext::queue_family_foreign::NAME,
];
/// Device extensions for sampling decoded buffers in place: hardware
/// buffers on Android. They are enabled when the GPU has all of them. The
/// hardware buffer extension's other dependencies, such as
/// `VK_KHR_sampler_ycbcr_conversion` and `VK_KHR_dedicated_allocation`, are
/// core in Vulkan 1.1.
#[cfg(target_os = "android")]
const IMPORT_EXTENSIONS: &[&CStr] = &[
    ash::android::external_memory_android_hardware_buffer::NAME,
    ash::ext::queue_family_foreign::NAME,
];
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const IMPORT_EXTENSIONS: &[&CStr] = &[];

/// What the import extensions let the renderer sample, for the log.
#[cfg(target_os = "android")]
const IMPORTED_BUFFERS: &str = "hardware buffers";
#[cfg(not(target_os = "android"))]
const IMPORTED_BUFFERS: &str = "dmabufs";

/// Vulkan instance and device with one graphics queue, destroyed on drop.
pub(crate) struct Gpu {
    pub instance: ash::Instance,
    pub physical_device: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue_family: u32,
    pub queue: vk::Queue,
    /// Whether the device has [`IMPORT_EXTENSIONS`] enabled.
    pub imports_buffers: bool,
    /// Keeps `libvulkan.so.1` loaded; declared last so it is dropped last.
    _entry: ash::Entry,
}

impl Gpu {
    /// Creates the instance and device through `XR_KHR_vulkan_enable2`, on the
    /// GPU the runtime drives the headset with.
    pub fn through_openxr(xr_instance: &xr::Instance, system: xr::SystemId) -> Result<Self, Error> {
        let requirements = xr_instance
            .graphics_requirements::<xr::Vulkan>(system)
            .call("xrGetVulkanGraphicsRequirements2KHR")?;
        if requirements.min_api_version_supported > xr::Version::new(1, 3, 0) {
            return Err(Error::Unsupported(format!(
                "the OpenXR runtime needs Vulkan {}, and the client is written for Vulkan 1.3",
                requirements.min_api_version_supported
            )));
        }
        let entry = load_entry()?;
        // SAFETY: both types are `vkGetInstanceProcAddr` function pointers with the same ABI.
        let get_instance_proc_addr = unsafe {
            std::mem::transmute::<
                vk::PFN_vkGetInstanceProcAddr,
                xr::sys::platform::VkGetInstanceProcAddr,
            >(entry.static_fn().get_instance_proc_addr)
        };

        let instance = create_instance(&entry, |info| {
            // SAFETY: `info` and what it points to live until the call returns.
            let raw = unsafe {
                xr_instance.create_vulkan_instance(
                    system,
                    get_instance_proc_addr,
                    std::ptr::from_ref(info).cast(),
                )
            }
            .call("xrCreateVulkanInstanceKHR")?
            .map_err(vk::Result::from_raw)
            .call("vkCreateInstance")?;
            Ok(vk::Instance::from_raw(raw as u64))
        })?;
        Self::with_device(entry, instance, |instance| {
            // SAFETY: `instance` was created through this runtime.
            let raw_physical_device = unsafe {
                xr_instance
                    .vulkan_graphics_device(system, instance.handle().as_raw() as *const c_void)
            }
            .call("xrGetVulkanGraphicsDevice2KHR")?;
            let physical_device = vk::PhysicalDevice::from_raw(raw_physical_device as u64);
            let queue_family = check_physical_device(instance, physical_device)?;
            let imports_buffers = has_import_extensions(instance, physical_device)?;
            let device = create_device(instance, queue_family, imports_buffers, |info| {
                // SAFETY: `info` and what it points to live until the call returns.
                let raw = unsafe {
                    xr_instance.create_vulkan_device(
                        system,
                        get_instance_proc_addr,
                        raw_physical_device,
                        std::ptr::from_ref(info).cast(),
                    )
                }
                .call("xrCreateVulkanDeviceKHR")?
                .map_err(vk::Result::from_raw)
                .call("vkCreateDevice")?;
                Ok(vk::Device::from_raw(raw as u64))
            })?;
            Ok(Created {
                physical_device,
                queue_family,
                device,
                imports_buffers,
            })
        })
    }

    /// Creates the instance and device directly, on the first GPU that has
    /// what the renderer needs.
    #[cfg(test)]
    pub fn standalone() -> Result<Self, Error> {
        let entry = load_entry()?;
        let instance = create_instance(&entry, |info| {
            // SAFETY: `info` and what it points to live until the call returns.
            unsafe { entry.create_instance(info, None) }
                .map(|instance| instance.handle())
                .call("vkCreateInstance")
        })?;
        Self::with_device(entry, instance, |instance| {
            // SAFETY: `instance` is live.
            let physical_devices = unsafe { instance.enumerate_physical_devices() }
                .call("vkEnumeratePhysicalDevices")?;
            let (physical_device, queue_family) = physical_devices
                .into_iter()
                .find_map(|physical_device| {
                    let family = check_physical_device(instance, physical_device).ok()?;
                    Some((physical_device, family))
                })
                .ok_or_else(|| Error::Unsupported("no GPU supports Vulkan 1.3".to_owned()))?;
            let imports_buffers = has_import_extensions(instance, physical_device)?;
            let device = create_device(instance, queue_family, imports_buffers, |info| {
                // SAFETY: `info` and what it points to live until the call returns.
                unsafe { instance.create_device(physical_device, info, None) }
                    .map(|device| device.handle())
                    .call("vkCreateDevice")
            })?;
            Ok(Created {
                physical_device,
                queue_family,
                device,
                imports_buffers,
            })
        })
    }

    /// Picks a GPU and creates the device on `instance` with
    /// `create_device`, destroying the instance if that fails.
    fn with_device(
        entry: ash::Entry,
        instance: ash::Instance,
        create_device: impl FnOnce(&ash::Instance) -> Result<Created, Error>,
    ) -> Result<Self, Error> {
        let created = match create_device(&instance) {
            Ok(created) => created,
            Err(error) => {
                // SAFETY: nothing else uses the instance.
                unsafe { instance.destroy_instance(None) };
                return Err(error);
            }
        };
        // SAFETY: the device was created with one queue in this family.
        let queue = unsafe { created.device.get_device_queue(created.queue_family, 0) };
        Ok(Self {
            instance,
            physical_device: created.physical_device,
            device: created.device,
            queue_family: created.queue_family,
            queue,
            imports_buffers: created.imports_buffers,
            _entry: entry,
        })
    }

    /// The raw handles an OpenXR session binds to.
    pub fn session_create_info(&self) -> xr::vulkan::SessionCreateInfo {
        xr::vulkan::SessionCreateInfo {
            instance: self.instance.handle().as_raw() as *const c_void,
            physical_device: self.physical_device.as_raw() as *const c_void,
            device: self.device.handle().as_raw() as *const c_void,
            queue_family_index: self.queue_family,
            queue_index: 0,
        }
    }
}

/// A device and what was chosen to create it.
struct Created {
    physical_device: vk::PhysicalDevice,
    queue_family: u32,
    device: ash::Device,
    imports_buffers: bool,
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: every object created on the device, and the OpenXR session
        // bound to it, is gone, and nothing else holds them.
        unsafe {
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn load_entry() -> Result<ash::Entry, Error> {
    // SAFETY: loads the system Vulkan loader.
    unsafe { ash::Entry::load() }
        .map_err(|error| Error::Unsupported(format!("cannot load libvulkan.so.1: {error}")))
}

fn create_instance(
    entry: &ash::Entry,
    create: impl FnOnce(&vk::InstanceCreateInfo) -> Result<vk::Instance, Error>,
) -> Result<ash::Instance, Error> {
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"KestrelVR")
        .api_version(API_VERSION);
    let info = vk::InstanceCreateInfo::default().application_info(&app_info);
    let raw = create(&info)?;
    // SAFETY: the instance was created with `entry`'s loader.
    Ok(unsafe { ash::Instance::load(entry.static_fn(), raw) })
}

/// Checks that `physical_device` has Vulkan 1.3 and the features the renderer
/// needs, and returns its first graphics queue family.
fn check_physical_device(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<u32, Error> {
    // SAFETY: `physical_device` belongs to `instance`.
    let properties = unsafe { instance.get_physical_device_properties(physical_device) };
    if properties.api_version < API_VERSION {
        return Err(Error::Unsupported(format!(
            "the headset GPU supports Vulkan {}.{}, and the client needs 1.3",
            vk::api_version_major(properties.api_version),
            vk::api_version_minor(properties.api_version)
        )));
    }
    let mut features11 = vk::PhysicalDeviceVulkan11Features::default();
    let mut features13 = vk::PhysicalDeviceVulkan13Features::default();
    let mut features = vk::PhysicalDeviceFeatures2::default()
        .push(&mut features11)
        .push(&mut features13);
    // SAFETY: `features` and its chain are valid for writing.
    unsafe { instance.get_physical_device_features2(physical_device, &mut features) };
    let missing: Vec<&str> = [
        (
            features11.sampler_ycbcr_conversion,
            "samplerYcbcrConversion",
        ),
        (features13.dynamic_rendering, "dynamicRendering"),
        (features13.synchronization2, "synchronization2"),
    ]
    .into_iter()
    .filter(|(supported, _)| *supported == vk::FALSE)
    .map(|(_, name)| name)
    .collect();
    if !missing.is_empty() {
        return Err(Error::Unsupported(format!(
            "the headset GPU lacks the Vulkan features {}",
            missing.join(", ")
        )));
    }
    // SAFETY: `physical_device` belongs to `instance`.
    let families = unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
    let family = families
        .iter()
        .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
        .ok_or_else(|| Error::Unsupported("the headset GPU has no graphics queue".to_owned()))?;
    Ok(u32::try_from(family).expect("queue family counts fit in u32"))
}

/// Whether `physical_device` has every one of [`IMPORT_EXTENSIONS`].
fn has_import_extensions(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<bool, Error> {
    // SAFETY: `physical_device` belongs to `instance`.
    let available = unsafe { instance.enumerate_device_extension_properties(physical_device) }
        .call("vkEnumerateDeviceExtensionProperties")?;
    let missing: Vec<&CStr> = IMPORT_EXTENSIONS
        .iter()
        .copied()
        .filter(|wanted| {
            !available
                .iter()
                .any(|extension| extension.extension_name_as_c_str() == Ok(*wanted))
        })
        .collect();
    if !missing.is_empty() {
        tracing::info!("the headset GPU cannot sample {IMPORTED_BUFFERS}; it lacks {missing:?}");
    }
    Ok(missing.is_empty())
}

fn create_device(
    instance: &ash::Instance,
    queue_family: u32,
    imports_buffers: bool,
    create: impl FnOnce(&vk::DeviceCreateInfo) -> Result<vk::Device, Error>,
) -> Result<ash::Device, Error> {
    let priorities = [1.0];
    let queues = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(queue_family)
        .queue_priorities(&priorities)];
    let mut features11 =
        vk::PhysicalDeviceVulkan11Features::default().sampler_ycbcr_conversion(true);
    let mut features13 = vk::PhysicalDeviceVulkan13Features::default()
        .dynamic_rendering(true)
        .synchronization2(true);
    let extensions = if imports_buffers {
        IMPORT_EXTENSIONS.iter().map(|name| name.as_ptr()).collect()
    } else {
        Vec::new()
    };
    let info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queues)
        .enabled_extension_names(&extensions)
        .push(&mut features11)
        .push(&mut features13);
    let raw = create(&info)?;
    // SAFETY: the device was created from `instance`.
    Ok(unsafe { ash::Device::load(instance.fp_v1_0(), raw) })
}
