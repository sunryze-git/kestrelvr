//! Draws decoded eye pictures into colour images such as swapchain images.
//!
//! Each eye's picture lives in a `G8_B8R8_2PLANE_420_UNORM` image that the
//! fragment shader samples through a `VkSamplerYcbcrConversion`. Frames in
//! system memory, from the `ffmpeg` decoder, are copied into an image of the
//! renderer's through a staging buffer. Frames in dmabufs, from the `v4l2`
//! decoder, are sampled where the decoder wrote them ([`Imports`]). A frame is
//! drawn with one submission that the CPU waits for, so every buffer and
//! image can be reused, and every dmabuf handed back to its decoder, right
//! after.

use std::io::Cursor;
use std::ptr::NonNull;
use std::time::Duration;

use ash::vk::{self, TaggedStructure as _};
use kestrel_decode::{DRM_FORMAT_MOD_LINEAR, DecodedFrame, FrameStorage, Nv12Planes};

use super::gpu::Gpu;
use super::import::{self, Imports};
use super::sink::EyeImage;
use super::{Call as _, Error};

/// SPIR-V for `shaders/eye.vert` and `shaders/eye.frag`, checked in so the
/// crate builds without a shader compiler. Regenerate them from the
/// repository root with
/// `glslangValidator --target-env vulkan1.3 -o crates/kestrel-client/src/xr/shaders/eye.vert.spv crates/kestrel-client/src/xr/shaders/eye.vert`,
/// and the same for `eye.frag`; the `spirv_matches_source` test fails until
/// they are.
const VERTEX_SHADER: &[u8] = include_bytes!("shaders/eye.vert.spv");
const FRAGMENT_SHADER: &[u8] = include_bytes!("shaders/eye.frag.spv");

pub(crate) const PICTURE_FORMAT: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;

/// How long a frame's GPU work may take before the renderer gives up.
const GPU_TIMEOUT: Duration = Duration::from_secs(1);

/// The chroma plane starts at this alignment in the staging buffer, which
/// covers the texel size of every plane format.
const PLANE_ALIGNMENT: usize = 16;

/// A colour image one eye is drawn into. It must be in
/// `COLOR_ATTACHMENT_OPTIMAL` layout when a frame is drawn and is left in it,
/// as OpenXR requires of swapchain images.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target {
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub extent: vk::Extent2D,
}

/// A decoded frame to draw, and whether it arrived since the last draw.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Picture<'a> {
    pub frame: &'a DecodedFrame,
    pub is_new: bool,
}

pub(crate) struct Renderer {
    device: ash::Device,
    queue: vk::Queue,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    target_format: vk::Format,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    conversion: vk::SamplerYcbcrConversion,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    sets: [vk::DescriptorSet; 2],
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    textures: [Option<Texture>; 2],
    /// Whether an eye's descriptor set points at its texture's view.
    texture_bound: [bool; 2],
    /// `None` where the GPU cannot import dmabufs.
    imports: Option<Imports>,
}

/// Where an eye's picture is sampled from in a draw.
#[derive(Debug, Clone, Copy)]
enum Source {
    /// The eye's texture, after copying the staged picture into it if
    /// `copy` is set.
    Texture { copy: bool },
    /// An imported dmabuf, by its index in [`Imports`].
    Dmabuf(usize),
}

/// One eye's picture on the GPU and the staging buffer it is copied through.
struct Texture {
    frame_id: u64,
    extent: vk::Extent2D,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    view: vk::ImageView,
    staging: vk::Buffer,
    staging_memory: vk::DeviceMemory,
    mapped: NonNull<u8>,
    staging_len: usize,
    /// Where the staged chroma plane starts.
    chroma_offset: u64,
    /// Row lengths of the staged luma and chroma planes, in texels.
    row_lengths: [u32; 2],
}

impl Renderer {
    /// Creates the pipeline for drawing into images of `target_format`.
    pub fn new(gpu: &Gpu, target_format: vk::Format) -> Result<Self, Error> {
        // SAFETY: `physical_device` belongs to `instance`.
        let memory_properties = unsafe {
            gpu.instance
                .get_physical_device_memory_properties(gpu.physical_device)
        };
        let mut renderer = Self {
            device: gpu.device.clone(),
            queue: gpu.queue,
            memory_properties,
            target_format,
            command_pool: vk::CommandPool::null(),
            command_buffer: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            conversion: vk::SamplerYcbcrConversion::null(),
            sampler: vk::Sampler::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            sets: [vk::DescriptorSet::null(); 2],
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            textures: [None, None],
            texture_bound: [false; 2],
            imports: None,
        };
        // On failure, dropping `renderer` destroys what was created.
        renderer.create(gpu)?;
        Ok(renderer)
    }

