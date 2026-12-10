//! Compute pass that converts an RGB eye image into the NV12 or P010 planes of the encoder's
//! input picture, resampling it through the foveation warp when the picture is smaller.

use std::io::Cursor;

use ash::vk;
use kestrel_foveation::{Foveation, ShaderWarp};

use crate::caps::BitDepth;
use crate::encoder::AlphaBand;
use crate::error::{Error, VkResultExt as _};

/// SPIR-V for `shaders/rgb_to_nv12.comp`, checked in so the crate builds without a shader
/// compiler. Regenerate from the repository root with
/// `glslangValidator --target-env vulkan1.3 -o crates/kestrel-encode/src/shaders/rgb_to_nv12.spv crates/kestrel-encode/src/shaders/rgb_to_nv12.comp`;
/// the `spirv_matches_source` test fails until it is.
const NV12_SHADER: &[u8] = include_bytes!("shaders/rgb_to_nv12.spv");

/// SPIR-V for `shaders/rgb_to_nv12.comp` with `TEN_BIT` defined. Regenerate with
/// `glslangValidator --target-env vulkan1.3 -DTEN_BIT -o crates/kestrel-encode/src/shaders/rgb_to_p010.spv crates/kestrel-encode/src/shaders/rgb_to_nv12.comp`.
const P010_SHADER: &[u8] = include_bytes!("shaders/rgb_to_p010.spv");

/// Workgroup size in each dimension, `local_size_x` and `local_size_y` in the shader.
const WORKGROUP_SIZE: u32 = 16;

/// Bounded cache capacity for input image views and their paired descriptor sets.
pub(crate) const INPUT_CACHE_SLOTS: usize = 16;

/// Input formats the shader reads. The sRGB ones are re-encoded after sampling.
pub(crate) fn is_srgb(format: vk::Format) -> Option<bool> {
    match format {
        vk::Format::R8G8B8A8_UNORM | vk::Format::B8G8R8A8_UNORM => Some(false),
        vk::Format::R8G8B8A8_SRGB | vk::Format::B8G8R8A8_SRGB => Some(true),
        _ => None,
    }
}

/// The RGB image a conversion reads.
pub(crate) struct Source {
    /// 2D view of the image.
    pub view: vk::ImageView,
    pub layout: vk::ImageLayout,
    pub extent: vk::Extent2D,
    /// The view decodes sRGB on sampling.
    pub srgb: bool,
    /// The warp from the image to the picture. Without it the image is the picture's size.
    pub foveation: Option<Foveation>,
}

/// The pipeline and its descriptor sets, bound to one NV12 or P010 picture.
pub(crate) struct Converter {
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    sets: [vk::DescriptorSet; INPUT_CACHE_SLOTS],
    bound: [(vk::ImageView, vk::ImageLayout); INPUT_CACHE_SLOTS],
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

impl Converter {
    /// Creates the pipeline that writes `depth`'s planes and binds the luma and chroma plane
    /// views of the output picture.
    pub(crate) fn new(
        device: &ash::Device,
        luma: vk::ImageView,
        chroma: vk::ImageView,
        depth: BitDepth,
    ) -> Result<Self, Error> {
        let mut converter = Self {
            sampler: vk::Sampler::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            pool: vk::DescriptorPool::null(),
            sets: [vk::DescriptorSet::null(); INPUT_CACHE_SLOTS],
            bound: [(vk::ImageView::null(), vk::ImageLayout::UNDEFINED); INPUT_CACHE_SLOTS],
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
        };
        if let Err(error) = converter.create(device, luma, chroma, depth) {
            // SAFETY: nothing has used the partly created objects.
            unsafe { converter.destroy(device) };
            return Err(error);
        }
        Ok(converter)
    }

    fn create(
        &mut self,
        device: &ash::Device,
        luma: vk::ImageView,
        chroma: vk::ImageView,
        depth: BitDepth,
    ) -> Result<(), Error> {
        let sampler_info = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE);
        // SAFETY: `sampler_info` is valid.
        self.sampler =
            unsafe { device.create_sampler(&sampler_info, None) }.call("vkCreateSampler")?;

        let bindings = [
            binding(0, vk::DescriptorType::COMBINED_IMAGE_SAMPLER),
            binding(1, vk::DescriptorType::STORAGE_IMAGE),
            binding(2, vk::DescriptorType::STORAGE_IMAGE),
        ];
        let layout_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        // SAFETY: `layout_info` and the bindings it points to are valid.
        self.set_layout = unsafe { device.create_descriptor_set_layout(&layout_info, None) }
            .call("vkCreateDescriptorSetLayout")?;

