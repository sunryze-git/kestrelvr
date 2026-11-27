//! The session's Vulkan instance and device, shared by Monado's compositor
//! and the encoders.

use std::ffi::CStr;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use ash::khr;
use ash::vk::{self, TaggedStructure as _};
use kestrel_encode::{
    AV1_DEVICE_EXTENSION, QUANTIZATION_MAP_DEVICE_EXTENSION, Queue, QueueLock,
    REQUIRED_DEVICE_EXTENSIONS, RawDevice,
};
use tracing::{info, warn};

use crate::ffi;

const API_VERSION: u32 = vk::API_VERSION_1_3;

/// Encode queues to create: one per eye, each with its own lock.
const MAX_ENCODE_QUEUES: u32 = 2;

/// What Monado's compositor helpers require. Monado loads the functions of
/// promoted extensions by their KHR names, which the loader only resolves
/// when the extension is enabled.
const MONADO_INSTANCE_EXTENSIONS: [&CStr; 4] = [
    khr::external_fence_capabilities::NAME,
    khr::external_memory_capabilities::NAME,
    khr::external_semaphore_capabilities::NAME,
    khr::get_physical_device_properties2::NAME,
];

/// As above. Monado shares swapchain images with apps as opaque fds.
const MONADO_DEVICE_EXTENSIONS: [&CStr; 8] = [
    khr::dedicated_allocation::NAME,
    khr::external_fence::NAME,
    khr::external_memory::NAME,
    khr::external_memory_fd::NAME,
    khr::external_semaphore::NAME,
    khr::get_memory_requirements2::NAME,
    khr::image_format_list::NAME,
    khr::timeline_semaphore::NAME,
];

/// Monado uses these for app fences and semaphores when present.
const OPTIONAL_DEVICE_EXTENSIONS: [&CStr; 2] = [
    khr::external_fence_fd::NAME,
    khr::external_semaphore_fd::NAME,
];

/// An instance and device with a graphics and compute queue for Monado and
/// up to two H.265 encode queues for the encoders, which also encode AV1
/// where the GPU does.
pub struct Vulkan {
    /// Keeps the Vulkan loader loaded.
    entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    device_uuid: [u8; vk::UUID_SIZE],
    main_family: u32,
    encode_family: u32,
    /// May be zero when the encode family is the main family and has a single
    /// queue; the encoders then share Monado's queue and serialize with it.
    encode_queue_count: u32,
    enabled_optional: Vec<&'static CStr>,
}

impl std::fmt::Debug for Vulkan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vulkan")
            .field("device", &self.device.handle())
            .field("main_family", &self.main_family)
            .field("encode_family", &self.encode_family)
            .field("encode_queue_count", &self.encode_queue_count)
            .finish_non_exhaustive()
    }
}

struct Candidate {
    physical_device: vk::PhysicalDevice,
    name: String,
    discrete: bool,
    main_family: u32,
    encode_family: u32,
    encode_queue_count: u32,
    /// Monado's optional extensions and [`AV1_DEVICE_EXTENSION`] where the
    /// device has them.
    optional: Vec<&'static CStr>,
    /// The core features Monado's shaders use that the device supports.
    features: vk::PhysicalDeviceFeatures,
}

