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

use crate::caps::Codec;
use crate::error::{Error, VkResultExt as _};

/// Device extensions the encoder uses. Callers that bring their own device must enable them.
pub const REQUIRED_DEVICE_EXTENSIONS: [&CStr; 3] = [
    khr::video_queue::NAME,
    khr::video_encode_queue::NAME,
    khr::video_encode_h265::NAME,
];

/// The device extension for AV1 encoding. Callers that bring their own device enable it, with
/// the `videoEncodeAV1` feature of `VkPhysicalDeviceVideoEncodeAV1FeaturesKHR`, where
/// [`encodes_av1`] says the device has both.
pub const AV1_DEVICE_EXTENSION: &CStr = khr::video_encode_av1::NAME;

/// The device extension for per-block QP offsets ([`QpRamp`](crate::QpRamp)). Callers that
/// bring their own device enable it, with the `videoEncodeQuantizationMap` feature of
/// `VkPhysicalDeviceVideoEncodeQuantizationMapFeaturesKHR`, where [`takes_quantization_maps`]
/// says the device has both.
pub const QUANTIZATION_MAP_DEVICE_EXTENSION: &CStr = khr::video_encode_quantization_map::NAME;

/// Whether `physical_device` lists the device extension `name`.
///
/// # Safety
///
/// `physical_device` must belong to `instance`.
unsafe fn lists_extension(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    name: &CStr,
) -> bool {
    // SAFETY: the caller guarantees the handles belong together.
    let extensions = unsafe { instance.enumerate_device_extension_properties(physical_device) };
    extensions.is_ok_and(|extensions| {
        extensions
            .iter()
            .any(|extension| extension.extension_name_as_c_str() == Ok(name))
    })
}

/// Whether `physical_device` has [`QUANTIZATION_MAP_DEVICE_EXTENSION`] and its
/// `videoEncodeQuantizationMap` feature.
///
/// # Safety
///
/// `physical_device` must belong to `instance`, which must have Vulkan 1.1 or
/// `VK_KHR_get_physical_device_properties2`.
#[must_use]
pub unsafe fn takes_quantization_maps(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> bool {
    // SAFETY: the caller guarantees the handles belong together.
    if !unsafe { lists_extension(instance, physical_device, QUANTIZATION_MAP_DEVICE_EXTENSION) } {
        return false;
    }
    let mut maps = vk::PhysicalDeviceVideoEncodeQuantizationMapFeaturesKHR::default();
    let mut features = vk::PhysicalDeviceFeatures2::default().push(&mut maps);
    // SAFETY: as above, and the device lists the extension that defines the chained structure.
    unsafe { instance.get_physical_device_features2(physical_device, &mut features) };
    maps.video_encode_quantization_map == vk::TRUE
}

/// Whether `physical_device` has [`AV1_DEVICE_EXTENSION`] and its `videoEncodeAV1` feature.
///
/// # Safety
///
/// `physical_device` must belong to `instance`, which must have Vulkan 1.1 or
/// `VK_KHR_get_physical_device_properties2`.
#[must_use]
pub unsafe fn encodes_av1(instance: &ash::Instance, physical_device: vk::PhysicalDevice) -> bool {
    // SAFETY: the caller guarantees the handles belong together.
    if !unsafe { lists_extension(instance, physical_device, AV1_DEVICE_EXTENSION) } {
        return false;
    }
    let mut av1 = vk::PhysicalDeviceVideoEncodeAV1FeaturesKHR::default();
    let mut features = vk::PhysicalDeviceFeatures2::default().push(&mut av1);
    // SAFETY: as above, and the device lists the extension that defines the chained structure.
    unsafe { instance.get_physical_device_features2(physical_device, &mut features) };
    av1.video_encode_av1 == vk::TRUE
}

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
    /// The `apiVersion` that `instance` was created with.
    pub instance_api_version: u32,
    /// Physical device behind `device`.
    pub physical_device: vk::PhysicalDevice,
    /// Device with [`REQUIRED_DEVICE_EXTENSIONS`] and the `synchronization2` and
    /// `timelineSemaphore` features enabled.
    pub device: vk::Device,
    /// Queue that runs the colour conversion. Its family must support compute and own the
    /// input images.
    pub compute_queue: Queue,
    /// Queues that run the encoders, at least one. Each family must support H.265 encode. Give
    /// each eye its own queue where the hardware has several.
    pub encode_queues: Vec<Queue>,
    /// Whether `device` was created with [`AV1_DEVICE_EXTENSION`] and its `videoEncodeAV1`
    /// feature.
    pub av1: bool,
    /// Whether `device` was created with [`QUANTIZATION_MAP_DEVICE_EXTENSION`] and its
    /// `videoEncodeQuantizationMap` feature.
    pub quantization_map: bool,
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
    pub(crate) video_encode_queue_instance: khr::video_encode_queue::Instance,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    compute_queue: Queue,
    compute_queue_flags: vk::QueueFlags,
    encode_queues: Vec<Queue>,
    av1: bool,
    quantization_map: bool,
    owned: bool,
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Device")
            .field("physical_device", &self.physical_device)
            .field("device", &self.device.handle())
            .field("compute_queue", &self.compute_queue)
            .field("encode_queues", &self.encode_queues)
            .field("av1", &self.av1)
            .field("owned", &self.owned)
            .finish_non_exhaustive()
    }
}

