//! Compute pass that scales a crop of an eye image into host-visible memory as `BGRx` rows, for
//! the VR View.

use std::{fmt, io::Cursor, ptr::NonNull, slice, sync::Arc, time::Duration};

use ash::vk;
use tracing::warn;

use crate::convert;
use crate::device::Device;
use crate::error::{Error, VkResultExt as _};

/// SPIR-V for `shaders/view_bgrx.comp`, checked in so the crate builds without a shader
/// compiler. Regenerate from the repository root with
/// `glslangValidator --target-env vulkan1.3 -o crates/kestrel-encode/src/shaders/view_bgrx.spv crates/kestrel-encode/src/shaders/view_bgrx.comp`;
/// the `spirv_matches_source` test fails until it is.
const VIEW_SHADER: &[u8] = include_bytes!("shaders/view_bgrx.spv");

/// Workgroup dimensions, `local_size_x` and `local_size_y` in the shader.
const WORKGROUP_X: u32 = 16;
const WORKGROUP_Y: u32 = 8;

/// How long dropping a [`ViewScaler`] waits for a pass still on the GPU.
const DROP_TIMEOUT: Duration = Duration::from_secs(1);

/// Bytes per output pixel: B, G, R and an opaque X.
const BYTES_PER_PIXEL: u64 = 4;

/// An eye image the view pass samples.
#[derive(Debug, Clone, Copy)]
pub struct ViewSource {
    /// A 2D image, or a 2D array image of which one layer is read.
    pub image: vk::Image,
    /// `R8G8B8A8` or `B8G8R8A8`, UNORM or sRGB.
    pub format: vk::Format,
    /// Size of the image.
    pub extent: vk::Extent2D,
    /// The layer to read.
    pub array_layer: u32,
    /// `SHADER_READ_ONLY_OPTIMAL` or `GENERAL`.
    pub layout: vk::ImageLayout,
}

/// A rectangle of the source in fractions of its size, (0, 0) top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewCrop {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

impl ViewCrop {
    /// The whole source.
    const FULL: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    /// The largest rectangle with `output`'s aspect ratio inside `source`, centered on `center`
    /// (fractions of the source) as closely as the source's edges allow.
    #[must_use]
    pub fn around(source: vk::Extent2D, output: vk::Extent2D, center: [f32; 2]) -> Self {
        if [source.width, source.height, output.width, output.height].contains(&0) {
            return Self::FULL;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "image sizes are far below f32's integer precision"
        )]
        let [source_aspect, output_aspect] =
            [source, output].map(|extent| extent.width as f32 / extent.height as f32);
        let (width, height) = if output_aspect >= source_aspect {
            (1.0, source_aspect / output_aspect)
        } else {
            (output_aspect / source_aspect, 1.0)
        };
        let place = |center: f32, length: f32| {
            let center = if center.is_finite() { center } else { 0.5 };
            (center - length / 2.0).clamp(0.0, 1.0 - length)
        };
        Self {
            x: place(center[0], width),
            y: place(center[1], height),
            width,
            height,
        }
    }

    fn is_valid(self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|value| value.is_finite())
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// Host-visible memory the view pass writes `BGRx` rows into.
pub struct ViewBuffer {
    device: Arc<Device>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapping: NonNull<u8>,
    len: usize,
    coherent: bool,
}

impl fmt::Debug for ViewBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViewBuffer")
            .field("buffer", &self.buffer)
            .field("len", &self.len)
            .field("coherent", &self.coherent)
            .finish_non_exhaustive()
    }
}

// SAFETY: the mapping is plain host memory that lives as long as the buffer. The GPU writes it
// only between `ViewScaler::submit` and `ViewScaler::wait`, whose caller does not read it then.
unsafe impl Send for ViewBuffer {}
// SAFETY: as above; shared access only reads the mapping.
unsafe impl Sync for ViewBuffer {}

impl ViewBuffer {
    /// Allocates `len` bytes of host-visible memory on `device`, cached where the device has
    /// such memory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] for an empty buffer or one larger than the address space,
    /// [`Error::Unsupported`] if the device has no host-visible memory for a storage buffer, and
    /// [`Error::Vulkan`] if allocating or mapping fails.
    pub fn new(device: &Arc<Device>, len: u64) -> Result<Self, Error> {
        let byte_len = usize::try_from(len)
            .ok()
            .filter(|&len| len > 0)
            .ok_or_else(|| {
                Error::InvalidInput(format!("a view buffer of {len} bytes cannot be mapped"))
            })?;
        let mut buffer = Self {
            device: Arc::clone(device),
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            mapping: NonNull::dangling(),
            len: byte_len,
            coherent: false,
        };
        buffer.create(len)?;
        Ok(buffer)
    }

