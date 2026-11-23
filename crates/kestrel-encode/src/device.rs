use std::{
    ffi::CStr,
    fmt,
    sync::{Arc, Mutex, PoisonError},
};

use ash::{
    khr,
    vk::{self, TaggedStructure as _},
};
use tracing::info;

use crate::error::{Error, VkResultExt as _};

/// Device extensions the encoder uses. Callers that bring their own device must enable them.
pub const REQUIRED_DEVICE_EXTENSIONS: [&CStr; 3] = [
    khr::video_queue::NAME,
    khr::video_encode_queue::NAME,
    khr::video_encode_h265::NAME,
];

/// Serializes access to a `VkQueue` that other code also submits to.
///
/// Vulkan requires external synchronization of `vkQueueSubmit2`. Monado guards each queue with
/// its own mutex, so a session passes that mutex in through this trait.
pub trait QueueLock: Send + Sync {
    /// Runs `access` while holding exclusive access to the queue.
    fn with_queue(&self, access: &mut dyn FnMut());
}

impl QueueLock for Mutex<()> {
    fn with_queue(&self, access: &mut dyn FnMut()) {
        let _guard = self.lock().unwrap_or_else(PoisonError::into_inner);
        access();
    }
}

/// A device queue and the lock that guards it.
#[derive(Clone)]
pub struct Queue {
    /// The queue handle.
    pub handle: vk::Queue,
    /// Family the queue belongs to.
    pub family_index: u32,
    /// Held for every submission to `handle`.
    pub lock: Arc<dyn QueueLock>,
}

impl fmt::Debug for Queue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Queue")
            .field("handle", &self.handle)
            .field("family_index", &self.family_index)
            .finish_non_exhaustive()
    }
}

impl Queue {
    pub(crate) fn submit(
        &self,
        device: &ash::Device,
        submit: &vk::SubmitInfo2<'_>,
        fence: vk::Fence,
    ) -> Result<(), Error> {
        let mut result = Ok(());
        self.lock.with_queue(&mut || {
            // SAFETY: the lock gives this thread exclusive use of the queue, and the caller keeps
            // everything `submit` points to alive.
            result =
                unsafe { device.queue_submit2(self.handle, std::slice::from_ref(submit), fence) };
        });
        result.call("vkQueueSubmit2")
    }
}

/// Handles of a Vulkan device created by someone else, such as Monado's compositor.
#[derive(Clone, Debug)]
pub struct RawDevice {
    /// `vkGetInstanceProcAddr` of the loader that created `instance`.
    pub get_instance_proc_addr: vk::PFN_vkGetInstanceProcAddr,
    /// Instance created with `apiVersion` 1.3 or newer.
    pub instance: vk::Instance,
    /// Physical device behind `device`.
    pub physical_device: vk::PhysicalDevice,
    /// Device with [`REQUIRED_DEVICE_EXTENSIONS`] and the `synchronization2` and
    /// `timelineSemaphore` features enabled.
    pub device: vk::Device,
    /// Queue that runs the colour conversion. Its family must support compute and own the
    /// input images.
    pub compute_queue: Queue,
    /// Queue that runs the encoder. Its family must support H.265 encode.
    pub encode_queue: Queue,
}

/// A Vulkan device the encoder runs on, with the function tables it needs.
///
/// Share one `Device` between the encoders of both eyes.
#[expect(
    clippy::struct_field_names,
    reason = "`physical_device` and `device` are Vulkan's names for the handles"
)]
pub struct Device {
    /// Keeps the Vulkan loader loaded when `Device::new` opened it.
    _entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    pub(crate) video_queue_instance: khr::video_queue::Instance,
    pub(crate) video_queue: khr::video_queue::Device,
    pub(crate) video_encode_queue: khr::video_encode_queue::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    compute_queue: Queue,
    encode_queue: Queue,
    owned: bool,
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Device")
            .field("physical_device", &self.physical_device)
            .field("device", &self.device.handle())
            .field("compute_queue", &self.compute_queue)
            .field("encode_queue", &self.encode_queue)
            .field("owned", &self.owned)
            .finish_non_exhaustive()
    }
}