impl Device {
    /// Wraps a device created by the caller.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if the instance or physical device is older than Vulkan
    /// 1.3, `raw` has no encode queue, or a queue's family cannot do its job.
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
        let mut device = Self::load(
            entry,
            instance,
            raw.physical_device,
            device,
            raw.compute_queue,
            raw.encode_queues,
            false,
        );
        device.av1 = raw.av1;
        device.quantization_map = raw.quantization_map;
        Ok(Arc::new(device))
    }

    /// Creates an instance and device of its own, on the first GPU that can encode H.265,
    /// preferring discrete GPUs, with AV1 encoding where the GPU has it. For tests and tools;
    /// the session uses [`Device::from_raw`].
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
            Ok((created, device)) => {
                let queue = |family_index, index| Queue {
                    // SAFETY: the device was created with these queues.
                    handle: unsafe { device.get_device_queue(family_index, index) },
                    family_index,
                    lock: Arc::new(Mutex::new(())),
                };
                let compute_queue = queue(created.compute_family, 0);
                let encode_queues = if created.encode_queue_count == 0 {
                    vec![compute_queue.clone()]
                } else {
                    (0..created.encode_queue_count)
                        .map(|index| queue(created.encode_family, index))
                        .collect()
                };
                let mut device = Self::load(
                    entry,
                    instance,
                    created.physical_device,
                    device,
                    compute_queue,
                    encode_queues,
                    true,
                );
                device.av1 = created.av1;
                device.quantization_map = created.quantization_map;
                Ok(Arc::new(device))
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
        encode_queues: Vec<Queue>,
        owned: bool,
    ) -> Self {
        // SAFETY: `physical_device` belongs to `instance`.
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(physical_device) };
        // SAFETY: `physical_device` belongs to `instance`.
        let queue_props =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
        let compute_queue_flags = queue_props
            .get(compute_queue.family_index as usize)
            .map_or(vk::QueueFlags::empty(), |props| props.queue_flags);
        Self {
            video_queue_instance: khr::video_queue::Instance::load(&entry, &instance),
            video_queue: khr::video_queue::Device::load(&instance, &device),
            video_encode_queue: khr::video_encode_queue::Device::load(&instance, &device),
            video_encode_queue_instance: khr::video_encode_queue::Instance::load(&entry, &instance),
            _entry: entry,
            instance,
            physical_device,
            device,
            memory_properties,
            compute_queue,
            compute_queue_flags,
            encode_queues,
            av1: false,
            quantization_map: false,
            owned,
        }
    }

    /// Whether the device was created with [`QUANTIZATION_MAP_DEVICE_EXTENSION`] and its
    /// `videoEncodeQuantizationMap` feature.
    #[must_use]
    pub fn quantization_map(&self) -> bool {
        self.quantization_map
    }

    /// Whether the device was created with [`AV1_DEVICE_EXTENSION`] and its `videoEncodeAV1`
    /// feature.
    #[must_use]
    pub fn av1(&self) -> bool {
        self.av1
    }

    /// Whether queues of `family_index` can encode `codec` on this device.
    pub(crate) fn encodes(&self, family_index: u32, codec: Codec) -> bool {
        (codec != Codec::Av1 || self.av1)
            && queue_families(&self.instance, self.physical_device)
                .get(family_index as usize)
                .is_some_and(|family| family.encodes(codec))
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

    /// The queues that run encoders. Pass an index into this list to [`Encoder::new`].
    ///
    /// [`Encoder::new`]: crate::Encoder::new
    #[must_use]
    pub fn encode_queues(&self) -> &[Queue] {
        &self.encode_queues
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

    /// Property flags of memory type `index`.
    pub(crate) fn memory_type_flags(&self, index: u32) -> vk::MemoryPropertyFlags {
        self.memory_properties.memory_types[index as usize].property_flags
    }

    /// Scoped image memory barrier making prior writes on the compute queue visible to
    /// sampled reads in a compute shader, using only pipeline stages supported by the compute
    /// queue family.
    pub(crate) fn compute_input_read_barrier(
        &self,
        image: vk::Image,
        layout: vk::ImageLayout,
        array_layer: u32,
    ) -> vk::ImageMemoryBarrier2<'static> {
        let mut src_stage =
            vk::PipelineStageFlags2::COMPUTE_SHADER | vk::PipelineStageFlags2::ALL_TRANSFER;
        let mut src_access =
            vk::AccessFlags2::SHADER_STORAGE_WRITE | vk::AccessFlags2::TRANSFER_WRITE;
        if self.compute_queue_flags.contains(vk::QueueFlags::GRAPHICS) {
            src_stage |= vk::PipelineStageFlags2::ALL_GRAPHICS;
            src_access |= vk::AccessFlags2::COLOR_ATTACHMENT_WRITE;
        }
        vk::ImageMemoryBarrier2::default()
            .src_stage_mask(src_stage)
            .src_access_mask(src_access)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(layout)
            .new_layout(layout)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: array_layer,
                layer_count: 1,
            })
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

