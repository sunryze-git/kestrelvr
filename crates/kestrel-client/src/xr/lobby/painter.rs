//! Draws egui's tessellated meshes into a colour image on the client's
//! Vulkan device.
//!
//! Textures are `R8G8B8A8_UNORM` images holding egui's gamma-encoded,
//! premultiplied colours. The fragment shader multiplies them with the
//! vertex colour in gamma-encoded values, as egui expects, and writes linear
//! colour like the eye renderer, so the same target formats work. Blending
//! then happens on linear values in an sRGB target, which is what `egui-wgpu`
//! does for sRGB targets too. Every frame is drawn with one submission that
//! the caller waits for, so buffers are reused without fences of their own.

use std::collections::HashMap;
use std::ptr::NonNull;

use ash::vk::{self, TaggedStructure as _};
use egui::epaint::{ImageDelta, Primitive, Vertex};
use egui::{
    ClippedPrimitive, ImageData, TextureFilter, TextureId, TextureOptions, TextureWrapMode,
    TexturesDelta,
};

use super::super::gpu::Gpu;
use super::super::renderer::{Target, color_range, shader_module};
use super::super::{Call as _, Error};

/// SPIR-V for `shaders/egui.vert` and `shaders/egui.frag`. Regenerate them
/// from the repository root with
/// `glslangValidator --target-env vulkan1.3 -o crates/kestrel-client/src/xr/shaders/egui.vert.spv crates/kestrel-client/src/xr/shaders/egui.vert`,
/// and the same for `egui.frag`.
const VERTEX_SHADER: &[u8] = include_bytes!("../shaders/egui.vert.spv");
const FRAGMENT_SHADER: &[u8] = include_bytes!("../shaders/egui.frag.spv");

const TEXTURE_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// Textures one painter holds at once: the font atlas and any images the
/// UI shows.
const MAX_TEXTURES: u32 = 64;

/// `epaint::Vertex` is copied to the GPU as it is: two `f32` pairs and four
/// bytes of colour, without padding.
const VERTEX_SIZE: usize = 20;
const _: () = assert!(size_of::<Vertex>() == VERTEX_SIZE);

pub(crate) struct Painter {
    device: ash::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    descriptor_pool: vk::DescriptorPool,
    textures: HashMap<TextureId, Texture>,
    vertices: Option<HostBuffer>,
    indices: Option<HostBuffer>,
    uploads: Vec<Upload>,
    draws: Vec<Draw>,
    size_in_points: [f32; 2],
}

/// What [`Painter::prepare`] set up for the next draw.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Prepared {
    pub vertices: usize,
    pub indices: usize,
    pub draws: usize,
    pub uploaded_bytes: usize,
}

struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    sampler: vk::Sampler,
    set: vk::DescriptorSet,
    size: [usize; 2],
    /// Whether the image holds pixels yet, so its layout is
    /// `SHADER_READ_ONLY_OPTIMAL` rather than `UNDEFINED`.
    initialised: bool,
}

struct Upload {
    staging: HostBuffer,
    image: vk::Image,
    offset: [usize; 2],
    size: [usize; 2],
    /// The image's contents before the copy are discarded.
    whole: bool,
    initialised: bool,
}

#[derive(Debug, Clone, Copy)]
struct Draw {
    set: vk::DescriptorSet,
    scissor: vk::Rect2D,
    first_index: u32,
    index_count: u32,
    vertex_offset: i32,
}

/// A host-visible, coherent buffer, mapped for its whole life.
pub(super) struct HostBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: NonNull<u8>,
    len: usize,
}

impl Painter {
    /// Creates the pipeline for drawing into images of `target_format`.
    pub fn new(gpu: &Gpu, target_format: vk::Format) -> Result<Self, Error> {
        // SAFETY: `physical_device` belongs to `instance`.
        let memory_properties = unsafe {
            gpu.instance
                .get_physical_device_memory_properties(gpu.physical_device)
        };
        let mut painter = Self {
            device: gpu.device.clone(),
            memory_properties,
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            textures: HashMap::new(),
            vertices: None,
            indices: None,
            uploads: Vec::new(),
            draws: Vec::new(),
            size_in_points: [1.0, 1.0],
        };
        // On failure, dropping `painter` destroys what was created.
        painter.create(target_format)?;
        Ok(painter)
    }