    fn create(&mut self, gpu: &Gpu) -> Result<(), Error> {
        let device = &self.device;
        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(gpu.queue_family);
        // SAFETY: `pool_info` is valid.
        self.command_pool =
            unsafe { device.create_command_pool(&pool_info, None) }.call("vkCreateCommandPool")?;
        let allocate_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool is valid.
        self.command_buffer = unsafe { device.allocate_command_buffers(&allocate_info) }
            .call("vkAllocateCommandBuffers")?[0];
        // SAFETY: the create info is valid.
        self.fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .call("vkCreateFence")?;

        let sampling = picture_sampling(gpu)?;
        let (chroma_offset, filter) = (sampling.chroma_offset, sampling.filter);
        let conversion_info = vk::SamplerYcbcrConversionCreateInfo::default()
            .format(PICTURE_FORMAT)
            .ycbcr_model(vk::SamplerYcbcrModelConversion::YCBCR_709)
            .ycbcr_range(vk::SamplerYcbcrRange::ITU_FULL)
            .x_chroma_offset(chroma_offset)
            .y_chroma_offset(chroma_offset)
            .chroma_filter(filter);
        // SAFETY: `conversion_info` is valid and the device enables samplerYcbcrConversion.
        self.conversion = unsafe { device.create_sampler_ycbcr_conversion(&conversion_info, None) }
            .call("vkCreateSamplerYcbcrConversion")?;
        if gpu.imports_dmabufs {
            self.imports = Some(Imports::new(gpu, self.conversion, sampling.features));
        }
        let mut conversion = vk::SamplerYcbcrConversionInfo::default().conversion(self.conversion);
        let sampler_info = vk::SamplerCreateInfo::default()
            .mag_filter(filter)
            .min_filter(filter)
            .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .push(&mut conversion);
        // SAFETY: `sampler_info` and its chain are valid.
        self.sampler =
            unsafe { device.create_sampler(&sampler_info, None) }.call("vkCreateSampler")?;

        // A sampler with a Y'CbCr conversion must be immutable in the layout.
        let immutable_samplers = [self.sampler];
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            .immutable_samplers(&immutable_samplers)];
        let layout_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: `layout_info` and what it points to are valid.
        self.set_layout = unsafe { device.create_descriptor_set_layout(&layout_info, None) }
            .call("vkCreateDescriptorSetLayout")?;

        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 2 * combined_image_sampler_descriptor_count(gpu)?,
        }];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(2)
            .pool_sizes(&pool_sizes);
        // SAFETY: `pool_info` is valid.
        self.descriptor_pool = unsafe { device.create_descriptor_pool(&pool_info, None) }
            .call("vkCreateDescriptorPool")?;
        let set_layouts = [self.set_layout; 2];
        let allocate_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.descriptor_pool)
            .set_layouts(&set_layouts);
        // SAFETY: the pool has room for both sets.
        let sets = unsafe { device.allocate_descriptor_sets(&allocate_info) }
            .call("vkAllocateDescriptorSets")?;
        self.sets = [sets[0], sets[1]];

        let set_layouts = [self.set_layout];
        let layout_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
        // SAFETY: `layout_info` and what it points to are valid.
        self.pipeline_layout = unsafe { device.create_pipeline_layout(&layout_info, None) }
            .call("vkCreatePipelineLayout")?;
        self.pipeline = self.create_pipeline()?;
        Ok(())
    }

    fn create_pipeline(&self) -> Result<vk::Pipeline, Error> {
        let device = &self.device;
        let vertex = shader_module(device, VERTEX_SHADER)?;
        let fragment = match shader_module(device, FRAGMENT_SHADER) {
            Ok(module) => module,
            Err(error) => {
                // SAFETY: no pipeline uses the module.
                unsafe { device.destroy_shader_module(vertex, None) };
                return Err(error);
            }
        };
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vertex)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fragment)
                .name(c"main"),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let attachments = [vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let formats = [self.target_format];
        let mut rendering =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport)
            .rasterization_state(&rasterization)
            .multisample_state(&multisample)
            .color_blend_state(&blend)
            .dynamic_state(&dynamic)
            .layout(self.pipeline_layout)
            .push(&mut rendering);
        // SAFETY: `info` and everything it points to are valid.
        let pipelines = unsafe {
            device.create_graphics_pipelines(
                vk::PipelineCache::null(),
                std::slice::from_ref(&info),
                None,
            )
        };
        // SAFETY: the modules are only needed while the pipeline is created.
        unsafe {
            device.destroy_shader_module(vertex, None);
            device.destroy_shader_module(fragment, None);
        }
        Ok(pipelines
            .map_err(|(_, result)| result)
            .call("vkCreateGraphicsPipelines")?[0])
    }

    /// Draws each eye's picture into its target, or clears the target to
    /// black where an eye has none, and waits for the GPU to finish. With
    /// `read_back`, also returns what the targets hold afterwards.
    pub fn draw(
        &mut self,
        pictures: [Option<Picture<'_>>; 2],
        targets: [Target; 2],
        read_back: bool,
    ) -> Result<Option<[EyeImage; 2]>, Error> {
        // Everything that can fail on the host happens before recording, so a
        // failure never leaves the command buffer recording.
        let mut sources = [None; 2];
        for (eye, picture) in pictures.iter().enumerate() {
            if let Some(picture) = picture {
                sources[eye] = Some(self.prepare(eye, *picture)?);
            }
        }
        let read_backs = if read_back {
            Some(self.read_back_buffers(targets)?)
        } else {
            None
        };

        let drawn = self
            .record(sources, targets, read_backs.as_ref())
            .and_then(|()| self.submit_and_wait());
        if drawn.is_ok()
            && let Some(imports) = &mut self.imports
        {
            imports.finish_draw(sources.into_iter().filter_map(|source| match source {
                Some(Source::Dmabuf(index)) => Some(index),
                _ => None,
            }));
        }
        let images = read_backs.map(|buffers| {
            let images = drawn.as_ref().ok().map(|()| {
                buffers
                    .each_ref()
                    .map(|buffer| buffer.image(self.target_format))
            });
            for buffer in buffers {
                buffer.destroy(&self.device);
            }
            images
        });
        drawn?;
        Ok(images.flatten())
    }

    fn record(
        &self,
        sources: [Option<Source>; 2],
        targets: [Target; 2],
        read_backs: Option<&[ReadBack; 2]>,
    ) -> Result<(), Error> {
        let device = &self.device;
        let command_buffer = self.command_buffer;
        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: the previous submission finished, so the buffer is not in use.
        unsafe { device.begin_command_buffer(command_buffer, &begin_info) }
            .call("vkBeginCommandBuffer")?;
        for (eye, source) in sources.iter().enumerate() {
            match (source, &self.textures[eye], &self.imports) {
                (Some(Source::Texture { copy: true }), Some(texture), _) => {
                    // SAFETY: the command buffer is recording and the GPU is idle.
                    unsafe { texture.record_copy(device, command_buffer) };
                }
                (Some(Source::Dmabuf(index)), _, Some(imports)) => {
                    // SAFETY: the command buffer is recording on the renderer's queue.
                    unsafe { imports.record_acquire(command_buffer, *index) };
                }
                _ => {}
            }
        }
        for (eye, target) in targets.iter().enumerate() {
            self.record_draw(eye, *target, sources[eye].is_some());
        }
        for source in sources {
            if let (Some(Source::Dmabuf(index)), Some(imports)) = (source, &self.imports) {
                // SAFETY: the command buffer is recording, after the acquire and the draws.
                unsafe { imports.record_release(command_buffer, index) };
            }
        }
        for (buffer, target) in read_backs.into_iter().flatten().zip(targets) {
            // SAFETY: the command buffer is recording, after the draws.
            unsafe { buffer.record_copy(device, command_buffer, target) };
        }
        // SAFETY: the command buffer is recording.
        unsafe { device.end_command_buffer(command_buffer) }.call("vkEndCommandBuffer")
    }

    fn submit_and_wait(&self) -> Result<(), Error> {
        let device = &self.device;
        let command_buffers =
            [vk::CommandBufferSubmitInfo::default().command_buffer(self.command_buffer)];
        let submit = vk::SubmitInfo2::default().command_buffer_infos(&command_buffers);
        // SAFETY: the fence is unsignalled after the reset and the command buffer is executable.
        // The queue is only used from the thread that drives the OpenXR session.
        unsafe {
            device.reset_fences(&[self.fence]).call("vkResetFences")?;
            device
                .queue_submit2(self.queue, &[submit], self.fence)
                .call("vkQueueSubmit2")?;
        }
        let timeout = u64::try_from(GPU_TIMEOUT.as_nanos()).unwrap_or(u64::MAX);
        // SAFETY: the fence was submitted above.
        match unsafe { device.wait_for_fences(&[self.fence], true, timeout) } {
            Err(vk::Result::TIMEOUT) => Err(Error::Unsupported(format!(
                "drawing a frame took longer than {GPU_TIMEOUT:?}; the GPU may be hung"
            ))),
            other => other.call("vkWaitForFences"),
        }
    }

    /// Makes `picture` ready to sample for `eye` and points the eye's
    /// descriptor set at it.
    fn prepare(&mut self, eye: usize, picture: Picture<'_>) -> Result<Source, Error> {
        let frame = picture.frame;
        match &frame.storage {
            FrameStorage::Cpu(planes) => {
                let copy = self.stage(eye, picture, planes)?;
                if !self.texture_bound[eye] {
                    let view = self.textures[eye]
                        .as_ref()
                        .expect("staging creates the texture")
                        .view;
                    self.write_descriptor(eye, view);
                    self.texture_bound[eye] = true;
                }
                Ok(Source::Texture { copy })
            }
            FrameStorage::Dmabuf(dmabuf) => {
                let imports = self.imports.as_mut().ok_or_else(|| {
                    Error::Unsupported(
                        "the headset GPU cannot sample decoded dmabufs; it lacks one of \
                         VK_KHR_external_memory_fd, VK_EXT_external_memory_dma_buf, \
                         VK_EXT_image_drm_format_modifier and VK_EXT_queue_family_foreign"
                            .to_owned(),
                    )
                })?;
                let index = imports.import(frame, dmabuf)?;
                let view = imports.view(index);
                self.write_descriptor(eye, view);
                self.texture_bound[eye] = false;
                Ok(Source::Dmabuf(index))
            }
            _ => Err(Error::Unsupported(
                "the OpenXR renderer shows frames in system memory or dmabufs".to_owned(),
            )),
        }
    }

    fn write_descriptor(&self, eye: usize, view: vk::ImageView) {
        let image_info = [vk::DescriptorImageInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(self.sets[eye])
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&image_info);
        // SAFETY: no submitted command buffer uses the set; each draw waits for the GPU.
        unsafe { self.device.update_descriptor_sets(&[write], &[]) };
    }

    /// Copies `planes` into the eye's staging buffer if they differ from the
    /// picture in the eye's texture, creating the texture at the picture's
    /// size. Returns whether the copy into the texture must be recorded.
    fn stage(
        &mut self,
        eye: usize,
        picture: Picture<'_>,
        planes: &Nv12Planes,
    ) -> Result<bool, Error> {
        let frame = picture.frame;
        let extent = vk::Extent2D {
            width: frame.width,
            height: frame.height,
        };
        let current = self.textures[eye]
            .as_ref()
            .map(|texture| (texture.frame_id, texture.extent, texture.staging_len));
        if !picture.is_new
            && current.is_some_and(|(id, size, _)| id == frame.frame_id && size == extent)
        {
            return Ok(false);
        }
        check_planes(planes, extent)?;
        let staging_len = staging_layout(planes).1;
        if current.is_none_or(|(_, size, len)| size != extent || len < staging_len) {
            if let Some(old) = self.textures[eye].take() {
                old.destroy(&self.device);
            }
            self.textures[eye] = Some(Texture::new(self, extent, staging_len)?);
            self.texture_bound[eye] = false;
        }
        let texture = self.textures[eye]
            .as_mut()
            .expect("the texture was created above");
        texture.stage(frame.frame_id, planes);
        Ok(true)
    }

    fn record_draw(&self, eye: usize, target: Target, shown: bool) {
        let device = &self.device;
        let command_buffer = self.command_buffer;
        let range = color_range();
        // The previous contents are cleared, so the old layout can be UNDEFINED.
        let to_attachment = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .image(target.image)
            .subresource_range(range);
        let attachments = [vk::RenderingAttachmentInfo::default()
            .image_view(target.view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            })];
        let area = vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: target.extent,
        };
        let rendering = vk::RenderingInfo::default()
            .render_area(area)
            .layer_count(1)
            .color_attachments(&attachments);
        #[expect(
            clippy::cast_precision_loss,
            reason = "image sizes are far below f32's integer precision"
        )]
        let viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: target.extent.width as f32,
            height: target.extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        // SAFETY: the command buffer is recording on a graphics queue; the target, pipeline and
        // descriptor set are valid, and the set's texture holds a picture when `shown` is set.
        unsafe {
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_attachment]),
            );
            device.cmd_begin_rendering(command_buffer, &rendering);
            if shown {
                device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.pipeline,
                );
                device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.pipeline_layout,
                    0,
                    &[self.sets[eye]],
                    &[],
                );
                device.cmd_set_viewport(command_buffer, 0, &[viewport]);
                device.cmd_set_scissor(command_buffer, 0, &[area]);
                device.cmd_draw(command_buffer, 3, 1, 0, 0);
            }
            device.cmd_end_rendering(command_buffer);
        }
    }

    /// Host-visible buffers for copies of both targets.
    fn read_back_buffers(&self, targets: [Target; 2]) -> Result<[ReadBack; 2], Error> {
        let first = ReadBack::new(self, targets[0].extent)?;
        match ReadBack::new(self, targets[1].extent) {
            Ok(second) => Ok([first, second]),
            Err(error) => {
                first.destroy(&self.device);
                Err(error)
            }
        }
    }

    fn memory_type(
        &self,
        requirements: &vk::MemoryRequirements,
        flags: vk::MemoryPropertyFlags,
    ) -> Result<u32, Error> {
        let properties = &self.memory_properties;
        (0..properties.memory_type_count)
            .find(|&index| {
                requirements.memory_type_bits & (1 << index) != 0
                    && properties.memory_types[index as usize]
                        .property_flags
                        .contains(flags)
            })
            .ok_or_else(|| Error::Unsupported(format!("the GPU has no {flags:?} memory")))
    }

    fn allocate(
        &self,
        requirements: &vk::MemoryRequirements,
        flags: vk::MemoryPropertyFlags,
    ) -> Result<vk::DeviceMemory, Error> {
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(self.memory_type(requirements, flags)?);
        // SAFETY: `info` is valid.
        unsafe { self.device.allocate_memory(&info, None) }.call("vkAllocateMemory")
    }

    /// A host-visible buffer of `len` bytes, mapped for its whole life.
    fn mapped_buffer(
        &self,
        len: usize,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory, NonNull<u8>), Error> {
        let device = &self.device;
        let info = vk::BufferCreateInfo::default()
            .size(len as u64)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: `info` is valid.
        let buffer = unsafe { device.create_buffer(&info, None) }.call("vkCreateBuffer")?;
        let memory = (|| {
            // SAFETY: `buffer` is valid.
            let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
            let memory = self.allocate(
                &requirements,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            // SAFETY: the memory fits the buffer and is not bound or mapped yet.
            let mapped = unsafe {
                device.bind_buffer_memory(buffer, memory, 0).and_then(|()| {
                    device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                })
            };
            match mapped.call("vkMapMemory") {
                Ok(pointer) => Ok((
                    memory,
                    NonNull::new(pointer.cast()).expect("vkMapMemory returns a pointer"),
                )),
                Err(error) => {
                    // SAFETY: nothing uses the memory.
                    unsafe { device.free_memory(memory, None) };
                    Err(error)
                }
            }
        })();
        match memory {
            Ok((memory, mapped)) => Ok((buffer, memory, mapped)),
            Err(error) => {
                // SAFETY: nothing uses the buffer.
                unsafe { device.destroy_buffer(buffer, None) };
                Err(error)
            }
        }
    }

    /// Waits until the queue has finished all submitted work, including work
    /// the OpenXR runtime submitted to it.
    pub fn wait_idle(&self) {
        // SAFETY: the queue is only used from the thread that drives the session.
        if let Err(error) = unsafe { self.device.queue_wait_idle(self.queue) } {
            tracing::warn!("vkQueueWaitIdle failed: {error}");
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let device = &self.device;
        for texture in self.textures.iter_mut().filter_map(Option::take) {
            texture.destroy(device);
        }
        // The imported images use the conversion destroyed below.
        self.imports = None;
        // SAFETY: every draw waits for its submission, so the GPU uses none of these objects.
        // Null handles are ignored.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_sampler(self.sampler, None);
            device.destroy_sampler_ycbcr_conversion(self.conversion, None);
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.command_pool, None);
        }
    }
}