impl Device {
    /// Wraps a device created by the caller.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if the physical device is older than Vulkan 1.3 or a
    /// queue's family cannot do its job.
    ///
    /// # Safety
    ///
    /// Every handle in `raw` must be valid and must outlive the returned `Device` and every
    /// encoder created from it. `raw` must meet the requirements documented on its fields. Each
    /// queue must only be used under its lock while the `Device` exists.
    pub unsafe fn from_raw(raw: RawDevice) -> Result<Arc<Self>, Error> {
        // SAFETY: the caller guarantees `get_instance_proc_addr` comes from a live loader.
        let entry = unsafe {
            ash::Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr: raw.get_instance_proc_addr,
            })
        };
        // SAFETY: the caller guarantees `raw.instance` was created by this loader.
        let instance = unsafe { ash::Instance::load(entry.static_fn(), raw.instance) };
        check_raw(&instance, &raw)?;
        // SAFETY: the caller guarantees `raw.device` was created from `raw.instance`.
        let device = unsafe { ash::Device::load(instance.fp_v1_0(), raw.device) };
        Ok(Arc::new(Self::load(
            entry,
            instance,
            raw.physical_device,
            device,
            raw.compute_queue,
            raw.encode_queue,
            false,
        )))
    }

    /// Creates an instance and device of its own, on the first GPU that can encode H.265,
    /// preferring discrete GPUs. For tests and tools; the session uses [`Device::from_raw`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Loading`] without a Vulkan loader, [`Error::NoDevice`] if no GPU can
    /// encode H.265 with Vulkan 1.3, and [`Error::Vulkan`] if creating the device fails.
    pub fn new() -> Result<Arc<Self>, Error> {
        // SAFETY: loads the system Vulkan loader.
        let entry = unsafe { ash::Entry::load() }?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"kestrel-encode")
            .api_version(vk::API_VERSION_1_3);
        let instance_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: `instance_info` and what it points to live until the call returns.
        let instance =
            unsafe { entry.create_instance(&instance_info, None) }.call("vkCreateInstance")?;

        match create_device(&instance) {
            Ok((physical_device, device, compute_family, encode_family)) => {
                let queue = |family_index| Queue {
                    // SAFETY: the device was created with one queue in this family.
                    handle: unsafe { device.get_device_queue(family_index, 0) },
                    family_index,
                    lock: Arc::new(Mutex::new(())),
                };
                let compute_queue = queue(compute_family);
                let encode_queue = queue(encode_family);
                Ok(Arc::new(Self::load(
                    entry,
                    instance,
                    physical_device,
                    device,
                    compute_queue,
                    encode_queue,
                    true,
                )))
            }
            Err(error) => {
                // SAFETY: nothing created from the instance is alive.
                unsafe { instance.destroy_instance(None) };
                Err(error)
            }
        }
    }

    fn load(
        entry: ash::Entry,
        instance: ash::Instance,
        physical_device: vk::PhysicalDevice,
        device: ash::Device,
        compute_queue: Queue,
        encode_queue: Queue,
        owned: bool,
    ) -> Self {
        // SAFETY: `physical_device` belongs to `instance`.
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(physical_device) };
        Self {
            video_queue_instance: khr::video_queue::Instance::load(&entry, &instance),
            video_queue: khr::video_queue::Device::load(&instance, &device),
            video_encode_queue: khr::video_encode_queue::Device::load(&instance, &device),
            _entry: entry,
            instance,
            physical_device,
            device,
            memory_properties,
            compute_queue,
            encode_queue,
            owned,
        }
    }

    /// The instance.
    #[must_use]
    pub fn instance(&self) -> &ash::Instance {
        &self.instance
    }

    /// The physical device.
    #[must_use]
    pub fn physical_device(&self) -> vk::PhysicalDevice {
        self.physical_device
    }

    /// The logical device.
    #[must_use]
    pub fn device(&self) -> &ash::Device {
        &self.device
    }

    /// The queue that runs the colour conversion.
    #[must_use]
    pub fn compute_queue(&self) -> &Queue {
        &self.compute_queue
    }

    /// The queue that runs the encoder.
    #[must_use]
    pub fn encode_queue(&self) -> &Queue {
        &self.encode_queue
    }

    /// Index of a memory type allowed by `type_bits` with all of `required` and, if one exists,
    /// all of `preferred`.
    pub(crate) fn memory_type(
        &self,
        type_bits: u32,
        required: vk::MemoryPropertyFlags,
        preferred: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        let types = &self.memory_properties.memory_types
            [..self.memory_properties.memory_type_count as usize];
        let find = |flags: vk::MemoryPropertyFlags| {
            (0..)
                .zip(types)
                .find(|(index, memory_type)| {
                    type_bits & (1 << index) != 0 && memory_type.property_flags.contains(flags)
                })
                .map(|(index, _)| index)
        };
        find(required | preferred).or_else(|| find(required))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: the device and instance were created by `Device::new`, and every encoder
            // holds an `Arc` to this `Device`, so nothing created from them is still alive.
            unsafe {
                self.device.destroy_device(None);
                self.instance.destroy_instance(None);
            }
        }
    }
}