    fn create(&mut self, target_format: vk::Format) -> Result<(), Error> {
        let device = &self.device;
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let layout_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: `layout_info` and what it points to are valid.
        self.set_layout = unsafe { device.create_descriptor_set_layout(&layout_info, None) }
            .call("vkCreateDescriptorSetLayout")?;
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: MAX_TEXTURES,
        }];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
            .max_sets(MAX_TEXTURES)
            .pool_sizes(&pool_sizes);
        // SAFETY: `pool_info` is valid.
        self.descriptor_pool = unsafe { device.create_descriptor_pool(&pool_info, None) }
            .call("vkCreateDescriptorPool")?;
        let set_layouts = [self.set_layout];
        let push_constants = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::VERTEX,
            offset: 0,
            size: 8,
        }];
        let layout_info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(&push_constants);
        // SAFETY: `layout_info` and what it points to are valid.
        self.pipeline_layout = unsafe { device.create_pipeline_layout(&layout_info, None) }
            .call("vkCreatePipelineLayout")?;
        self.pipeline = self.create_pipeline(target_format)?;
        Ok(())
    }

    fn create_pipeline(&self, target_format: vk::Format) -> Result<vk::Pipeline, Error> {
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
        let bindings = [vk::VertexInputBindingDescription {
            binding: 0,
            stride: u32::try_from(VERTEX_SIZE).expect("a vertex is 20 bytes"),
            input_rate: vk::VertexInputRate::VERTEX,
        }];
        let attributes = [
            (vk::Format::R32G32_SFLOAT, 0),
            (vk::Format::R32G32_SFLOAT, 8),
            (vk::Format::R8G8B8A8_UNORM, 16),
        ]
        .into_iter()
        .zip(0..)
        .map(
            |((format, offset), location)| vk::VertexInputAttributeDescription {
                location,
                binding: 0,
                format,
                offset,
            },
        )
        .collect::<Vec<_>>();
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&bindings)
            .vertex_attribute_descriptions(&attributes);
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
        // Premultiplied alpha, with egui-wgpu's factors.
        let attachments = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_DST_ALPHA)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let formats = [target_format];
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

    /// Applies egui's texture changes and copies the meshes into the vertex
    /// and index buffers, ready for [`record`](Self::record). The GPU must
    /// have finished the previous frame's draw.
    pub fn prepare(
        &mut self,
        textures: &TexturesDelta,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
        target: vk::Extent2D,
    ) -> Result<Prepared, Error> {
        let mut prepared = Prepared::default();
        for (id, deltas) in &textures.set {
            for delta in deltas {
                prepared.uploaded_bytes += self.stage_texture(*id, delta)?;
            }
        }

        let meshes: Vec<_> = primitives
            .iter()
            .filter_map(|primitive| match &primitive.primitive {
                Primitive::Mesh(mesh) if !mesh.indices.is_empty() => {
                    Some((primitive.clip_rect, mesh))
                }
                Primitive::Mesh(_) => None,
                Primitive::Callback(_) => {
                    tracing::warn!("the lobby painter does not run egui paint callbacks");
                    None
                }
            })
            .collect();
        prepared.vertices = meshes.iter().map(|(_, mesh)| mesh.vertices.len()).sum();
        prepared.indices = meshes.iter().map(|(_, mesh)| mesh.indices.len()).sum();
        let vertices = grow(
            &self.device,
            &self.memory_properties,
            &mut self.vertices,
            prepared.vertices * VERTEX_SIZE,
            vk::BufferUsageFlags::VERTEX_BUFFER,
        )?;
        let vertex_base = vertices.mapped;
        let indices = grow(
            &self.device,
            &self.memory_properties,
            &mut self.indices,
            prepared.indices * 4,
            vk::BufferUsageFlags::INDEX_BUFFER,
        )?;
        let index_base = indices.mapped;

        self.draws.clear();
        let (mut vertex_count, mut index_count) = (0usize, 0usize);
        for (clip, mesh) in meshes {
            // SAFETY: both buffers were grown to hold every mesh, the GPU is not reading them,
            // and `Vertex` is plain data of `VERTEX_SIZE` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    mesh.vertices.as_ptr().cast::<u8>(),
                    vertex_base.as_ptr().add(vertex_count * VERTEX_SIZE),
                    mesh.vertices.len() * VERTEX_SIZE,
                );
                std::ptr::copy_nonoverlapping(
                    mesh.indices.as_ptr().cast::<u8>(),
                    index_base.as_ptr().add(index_count * 4),
                    mesh.indices.len() * 4,
                );
            }
            let first = (vertex_count, index_count);
            vertex_count += mesh.vertices.len();
            index_count += mesh.indices.len();
            let Some(scissor) = scissor(clip, pixels_per_point, target) else {
                continue;
            };
            let Some(texture) = self.textures.get(&mesh.texture_id) else {
                tracing::warn!(
                    "egui drew with texture {:?}, which it never set",
                    mesh.texture_id
                );
                continue;
            };
            self.draws.push(Draw {
                set: texture.set,
                scissor,
                first_index: u32::try_from(first.1).unwrap_or(u32::MAX),
                index_count: u32::try_from(mesh.indices.len()).unwrap_or(u32::MAX),
                vertex_offset: i32::try_from(first.0).unwrap_or(i32::MAX),
            });
        }
        prepared.draws = self.draws.len();
        #[expect(
            clippy::cast_precision_loss,
            reason = "image sizes are far below f32's integer precision"
        )]
        {
            self.size_in_points = [
                target.width as f32 / pixels_per_point,
                target.height as f32 / pixels_per_point,
            ];
        }
        Ok(prepared)
    }

    /// Creates the texture if `delta` replaces it whole at a new size, and
    /// stages its pixels. Returns the bytes staged.
    fn stage_texture(&mut self, id: TextureId, delta: &ImageDelta) -> Result<usize, Error> {
        let ImageData::Color(image) = &delta.image;
        let size = image.size;
        let whole = delta.pos.is_none();
        if whole
            && self
                .textures
                .get(&id)
                .is_none_or(|texture| texture.size != size)
        {
            if let Some(old) = self.textures.remove(&id) {
                old.destroy(&self.device, self.descriptor_pool);
            }
            let texture = self.create_texture(size, delta.options)?;
            self.textures.insert(id, texture);
        }
        let Some(texture) = self.textures.get_mut(&id) else {
            tracing::warn!("egui updated part of texture {id:?}, which it never set");
            return Ok(0);
        };
        let len = size[0] * size[1] * 4;
        let staging = HostBuffer::new(
            &self.device,
            &self.memory_properties,
            len,
            vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        let bytes: Vec<u8> = image
            .pixels
            .iter()
            .flat_map(egui::Color32::to_array)
            .collect();
        // SAFETY: the buffer holds `len` bytes, which is `bytes.len()`, and the GPU does not use
        // it yet.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), staging.mapped.as_ptr(), bytes.len());
        }
        self.uploads.push(Upload {
            staging,
            image: texture.image,
            offset: delta.pos.unwrap_or([0, 0]),
            size,
            whole,
            initialised: texture.initialised,
        });
        texture.initialised = true;
        Ok(len)
    }

    fn create_texture(&self, size: [usize; 2], options: TextureOptions) -> Result<Texture, Error> {
        let device = &self.device;
        let extent = vk::Extent3D {
            width: u32::try_from(size[0]).unwrap_or(u32::MAX),
            height: u32::try_from(size[1]).unwrap_or(u32::MAX),
            depth: 1,
        };
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(TEXTURE_FORMAT)
            .extent(extent)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let mut texture = Texture {
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            sampler: vk::Sampler::null(),
            set: vk::DescriptorSet::null(),
            size,
            initialised: false,
        };
        let created = (|| {
            // SAFETY: `info` is valid.
            texture.image = unsafe { device.create_image(&info, None) }.call("vkCreateImage")?;
            // SAFETY: the image is valid.
            let requirements = unsafe { device.get_image_memory_requirements(texture.image) };
            texture.memory = allocate(
                device,
                &self.memory_properties,
                &requirements,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            // SAFETY: the memory fits the image and is not bound.
            unsafe { device.bind_image_memory(texture.image, texture.memory, 0) }
                .call("vkBindImageMemory")?;
            let view_info = vk::ImageViewCreateInfo::default()
                .image(texture.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(TEXTURE_FORMAT)
                .subresource_range(color_range());
            // SAFETY: `view_info` is valid.
            texture.view =
                unsafe { device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;
            let wrap = match options.wrap_mode {
                TextureWrapMode::ClampToEdge => vk::SamplerAddressMode::CLAMP_TO_EDGE,
                TextureWrapMode::Repeat => vk::SamplerAddressMode::REPEAT,
                TextureWrapMode::MirroredRepeat => vk::SamplerAddressMode::MIRRORED_REPEAT,
            };
            let sampler_info = vk::SamplerCreateInfo::default()
                .mag_filter(filter(options.magnification))
                .min_filter(filter(options.minification))
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(wrap)
                .address_mode_v(wrap)
                .address_mode_w(wrap);
            // SAFETY: `sampler_info` is valid.
            texture.sampler =
                unsafe { device.create_sampler(&sampler_info, None) }.call("vkCreateSampler")?;
            let set_layouts = [self.set_layout];
            let allocate_info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.descriptor_pool)
                .set_layouts(&set_layouts);
            // SAFETY: the pool and layout are valid.
            texture.set =
                unsafe { device.allocate_descriptor_sets(&allocate_info) }.map_err(|result| {
                    match result {
                        vk::Result::ERROR_OUT_OF_POOL_MEMORY => Error::Unsupported(format!(
                            "the lobby shows more than {MAX_TEXTURES} textures at once"
                        )),
                        result => Error::Vulkan {
                            call: "vkAllocateDescriptorSets",
                            result,
                        },
                    }
                })?[0];
            let image_info = [vk::DescriptorImageInfo::default()
                .sampler(texture.sampler)
                .image_view(texture.view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let write = vk::WriteDescriptorSet::default()
                .dst_set(texture.set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&image_info);
            // SAFETY: the set is new and unused.
            unsafe { device.update_descriptor_sets(&[write], &[]) };
            Ok(())
        })();
        match created {
            Ok(()) => Ok(texture),
            Err(error) => {
                texture.destroy(device, self.descriptor_pool);
                Err(error)
            }
        }
    }

    /// Records the texture copies [`prepare`](Self::prepare) staged, then
    /// clears `target` to transparent and draws the meshes into it. Leaves
    /// `target` in `COLOR_ATTACHMENT_OPTIMAL`.
    ///
    /// # Safety
    ///
    /// `command_buffer` must be recording on a graphics queue of the
    /// painter's device, and `target` must be an image of the format the
    /// painter was created for.
    pub unsafe fn record(&self, command_buffer: vk::CommandBuffer, target: Target) {
        let device = &self.device;
        for upload in &self.uploads {
            // SAFETY: the caller guarantees the command buffer is recording.
            unsafe { upload.record(device, command_buffer) };
        }
        let to_attachment = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .image(target.image)
            .subresource_range(color_range());
        let attachments = [vk::RenderingAttachmentInfo::default()
            .image_view(target.view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue { float32: [0.0; 4] },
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
        let push: Vec<u8> = self
            .size_in_points
            .iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect();
        // SAFETY: the caller guarantees the command buffer and target; the pipeline, buffers and
        // descriptor sets are valid, and `prepare` filled the buffers the draws read.
        unsafe {
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_attachment]),
            );
            device.cmd_begin_rendering(command_buffer, &rendering);
            if let (Some(vertices), Some(indices), false) =
                (&self.vertices, &self.indices, self.draws.is_empty())
            {
                device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.pipeline,
                );
                device.cmd_set_viewport(command_buffer, 0, &[viewport]);
                device.cmd_push_constants(
                    command_buffer,
                    self.pipeline_layout,
                    vk::ShaderStageFlags::VERTEX,
                    0,
                    &push,
                );
                device.cmd_bind_vertex_buffers(command_buffer, 0, &[vertices.buffer], &[0]);
                device.cmd_bind_index_buffer(
                    command_buffer,
                    indices.buffer,
                    0,
                    vk::IndexType::UINT32,
                );
                for draw in &self.draws {
                    device.cmd_bind_descriptor_sets(
                        command_buffer,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.pipeline_layout,
                        0,
                        &[draw.set],
                        &[],
                    );
                    device.cmd_set_scissor(command_buffer, 0, &[draw.scissor]);
                    device.cmd_draw_indexed(
                        command_buffer,
                        draw.index_count,
                        1,
                        draw.first_index,
                        draw.vertex_offset,
                        0,
                    );
                }
            }
            device.cmd_end_rendering(command_buffer);
        }
    }

    /// Releases the staging buffers of the last draw and the textures egui
    /// freed. Call after the GPU finished the draw.
    pub fn finish<'a>(&mut self, freed: impl IntoIterator<Item = &'a TextureId>) {
        for upload in self.uploads.drain(..) {
            upload.staging.destroy(&self.device);
        }
        for id in freed {
            if let Some(texture) = self.textures.remove(id) {
                texture.destroy(&self.device, self.descriptor_pool);
            }
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        self.finish([]);
        let device = &self.device;
        for (_, texture) in self.textures.drain() {
            texture.destroy(device, self.descriptor_pool);
        }
        for buffer in [self.vertices.take(), self.indices.take()]
            .into_iter()
            .flatten()
        {
            buffer.destroy(device);
        }
        // SAFETY: the caller waits for every draw, so the GPU uses none of these objects. Null
        // handles are ignored.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

impl Texture {
    fn destroy(self, device: &ash::Device, pool: vk::DescriptorPool) {
        // SAFETY: no submitted work uses the texture. Null handles are ignored.
        unsafe {
            if self.set != vk::DescriptorSet::null()
                && let Err(error) = device.free_descriptor_sets(pool, &[self.set])
            {
                tracing::warn!("vkFreeDescriptorSets failed: {error}");
            }
            device.destroy_sampler(self.sampler, None);
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

impl Upload {
    /// # Safety
    ///
    /// `command_buffer` must be recording.
    unsafe fn record(&self, device: &ash::Device, command_buffer: vk::CommandBuffer) {
        let old_layout = if self.whole || !self.initialised {
            vk::ImageLayout::UNDEFINED
        } else {
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        };
        let to_transfer = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(old_layout)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(self.image)
            .subresource_range(color_range());
        let to_sampled = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(self.image)
            .subresource_range(color_range());
        let unsigned = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        let signed = |value: usize| i32::try_from(value).unwrap_or(i32::MAX);
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_offset(vk::Offset3D {
                x: signed(self.offset[0]),
                y: signed(self.offset[1]),
                z: 0,
            })
            .image_extent(vk::Extent3D {
                width: unsigned(self.size[0]),
                height: unsigned(self.size[1]),
                depth: 1,
            });
        // SAFETY: the caller guarantees the command buffer is recording; the staging buffer
        // holds the whole region.
        unsafe {
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_transfer]),
            );
            device.cmd_copy_buffer_to_image(
                command_buffer,
                self.staging.buffer,
                self.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_sampled]),
            );
        }
    }
}

impl HostBuffer {
    pub(super) fn new(
        device: &ash::Device,
        memory_properties: &vk::PhysicalDeviceMemoryProperties,
        len: usize,
        usage: vk::BufferUsageFlags,
    ) -> Result<Self, Error> {
        let info = vk::BufferCreateInfo::default()
            .size(len.max(1) as u64)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: `info` is valid.
        let buffer = unsafe { device.create_buffer(&info, None) }.call("vkCreateBuffer")?;
        let memory = (|| {
            // SAFETY: `buffer` is valid.
            let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
            let memory = allocate(
                device,
                memory_properties,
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
            Ok((memory, mapped)) => Ok(Self {
                buffer,
                memory,
                mapped,
                len,
            }),
            Err(error) => {
                // SAFETY: nothing uses the buffer.
                unsafe { device.destroy_buffer(buffer, None) };
                Err(error)
            }
        }
    }

    pub(super) fn buffer(&self) -> vk::Buffer {
        self.buffer
    }

    /// The buffer's bytes. Call only while the GPU does not write to it.
    pub(super) fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping holds `len` bytes, and the caller guarantees no GPU writes.
        unsafe { std::slice::from_raw_parts(self.mapped.as_ptr(), self.len) }
    }

    pub(super) fn destroy(self, device: &ash::Device) {
        // SAFETY: no submitted work uses the buffer; freeing mapped memory unmaps it.
        unsafe {
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// Makes `slot` hold a buffer of at least `len` bytes, replacing a smaller
/// one with one twice as large as needed.
fn grow<'a>(
    device: &ash::Device,
    memory_properties: &vk::PhysicalDeviceMemoryProperties,
    slot: &'a mut Option<HostBuffer>,
    len: usize,
    usage: vk::BufferUsageFlags,
) -> Result<&'a HostBuffer, Error> {
    if slot.as_ref().is_none_or(|buffer| buffer.len < len) {
        if let Some(old) = slot.take() {
            old.destroy(device);
        }
        *slot = Some(HostBuffer::new(device, memory_properties, len * 2, usage)?);
    }
    Ok(slot.as_ref().expect("the buffer was created above"))
}

fn allocate(
    device: &ash::Device,
    properties: &vk::PhysicalDeviceMemoryProperties,
    requirements: &vk::MemoryRequirements,
    flags: vk::MemoryPropertyFlags,
) -> Result<vk::DeviceMemory, Error> {
    let index = (0..properties.memory_type_count)
        .find(|&index| {
            requirements.memory_type_bits & (1 << index) != 0
                && properties.memory_types[index as usize]
                    .property_flags
                    .contains(flags)
        })
        .ok_or_else(|| Error::Unsupported(format!("the GPU has no {flags:?} memory")))?;
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(index);
    // SAFETY: `info` is valid.
    unsafe { device.allocate_memory(&info, None) }.call("vkAllocateMemory")
}

fn filter(filter: TextureFilter) -> vk::Filter {
    match filter {
        TextureFilter::Nearest => vk::Filter::NEAREST,
        TextureFilter::Linear => vk::Filter::LINEAR,
    }
}

/// The part of `target` a clip rectangle in points covers, in pixels, or
/// `None` if it covers nothing.
fn scissor(clip: egui::Rect, pixels_per_point: f32, target: vk::Extent2D) -> Option<vk::Rect2D> {
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the values are clamped to the target, whose size f32 holds exactly"
    )]
    let to_pixels = |points: f32, limit: u32| {
        (points * pixels_per_point).round().clamp(0.0, limit as f32) as u32
    };
    let min_x = to_pixels(clip.min.x, target.width);
    let min_y = to_pixels(clip.min.y, target.height);
    let max_x = to_pixels(clip.max.x, target.width);
    let max_y = to_pixels(clip.max.y, target.height);
    if max_x <= min_x || max_y <= min_y {
        return None;
    }
    Some(vk::Rect2D {
        offset: vk::Offset2D {
            x: i32::try_from(min_x).unwrap_or(i32::MAX),
            y: i32::try_from(min_y).unwrap_or(i32::MAX),
        },
        extent: vk::Extent2D {
            width: max_x - min_x,
            height: max_y - min_y,
        },
    })
}

#[cfg(test)]
mod tests {
    use egui::{Pos2, Rect};

    use super::*;

    #[test]
    fn scissors_clamp_to_the_target_in_pixels() {
        let target = vk::Extent2D {
            width: 1280,
            height: 800,
        };
        let clip = Rect::from_min_max(Pos2::new(-10.0, 100.25), Pos2::new(700.0, 200.0));
        let rect = scissor(clip, 2.0, target).expect("covers part of the target");
        assert_eq!(rect.offset, vk::Offset2D { x: 0, y: 201 });
        assert_eq!(
            rect.extent,
            vk::Extent2D {
                width: 1280,
                height: 199
            }
        );
        let outside = Rect::from_min_max(Pos2::new(700.0, 0.0), Pos2::new(800.0, 10.0));
        assert!(scissor(outside, 2.0, target).is_none());
    }

    #[test]
    fn spirv_matches_source() {
        super::super::super::renderer::tests::check_spirv(
            &[("egui.vert", VERTEX_SHADER), ("egui.frag", FRAGMENT_SHADER)],
            "src/xr/lobby/painter.rs",
        );
    }
}