impl Texture {
    fn new(renderer: &Renderer, extent: vk::Extent2D, staging_len: usize) -> Result<Self, Error> {
        let device = &renderer.device;
        let (staging, staging_memory, mapped) =
            renderer.mapped_buffer(staging_len, vk::BufferUsageFlags::TRANSFER_SRC)?;
        let mut texture = Self {
            frame_id: 0,
            extent,
            image: vk::Image::null(),
            image_memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            staging,
            staging_memory,
            mapped,
            staging_len,
            chroma_offset: 0,
            row_lengths: [0; 2],
        };
        let created = (|| {
            let image_info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(PICTURE_FORMAT)
                .extent(extent.into())
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            // SAFETY: `image_info` is valid; the format's features were checked at startup.
            texture.image =
                unsafe { device.create_image(&image_info, None) }.call("vkCreateImage")?;
            // SAFETY: the image is valid.
            let requirements = unsafe { device.get_image_memory_requirements(texture.image) };
            texture.image_memory =
                renderer.allocate(&requirements, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            // SAFETY: the memory fits the image and is not bound.
            unsafe { device.bind_image_memory(texture.image, texture.image_memory, 0) }
                .call("vkBindImageMemory")?;
            let mut conversion =
                vk::SamplerYcbcrConversionInfo::default().conversion(renderer.conversion);
            let view_info = vk::ImageViewCreateInfo::default()
                .image(texture.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(PICTURE_FORMAT)
                .subresource_range(color_range())
                .push(&mut conversion);
            // SAFETY: `view_info` and its chain are valid.
            texture.view =
                unsafe { device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;
            Ok(())
        })();
        match created {
            Ok(()) => Ok(texture),
            Err(error) => {
                texture.destroy(device);
                Err(error)
            }
        }
    }

    /// Copies `planes` of frame `frame_id` into the staging buffer.
    fn stage(&mut self, frame_id: u64, planes: &Nv12Planes) {
        let (chroma_offset, len) = staging_layout(planes);
        assert!(len <= self.staging_len, "the staging buffer is too small");
        // SAFETY: the mapping is `staging_len` bytes long, and the GPU is idle, so nothing else
        // reads or writes it.
        let staging =
            unsafe { std::slice::from_raw_parts_mut(self.mapped.as_ptr(), self.staging_len) };
        staging[..planes.y.len()].copy_from_slice(&planes.y);
        staging[chroma_offset..len].copy_from_slice(&planes.uv);
        self.frame_id = frame_id;
        self.chroma_offset = chroma_offset as u64;
        self.row_lengths = [planes.y_stride, planes.uv_stride / 2]
            .map(|texels| u32::try_from(texels).unwrap_or(u32::MAX));
    }

    /// Records the copy of the staged picture into the image, which ends in
    /// `SHADER_READ_ONLY_OPTIMAL` layout.
    ///
    /// # Safety
    ///
    /// `command_buffer` must be recording, and no submitted work may use the
    /// staging buffer or the image.
    unsafe fn record_copy(&self, device: &ash::Device, command_buffer: vk::CommandBuffer) {
        let range = color_range();
        // The whole picture is replaced, so the old layout can be UNDEFINED.
        let to_transfer = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(self.image)
            .subresource_range(range);
        let to_sampled = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(self.image)
            .subresource_range(range);
        // Luma at full size, then interleaved chroma at half size in both directions.
        let regions = [
            (vk::ImageAspectFlags::PLANE_0, 0, 1),
            (vk::ImageAspectFlags::PLANE_1, self.chroma_offset, 2),
        ]
        .into_iter()
        .zip(self.row_lengths)
        .map(|((aspect, offset, divisor), row_length)| {
            vk::BufferImageCopy::default()
                .buffer_offset(offset)
                .buffer_row_length(row_length)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: aspect,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: self.extent.width / divisor,
                    height: self.extent.height / divisor,
                    depth: 1,
                })
        })
        .collect::<Vec<_>>();
        // SAFETY: the caller guarantees the command buffer is recording and the resources are
        // idle; `Renderer::stage` checked that the regions lie within the staging buffer.
        unsafe {
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_transfer]),
            );
            device.cmd_copy_buffer_to_image(
                command_buffer,
                self.staging,
                self.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &regions,
            );
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_sampled]),
            );
        }
    }

    fn destroy(self, device: &ash::Device) {
        // SAFETY: no submitted work uses the texture; null handles are ignored, and freeing
        // mapped memory unmaps it.
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.image_memory, None);
            device.destroy_buffer(self.staging, None);
            device.free_memory(self.staging_memory, None);
        }
    }
}