struct Candidate {
    physical_device: vk::PhysicalDevice,
    discrete: bool,
    name: String,
    compute_family: u32,
    encode_family: u32,
}

fn create_device(
    instance: &ash::Instance,
) -> Result<(vk::PhysicalDevice, ash::Device, u32, u32), Error> {
    // SAFETY: `instance` is live.
    let physical_devices =
        unsafe { instance.enumerate_physical_devices() }.call("vkEnumeratePhysicalDevices")?;
    let mut candidates = Vec::new();
    for physical_device in physical_devices {
        if let Some(candidate) = candidate(instance, physical_device)? {
            candidates.push(candidate);
        }
    }
    let chosen = candidates
        .iter()
        .find(|candidate| candidate.discrete)
        .or(candidates.first())
        .ok_or(Error::NoDevice)?;
    info!(
        gpu = chosen.name,
        compute_family = chosen.compute_family,
        encode_family = chosen.encode_family,
        "creating Vulkan device"
    );

    let priorities = [1.0];
    let queue_infos = [chosen.compute_family, chosen.encode_family].map(|family| {
        vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities)
    });
    let extensions = REQUIRED_DEVICE_EXTENSIONS.map(CStr::as_ptr);
    let mut vulkan12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
    let mut vulkan13 = vk::PhysicalDeviceVulkan13Features::default().synchronization2(true);
    let device_info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queue_infos)
        .enabled_extension_names(&extensions)
        .push(&mut vulkan12)
        .push(&mut vulkan13);
    // SAFETY: `device_info` and what it points to live until the call returns.
    let device = unsafe { instance.create_device(chosen.physical_device, &device_info, None) }
        .call("vkCreateDevice")?;
    Ok((
        chosen.physical_device,
        device,
        chosen.compute_family,
        chosen.encode_family,
    ))
}