        let slot_count = u32::try_from(INPUT_CACHE_SLOTS).expect("cache slot count fits u32");
        let pool_sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: slot_count,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_IMAGE,
                descriptor_count: 2 * slot_count,
            },
        ];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(slot_count)
            .pool_sizes(&pool_sizes);
        // SAFETY: `pool_info` is valid.
        self.pool = unsafe { device.create_descriptor_pool(&pool_info, None) }
            .call("vkCreateDescriptorPool")?;
        let set_layouts = [self.set_layout; INPUT_CACHE_SLOTS];
        let allocate_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.pool)
            .set_layouts(&set_layouts);
        // SAFETY: the pool has room for `INPUT_CACHE_SLOTS` sets.
        let allocated = unsafe { device.allocate_descriptor_sets(&allocate_info) }
            .call("vkAllocateDescriptorSets")?;
        self.sets.copy_from_slice(&allocated);

        let planes = [luma, chroma].map(|view| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)]
        });
        let mut writes = Vec::with_capacity(2 * INPUT_CACHE_SLOTS);
        for set in self.sets {
            for binding in [1_u32, 2] {
                writes.push(
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(binding)
                        .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                        .image_info(&planes[binding as usize - 1]),
                );
            }
        }
        // SAFETY: the sets are not in use and the views are valid storage views.
        unsafe { device.update_descriptor_sets(&writes, &[]) };

        let push_constant_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            offset: 0,
            size: PushConstants::SIZE,
        }];
        let pipeline_layout_info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(std::slice::from_ref(&self.set_layout))
            .push_constant_ranges(&push_constant_ranges);
        // SAFETY: `pipeline_layout_info` and what it points to are valid.
        self.pipeline_layout =
            unsafe { device.create_pipeline_layout(&pipeline_layout_info, None) }
                .call("vkCreatePipelineLayout")?;

        let shader = match depth {
            BitDepth::Eight => NV12_SHADER,
            BitDepth::Ten => P010_SHADER,
        };
        let code = ash::util::read_spv(&mut Cursor::new(shader))
            .expect("the checked-in SPIR-V is a whole number of words");
        let module_info = vk::ShaderModuleCreateInfo::default().code(&code);
        // SAFETY: `code` is SPIR-V compiled for Vulkan 1.3.
        let module = unsafe { device.create_shader_module(&module_info, None) }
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
            device.create_compute_pipelines(
                vk::PipelineCache::null(),
                std::slice::from_ref(&pipeline_info),
                None,
            )
        };
        // SAFETY: the module is only needed while the pipeline is created.
        unsafe { device.destroy_shader_module(module, None) };
        self.pipeline = pipelines
            .map_err(|(_, result)| result)
            .call("vkCreateComputePipelines")?[0];
        Ok(())
    }

    /// Marks descriptor slot `slot` stale after its cached input image view is replaced.
    pub(crate) fn invalidate_slot(&mut self, slot: usize) {
        self.bound[slot] = (vk::ImageView::null(), vk::ImageLayout::UNDEFINED);
    }

    /// Records the conversion of `source` into the output picture of `picture` size, coded at
    /// `coded` size, using descriptor cache `slot`. The picture must be in `GENERAL` layout.
    ///
    /// # Safety
    ///
    /// `command_buffer` must be recording on a compute queue, and no submitted command buffer
    /// may still use this converter.
    #[expect(
        clippy::too_many_arguments,
        reason = "descriptor cache slot is paired with the input view"
    )]
    pub(crate) unsafe fn record(
        &mut self,
        device: &ash::Device,
        command_buffer: vk::CommandBuffer,
        slot: usize,
        source: &Source,
        picture: vk::Extent2D,
        alpha: Option<(AlphaBand, bool)>,
        coded: vk::Extent2D,
    ) {
        let set = self.sets[slot];
        if self.bound[slot] != (source.view, source.layout) {
            let source_info = [vk::DescriptorImageInfo::default()
                .sampler(self.sampler)
                .image_view(source.view)
                .image_layout(source.layout)];
            let write = vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&source_info);
            // SAFETY: the caller guarantees the set is idle.
            unsafe {
                device.update_descriptor_sets(std::slice::from_ref(&write), &[]);
            }
            self.bound[slot] = (source.view, source.layout);
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "image sizes are far below f32's integer precision"
        )]
        let push_constants = PushConstants {
            warp: source
                .foveation
                .unwrap_or(Foveation::IDENTITY)
                .shader_warp(),
            source_size: [source.extent.width as f32, source.extent.height as f32],
            picture_max: [
                picture.width.cast_signed() - 1,
                picture.height.cast_signed() - 1,
            ],
            source_max: [
                source.extent.width.cast_signed() - 1,
                source.extent.height.cast_signed() - 1,
            ],
            srgb_source: u32::from(source.srgb),
            resample: u32::from(source.foveation.is_some()),
            alpha_band: alpha.map_or([i32::MAX, 0, 0, 0], |(band, _)| {
                [band.top, band.rows, picture.width / band.scale, band.scale].map(u32::cast_signed)
            }),
            alpha_source: u32::from(alpha.is_some_and(|(_, from_source)| from_source)),
        };
        // SAFETY: the caller guarantees the set is idle and the command buffer is recording.
        unsafe {
            device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline,
            );
            device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[set],
                &[],
            );
            device.cmd_push_constants(
                command_buffer,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &push_constants.to_bytes(),
            );
            // One invocation per chroma sample.
            device.cmd_dispatch(
                command_buffer,
                (coded.width / 2).div_ceil(WORKGROUP_SIZE),
                (coded.height / 2).div_ceil(WORKGROUP_SIZE),
                1,
            );
        }
    }

    /// # Safety
    ///
    /// No submitted command buffer may still use the converter.
    pub(crate) unsafe fn destroy(&self, device: &ash::Device) {
        // SAFETY: the caller guarantees the objects are idle; null handles are ignored.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_pool(self.pool, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_sampler(self.sampler, None);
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
    warp: ShaderWarp,
    source_size: [f32; 2],
    picture_max: [i32; 2],
    source_max: [i32; 2],
    srgb_source: u32,
    resample: u32,
    /// Top row, rows per strip, strip width and scale, or a top of `i32::MAX` without a band.
    alpha_band: [i32; 4],
    alpha_source: u32,
}

impl PushConstants {
    const SIZE: u32 = 100;