/// A host-visible copy of one target.
struct ReadBack {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: NonNull<u8>,
    extent: vk::Extent2D,
}

impl ReadBack {
    fn new(renderer: &Renderer, extent: vk::Extent2D) -> Result<Self, Error> {
        let len = extent.width as usize * extent.height as usize * 4;
        let (buffer, memory, mapped) =
            renderer.mapped_buffer(len, vk::BufferUsageFlags::TRANSFER_DST)?;
        Ok(Self {
            buffer,
            memory,
            mapped,
            extent,
        })
    }

    /// # Safety
    ///
    /// `command_buffer` must be recording, after the commands that draw `target`.
    unsafe fn record_copy(
        &self,
        device: &ash::Device,
        command_buffer: vk::CommandBuffer,
        target: Target,
    ) {
        let barrier = |src_stage, src_access, dst_stage, dst_access, old, new| {
            vk::ImageMemoryBarrier2::default()
                .src_stage_mask(src_stage)
                .src_access_mask(src_access)
                .dst_stage_mask(dst_stage)
                .dst_access_mask(dst_access)
                .old_layout(old)
                .new_layout(new)
                .image(target.image)
                .subresource_range(color_range())
        };
        let to_transfer = barrier(
            vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
            vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
            vk::PipelineStageFlags2::COPY,
            vk::AccessFlags2::TRANSFER_READ,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        );
        let to_attachment = barrier(
            vk::PipelineStageFlags2::COPY,
            vk::AccessFlags2::NONE,
            vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT,
            vk::AccessFlags2::COLOR_ATTACHMENT_WRITE,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        );
        let host_read = vk::BufferMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::HOST)
            .dst_access_mask(vk::AccessFlags2::HOST_READ)
            .buffer(self.buffer)
            .size(vk::WHOLE_SIZE);
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(target.extent.into());
        // SAFETY: the caller guarantees the command buffer is recording; the buffer holds the
        // whole image.
        unsafe {
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_transfer]),
            );
            device.cmd_copy_image_to_buffer(
                command_buffer,
                target.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.buffer,
                &[region],
            );
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default()
                    .image_memory_barriers(&[to_attachment])
                    .buffer_memory_barriers(&[host_read]),
            );
        }
    }

    /// The copied pixels as 8-bit sRGB-encoded RGB. Call only after the copy
    /// finished.
    fn image(&self, format: vk::Format) -> EyeImage {
        let len = self.extent.width as usize * self.extent.height as usize * 4;
        // SAFETY: the mapping holds `len` bytes, which the finished copy wrote.
        let pixels = unsafe { std::slice::from_raw_parts(self.mapped.as_ptr(), len) };
        EyeImage {
            width: self.extent.width,
            height: self.extent.height,
            rgb: srgb_rgb(format, pixels),
        }
    }

    fn destroy(self, device: &ash::Device) {
        // SAFETY: the copy finished or was never submitted; freeing mapped memory unmaps it.
        unsafe {
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// Converts 4-byte pixels of a swapchain `format` to sRGB-encoded RGB.
fn srgb_rgb(format: vk::Format, pixels: &[u8]) -> Vec<u8> {
    let bgr = matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::B8G8R8A8_UNORM
    );
    let linear = matches!(
        format,
        vk::Format::R8G8B8A8_UNORM | vk::Format::B8G8R8A8_UNORM
    );
    let encode = |value: u8| {
        if !linear {
            return value;
        }
        let linear = f32::from(value) / 255.0;
        let srgb = if linear <= 0.003_130_8 {
            12.92 * linear
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the value is rounded and clamped to 0..=255 first"
        )]
        let byte = (srgb * 255.0).round().clamp(0.0, 255.0) as u8;
        byte
    };
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[first, g, third, _]| {
            let [r, b] = if bgr { [third, first] } else { [first, third] };
            [encode(r), encode(g), encode(b)]
        })
        .collect()
}