/// Encode queues `Device::new` asks for: one per eye.
const MAX_ENCODE_QUEUES: u32 = 2;

struct Candidate {
    physical_device: vk::PhysicalDevice,
    discrete: bool,
    name: String,
    compute_family: u32,
    encode_family: u32,
    encode_queue_count: u32,
}

/// A device made by `Device::new` and the queues it was created with.
struct Created {
    physical_device: vk::PhysicalDevice,
    compute_family: u32,
    encode_family: u32,
    /// Zero when the encode family is the compute family and the encoders share its queue.
    encode_queue_count: u32,
    av1: bool,
    quantization_map: bool,
}

fn create_device(instance: &ash::Instance) -> Result<(Created, ash::Device), Error> {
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

    let shared_family = chosen.compute_family == chosen.encode_family;
    let encode_queue_count = if shared_family {
        0
    } else {
        chosen.encode_queue_count.min(MAX_ENCODE_QUEUES)
    };
    let priorities = [1.0; MAX_ENCODE_QUEUES as usize];
    let mut queue_infos = vec![
        vk::DeviceQueueCreateInfo::default()
            .queue_family_index(chosen.compute_family)
            .queue_priorities(&priorities[..1]),
    ];
    if !shared_family {
        queue_infos.push(
            vk::DeviceQueueCreateInfo::default()
                .queue_family_index(chosen.encode_family)
                .queue_priorities(&priorities[..encode_queue_count as usize]),
        );
    }
    // SAFETY: the physical device was enumerated from `instance`, which has Vulkan 1.3.
    let av1 = unsafe { encodes_av1(instance, chosen.physical_device) };
    // SAFETY: as above.
    let quantization_map = unsafe { takes_quantization_maps(instance, chosen.physical_device) };
    let extensions: Vec<_> = REQUIRED_DEVICE_EXTENSIONS
        .iter()
        .chain(av1.then_some(&AV1_DEVICE_EXTENSION))
        .chain(quantization_map.then_some(&QUANTIZATION_MAP_DEVICE_EXTENSION))
        .map(|name| name.as_ptr())
        .collect();
    let mut vulkan12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
    let mut vulkan13 = vk::PhysicalDeviceVulkan13Features::default().synchronization2(true);
    let mut av1_features =
        vk::PhysicalDeviceVideoEncodeAV1FeaturesKHR::default().video_encode_av1(true);
    let mut device_info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queue_infos)
        .enabled_extension_names(&extensions)
        .push(&mut vulkan12)
        .push(&mut vulkan13);
    if av1 {
        device_info = device_info.push(&mut av1_features);
    }
    let mut map_features = vk::PhysicalDeviceVideoEncodeQuantizationMapFeaturesKHR::default()
        .video_encode_quantization_map(true);
    if quantization_map {
        device_info = device_info.push(&mut map_features);
    }
    // SAFETY: `device_info` and what it points to live until the call returns.
    let device = unsafe { instance.create_device(chosen.physical_device, &device_info, None) }
        .call("vkCreateDevice")?;
    Ok((
        Created {
            physical_device: chosen.physical_device,
            compute_family: chosen.compute_family,
            encode_family: chosen.encode_family,
            encode_queue_count,
            av1,
            quantization_map,
        },
        device,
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
        .map(|(index, family)| (index, family.queue_count));
    let (Some(compute_family), Some((encode_family, encode_queue_count))) =
        (compute_family, encode_family)
    else {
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
        encode_queue_count,
    }))
}

/// What a queue family can do, as far as the encoder cares.
pub(crate) struct QueueFamily {
    flags: vk::QueueFlags,
    queue_count: u32,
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
        self.encodes(Codec::H265)
    }

    fn encodes(&self, codec: Codec) -> bool {
        self.flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR)
            && self.video_codecs.contains(codec.operation())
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
            queue_count: properties.queue_count,
            video_codecs: video.video_codec_operations,
            timestamp_valid_bits: properties.timestamp_valid_bits,
            // RADV 26.3 writes the queue flag bit (64) instead of VK_TRUE.
            result_status: status.query_result_status_support != vk::FALSE,
        })
        .collect()
}

/// Checks the parts of a caller's device that can be queried.
fn check_raw(instance: &ash::Instance, raw: &RawDevice) -> Result<(), Error> {
    if raw.instance_api_version < vk::API_VERSION_1_3 {
        return Err(Error::Unsupported(format!(
            "the encoder needs an instance created with Vulkan 1.3; it was created with {}.{}",
            vk::api_version_major(raw.instance_api_version),
            vk::api_version_minor(raw.instance_api_version)
        )));
    }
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
    if raw.encode_queues.is_empty() {
        return Err(Error::Unsupported("no encode queue was given".into()));
    }
    for queue in &raw.encode_queues {
        if !family(queue.family_index).is_some_and(QueueFamily::can_encode_h265) {
            return Err(Error::Unsupported(format!(
                "queue family {} cannot encode H.265",
                queue.family_index
            )));
        }
    }
    Ok(())
}