    fn to_bytes(&self) -> [u8; Self::SIZE as usize] {
        let mut bytes = [0; Self::SIZE as usize];
        bytes[..ShaderWarp::SIZE].copy_from_slice(&self.warp.to_bytes());
        let words = [
            self.source_size[0].to_ne_bytes(),
            self.source_size[1].to_ne_bytes(),
            self.picture_max[0].to_ne_bytes(),
            self.picture_max[1].to_ne_bytes(),
            self.source_max[0].to_ne_bytes(),
            self.source_max[1].to_ne_bytes(),
            self.srgb_source.to_ne_bytes(),
            self.resample.to_ne_bytes(),
            self.alpha_band[0].to_ne_bytes(),
            self.alpha_band[1].to_ne_bytes(),
            self.alpha_band[2].to_ne_bytes(),
            self.alpha_band[3].to_ne_bytes(),
            self.alpha_source.to_ne_bytes(),
        ];
        for (chunk, word) in bytes[ShaderWarp::SIZE..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(words)
        {
            *chunk = word;
        }
        bytes
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{io::ErrorKind, path::Path, process::Command, slice};

    use ash::vk;
    use kestrel_foveation::{Axis, Foveation};

    use super::{Converter, NV12_SHADER, P010_SHADER, Source};
    use crate::{AlphaBand, BitDepth, Device};

    #[test]
    fn spirv_matches_source() {
        check_spirv("rgb_to_nv12", "rgb_to_nv12.comp", &[], NV12_SHADER);
        check_spirv(
            "rgb_to_p010",
            "rgb_to_nv12.comp",
            &["-DTEN_BIT"],
            P010_SHADER,
        );
    }

    /// Compiles `src/shaders/{source}` with `defines` and checks that the result is
    /// `checked_in`, the contents of `src/shaders/{name}.spv`.
    pub(crate) fn check_spirv(name: &str, source: &str, defines: &[&str], checked_in: &[u8]) {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/shaders")
            .join(source);
        let output =
            std::env::temp_dir().join(format!("kestrel-encode-{name}-{}.spv", std::process::id()));
        let status = match Command::new("glslangValidator")
            .args(["--target-env", "vulkan1.3"])
            .args(defines)
            .arg("-o")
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
            compiled == checked_in,
            "src/shaders/{name}.spv is stale; regenerate it with the command on the constant \
             that includes it"
        );
    }

    struct GpuImage {
        image: vk::Image,
        memory: vk::DeviceMemory,
        view: vk::ImageView,
    }

    struct GpuBuffer {
        buffer: vk::Buffer,
        memory: vk::DeviceMemory,
        mapping: *mut u8,
        size: usize,
    }

    fn alloc_mem(
        device: &Device,
        reqs: vk::MemoryRequirements,
        required: vk::MemoryPropertyFlags,
        preferred: vk::MemoryPropertyFlags,
    ) -> vk::DeviceMemory {
        let idx = device
            .memory_type(reqs.memory_type_bits, required, preferred)
            .expect("matching memory type");
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(idx);
        // SAFETY: info references a valid memory type on this device.
        unsafe { device.device().allocate_memory(&info, None) }.expect("allocate memory")
    }

    fn create_gpu_image(
        device: &Device,
        width: u32,
        height: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> GpuImage {
        let vk_dev = device.device();
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage);
        // SAFETY: valid create info; caller destroys handles.
        unsafe {
            let image = vk_dev.create_image(&info, None).expect("create image");
            let reqs = vk_dev.get_image_memory_requirements(image);
            let memory = alloc_mem(
                device,
                reqs,
                vk::MemoryPropertyFlags::empty(),
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            );
            vk_dev
                .bind_image_memory(image, memory, 0)
                .expect("bind image");
            let view = vk_dev
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                    None,
                )
                .expect("create view");
            GpuImage {
                image,
                memory,
                view,
            }
        }
    }

    fn create_host_buffer(device: &Device, size: usize, usage: vk::BufferUsageFlags) -> GpuBuffer {
        let vk_dev = device.device();
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(usage);
        // SAFETY: valid create info; caller destroys handles.
        unsafe {
            let buffer = vk_dev.create_buffer(&info, None).expect("create buffer");
            let reqs = vk_dev.get_buffer_memory_requirements(buffer);
            let memory = alloc_mem(
                device,
                reqs,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                vk::MemoryPropertyFlags::HOST_CACHED,
            );
            vk_dev
                .bind_buffer_memory(buffer, memory, 0)
                .expect("bind buffer");
            let mapping = vk_dev
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .expect("map buffer")
                .cast::<u8>();
            GpuBuffer {
                buffer,
                memory,
                mapping,
                size,
            }
        }
    }

    struct ConvertCase {
        src_extent: vk::Extent2D,
        picture: vk::Extent2D,
        coded: vk::Extent2D,
        format: vk::Format,
        depth: BitDepth,
        foveation: Option<Foveation>,
        alpha: Option<(AlphaBand, bool)>,
    }