/// Swapchain formats the renderer draws into, in order of preference. The
/// sRGB formats keep 8-bit precision for the gamma-encoded video.
pub(crate) const TARGET_FORMATS: [vk::Format; 4] = [
    vk::Format::R8G8B8A8_SRGB,
    vk::Format::B8G8R8A8_SRGB,
    vk::Format::R8G8B8A8_UNORM,
    vk::Format::B8G8R8A8_UNORM,
];

/// How pictures are sampled.
struct Sampling {
    chroma_offset: vk::ChromaLocation,
    filter: vk::Filter,
    /// The format features this needs of every sampled image.
    features: vk::FormatFeatureFlags,
}

/// The chroma sample position and filter the GPU supports for the picture
/// format, in optimal tiling and, where it imports dmabufs, in the linear
/// layout the `v4l2` decoder outputs. The encoder averages each 2x2 block,
/// so its chroma sits at the midpoint; cosited samples shift chroma by a
/// quarter pixel.
fn picture_sampling(gpu: &Gpu) -> Result<Sampling, Error> {
    // SAFETY: `physical_device` belongs to `instance`.
    let optimal = unsafe {
        gpu.instance
            .get_physical_device_format_properties(gpu.physical_device, PICTURE_FORMAT)
    }
    .optimal_tiling_features;
    let required = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_DST;
    let linear = gpu
        .imports_dmabufs
        .then(|| linear_modifier_features(gpu))
        .flatten();
    let features = optimal & linear.unwrap_or(optimal);
    let chroma_offset = if features.contains(vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES) {
        vk::ChromaLocation::MIDPOINT
    } else if features.contains(vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES) {
        vk::ChromaLocation::COSITED_EVEN
    } else {
        return Err(Error::Unsupported(format!(
            "the headset GPU cannot sample NV12 images through a Y'CbCr conversion (format \
             features {optimal:?}, linear {linear:?})"
        )));
    };
    if !optimal.contains(required) {
        return Err(Error::Unsupported(format!(
            "the headset GPU cannot copy into and sample NV12 images (format features \
             {optimal:?})"
        )));
    }
    let filter = if features
        .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER)
    {
        vk::Filter::LINEAR
    } else {
        vk::Filter::NEAREST
    };
    let mut needed = vk::FormatFeatureFlags::SAMPLED_IMAGE
        | if chroma_offset == vk::ChromaLocation::MIDPOINT {
            vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES
        } else {
            vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES
        };
    if filter == vk::Filter::LINEAR {
        needed |= vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER;
    }
    Ok(Sampling {
        chroma_offset,
        filter,
        features: needed,
    })
}

/// The picture format's features with `DRM_FORMAT_MOD_LINEAR`, if the GPU
/// lists that modifier for it.
fn linear_modifier_features(gpu: &Gpu) -> Option<vk::FormatFeatureFlags> {
    import::modifier_properties(&gpu.instance, gpu.physical_device)
        .into_iter()
        .find(|properties| properties.drm_format_modifier == DRM_FORMAT_MOD_LINEAR)
        .map(|properties| properties.drm_format_modifier_tiling_features)
}

/// How many descriptors the implementation uses for one combined image
/// sampler of the picture format; descriptor pools must count them all.
fn combined_image_sampler_descriptor_count(gpu: &Gpu) -> Result<u32, Error> {
    let optimal = image_sampler_descriptor_count(gpu, None)?;
    if !gpu.imports_dmabufs {
        return Ok(optimal);
    }
    // The linear layout may be missing, which the first import reports.
    let linear = image_sampler_descriptor_count(gpu, Some(DRM_FORMAT_MOD_LINEAR)).unwrap_or(1);
    Ok(optimal.max(linear))
}

/// The descriptor count for optimal tiling, or for `modifier`.
fn image_sampler_descriptor_count(gpu: &Gpu, modifier: Option<u64>) -> Result<u32, Error> {
    let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier.unwrap_or_default())
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut format_info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(PICTURE_FORMAT)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::SAMPLED);
    if modifier.is_some() {
        format_info = format_info
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .push(&mut modifier_info);
    }
    let mut ycbcr = vk::SamplerYcbcrConversionImageFormatProperties::default();
    let mut properties = vk::ImageFormatProperties2::default().push(&mut ycbcr);
    // SAFETY: the structures are valid for reading and writing.
    unsafe {
        gpu.instance.get_physical_device_image_format_properties2(
            gpu.physical_device,
            &format_info,
            &mut properties,
        )
    }
    .call("vkGetPhysicalDeviceImageFormatProperties2")?;
    Ok(ycbcr.combined_image_sampler_descriptor_count.max(1))
}

/// Checks that `planes` hold a whole picture of `extent` that the copy can
/// read.
fn check_planes(planes: &Nv12Planes, extent: vk::Extent2D) -> Result<(), Error> {
    let (width, height) = (extent.width as usize, extent.height as usize);
    let fits = width.is_multiple_of(2)
        && height.is_multiple_of(2)
        && width > 0
        && height > 0
        && planes.y_stride >= width
        && planes.uv_stride >= width
        && planes.uv_stride.is_multiple_of(2)
        && planes.y.len() >= planes.y_stride * height
        && planes.uv.len() >= planes.uv_stride * height / 2;
    if fits {
        Ok(())
    } else {
        Err(Error::Unsupported(format!(
            "a decoded {width}x{height} frame has planes of {} and {} bytes with strides {} and \
             {}, which the renderer cannot copy",
            planes.y.len(),
            planes.uv.len(),
            planes.y_stride,
            planes.uv_stride
        )))
    }
}