    fn create(&mut self, len: u64) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let vk_device = device.device();
        let info = vk::BufferCreateInfo::default()
            .size(len)
            .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: `info` is valid.
        self.buffer = unsafe { vk_device.create_buffer(&info, None) }.call("vkCreateBuffer")?;
        // SAFETY: the buffer is valid.
        let requirements = unsafe { vk_device.get_buffer_memory_requirements(self.buffer) };
        let visible = vk::MemoryPropertyFlags::HOST_VISIBLE;
        let cached = visible | vk::MemoryPropertyFlags::HOST_CACHED;
        let coherent = vk::MemoryPropertyFlags::HOST_COHERENT;
        let memory_type = device
            .memory_type(requirements.memory_type_bits, cached, coherent)
            .or_else(|| device.memory_type(requirements.memory_type_bits, visible, coherent))
            .ok_or_else(|| {
                Error::Unsupported(
                    "the device has no host-visible memory for the view's buffer".into(),
                )
            })?;
        // SAFETY: the physical device belongs to the instance.
        let properties = unsafe {
            device
                .instance()
                .get_physical_device_memory_properties(device.physical_device())
        };
        self.coherent = properties.memory_types[memory_type as usize]
            .property_flags
            .contains(coherent);
        let allocate_info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        // SAFETY: `allocate_info` names a memory type of this device.
        self.memory =
            unsafe { vk_device.allocate_memory(&allocate_info, None) }.call("vkAllocateMemory")?;
        // SAFETY: the memory fits the buffer and is host visible.
        unsafe {
            vk_device
                .bind_buffer_memory(self.buffer, self.memory, 0)
                .call("vkBindBufferMemory")?;
            let mapping = vk_device
                .map_memory(self.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .call("vkMapMemory")?;
            self.mapping = NonNull::new(mapping.cast::<u8>()).ok_or(Error::Vulkan {
                call: "vkMapMemory",
                result: vk::Result::ERROR_MEMORY_MAP_FAILED,
            })?;
        }
        Ok(())
    }

    /// The buffer's size in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the buffer holds no bytes, which [`ViewBuffer::new`] does not allow.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl AsRef<[u8]> for ViewBuffer {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: the mapping covers `len` bytes for as long as the buffer lives, and the caller
        // of `ViewScaler::submit` does not read them while a pass writes them.
        unsafe { slice::from_raw_parts(self.mapping.as_ptr(), self.len) }
    }
}

impl Drop for ViewBuffer {
    fn drop(&mut self) {
        let vk_device = self.device.device();
        // SAFETY: no pass writes the buffer any more, by the contract of `ViewScaler::submit`.
        // Freeing the memory unmaps it. Null handles are ignored.
        unsafe {
            vk_device.destroy_buffer(self.buffer, None);
            vk_device.free_memory(self.memory, None);
        }
    }
}

/// Scales a crop of an eye image into a [`ViewBuffer`] on the device's compute queue.
///
/// One pass is in flight at a time: [`ViewScaler::submit`] records and submits it, and
/// [`ViewScaler::wait`] waits for it.
#[derive(Debug)]
pub struct ViewScaler {
    device: Arc<Device>,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    /// View of the source of the pass in flight, destroyed once it completes.
    source_view: vk::ImageView,
    /// The target of the pass in flight, or null when none is.
    pending_target: vk::Buffer,
}

impl ViewScaler {
    /// Creates the pipeline and the command buffer on `device`'s compute queue.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Vulkan`] if creating an object fails.
    pub fn new(device: &Arc<Device>) -> Result<Self, Error> {
        let mut scaler = Self {
            device: Arc::clone(device),
            sampler: vk::Sampler::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            command_pool: vk::CommandPool::null(),
            command_buffer: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            source_view: vk::ImageView::null(),
            pending_target: vk::Buffer::null(),
        };
        // Dropping the scaler on an error destroys what was created.
        scaler.create()?;
        Ok(scaler)
    }