impl Vulkan {
    /// Creates the instance and a device on the first GPU that can render and
    /// encode H.265, preferring discrete GPUs.
    ///
    /// # Errors
    ///
    /// Fails if the Vulkan loader is missing or no GPU qualifies.
    pub fn new() -> Result<Self> {
        // SAFETY: loads the system Vulkan loader.
        let entry = unsafe { ash::Entry::load() }.context("cannot load libvulkan.so.1")?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"kestrel-session")
            .api_version(API_VERSION);
        let extensions = MONADO_INSTANCE_EXTENSIONS.map(CStr::as_ptr);
        let instance_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&extensions);
        // SAFETY: the create info and what it points to live until the call returns.
        let instance = unsafe { entry.create_instance(&instance_info, None) }
            .context("vkCreateInstance failed")?;
        match create_device(&instance) {
            Ok((chosen, device)) => {
                // SAFETY: the physical device belongs to the instance.
                let device_uuid = unsafe { device_uuid(&instance, chosen.physical_device) };
                Ok(Self {
                    entry,
                    instance,
                    physical_device: chosen.physical_device,
                    device,
                    device_uuid,
                    main_family: chosen.main_family,
                    encode_family: chosen.encode_family,
                    encode_queue_count: chosen.encode_queue_count,
                    enabled_optional: chosen.optional,
                })
            }
            Err(error) => {
                // SAFETY: nothing created from the instance is alive.
                unsafe { instance.destroy_instance(None) };
                Err(error)
            }
        }
    }

    /// The handles Monado's `vk_init_from_given` takes.
    #[must_use]
    pub fn handles(&self) -> ffi::VulkanDevice {
        let has = |name: &CStr| self.enabled_optional.contains(&name);
        ffi::VulkanDevice {
            get_instance_proc_addr: self.entry.static_fn().get_instance_proc_addr as usize,
            instance: handle(self.instance.handle()),
            physical_device: handle(self.physical_device),
            device: handle(self.device.handle()),
            api_version: API_VERSION,
            main_queue_family: self.main_family,
            external_fence_fd: has(khr::external_fence_fd::NAME),
            external_semaphore_fd: has(khr::external_semaphore_fd::NAME),
            device_uuid: self.device_uuid,
        }
    }

    /// What the encoders can take on this device.
    ///
    /// # Errors
    ///
    /// Fails if the device cannot encode H.265.
    pub fn encode_limits(&self) -> Result<kestrel_encode::Limits> {
        // SAFETY: the instance is this struct's, created from `entry` with Vulkan 1.3, and the
        // physical device is one of its devices.
        unsafe { kestrel_encode::Limits::probe(&self.entry, &self.instance, self.physical_device) }
            .context("cannot read what the encoder takes")
    }

    /// The device as the encoders see it. Queue 0 of the main family is
    /// Monado's, guarded by `main_queue_lock`. Each encode queue has its own
    /// lock, so the eyes encode in parallel.
    ///
    /// # Errors
    ///
    /// Fails if the encoders cannot use the device.
    pub fn encode_device(
        &self,
        main_queue_lock: Arc<dyn QueueLock>,
    ) -> Result<Arc<kestrel_encode::Device>> {
        let queue = |family_index, index, lock| Queue {
            // SAFETY: the device was created with this queue.
            handle: unsafe { self.device.get_device_queue(family_index, index) },
            family_index,
            lock,
        };
        let main_queue = queue(self.main_family, 0, main_queue_lock);
        // Queue 0 of the main family is Monado's; encode queues follow it.
        let first_encode_index = u32::from(self.encode_family == self.main_family);
        let mut encode_queues: Vec<_> = (0..self.encode_queue_count)
            .map(|index| {
                let lock: Arc<dyn QueueLock> = Arc::new(Mutex::new(()));
                queue(self.encode_family, first_encode_index + index, lock)
            })
            .collect();
        if encode_queues.is_empty() {
            encode_queues.push(main_queue.clone());
        }
        let raw = RawDevice {
            get_instance_proc_addr: self.entry.static_fn().get_instance_proc_addr,
            instance: self.instance.handle(),
            instance_api_version: API_VERSION,
            physical_device: self.physical_device,
            device: self.device.handle(),
            compute_queue: main_queue,
            encode_queues,
            av1: self.enabled_optional.contains(&AV1_DEVICE_EXTENSION),
            quantization_map: self
                .enabled_optional
                .contains(&QUANTIZATION_MAP_DEVICE_EXTENSION),
        };
        // SAFETY: the handles are this struct's, which `Session` drops after the
        // encoders. The device has the encoder's extensions and features, and
        // the encode queues are used only by the encoders, under their lock.
        unsafe { kestrel_encode::Device::from_raw(raw) }.context("cannot use the Vulkan device")
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        // SAFETY: Monado's compositor and the encoders, the only users of the
        // device, have stopped submitting by the time the session drops this.
        unsafe {
            if let Err(error) = self.device.device_wait_idle() {
                warn!(%error, "vkDeviceWaitIdle failed before destroying the device");
            }
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

/// A Vulkan handle as the integer the bridge carries.
fn handle(handle: impl vk::Handle) -> u64 {
    handle.as_raw()
}

fn create_device(instance: &ash::Instance) -> Result<(Candidate, ash::Device)> {
    // SAFETY: `instance` is live.
    let physical_devices = unsafe { instance.enumerate_physical_devices() }
        .context("vkEnumeratePhysicalDevices failed")?;
    let mut candidates = Vec::new();
    for physical_device in physical_devices {
        // SAFETY: enumerated from `instance`.
        if let Some(candidate) = unsafe { candidate(instance, physical_device) }? {
            candidates.push(candidate);
        }
    }
    let chosen_index = candidates
        .iter()
        .position(|candidate| candidate.discrete)
        .or((!candidates.is_empty()).then_some(0))
        .ok_or_else(|| {
            anyhow!(
                "no GPU supports Vulkan 1.3 with graphics, H.265 encode and \
                 VK_KHR_external_memory_fd; check the GPU driver"
            )
        })?;
    let chosen = candidates.swap_remove(chosen_index);

    let shared_family = chosen.main_family == chosen.encode_family;
    let priorities = [1.0; 1 + MAX_ENCODE_QUEUES as usize];
    let main_queue_count = 1 + if shared_family {
        chosen.encode_queue_count
    } else {
        0
    };
    let mut queue_infos = vec![
        vk::DeviceQueueCreateInfo::default()
            .queue_family_index(chosen.main_family)
            .queue_priorities(&priorities[..main_queue_count as usize]),
    ];
    if !shared_family {
        queue_infos.push(
            vk::DeviceQueueCreateInfo::default()
                .queue_family_index(chosen.encode_family)
                .queue_priorities(&priorities[..chosen.encode_queue_count as usize]),
        );
    }
    if chosen.encode_queue_count == 0 {
        warn!("the main queue family has one queue, so the encoders serialize with Monado");
    }
    let extensions: Vec<_> = REQUIRED_DEVICE_EXTENSIONS
        .iter()
        .chain(&MONADO_DEVICE_EXTENSIONS)
        .chain(&chosen.optional)
        .map(|name| name.as_ptr())
        .collect();
    let mut vulkan12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
    let mut vulkan13 = vk::PhysicalDeviceVulkan13Features::default().synchronization2(true);
    let mut av1 = vk::PhysicalDeviceVideoEncodeAV1FeaturesKHR::default().video_encode_av1(true);
    let mut device_info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queue_infos)
        .enabled_extension_names(&extensions)
        .enabled_features(&chosen.features)
        .push(&mut vulkan12)
        .push(&mut vulkan13);
    if chosen.optional.contains(&AV1_DEVICE_EXTENSION) {
        device_info = device_info.push(&mut av1);
    }
    let mut maps = vk::PhysicalDeviceVideoEncodeQuantizationMapFeaturesKHR::default()
        .video_encode_quantization_map(true);
    if chosen.optional.contains(&QUANTIZATION_MAP_DEVICE_EXTENSION) {
        device_info = device_info.push(&mut maps);
    }
    // SAFETY: `device_info` and what it points to live until the call returns.
    let device = unsafe { instance.create_device(chosen.physical_device, &device_info, None) }
        .context("vkCreateDevice failed")?;
    info!(
        gpu = chosen.name,
        main_family = chosen.main_family,
        encode_family = chosen.encode_family,
        encode_queues = chosen.encode_queue_count,
        "created Vulkan device"
    );
    Ok((chosen, device))
}

/// The physical device's queue families and extensions if it can run the
/// session, or `None`.
///
/// # Safety
///
/// `physical_device` must belong to `instance`.
unsafe fn candidate(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<Option<Candidate>> {
    // SAFETY: the caller guarantees the handles belong together.
    let properties = unsafe { instance.get_physical_device_properties(physical_device) };
    if properties.api_version < API_VERSION {
        return Ok(None);
    }
    // SAFETY: as above.
    let available = unsafe { instance.enumerate_device_extension_properties(physical_device) }
        .context("vkEnumerateDeviceExtensionProperties failed")?;
    let has = |name: &CStr| {
        available
            .iter()
            .any(|extension| extension.extension_name_as_c_str() == Ok(name))
    };
    if !REQUIRED_DEVICE_EXTENSIONS
        .iter()
        .chain(&MONADO_DEVICE_EXTENSIONS)
        .all(|name| has(name))
    {
        return Ok(None);
    }

    // SAFETY: as above, and the device has VK_KHR_video_queue.
    let families = unsafe { queue_families(instance, physical_device) };
    let main_family = families.iter().position(|(flags, _, _)| {
        flags.contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
    });
    let encode_family = families.iter().position(|(flags, _, codecs)| {
        flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR)
            && codecs.contains(vk::VideoCodecOperationFlagsKHR::ENCODE_H265)
    });
    let (Some(main_family), Some(encode_family)) = (main_family, encode_family) else {
        return Ok(None);
    };
    let to_u32 = |index: usize| u32::try_from(index).context("queue family index overflows");
    let encode_queue_count = if main_family == encode_family {
        // Queue 0 is Monado's.
        families[encode_family].1.saturating_sub(1)
    } else {
        families[encode_family].1
    }
    .min(MAX_ENCODE_QUEUES);
    // SAFETY: as above.
    let supported = unsafe { instance.get_physical_device_features(physical_device) };
    let features = vk::PhysicalDeviceFeatures::default()
        .shader_image_gather_extended(supported.shader_image_gather_extended == vk::TRUE)
        .shader_storage_image_write_without_format(
            supported.shader_storage_image_write_without_format == vk::TRUE,
        );
    // SAFETY: as above, and the instance has Vulkan 1.3.
    let av1 = unsafe { kestrel_encode::encodes_av1(instance, physical_device) };
    // SAFETY: as above.
    let maps = unsafe { kestrel_encode::takes_quantization_maps(instance, physical_device) };
    Ok(Some(Candidate {
        physical_device,
        name: properties
            .device_name_as_c_str()
            .map_or_default(|name| name.to_string_lossy().into_owned()),
        discrete: properties.device_type == vk::PhysicalDeviceType::DISCRETE_GPU,
        main_family: to_u32(main_family)?,
        encode_family: to_u32(encode_family)?,
        encode_queue_count,
        optional: OPTIONAL_DEVICE_EXTENSIONS
            .into_iter()
            .filter(|name| has(name))
            .chain(av1.then_some(AV1_DEVICE_EXTENSION))
            .chain(maps.then_some(QUANTIZATION_MAP_DEVICE_EXTENSION))
            .collect(),
        features,
    }))
}

/// Flags, queue count and video codecs of each queue family.
///
/// # Safety
///
/// `physical_device` must belong to `instance` and support
/// `VK_KHR_video_queue`.
unsafe fn queue_families(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Vec<(vk::QueueFlags, u32, vk::VideoCodecOperationFlagsKHR)> {
    // SAFETY: the caller guarantees the handles belong together.
    let count =
        unsafe { instance.get_physical_device_queue_family_properties2_len(physical_device) };
    let mut video = vec![vk::QueueFamilyVideoPropertiesKHR::default(); count];
    let mut families: Vec<_> = video
        .iter_mut()
        .map(|video| vk::QueueFamilyProperties2::default().push(video))
        .collect();
    // SAFETY: the device has VK_KHR_video_queue, which defines the chained structure.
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
        .zip(&video)
        .map(|(family, video)| {
            (
                family.queue_flags,
                family.queue_count,
                video.video_codec_operations,
            )
        })
        .collect()
}

/// The `deviceUUID` that tells apps which GPU the session runs on.
///
/// # Safety
///
/// `physical_device` must belong to `instance`.
unsafe fn device_uuid(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> [u8; vk::UUID_SIZE] {
    let mut id = vk::PhysicalDeviceIDProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push(&mut id);
    // SAFETY: the caller guarantees the handles belong together.
    unsafe { instance.get_physical_device_properties2(physical_device, &mut properties) };
    id.device_uuid
}

/// Monado's mutex for its main queue (`vk_bundle::main_queue`), which its
/// swapchain code submits to from IPC threads.
#[derive(Debug)]
pub struct MonadoQueueLock(NonNull<libc::pthread_mutex_t>);

// SAFETY: a pthread mutex may be locked and unlocked from any thread.
unsafe impl Send for MonadoQueueLock {}
// SAFETY: as above.
unsafe impl Sync for MonadoQueueLock {}

impl MonadoQueueLock {
    /// # Errors
    ///
    /// Fails if `mutex` is null.
    ///
    /// # Safety
    ///
    /// `mutex` must be an initialized pthread mutex that outlives the lock and
    /// every clone of the `Arc` it goes into.
    pub unsafe fn new(mutex: *mut libc::pthread_mutex_t) -> Result<Self> {
        match NonNull::new(mutex) {
            Some(mutex) => Ok(Self(mutex)),
            None => bail!("Monado passed no main queue mutex"),
        }
    }
}

impl QueueLock for MonadoQueueLock {
    fn with_queue(&self, access: &mut dyn FnMut()) {
        struct Locked(NonNull<libc::pthread_mutex_t>);
        impl Drop for Locked {
            fn drop(&mut self) {
                // SAFETY: this thread locked the mutex in `with_queue`.
                unsafe { libc::pthread_mutex_unlock(self.0.as_ptr()) };
            }
        }
        // SAFETY: `MonadoQueueLock::new` requires a live, initialized mutex.
        let result = unsafe { libc::pthread_mutex_lock(self.0.as_ptr()) };
        // Without the lock `access` would race Monado, and the guard would
        // unlock a mutex this thread does not hold.
        assert_eq!(result, 0, "pthread_mutex_lock failed");
        let _locked = Locked(self.0);
        access();
    }
}