/// The offset of the chroma plane and the total length of `planes` in a
/// staging buffer.
fn staging_layout(planes: &Nv12Planes) -> (usize, usize) {
    let chroma_offset = planes.y.len().next_multiple_of(PLANE_ALIGNMENT);
    (chroma_offset, chroma_offset + planes.uv.len())
}

pub(crate) fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

pub(crate) fn shader_module(device: &ash::Device, spirv: &[u8]) -> Result<vk::ShaderModule, Error> {
    let code = ash::util::read_spv(&mut Cursor::new(spirv))
        .expect("the checked-in SPIR-V is a whole number of words");
    let info = vk::ShaderModuleCreateInfo::default().code(&code);
    // SAFETY: `code` is SPIR-V compiled for Vulkan 1.3.
    unsafe { device.create_shader_module(&info, None) }.call("vkCreateShaderModule")
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::ErrorKind;
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::process::Command;
    use std::time::Instant;

    use kestrel_decode::{DRM_FORMAT_NV12, Dmabuf, DmabufPlane};

    use super::*;

    #[test]
    fn spirv_matches_source() {
        check_spirv(
            &[("eye.vert", VERTEX_SHADER), ("eye.frag", FRAGMENT_SHADER)],
            "src/xr/renderer.rs",
        );
    }

    /// Compiles each shader in `src/xr/shaders` and checks that its
    /// checked-in SPIR-V matches. `module` holds the command that
    /// regenerates them.
    pub(crate) fn check_spirv(shaders: &[(&str, &[u8])], module: &str) {
        for (name, spirv) in shaders {
            let source = format!("{}/src/xr/shaders/{name}", env!("CARGO_MANIFEST_DIR"));
            let output = std::env::temp_dir()
                .join(format!("kestrel-client-{name}-{}.spv", std::process::id()));
            let status = match Command::new("glslangValidator")
                .args(["--target-env", "vulkan1.3", "-o"])
                .arg(&output)
                .arg(&source)
                .status()
            {
                Ok(status) => status,
                Err(error)
                    if error.kind() == ErrorKind::NotFound && std::env::var_os("CI").is_none() =>
                {
                    eprintln!(
                        "skipping: glslangValidator is not installed; it is in the Nix dev shell"
                    );
                    return;
                }
                Err(error) => panic!("glslangValidator did not run: {error}"),
            };
            assert!(status.success(), "glslangValidator failed with {status}");
            let compiled = std::fs::read(&output).expect("glslangValidator wrote its output");
            std::fs::remove_file(&output).expect("the output file can be removed");
            assert!(
                compiled == *spirv,
                "src/xr/shaders/{name}.spv is stale; regenerate it with the command in {module}"
            );
        }
    }

    #[test]
    fn swapchain_pixels_become_srgb_rgb() {
        let pixels = [10, 20, 30, 255, 0, 255, 128, 255];
        assert_eq!(
            srgb_rgb(vk::Format::R8G8B8A8_SRGB, &pixels),
            [10, 20, 30, 0, 255, 128]
        );
        assert_eq!(
            srgb_rgb(vk::Format::B8G8R8A8_SRGB, &pixels),
            [30, 20, 10, 128, 255, 0]
        );
        assert_eq!(
            srgb_rgb(vk::Format::R8G8B8A8_UNORM, &pixels),
            [56, 79, 96, 0, 255, 188]
        );
    }

    #[test]
    fn planes_must_cover_the_picture() {
        let planes = Nv12Planes {
            y: vec![0; 64 * 32],
            uv: vec![0; 64 * 16],
            y_stride: 64,
            uv_stride: 64,
        };
        let extent = |width, height| vk::Extent2D { width, height };
        assert!(check_planes(&planes, extent(64, 32)).is_ok());
        assert!(check_planes(&planes, extent(60, 32)).is_ok());
        assert!(check_planes(&planes, extent(65, 32)).is_err());
        assert!(check_planes(&planes, extent(64, 34)).is_err());
        assert!(check_planes(&planes, extent(66, 32)).is_err());
        assert_eq!(staging_layout(&planes), (64 * 32, 64 * 32 + 64 * 16));
    }

    /// Four flat quadrants of BT.709 full range `Y'CbCr`: the eye picture.
    const QUADRANTS: [[u8; 3]; 4] = [
        [200, 128, 128],
        [81, 90, 240],
        [145, 54, 34],
        [41, 240, 110],
    ];

    /// R'G'B' of a full range BT.709 `Y'CbCr` triple (ITU-T H.273).
    fn bt709_rgb([y, cb, cr]: [u8; 3]) -> [f32; 3] {
        let y = f32::from(y) / 255.0;
        let pb = (f32::from(cb) - 128.0) / 255.0;
        let pr = (f32::from(cr) - 128.0) / 255.0;
        let r = y + 1.5748 * pr;
        let b = y + 1.8556 * pb;
        let g = (y - 0.2126 * r - 0.0722 * b) / 0.7152;
        [r, g, b].map(|value| value.clamp(0.0, 1.0) * 255.0)
    }

    fn quadrant_frame(width: u32, height: u32) -> DecodedFrame {
        let (w, h) = (width as usize, height as usize);
        let quadrant =
            |x: usize, y: usize| QUADRANTS[usize::from(x >= w / 2) + 2 * usize::from(y >= h / 2)];
        let mut planes = Nv12Planes {
            y: vec![0; w * h],
            uv: vec![0; w * h / 2],
            y_stride: w,
            uv_stride: w,
        };
        for y in 0..h {
            for x in 0..w {
                planes.y[y * w + x] = quadrant(x, y)[0];
            }
        }
        for y in 0..h / 2 {
            for x in 0..w / 2 {
                let [_, cb, cr] = quadrant(2 * x, 2 * y);
                planes.uv[y * w + 2 * x] = cb;
                planes.uv[y * w + 2 * x + 1] = cr;
            }
        }
        DecodedFrame {
            frame_id: 1,
            timestamp_us: 0,
            width,
            height,
            decode_start: Instant::now(),
            decode_end: Instant::now(),
            storage: FrameStorage::Cpu(planes),
        }
    }

    /// A colour image to draw into, in `COLOR_ATTACHMENT_OPTIMAL` layout as a
    /// swapchain image would be.
    struct TestTarget {
        image: vk::Image,
        memory: vk::DeviceMemory,
        view: vk::ImageView,
        extent: vk::Extent2D,
    }

    impl TestTarget {
        fn new(renderer: &Renderer, format: vk::Format, extent: vk::Extent2D) -> Self {
            let device = &renderer.device;
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(extent.into())
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC);
            // SAFETY: test setup with valid create infos on an idle device.
            unsafe {
                let image = device.create_image(&info, None).expect("vkCreateImage");
                let requirements = device.get_image_memory_requirements(image);
                let memory = renderer
                    .allocate(&requirements, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                    .expect("vkAllocateMemory");
                device
                    .bind_image_memory(image, memory, 0)
                    .expect("vkBindImageMemory");
                let view_info = vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(color_range());
                let view = device
                    .create_image_view(&view_info, None)
                    .expect("vkCreateImageView");
                Self {
                    image,
                    memory,
                    view,
                    extent,
                }
            }
        }

        fn target(&self) -> Target {
            Target {
                image: self.image,
                view: self.view,
                extent: self.extent,
            }
        }

        fn destroy(self, device: &ash::Device) {
            // SAFETY: the renderer waited for its last draw.
            unsafe {
                device.destroy_image_view(self.view, None);
                device.destroy_image(self.image, None);
                device.free_memory(self.memory, None);
            }
        }
    }

    /// Checks that `image`, drawn into a target of `format`, shows the four
    /// quadrants of [`quadrant_frame`].
    fn assert_quadrants(image: &EyeImage, format: vk::Format) {
        assert_eq!((image.width, image.height), (64, 48));
        let pixel = |x: u32, y: u32| {
            let at = 3 * (y * image.width + x) as usize;
            [image.rgb[at], image.rgb[at + 1], image.rgb[at + 2]]
        };
        // A UNORM target stores linear values in 8 bits, which loses precision in the
        // shadows.
        let tolerance = if matches!(
            format,
            vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB
        ) {
            2.0
        } else {
            8.0
        };
        for (index, (x, y)) in [(16, 12), (48, 12), (16, 36), (48, 36)]
            .into_iter()
            .enumerate()
        {
            let expected = bt709_rgb(QUADRANTS[index]);
            for (got, expected) in pixel(x, y).iter().zip(expected) {
                assert!(
                    (f32::from(*got) - expected).abs() <= tolerance,
                    "{format:?} quadrant {index}: got {got:?}, expected {expected:?}"
                );
            }
        }
    }

    const TEST_EXTENT: vk::Extent2D = vk::Extent2D {
        width: 64,
        height: 48,
    };

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn draws_nv12_pictures_as_bt709_colour() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        for format in TARGET_FORMATS {
            let mut renderer = Renderer::new(&gpu, format).expect("renderer");
            let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, TEST_EXTENT));
            let frame = quadrant_frame(128, 96);
            let picture = Picture {
                frame: &frame,
                is_new: true,
            };
            let [left, right] = renderer
                .draw(
                    [Some(picture), None],
                    test_targets.each_ref().map(TestTarget::target),
                    true,
                )
                .expect("draw")
                .expect("read back");
            assert_quadrants(&left, format);
            assert!(right.rgb.iter().all(|&value| value == 0), "{format:?}");
            for target in test_targets {
                target.destroy(&gpu.device);
            }
        }
    }

    /// Host-visible memory exported as a dmabuf, standing in for a V4L2
    /// CAPTURE buffer.
    struct ExportedBuffer {
        buffer: vk::Buffer,
        memory: vk::DeviceMemory,
        external_memory_fd: ash::khr::external_memory_fd::Device,
    }

    impl ExportedBuffer {
        fn new(gpu: &Gpu, renderer: &Renderer, len: usize) -> Self {
            let device = &gpu.device;
            let mut external = vk::ExternalMemoryBufferCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::BufferCreateInfo::default()
                .size(len as u64)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .push(&mut external);
            // SAFETY: test setup with valid create infos on an idle device.
            unsafe {
                let buffer = device.create_buffer(&info, None).expect("vkCreateBuffer");
                let requirements = device.get_buffer_memory_requirements(buffer);
                let memory_type = renderer
                    .memory_type(
                        &requirements,
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )
                    .expect("host-visible memory");
                let mut export = vk::ExportMemoryAllocateInfo::default()
                    .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
                let allocate_info = vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(memory_type)
                    .push(&mut export)
                    .push(&mut dedicated);
                let memory = device
                    .allocate_memory(&allocate_info, None)
                    .expect("vkAllocateMemory");
                device
                    .bind_buffer_memory(buffer, memory, 0)
                    .expect("vkBindBufferMemory");
                Self {
                    buffer,
                    memory,
                    external_memory_fd: ash::khr::external_memory_fd::Device::load(
                        &gpu.instance,
                        device,
                    ),
                }
            }
        }

        fn write(&self, device: &ash::Device, bytes: &[u8]) {
            // SAFETY: the memory is host visible, coherent and at least `bytes` long, and no
            // GPU work uses it.
            unsafe {
                let mapped = device
                    .map_memory(self.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                    .expect("vkMapMemory");
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast(), bytes.len());
                device.unmap_memory(self.memory);
            }
        }

        /// A new file descriptor for the dmabuf, as each decoded frame has.
        fn fd(&self) -> OwnedFd {
            let info = vk::MemoryGetFdInfoKHR::default()
                .memory(self.memory)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            // SAFETY: the memory was allocated for export as a dmabuf.
            let raw =
                unsafe { self.external_memory_fd.get_memory_fd(&info) }.expect("vkGetMemoryFdKHR");
            // SAFETY: vkGetMemoryFdKHR returns a new descriptor the caller owns.
            unsafe { OwnedFd::from_raw_fd(raw) }
        }

        fn destroy(self, device: &ash::Device) {
            // SAFETY: the renderer waited for its last draw.
            unsafe {
                device.destroy_buffer(self.buffer, None);
                device.free_memory(self.memory, None);
            }
        }
    }

    /// The quadrant picture laid out as the Iris decoder writes it: rows
    /// padded to `stride` and chroma after `coded_height` luma rows.
    fn padded_nv12(width: u32, height: u32, stride: u32, coded_height: u32) -> Vec<u8> {
        let FrameStorage::Cpu(planes) = quadrant_frame(width, height).storage else {
            unreachable!("quadrant frames are in system memory");
        };
        let (width, height, stride) = (width as usize, height as usize, stride as usize);
        let chroma_offset = stride * coded_height as usize;
        let mut bytes = vec![0; chroma_offset + stride * coded_height as usize / 2];
        for row in 0..height {
            bytes[row * stride..][..width].copy_from_slice(&planes.y[row * width..][..width]);
        }
        for row in 0..height / 2 {
            bytes[chroma_offset + row * stride..][..width]
                .copy_from_slice(&planes.uv[row * width..][..width]);
        }
        bytes
    }

    fn dmabuf_frame(frame_id: u64, fd: OwnedFd, stride: u32, coded_height: u32) -> DecodedFrame {
        DecodedFrame {
            frame_id,
            timestamp_us: 0,
            width: 128,
            height: 96,
            decode_start: Instant::now(),
            decode_end: Instant::now(),
            storage: FrameStorage::Dmabuf(Dmabuf::new(
                fd,
                DRM_FORMAT_NV12,
                DRM_FORMAT_MOD_LINEAR,
                vec![
                    DmabufPlane { offset: 0, stride },
                    DmabufPlane {
                        offset: stride * coded_height,
                        stride,
                    },
                ],
            )),
        }
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3 that imports dmabufs"]
    fn samples_nv12_dmabufs_in_place() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        assert!(gpu.imports_dmabufs, "the GPU cannot import dmabufs");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, TEST_EXTENT));
        let (stride, coded_height) = (256, 128);
        let bytes = padded_nv12(128, 96, stride, coded_height);
        let exported = ExportedBuffer::new(&gpu, &renderer, bytes.len());
        exported.write(&gpu.device, &bytes);

        // Two frames in the same buffer, each with its own descriptor, share one import.
        for frame_id in 1..=2 {
            let frame = dmabuf_frame(frame_id, exported.fd(), stride, coded_height);
            let picture = Picture {
                frame: &frame,
                is_new: true,
            };
            let [left, right] = renderer
                .draw(
                    [None, Some(picture)],
                    test_targets.each_ref().map(TestTarget::target),
                    true,
                )
                .expect("draw")
                .expect("read back");
            assert!(left.rgb.iter().all(|&value| value == 0));
            assert_quadrants(&right, format);
            assert_eq!(renderer.imports.as_ref().map(Imports::len), Some(1));
        }

        for _ in 0..=import::IDLE_DRAWS {
            renderer
                .draw(
                    [None, None],
                    test_targets.each_ref().map(TestTarget::target),
                    false,
                )
                .expect("draw");
        }
        assert_eq!(renderer.imports.as_ref().map(Imports::len), Some(0));

        drop(renderer);
        exported.destroy(&gpu.device);
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }

    /// 60 frames of H.265 Main at 2160x2160 with an IDR every 30, the clip
    /// `kestrel-probe --decode` checks the decoder with.
    #[cfg(target_os = "linux")]
    const CLIP: &[u8] = include_bytes!("../../../kestrel-probe/assets/decode-test.h265");

    /// Splits an H.265 Annex B stream before each access unit delimiter.
    #[cfg(target_os = "linux")]
    fn access_units(stream: &[u8]) -> Vec<&[u8]> {
        let mut starts: Vec<usize> = stream
            .windows(4)
            .enumerate()
            .filter(|(_, window)| window[..3] == [0, 0, 1] && (window[3] >> 1) & 0x3f == 35)
            .map(|(index, _)| index)
            .collect();
        starts.push(stream.len());
        starts
            .windows(2)
            .map(|pair| &stream[pair[0]..pair[1]])
            .collect()
    }

    /// Copies the visible rows of an NV12 dmabuf into system memory, read
    /// through a CPU mapping bracketed by `DMA_BUF_IOCTL_SYNC`.
    #[cfg(target_os = "linux")]
    fn read_nv12(frame: &DecodedFrame) -> Nv12Planes {
        use std::num::NonZeroUsize;
        use std::os::fd::{AsFd as _, AsRawFd as _};

        use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};
        use nix::unistd::{Whence, lseek};

        #[repr(C)]
        struct DmaBufSync {
            flags: u64,
        }
        nix::ioctl_write_ptr!(dma_buf_sync, b'b', 0, DmaBufSync);
        const SYNC_READ: u64 = 1;
        const SYNC_END: u64 = 1 << 2;

        let FrameStorage::Dmabuf(dmabuf) = &frame.storage else {
            panic!("expected a dmabuf");
        };
        let size = lseek(dmabuf.fd.as_fd(), 0, Whence::SeekEnd).expect("dmabuf size");
        let length = NonZeroUsize::new(usize::try_from(size).unwrap()).expect("a non-empty dmabuf");
        let sync = |flags| {
            let sync = DmaBufSync { flags };
            // SAFETY: `DmaBufSync` matches `struct dma_buf_sync`.
            unsafe { dma_buf_sync(dmabuf.fd.as_raw_fd(), &raw const sync) }
                .expect("DMA_BUF_IOCTL_SYNC");
        };
        // SAFETY: maps the whole buffer read-only and unmaps it below.
        let address = unsafe {
            mmap(
                None,
                length,
                ProtFlags::PROT_READ,
                MapFlags::MAP_SHARED,
                dmabuf.fd.as_fd(),
                0,
            )
        }
        .expect("mmap");
        sync(SYNC_READ);
        // SAFETY: the mapping is readable for `length` bytes until it is unmapped below.
        let bytes =
            unsafe { std::slice::from_raw_parts(address.as_ptr().cast::<u8>(), length.get()) };
        let width = frame.width as usize;
        let rows = |plane: &DmabufPlane, count: usize| {
            (0..count)
                .flat_map(|row| {
                    let start = plane.offset as usize + row * plane.stride as usize;
                    bytes[start..start + width].iter().copied()
                })
                .collect::<Vec<u8>>()
        };
        let planes = Nv12Planes {
            y: rows(&dmabuf.planes[0], frame.height as usize),
            uv: rows(&dmabuf.planes[1], frame.height as usize / 2),
            y_stride: width,
            uv_stride: width,
        };
        sync(SYNC_READ | SYNC_END);
        // SAFETY: nothing borrows the mapping any more.
        unsafe { munmap(address, length.get()) }.expect("munmap");
        planes
    }

    /// Decodes the probe's clip with the V4L2 decoder and draws each picture
    /// twice in one submission: sampled from its dmabuf for the left eye, and
    /// uploaded from a CPU copy for the right. Both must give the same image.
    /// The last eight pictures stay held, the most the decoder's buffers
    /// allow, so it cycles through its buffers with only the driver's minimum
    /// queued.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a V4L2 H.265 decoder and a GPU that imports its dmabufs, as on the Steam Frame"]
    fn samples_v4l2_pictures_like_uploaded_copies() {
        use kestrel_decode::v4l2::{V4l2Decoder, V4l2Options};
        use kestrel_decode::{AccessUnit, Codec, Decoder as _};

        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        assert!(gpu.imports_dmabufs, "the GPU cannot import dmabufs");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        let extent = vk::Extent2D {
            width: 1080,
            height: 1080,
        };
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, extent));
        let targets = test_targets.each_ref().map(TestTarget::target);
        let mut decoder =
            V4l2Decoder::open(Codec::H265, &V4l2Options::default()).expect("a V4L2 decoder");
        let mut frames = Vec::new();
        let mut held = std::collections::VecDeque::new();
        let mut compared = 0;
        for (frame_id, data) in (0..).zip(access_units(CLIP)) {
            let unit = AccessUnit {
                frame_id,
                timestamp_us: 0,
                data,
            };
            decoder.decode(&unit, &mut frames).expect("decode");
            for frame in frames.drain(..) {
                let copy = DecodedFrame {
                    storage: FrameStorage::Cpu(read_nv12(&frame)),
                    ..frame
                };
                let [sampled, uploaded] = renderer
                    .draw(
                        [&frame, &copy].map(|frame| {
                            Some(Picture {
                                frame,
                                is_new: true,
                            })
                        }),
                        targets,
                        true,
                    )
                    .expect("draw")
                    .expect("read back");
                let largest_difference = sampled
                    .rgb
                    .iter()
                    .zip(&uploaded.rgb)
                    .map(|(a, b)| a.abs_diff(*b))
                    .max();
                assert!(
                    largest_difference <= Some(1),
                    "frame {}: the dmabuf and its copy differ by up to {largest_difference:?}",
                    frame.frame_id
                );
                assert!(sampled.rgb.iter().any(|&value| value != 0));
                compared += 1;
                held.push_back(frame);
                if held.len() > 8
                    && let Some(oldest) = held.pop_front()
                {
                    decoder.recycle(oldest);
                }
            }
        }
        let imports = renderer.imports.as_ref().map_or(0, Imports::len);
        eprintln!("compared {compared} pictures; {imports} dmabufs imported");
        assert_eq!(compared, 60);
        // At least the nine frames held or being drawn at a time are in different buffers, and
        // each buffer is imported once.
        assert!((9..=compared / 2).contains(&imports), "{imports} imports");

        drop(renderer);
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }
}