    fn create(&mut self) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let vk_device = device.device();
        let sampler_info = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE);
        // SAFETY: `sampler_info` is valid.
        self.sampler =
            unsafe { vk_device.create_sampler(&sampler_info, None) }.call("vkCreateSampler")?;

        let bindings = [
            binding(0, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
            binding(1, vk::DescriptorType::STORAGE_BUFFER),
        ];
        let layout_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: `layout_info` and the bindings it points to are valid.
        self.set_layout = unsafe { vk_device.create_descriptor_set_layout(&layout_info, None) }
            .call("vkCreateDescriptorSetLayout")?;

        let pool_sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 1,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: 1,
            },
        ];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(1)
            .pool_sizes(&pool_sizes);
        // SAFETY: `pool_info` is valid.
        self.descriptor_pool = unsafe { vk_device.create_descriptor_pool(&pool_info, None) }
            .call("vkCreateDescriptorPool")?;
        let set_layouts = [self.set_layout];
        let allocate_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.descriptor_pool)
            .set_layouts(&set_layouts);
        // SAFETY: the pool has room for this one set.
        self.set = unsafe { vk_device.allocate_descriptor_sets(&allocate_info) }
            .call("vkAllocateDescriptorSets")?[0];

        let push_constant_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            offset: 0,
            size: PushConstants::SIZE,
        }];
        let pipeline_layout_info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(&push_constant_ranges);
        // SAFETY: `pipeline_layout_info` and what it points to are valid.
        self.pipeline_layout =
            unsafe { vk_device.create_pipeline_layout(&pipeline_layout_info, None) }
                .call("vkCreatePipelineLayout")?;

        let code = ash::util::read_spv(&mut Cursor::new(VIEW_SHADER))
            .expect("the checked-in SPIR-V is a whole number of words");
        let module_info = vk::ShaderModuleCreateInfo::default().code(&code);
        // SAFETY: `code` is SPIR-V compiled for Vulkan 1.3.
        let module = unsafe { vk_device.create_shader_module(&module_info, None) }
            .call("vkCreateShaderModule")?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        let pipeline_info = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(self.pipeline_layout);
        // SAFETY: `pipeline_info` and the module are valid.
        let pipelines = unsafe {
            vk_device.create_compute_pipelines(
                vk::PipelineCache::null(),
                slice::from_ref(&pipeline_info),
                None,
            )
        };
        // SAFETY: the module is only needed while the pipeline is created.
        unsafe { vk_device.destroy_shader_module(module, None) };
        self.pipeline = pipelines
            .map_err(|(_, result)| result)
            .call("vkCreateComputePipelines")?[0];

        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(device.compute_queue().family_index);
        // SAFETY: `pool_info` is valid.
        self.command_pool = unsafe { vk_device.create_command_pool(&pool_info, None) }
            .call("vkCreateCommandPool")?;
        let command_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool is valid.
        self.command_buffer = unsafe { vk_device.allocate_command_buffers(&command_info) }
            .call("vkAllocateCommandBuffers")?[0];
        // SAFETY: the create info is valid.
        self.fence = unsafe { vk_device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .call("vkCreateFence")?;
        Ok(())
    }

    /// Records and submits the scale of `crop` of `source` to `output` pixels, written to
    /// `target` as `BGRx` rows `output.width * 4` bytes apart.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] for a source format or layout the pass cannot read, an
    /// empty output, a crop that is empty or not finite, a target smaller than the output, or a
    /// previous pass that is still running, and [`Error::Vulkan`] if recording or submitting
    /// fails.
    ///
    /// # Safety
    ///
    /// Vulkan cannot check the handles in `source`, so the caller must guarantee that:
    ///
    /// - `source.image` is a live 2D image of `source.format` and `source.extent`, created with
    ///   `SAMPLED` usage, with a layer `source.array_layer`, and in layout `source.layout`;
    /// - the compute queue's family owns the image, and every write to it was submitted to the
    ///   compute queue before this call or has completed;
    /// - the image is not written or destroyed until [`ViewScaler::wait`] returns;
    /// - `target` is not read until `wait` returns, and not dropped until `wait` returns or the
    ///   scaler is dropped.
    pub unsafe fn submit(
        &mut self,
        source: &ViewSource,
        crop: ViewCrop,
        output: vk::Extent2D,
        target: &ViewBuffer,
    ) -> Result<(), Error> {
        self.check_idle()?;
        let srgb = convert::is_srgb(source.format).ok_or_else(|| {
            Error::InvalidInput(format!(
                "view source format {:?} is not an 8-bit RGBA or BGRA format",
                source.format
            ))
        })?;
        if !matches!(
            source.layout,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL | vk::ImageLayout::GENERAL
        ) {
            return Err(Error::InvalidInput(format!(
                "view source layout {:?} is not SHADER_READ_ONLY_OPTIMAL or GENERAL",
                source.layout
            )));
        }
        if output.width == 0 || output.height == 0 {
            return Err(Error::InvalidInput(format!(
                "the view output {}x{} is empty",
                output.width, output.height
            )));
        }
        if !crop.is_valid() {
            return Err(Error::InvalidInput(format!(
                "the view crop {crop:?} is empty or not finite"
            )));
        }
        let needed = u64::from(output.width) * u64::from(output.height) * BYTES_PER_PIXEL;
        if (target.len() as u64) < needed {
            return Err(Error::InvalidInput(format!(
                "the view buffer holds {} bytes but a {}x{} output needs {needed}",
                target.len(),
                output.width,
                output.height
            )));
        }

        let device = Arc::clone(&self.device);
        let vk_device = device.device();
        let view_info = vk::ImageViewCreateInfo::default()
            .image(source.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(source.format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: source.array_layer,
                layer_count: 1,
            });
        // SAFETY: the caller guarantees `source.image` is a valid image of `source.format` with
        // layer `source.array_layer`.
        self.source_view =
            unsafe { vk_device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;

        let result = self
            .record(source, srgb, crop, output, target)
            .and_then(|()| {
                let commands =
                    [vk::CommandBufferSubmitInfo::default().command_buffer(self.command_buffer)];
                let submit = vk::SubmitInfo2::default().command_buffer_infos(&commands);
                device
                    .compute_queue()
                    .submit(vk_device, &submit, self.fence)
            });
        match result {
            Ok(()) => {
                self.pending_target = target.buffer;
                Ok(())
            }
            Err(error) => {
                self.destroy_source_view();
                Err(error)
            }
        }
    }

    fn record(
        &self,
        source: &ViewSource,
        srgb: bool,
        crop: ViewCrop,
        output: vk::Extent2D,
        target: &ViewBuffer,
    ) -> Result<(), Error> {
        let vk_device = self.device.device();
        let cmd = self.command_buffer;
        let source_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(self.source_view)
            .image_layout(source.layout)];
        let target_info = [vk::DescriptorBufferInfo::default()
            .buffer(target.buffer)
            .offset(0)
            .range(vk::WHOLE_SIZE)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&source_info),
            vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&target_info),
        ];
        #[expect(
            clippy::cast_precision_loss,
            reason = "image sizes are far below f32's integer precision"
        )]
        let push_constants = PushConstants {
            crop_origin: [crop.x, crop.y],
            crop_size: [crop.width, crop.height],
            source_size: [source.extent.width as f32, source.extent.height as f32],
            output_size: [output.width.cast_signed(), output.height.cast_signed()],
            srgb_source: u32::from(srgb),
        };
        // SAFETY: the previous pass has completed, so the set and the command buffer are idle,
        // and the views and buffer they name are live.
        unsafe {
            vk_device.update_descriptor_sets(&writes, &[]);
            vk_device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .call("vkBeginCommandBuffer")?;
            // Covers writes to the source submitted earlier to this queue, such as Monado's
            // layer squasher. The target's previous contents were read on the host before this
            // submission, which orders them.
            let before = vk::MemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .src_access_mask(vk::AccessFlags2::MEMORY_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ);
            vk_device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().memory_barriers(slice::from_ref(&before)),
            );
            vk_device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            vk_device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[self.set],
                &[],
            );
            vk_device.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &push_constants.to_bytes(),
            );
            vk_device.cmd_dispatch(
                cmd,
                output.width.div_ceil(WORKGROUP_X),
                output.height.div_ceil(WORKGROUP_Y),
                1,
            );
            let after = vk::MemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::HOST)
                .dst_access_mask(vk::AccessFlags2::HOST_READ);
            vk_device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().memory_barriers(slice::from_ref(&after)),
            );
            vk_device.end_command_buffer(cmd).call("vkEndCommandBuffer")
        }
    }

    /// Waits for the submitted pass and makes `target`'s bytes visible to the CPU. Returns at
    /// once when no pass is in flight.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Timeout`] after `timeout`, when the GPU may still use the source and
    /// target, [`Error::InvalidInput`] if `target` is not the pass's target, and
    /// [`Error::Vulkan`] if waiting fails.
    pub fn wait(&mut self, target: &ViewBuffer, timeout: Duration) -> Result<(), Error> {
        if self.pending_target == vk::Buffer::null() {
            return Ok(());
        }
        if target.buffer != self.pending_target {
            return Err(Error::InvalidInput(
                "the view buffer waited for is not the one the pass writes".into(),
            ));
        }
        self.wait_fence(timeout)?;
        if !target.coherent {
            let range = vk::MappedMemoryRange::default()
                .memory(target.memory)
                .offset(0)
                .size(vk::WHOLE_SIZE);
            // SAFETY: the memory is mapped from offset 0, and the pass that wrote it completed.
            unsafe {
                self.device
                    .device()
                    .invalidate_mapped_memory_ranges(slice::from_ref(&range))
            }
            .call("vkInvalidateMappedMemoryRanges")?;
        }
        Ok(())
    }

    /// Fails unless no pass is in flight, cleaning up after one that has completed since.
    fn check_idle(&mut self) -> Result<(), Error> {
        if self.pending_target == vk::Buffer::null() {
            return Ok(());
        }
        // SAFETY: the fence belongs to this device.
        let done = unsafe { self.device.device().get_fence_status(self.fence) }
            .call("vkGetFenceStatus")?;
        if !done {
            return Err(Error::InvalidInput(
                "the previous view pass is still running; wait for it before submitting another"
                    .into(),
            ));
        }
        self.finish_pass()
    }

    fn wait_fence(&mut self, timeout: Duration) -> Result<(), Error> {
        let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        // SAFETY: the fence belongs to this device.
        match unsafe {
            self.device
                .device()
                .wait_for_fences(&[self.fence], true, timeout_ns)
        } {
            Ok(()) => self.finish_pass(),
            Err(vk::Result::TIMEOUT) => Err(Error::Timeout(timeout)),
            Err(result) => Err(Error::Vulkan {
                call: "vkWaitForFences",
                result,
            }),
        }
    }

    /// Releases what the completed pass used.
    fn finish_pass(&mut self) -> Result<(), Error> {
        self.pending_target = vk::Buffer::null();
        self.destroy_source_view();
        // SAFETY: the fence is signaled and no submission waits on it.
        unsafe { self.device.device().reset_fences(&[self.fence]) }.call("vkResetFences")
    }

    fn destroy_source_view(&mut self) {
        // SAFETY: no pending pass uses the view; a null view is ignored.
        unsafe {
            self.device
                .device()
                .destroy_image_view(self.source_view, None);
        }
        self.source_view = vk::ImageView::null();
    }
}