    /// Runs `Converter` on `rgba` pixels, returning `(luma_bytes, chroma_bytes, gpu_times_us)`.
    #[expect(
        clippy::too_many_lines,
        reason = "self-contained Vulkan test harness for converter parity and GPU timing"
    )]
    fn run_converter_gpu(
        device: &Device,
        case: &ConvertCase,
        rgba: &[u8],
        warmup: usize,
        iters: usize,
    ) -> (Vec<u8>, Vec<u8>, Vec<f64>) {
        let vk_dev = device.device();
        let srgb = super::is_srgb(case.format).expect("valid input format");
        let [luma_fmt, chroma_fmt] = case.depth.plane_formats();
        let bytes_per_sample: usize = match case.depth {
            BitDepth::Eight => 1,
            BitDepth::Ten => 2,
        };

        let src_img = create_gpu_image(
            device,
            case.src_extent.width,
            case.src_extent.height,
            case.format,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        );
        let luma_img = create_gpu_image(
            device,
            case.coded.width,
            case.coded.height,
            luma_fmt,
            vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC,
        );
        let chroma_w = case.coded.width / 2;
        let chroma_h = case.coded.height / 2;
        let chroma_img = create_gpu_image(
            device,
            chroma_w,
            chroma_h,
            chroma_fmt,
            vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC,
        );

        let src_buf = create_host_buffer(device, rgba.len(), vk::BufferUsageFlags::TRANSFER_SRC);
        let luma_bytes = case.coded.width as usize * case.coded.height as usize * bytes_per_sample;
        let chroma_bytes = chroma_w as usize * chroma_h as usize * 2 * bytes_per_sample;
        let luma_buf = create_host_buffer(device, luma_bytes, vk::BufferUsageFlags::TRANSFER_DST);
        let chroma_buf =
            create_host_buffer(device, chroma_bytes, vk::BufferUsageFlags::TRANSFER_DST);

        // SAFETY: src_buf is mapped for rgba.len() bytes and idle.
        unsafe {
            slice::from_raw_parts_mut(src_buf.mapping, src_buf.size).copy_from_slice(rgba);
        }

        let mut converter =
            Converter::new(vk_dev, luma_img.view, chroma_img.view, case.depth).expect("converter");

        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };

        // SAFETY: all Vulkan objects live until destroyed after wait_for_fences below.
        unsafe {
            let pool = vk_dev
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(device.compute_queue().family_index),
                    None,
                )
                .expect("command pool");
            let cmd = vk_dev
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .expect("command buffer")[0];
            let fence = vk_dev
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .expect("fence");
            let query_pool = vk_dev
                .create_query_pool(
                    &vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count(2),
                    None,
                )
                .expect("query pool");
            let period = f64::from(
                device
                    .instance()
                    .get_physical_device_properties(device.physical_device())
                    .limits
                    .timestamp_period,
            );

            // Upload source image once.
            vk_dev
                .begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
                .expect("begin upload");
            let to_dst = vk::ImageMemoryBarrier2::default()
                .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .image(src_img.image)
                .subresource_range(range);
            vk_dev.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_dst)),
            );
            let copy_region = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: case.src_extent.width,
                    height: case.src_extent.height,
                    depth: 1,
                });
            vk_dev.cmd_copy_buffer_to_image(
                cmd,
                src_buf.buffer,
                src_img.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[copy_region],
            );
            let to_ro = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COPY)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .image(src_img.image)
                .subresource_range(range);
            vk_dev.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_ro)),
            );
            vk_dev.end_command_buffer(cmd).expect("end upload");
            let cmd_info = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
            let submit = vk::SubmitInfo2::default().command_buffer_infos(&cmd_info);
            device
                .compute_queue()
                .submit(vk_dev, &submit, fence)
                .expect("submit upload");
            vk_dev
                .wait_for_fences(&[fence], true, u64::MAX)
                .expect("wait upload");
            vk_dev.reset_fences(&[fence]).expect("reset upload fence");

            let source = Source {
                view: src_img.view,
                layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                extent: case.src_extent,
                srgb,
                foveation: case.foveation,
            };

            let mut times_us = Vec::with_capacity(iters);
            let total_runs = warmup + iters;
            for run in 0..total_runs {
                vk_dev
                    .begin_command_buffer(
                        cmd,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                    .expect("begin compute");
                vk_dev.cmd_reset_query_pool(cmd, query_pool, 0, 2);
                let out_barriers = [luma_img.image, chroma_img.image].map(|image| {
                    vk::ImageMemoryBarrier2::default()
                        .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                        .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .image(image)
                        .subresource_range(range)
                });
                vk_dev.cmd_pipeline_barrier2(
                    cmd,
                    &vk::DependencyInfo::default().image_memory_barriers(&out_barriers),
                );
                vk_dev.cmd_write_timestamp2(
                    cmd,
                    vk::PipelineStageFlags2::TOP_OF_PIPE,
                    query_pool,
                    0,
                );
                converter.record(
                    vk_dev,
                    cmd,
                    0,
                    &source,
                    case.picture,
                    case.alpha,
                    case.coded,
                );
                vk_dev.cmd_write_timestamp2(
                    cmd,
                    vk::PipelineStageFlags2::COMPUTE_SHADER,
                    query_pool,
                    1,
                );
                if run + 1 == total_runs {
                    let to_src = [luma_img.image, chroma_img.image].map(|image| {
                        vk::ImageMemoryBarrier2::default()
                            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                            .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                            .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
                            .old_layout(vk::ImageLayout::GENERAL)
                            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                            .image(image)
                            .subresource_range(range)
                    });
                    vk_dev.cmd_pipeline_barrier2(
                        cmd,
                        &vk::DependencyInfo::default().image_memory_barriers(&to_src),
                    );
                    let luma_copy = vk::BufferImageCopy::default()
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_extent(vk::Extent3D {
                            width: case.coded.width,
                            height: case.coded.height,
                            depth: 1,
                        });
                    vk_dev.cmd_copy_image_to_buffer(
                        cmd,
                        luma_img.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        luma_buf.buffer,
                        &[luma_copy],
                    );
                    let chroma_copy = vk::BufferImageCopy::default()
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_extent(vk::Extent3D {
                            width: chroma_w,
                            height: chroma_h,
                            depth: 1,
                        });
                    vk_dev.cmd_copy_image_to_buffer(
                        cmd,
                        chroma_img.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        chroma_buf.buffer,
                        &[chroma_copy],
                    );
                }
                vk_dev.end_command_buffer(cmd).expect("end compute");
                let cmd_info = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
                let submit = vk::SubmitInfo2::default().command_buffer_infos(&cmd_info);
                device
                    .compute_queue()
                    .submit(vk_dev, &submit, fence)
                    .expect("submit compute");
                vk_dev
                    .wait_for_fences(&[fence], true, u64::MAX)
                    .expect("wait compute");
                vk_dev.reset_fences(&[fence]).expect("reset compute fence");

                if run >= warmup {
                    let mut ticks = [0_u64; 2];
                    vk_dev
                        .get_query_pool_results(
                            query_pool,
                            0,
                            &mut ticks,
                            vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                        )
                        .expect("timestamps");
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "single dispatch tick delta fits f64"
                    )]
                    let us = ticks[1].saturating_sub(ticks[0]) as f64 * period / 1000.0;
                    times_us.push(us);
                }
            }

            let luma_out = slice::from_raw_parts(luma_buf.mapping, luma_buf.size).to_vec();
            let chroma_out = slice::from_raw_parts(chroma_buf.mapping, chroma_buf.size).to_vec();

            converter.destroy(vk_dev);
            vk_dev.destroy_query_pool(query_pool, None);
            vk_dev.destroy_fence(fence, None);
            vk_dev.destroy_command_pool(pool, None);
            for buf in [src_buf, luma_buf, chroma_buf] {
                vk_dev.destroy_buffer(buf.buffer, None);
                vk_dev.free_memory(buf.memory, None);
            }
            for img in [src_img, luma_img, chroma_img] {
                vk_dev.destroy_image_view(img.view, None);
                vk_dev.destroy_image(img.image, None);
                vk_dev.free_memory(img.memory, None);
            }
            (luma_out, chroma_out, times_us)
        }
    }

    fn synthetic_rgba(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for row in 0..height {
            for col in 0..width {
                let hash = (col.wrapping_mul(2_654_435_761) ^ row.wrapping_mul(40_503))
                    .wrapping_mul(2_246_822_519);
                let noise = hash.to_le_bytes()[2];
                let fine_checker = if (col + row).is_multiple_of(2) {
                    220_u8
                } else {
                    30_u8
                };
                let block = if (col / 17 + row / 19).is_multiple_of(2) {
                    200_u8
                } else {
                    50_u8
                };
                let red = if row < height / 3 {
                    fine_checker
                } else if row < 2 * height / 3 {
                    u8::try_from((col * 255) / width.max(1)).expect("scaled to u8")
                } else {
                    noise
                };
                let green = u8::try_from((row * 255) / height.max(1)).expect("scaled to u8");
                let blue = block;
                let alpha = u8::try_from((col.wrapping_mul(3) ^ row.wrapping_mul(5)) & 0xff)
                    .expect("masked to u8");
                rgba.extend_from_slice(&[red, green, blue, alpha]);
            }
        }
        rgba
    }

    fn srgb_to_linear_f64(c: u8) -> f64 {
        let v = f64::from(c) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    fn linear_to_srgb_f64(v: f64) -> f64 {
        if v < 0.003_130_8 {
            12.92 * v
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    }

    fn sample_bilinear(
        rgba: &[u8],
        width: usize,
        height: usize,
        srgb: bool,
        bgra: bool,
        coord_u: f64,
        coord_v: f64,
    ) -> [f64; 4] {
        #[expect(clippy::cast_precision_loss, reason = "image dims fit f64")]
        let (fx, fy) = (coord_u * width as f64 - 0.5, coord_v * height as f64 - 0.5);
        let x0 = fx.floor();
        let y0 = fy.floor();
        let tx = fx - x0;
        let ty = fy - y0;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "clamped to valid image index"
        )]
        let clamp_idx = |coord: f64, max: usize| coord.clamp(0.0, (max - 1) as f64) as usize;
        let (ix0, ix1) = (clamp_idx(x0, width), clamp_idx(x0 + 1.0, width));
        let (iy0, iy1) = (clamp_idx(y0, height), clamp_idx(y0 + 1.0, height));
        let load = |ix: usize, iy: usize| -> [f64; 4] {
            let off = (iy * width + ix) * 4;
            let (red, green, blue, alpha) = if bgra {
                (rgba[off + 2], rgba[off + 1], rgba[off], rgba[off + 3])
            } else {
                (rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3])
            };
            if srgb {
                [
                    srgb_to_linear_f64(red),
                    srgb_to_linear_f64(green),
                    srgb_to_linear_f64(blue),
                    f64::from(alpha) / 255.0,
                ]
            } else {
                [
                    f64::from(red) / 255.0,
                    f64::from(green) / 255.0,
                    f64::from(blue) / 255.0,
                    f64::from(alpha) / 255.0,
                ]
            }
        };
        let c00 = load(ix0, iy0);
        let c10 = load(ix1, iy0);
        let c01 = load(ix0, iy1);
        let c11 = load(ix1, iy1);
        let mut out = [0.0; 4];
        for i in 0..4 {
            let top = c00[i] * (1.0 - tx) + c10[i] * tx;
            let bot = c01[i] * (1.0 - tx) + c11[i] * tx;
            out[i] = top * (1.0 - ty) + bot * ty;
        }
        out
    }

    #[expect(
        clippy::too_many_lines,
        reason = "CPU reference mirrors the full rgb_to_nv12 shader"
    )]
    fn cpu_reference_convert(case: &ConvertCase, rgba: &[u8]) -> (Vec<u16>, Vec<u16>) {
        let srgb = super::is_srgb(case.format).expect("format");
        let bgra = matches!(
            case.format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
        );
        let code_max = match case.depth {
            BitDepth::Eight => 255.0_f64,
            BitDepth::Ten => 1023.0_f64,
        };
        let quantize = |v: f64, offset: f64| -> u16 {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to 0..=1023"
            )]
            let q = (v * code_max + offset).round().clamp(0.0, code_max) as u16;
            q
        };
        let warp = case.foveation.unwrap_or(Foveation::IDENTITY);
        let (sw, sh) = (
            case.src_extent.width as usize,
            case.src_extent.height as usize,
        );
        let (pw, ph) = (case.picture.width, case.picture.height);
        let (cw, ch) = (case.coded.width, case.coded.height);
        let picture_area = |enc_x: f64, enc_y: f64, size: f64| -> [f64; 4] {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "normalized image coordinates match f32 shader math"
            )]
            let (nx, ny) = (
                (enc_x / f64::from(pw)) as f32,
                (enc_y / f64::from(ph)) as f32,
            );
            let sx = f64::from(warp.x.source_of(nx)) * f64::from(case.src_extent.width);
            let sy = f64::from(warp.y.source_of(ny)) * f64::from(case.src_extent.height);
            let fx = f64::from(warp.x.source_span(nx)) * f64::from(case.src_extent.width) * size
                / f64::from(pw);
            let fy = f64::from(warp.y.source_span(ny)) * f64::from(case.src_extent.height) * size
                / f64::from(ph);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to 1..=8"
            )]
            let taps_x = (fx - 1e-3).ceil().clamp(1.0, 8.0) as usize;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to 1..=8"
            )]
            let taps_y = (fy - 1e-3).ceil().clamp(1.0, 8.0) as usize;
            #[expect(clippy::cast_precision_loss, reason = "taps <= 8")]
            let step_x = fx / taps_x as f64;
            #[expect(clippy::cast_precision_loss, reason = "taps <= 8")]
            let step_y = fy / taps_y as f64;
            let first_x = sx - 0.5 * fx + 0.5 * step_x;
            let first_y = sy - 0.5 * fy + 0.5 * step_y;
            let mut sum = [0.0; 4];
            for tap_y in 0..taps_y {
                for tap_x in 0..taps_x {
                    #[expect(clippy::cast_precision_loss, reason = "tap <= 8")]
                    let u = (first_x + tap_x as f64 * step_x) / f64::from(case.src_extent.width);
                    #[expect(clippy::cast_precision_loss, reason = "tap <= 8")]
                    let v = (first_y + tap_y as f64 * step_y) / f64::from(case.src_extent.height);
                    let c = sample_bilinear(rgba, sw, sh, srgb, bgra, u, v);
                    for i in 0..4 {
                        sum[i] += c[i];
                    }
                }
            }
            #[expect(clippy::cast_precision_loss, reason = "taps <= 64")]
            let inv = 1.0 / (taps_x * taps_y) as f64;
            sum.map(|v| v * inv)
        };

        let mut luma = vec![0_u16; cw as usize * ch as usize];
        let mut chroma = vec![0_u16; (cw / 2) as usize * (ch / 2) as usize * 2];
        let band_top = case.alpha.map_or(u32::MAX, |(b, _)| b.top);
        let chroma_offset = f64::midpoint(code_max, 1.0);

        for cy in 0..(ch / 2) {
            for cx in 0..(cw / 2) {
                let c_idx = (cy as usize * (cw / 2) as usize + cx as usize) * 2;
                if 2 * cy + 2 >= band_top {
                    let (band, from_source) = case.alpha.expect("alpha band present");
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let lx = 2 * cx + dx;
                            let ly = 2 * cy + dy;
                            let val = if from_source {
                                let strip_w = pw / band.scale;
                                let strip = (lx / strip_w).min(band.scale - 1);
                                let tx = (lx - strip * strip_w).min(strip_w - 1);
                                let ty = strip * band.rows
                                    + ly.saturating_sub(band.top).min(band.rows - 1);
                                let bx = ((f64::from(tx) + 0.5) * f64::from(band.scale))
                                    .min(f64::from(pw));
                                let by = ((f64::from(ty) + 0.5) * f64::from(band.scale))
                                    .min(f64::from(ph));
                                picture_area(bx, by, f64::from(band.scale))[3]
                            } else {
                                1.0
                            };
                            luma[ly as usize * cw as usize + lx as usize] = quantize(val, 0.0);
                        }
                    }
                    let neutral = quantize(0.0, chroma_offset);
                    chroma[c_idx] = neutral;
                    chroma[c_idx + 1] = neutral;
                    continue;
                }

                let mut blue_sum = 0.0;
                let mut red_sum = 0.0;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let lx = 2 * cx + dx;
                        let ly = 2 * cy + dy;
                        let mut rgb = if case.foveation.is_none() {
                            let sx = lx.min(case.src_extent.width - 1) as usize;
                            let sy = ly.min(case.src_extent.height - 1) as usize;
                            let off = (sy * sw + sx) * 4;
                            let (red, green, blue) = if bgra {
                                (rgba[off + 2], rgba[off + 1], rgba[off])
                            } else {
                                (rgba[off], rgba[off + 1], rgba[off + 2])
                            };
                            if srgb {
                                [
                                    srgb_to_linear_f64(red),
                                    srgb_to_linear_f64(green),
                                    srgb_to_linear_f64(blue),
                                ]
                            } else {
                                [
                                    f64::from(red) / 255.0,
                                    f64::from(green) / 255.0,
                                    f64::from(blue) / 255.0,
                                ]
                            }
                        } else {
                            let c = picture_area(
                                f64::from(lx.min(pw - 1)) + 0.5,
                                f64::from(ly.min(ph - 1)) + 0.5,
                                1.0,
                            );
                            [c[0], c[1], c[2]]
                        };
                        if srgb {
                            rgb = rgb.map(linear_to_srgb_f64);
                        }
                        let y = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
                        luma[ly as usize * cw as usize + lx as usize] = quantize(y, 0.0);
                        blue_sum += (rgb[2] - y) / 1.8556;
                        red_sum += (rgb[0] - y) / 1.5748;
                    }
                }
                chroma[c_idx] = quantize(blue_sum / 4.0, chroma_offset);
                chroma[c_idx + 1] = quantize(red_sum / 4.0, chroma_offset);
            }
        }
        (luma, chroma)
    }

    fn decode_plane(bytes: &[u8], depth: BitDepth) -> Vec<u16> {
        match depth {
            BitDepth::Eight => bytes.iter().map(|&b| u16::from(b)).collect(),
            BitDepth::Ten => bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&chunk| {
                    let raw = u16::from_le_bytes(chunk);
                    assert_eq!(raw & 0x3f, 0, "P010 low 6 bits must be zero");
                    raw >> 6
                })
                .collect(),
        }
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan compute; run in --release with -- --ignored --nocapture"]
    #[expect(
        clippy::too_many_lines,
        reason = "lists all GPU converter benchmark cases in one table"
    )]
    fn bench_gpu_converter() {
        let device = Device::new().expect("Vulkan device");
        let full = vk::Extent2D {
            width: 2160,
            height: 2160,
        };
        let rgba = synthetic_rgba(full.width, full.height);
        let fov_med = Foveation {
            x: Axis::aligned(2160, 1620, 0.42, 0.15),
            y: Axis::aligned(2160, 1620, 0.52, 0.15),
        };
        let fov_strong = Foveation {
            x: Axis::aligned(2160, 1512, 0.35, 0.15),
            y: Axis::aligned(2160, 1512, 0.65, 0.15),
        };
        let fov_extreme = Foveation {
            x: Axis::aligned(2160, 1080, 0.5, 0.10),
            y: Axis::aligned(2160, 1080, 0.5, 0.10),
        };
        let alpha2 = AlphaBand {
            scale: 2,
            top: (1512_u32 + 4).next_multiple_of(16),
            rows: 1512_u32.div_ceil(2).div_ceil(2).next_multiple_of(2),
        };

        let cases = [
            (
                "nv12_2160_native_unorm",
                ConvertCase {
                    src_extent: full,
                    picture: full,
                    coded: vk::Extent2D {
                        width: 2176,
                        height: 2160,
                    },
                    format: vk::Format::R8G8B8A8_UNORM,
                    depth: BitDepth::Eight,
                    foveation: None,
                    alpha: None,
                },
            ),
            (
                "nv12_2160_native_srgb",
                ConvertCase {
                    src_extent: full,
                    picture: full,
                    coded: vk::Extent2D {
                        width: 2176,
                        height: 2160,
                    },
                    format: vk::Format::R8G8B8A8_SRGB,
                    depth: BitDepth::Eight,
                    foveation: None,
                    alpha: None,
                },
            ),
            (
                "nv12_2160_to_1620_fov_unorm",
                ConvertCase {
                    src_extent: full,
                    picture: vk::Extent2D {
                        width: 1620,
                        height: 1620,
                    },
                    coded: vk::Extent2D {
                        width: 1664,
                        height: 1632,
                    },
                    format: vk::Format::R8G8B8A8_UNORM,
                    depth: BitDepth::Eight,
                    foveation: Some(fov_med),
                    alpha: None,
                },
            ),
            (
                "nv12_2160_to_1620_fov_srgb",
                ConvertCase {
                    src_extent: full,
                    picture: vk::Extent2D {
                        width: 1620,
                        height: 1620,
                    },
                    coded: vk::Extent2D {
                        width: 1664,
                        height: 1632,
                    },
                    format: vk::Format::B8G8R8A8_SRGB,
                    depth: BitDepth::Eight,
                    foveation: Some(fov_med),
                    alpha: None,
                },
            ),
            (
                "nv12_2160_to_1512_fov_srgb_alpha2",
                ConvertCase {
                    src_extent: full,
                    picture: vk::Extent2D {
                        width: 1512,
                        height: 1512,
                    },
                    coded: vk::Extent2D {
                        width: 1536,
                        height: (alpha2.top + alpha2.rows).next_multiple_of(16),
                    },
                    format: vk::Format::R8G8B8A8_SRGB,
                    depth: BitDepth::Eight,
                    foveation: Some(fov_strong),
                    alpha: Some((alpha2, true)),
                },
            ),
            (
                "p010_2160_to_1512_fov_srgb",
                ConvertCase {
                    src_extent: full,
                    picture: vk::Extent2D {
                        width: 1512,
                        height: 1512,
                    },
                    coded: vk::Extent2D {
                        width: 1536,
                        height: 1520,
                    },
                    format: vk::Format::R8G8B8A8_SRGB,
                    depth: BitDepth::Ten,
                    foveation: Some(fov_strong),
                    alpha: None,
                },
            ),
            (
                "nv12_2160_to_1080_fov_extreme_unorm",
                ConvertCase {
                    src_extent: full,
                    picture: vk::Extent2D {
                        width: 1080,
                        height: 1080,
                    },
                    coded: vk::Extent2D {
                        width: 1088,
                        height: 1088,
                    },
                    format: vk::Format::R8G8B8A8_UNORM,
                    depth: BitDepth::Eight,
                    foveation: Some(fov_extreme),
                    alpha: None,
                },
            ),
        ];

        println!("\n=== Pure Converter GPU Compute Timings (200 iters) ===");
        for (name, case) in &cases {
            let (_, _, mut times) = run_converter_gpu(&device, case, &rgba, 20, 200);
            times.sort_by(f64::total_cmp);
            #[expect(clippy::cast_precision_loss, reason = "sample count is 200")]
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            let p50 = times[(times.len() - 1) * 50 / 100];
            let p99 = times[(times.len() - 1) * 99 / 100];
            let min = times[0];
            println!(
                "  {name:<36} min {min:6.2} us | mean {mean:6.2} | p50 {p50:6.2} | p99 {p99:6.2}"
            );
        }
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan compute; run with -- --ignored --nocapture"]
    #[expect(
        clippy::too_many_lines,
        reason = "lists all GPU converter parity cases in one table"
    )]
    fn converter_pixel_parity() {
        let device = Device::new().expect("Vulkan device");
        let src = vk::Extent2D {
            width: 320,
            height: 256,
        };
        let rgba = synthetic_rgba(src.width, src.height);
        let fov = Foveation {
            x: Axis::aligned(320, 224, 0.42, 0.15),
            y: Axis::aligned(256, 176, 0.56, 0.15),
        };
        let fov_extreme = Foveation {
            x: Axis::aligned(320, 160, 0.35, 0.10),
            y: Axis::aligned(256, 128, 0.65, 0.10),
        };
        let alpha2 = AlphaBand {
            scale: 2,
            top: (176_u32 + 4).next_multiple_of(16),
            rows: 176_u32.div_ceil(2).div_ceil(2).next_multiple_of(2),
        };
        let alpha4 = AlphaBand {
            scale: 4,
            top: (176_u32 + 4).next_multiple_of(16),
            rows: 176_u32.div_ceil(4).div_ceil(4).next_multiple_of(2),
        };

        let cases = [
            (
                "nv12_native_unorm",
                ConvertCase {
                    src_extent: src,
                    picture: src,
                    coded: vk::Extent2D {
                        width: 336,
                        height: 272,
                    },
                    format: vk::Format::R8G8B8A8_UNORM,
                    depth: BitDepth::Eight,
                    foveation: None,
                    alpha: None,
                },
                1_u16,
            ),
            (
                "nv12_fov_unorm",
                ConvertCase {
                    src_extent: src,
                    picture: vk::Extent2D {
                        width: 224,
                        height: 176,
                    },
                    coded: vk::Extent2D {
                        width: 256,
                        height: 192,
                    },
                    format: vk::Format::R8G8B8A8_UNORM,
                    depth: BitDepth::Eight,
                    foveation: Some(fov),
                    alpha: None,
                },
                1_u16,
            ),
            (
                "nv12_fov_srgb_alpha2",
                ConvertCase {
                    src_extent: src,
                    picture: vk::Extent2D {
                        width: 224,
                        height: 176,
                    },
                    coded: vk::Extent2D {
                        width: 256,
                        height: (alpha2.top + alpha2.rows).next_multiple_of(16),
                    },
                    format: vk::Format::B8G8R8A8_SRGB,
                    depth: BitDepth::Eight,
                    foveation: Some(fov),
                    alpha: Some((alpha2, true)),
                },
                1_u16,
            ),
            (
                "nv12_fov_unorm_alpha4",
                ConvertCase {
                    src_extent: src,
                    picture: vk::Extent2D {
                        width: 224,
                        height: 176,
                    },
                    coded: vk::Extent2D {
                        width: 256,
                        height: (alpha4.top + alpha4.rows).next_multiple_of(16),
                    },
                    format: vk::Format::R8G8B8A8_UNORM,
                    depth: BitDepth::Eight,
                    foveation: Some(fov),
                    alpha: Some((alpha4, true)),
                },
                1_u16,
            ),
            (
                "p010_fov_srgb",
                ConvertCase {
                    src_extent: src,
                    picture: vk::Extent2D {
                        width: 224,
                        height: 176,
                    },
                    coded: vk::Extent2D {
                        width: 256,
                        height: 192,
                    },
                    format: vk::Format::R8G8B8A8_SRGB,
                    depth: BitDepth::Ten,
                    foveation: Some(fov),
                    alpha: None,
                },
                2_u16,
            ),
            (
                "nv12_fov_extreme_unorm",
                ConvertCase {
                    src_extent: src,
                    picture: vk::Extent2D {
                        width: 160,
                        height: 128,
                    },
                    coded: vk::Extent2D {
                        width: 192,
                        height: 144,
                    },
                    format: vk::Format::R8G8B8A8_UNORM,
                    depth: BitDepth::Eight,
                    foveation: Some(fov_extreme),
                    alpha: None,
                },
                1_u16,
            ),
        ];

        for (name, case, max_allowed) in &cases {
            let (gpu_luma_raw, gpu_chroma_raw, _) = run_converter_gpu(&device, case, &rgba, 0, 1);
            let gpu_luma = decode_plane(&gpu_luma_raw, case.depth);
            let gpu_chroma = decode_plane(&gpu_chroma_raw, case.depth);
            let (ref_luma, ref_chroma) = cpu_reference_convert(case, &rgba);

            let max_luma = gpu_luma
                .iter()
                .zip(&ref_luma)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            let max_chroma = gpu_chroma
                .iter()
                .zip(&ref_chroma)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            let mismatch_luma = gpu_luma
                .iter()
                .zip(&ref_luma)
                .filter(|&(&a, &b)| a != b)
                .count();
            println!(
                "  [parity] {name:<26} max_luma_diff={max_luma} max_chroma_diff={max_chroma} \
                 nonzero_luma={mismatch_luma}/{}",
                gpu_luma.len()
            );
            assert!(
                max_luma <= *max_allowed,
                "{name}: luma max diff {max_luma} > {max_allowed}"
            );
            assert!(
                max_chroma <= *max_allowed,
                "{name}: chroma max diff {max_chroma} > {max_allowed}"
            );
        }
    }
}