fn candidate(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<Option<Candidate>, Error> {
    // SAFETY: `physical_device` was enumerated from `instance`.
    let properties = unsafe { instance.get_physical_device_properties(physical_device) };
    if properties.api_version < vk::API_VERSION_1_3 {
        return Ok(None);
    }
    // SAFETY: as above.
    let extensions = unsafe { instance.enumerate_device_extension_properties(physical_device) }
        .call("vkEnumerateDeviceExtensionProperties")?;
    let has_extensions = REQUIRED_DEVICE_EXTENSIONS.iter().all(|required| {
        extensions
            .iter()
            .any(|extension| extension.extension_name_as_c_str() == Ok(*required))
    });
    if !has_extensions {
        return Ok(None);
    }

    let families = queue_families(instance, physical_device);
    let compute_family = (0..)
        .zip(&families)
        .find(|(_, family)| family.can_compute())
        .map(|(index, _)| index);
    let encode_family = (0..)
        .zip(&families)
        .find(|(_, family)| family.can_encode_h265())
        .map(|(index, _)| index);
    let (Some(compute_family), Some(encode_family)) = (compute_family, encode_family) else {
        return Ok(None);
    };
    Ok(Some(Candidate {
        physical_device,
        discrete: properties.device_type == vk::PhysicalDeviceType::DISCRETE_GPU,
        name: properties.device_name_as_c_str().map_or_else(
            |_| String::new(),
            |name| name.to_string_lossy().into_owned(),
        ),
        compute_family,
        encode_family,
    }))
}

/// What a queue family can do, as far as the encoder cares.
pub(crate) struct QueueFamily {
    flags: vk::QueueFlags,
    video_codecs: vk::VideoCodecOperationFlagsKHR,
    pub timestamp_valid_bits: u32,
    /// Queries can report whether a video operation failed.
    pub result_status: bool,
}

impl QueueFamily {
    fn can_compute(&self) -> bool {
        self.flags.contains(vk::QueueFlags::COMPUTE)
    }

    fn can_encode_h265(&self) -> bool {
        self.flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR)
            && self
                .video_codecs
                .contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H265)
    }
}

/// The queue families of a device that supports `VK_KHR_video_queue`.
pub(crate) fn queue_families(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Vec<QueueFamily> {
    // SAFETY: `physical_device` belongs to `instance`.
    let count =
        unsafe { instance.get_physical_device_queue_family_properties2_len(physical_device) };
    let mut video = vec![vk::QueueFamilyVideoPropertiesKHR::default(); count];
    let mut status = vec![vk::QueueFamilyQueryResultStatusPropertiesKHR::default(); count];
    let mut families: Vec<_> = video
        .iter_mut()
        .zip(&mut status)
        .map(|(video, status)| {
            vk::QueueFamilyProperties2::default()
                .push(video)
                .push(status)
        })
        .collect();
    // SAFETY: the device has VK_KHR_video_queue, which defines the chained structures.
    unsafe {
        instance.get_physical_device_queue_family_properties2(physical_device, &mut families);
    }
    let properties: Vec<_> = families
        .iter()
        .map(|family| family.queue_family_properties)
        .collect();
    drop(families);
    properties
        .into_iter()
        .zip(video.iter().zip(&status))
        .map(|(properties, (video, status))| QueueFamily {
            flags: properties.queue_flags,
            video_codecs: video.video_codec_operations,
            timestamp_valid_bits: properties.timestamp_valid_bits,
            // RADV 26.3 writes the queue flag bit (64) instead of VK_TRUE.
            result_status: status.query_result_status_support != vk::FALSE,
        })
        .collect()
}

/// Checks the parts of a caller's device that can be queried.
fn check_raw(instance: &ash::Instance, raw: &RawDevice) -> Result<(), Error> {
    // SAFETY: the caller of `Device::from_raw` guarantees the handles are valid.
    let properties = unsafe { instance.get_physical_device_properties(raw.physical_device) };
    if properties.api_version < vk::API_VERSION_1_3 {
        return Err(Error::Unsupported(format!(
            "the encoder needs Vulkan 1.3; the device supports {}.{}",
            vk::api_version_major(properties.api_version),
            vk::api_version_minor(properties.api_version)
        )));
    }
    let families = queue_families(instance, raw.physical_device);
    let family = |index: u32| families.get(index as usize);
    if !family(raw.compute_queue.family_index).is_some_and(QueueFamily::can_compute) {
        return Err(Error::Unsupported(format!(
            "queue family {} cannot run compute shaders",
            raw.compute_queue.family_index
        )));
    }
    if !family(raw.encode_queue.family_index).is_some_and(QueueFamily::can_encode_h265) {
        return Err(Error::Unsupported(format!(
            "queue family {} cannot encode H.265",
            raw.encode_queue.family_index
        )));
    }
    Ok(())
}