impl Drop for ViewScaler {
    fn drop(&mut self) {
        if self.pending_target != vk::Buffer::null() && self.wait_fence(DROP_TIMEOUT).is_err() {
            warn!("GPU still busy with a view pass that is being dropped, leaking its objects");
            return;
        }
        let vk_device = self.device.device();
        // SAFETY: no pass is in flight. Null handles are ignored, and destroying the pools frees
        // the command buffer and descriptor set.
        unsafe {
            vk_device.destroy_image_view(self.source_view, None);
            vk_device.destroy_fence(self.fence, None);
            vk_device.destroy_command_pool(self.command_pool, None);
            vk_device.destroy_pipeline(self.pipeline, None);
            vk_device.destroy_pipeline_layout(self.pipeline_layout, None);
            vk_device.destroy_descriptor_pool(self.descriptor_pool, None);
            vk_device.destroy_descriptor_set_layout(self.set_layout, None);
            vk_device.destroy_sampler(self.sampler, None);
        }
    }
}

fn binding(index: u32, ty: vk::DescriptorType) -> vk::DescriptorSetLayoutBinding<'static> {
    vk::DescriptorSetLayoutBinding::default()
        .binding(index)
        .descriptor_type(ty)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::COMPUTE)
}

/// The shader's push constant block, std430 layout.
struct PushConstants {
    crop_origin: [f32; 2],
    crop_size: [f32; 2],
    source_size: [f32; 2],
    output_size: [i32; 2],
    srgb_source: u32,
}

impl PushConstants {
    const SIZE: u32 = 36;

    fn to_bytes(&self) -> [u8; Self::SIZE as usize] {
        let words = [
            self.crop_origin[0].to_ne_bytes(),
            self.crop_origin[1].to_ne_bytes(),
            self.crop_size[0].to_ne_bytes(),
            self.crop_size[1].to_ne_bytes(),
            self.source_size[0].to_ne_bytes(),
            self.source_size[1].to_ne_bytes(),
            self.output_size[0].to_ne_bytes(),
            self.output_size[1].to_ne_bytes(),
            self.srgb_source.to_ne_bytes(),
        ];
        let mut bytes = [0; Self::SIZE as usize];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *chunk = word;
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use ash::vk;

    use super::{VIEW_SHADER, ViewCrop};
    use crate::convert::tests::check_spirv;

    fn extent(width: u32, height: u32) -> vk::Extent2D {
        vk::Extent2D { width, height }
    }

    fn assert_close(actual: ViewCrop, expected: ViewCrop) {
        let pairs = [
            (actual.x, expected.x),
            (actual.y, expected.y),
            (actual.width, expected.width),
            (actual.height, expected.height),
        ];
        assert!(
            pairs.iter().all(|(a, e)| (a - e).abs() < 1e-6),
            "{actual:?} is not {expected:?}"
        );
    }

    #[test]
    fn spirv_matches_source() {
        check_spirv("view_bgrx", "view_bgrx.comp", &[], VIEW_SHADER);
    }

    #[test]
    fn a_wide_output_takes_a_centered_band_of_a_square_eye() {
        assert_close(
            ViewCrop::around(extent(2160, 2160), extent(1920, 1080), [0.5, 0.5]),
            ViewCrop {
                x: 0.0,
                y: 0.21875,
                width: 1.0,
                height: 0.5625,
            },
        );
    }

    #[test]
    fn the_crop_stops_at_the_source_edges() {
        let square = extent(2160, 2160);
        let wide = extent(1920, 1080);
        assert_close(
            ViewCrop::around(square, wide, [0.2, 0.05]),
            ViewCrop {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 0.5625,
            },
        );
        assert_close(
            ViewCrop::around(square, wide, [0.5, 0.99]),
            ViewCrop {
                x: 0.0,
                y: 0.4375,
                width: 1.0,
                height: 0.5625,
            },
        );
        assert_close(
            ViewCrop::around(square, wide, [0.5, 0.6]),
            ViewCrop {
                x: 0.0,
                y: 0.31875,
                width: 1.0,
                height: 0.5625,
            },
        );
    }

    #[test]
    fn a_tall_output_takes_a_column_of_a_wide_source() {
        let width = (1080.0 / 1920.0) * (1080.0 / 1920.0);
        assert_close(
            ViewCrop::around(extent(1920, 1080), extent(1080, 1920), [0.9, 0.5]),
            ViewCrop {
                x: 1.0 - width,
                y: 0.0,
                width,
                height: 1.0,
            },
        );
        assert_close(
            ViewCrop::around(extent(1920, 1080), extent(1080, 1920), [0.4, 0.5]),
            ViewCrop {
                x: 0.4 - width / 2.0,
                y: 0.0,
                width,
                height: 1.0,
            },
        );
    }

    #[test]
    fn an_output_wider_than_a_tall_eye_takes_its_full_width() {
        let height = (1832.0 / 1920.0) / (16.0 / 9.0);
        assert_close(
            ViewCrop::around(extent(1832, 1920), extent(1600, 900), [0.5, 0.5]),
            ViewCrop {
                x: 0.0,
                y: 0.5 - height / 2.0,
                width: 1.0,
                height,
            },
        );
    }

    #[test]
    fn a_matching_aspect_takes_the_whole_source() {
        assert_close(
            ViewCrop::around(extent(3840, 2160), extent(1920, 1080), [0.1, 0.9]),
            ViewCrop::FULL,
        );
    }

    #[test]
    fn an_empty_size_or_center_falls_back_to_something_usable() {
        assert_close(
            ViewCrop::around(extent(0, 2160), extent(1920, 1080), [0.5, 0.5]),
            ViewCrop::FULL,
        );
        assert_close(
            ViewCrop::around(
                extent(2160, 2160),
                extent(1920, 1080),
                [f32::NAN, f32::INFINITY],
            ),
            ViewCrop {
                x: 0.0,
                y: 0.21875,
                width: 1.0,
                height: 0.5625,
            },
        );
    }
}
