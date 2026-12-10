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
const WORKGROUP_SIZE: u32 = 8;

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
    /// Frame counter for the diagnostic tear-probe strip, when enabled.
    pub tear_probe: Option<u32>,
}

/// The pipeline and its descriptor set, bound to one NV12 or P010 picture.
pub(crate) struct Converter {
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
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
            set: vk::DescriptorSet::null(),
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

        let pool_sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 1,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_IMAGE,
                descriptor_count: 2,
            },
        ];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(1)
            .pool_sizes(&pool_sizes);
        // SAFETY: `pool_info` is valid.
        self.pool = unsafe { device.create_descriptor_pool(&pool_info, None) }
            .call("vkCreateDescriptorPool")?;
        let set_layouts = [self.set_layout];
        let allocate_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.pool)
            .set_layouts(&set_layouts);
        // SAFETY: the pool has room for this one set.
        self.set = unsafe { device.allocate_descriptor_sets(&allocate_info) }
            .call("vkAllocateDescriptorSets")?[0];

        let planes = [luma, chroma].map(|view| {
            [vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)]
        });
        let writes = [1, 2].map(|binding| {
            vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&planes[binding as usize - 1])
        });
        // SAFETY: the set is not in use and the views are valid storage views.
        unsafe { device.update_descriptor_sets(&writes, &[]) };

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

    /// Records the conversion of `source` into the output picture of `picture` size, coded at
    /// `coded` size. The picture must be in `GENERAL` layout.
    ///
    /// # Safety
    ///
    /// `command_buffer` must be recording on a compute queue, and no submitted command buffer
    /// may still use this converter.
    pub(crate) unsafe fn record(
        &self,
        device: &ash::Device,
        command_buffer: vk::CommandBuffer,
        source: &Source,
        picture: vk::Extent2D,
        alpha: Option<(AlphaBand, bool)>,
        coded: vk::Extent2D,
    ) {
        let source_info = [vk::DescriptorImageInfo::default()
            .sampler(self.sampler)
            .image_view(source.view)
            .image_layout(source.layout)];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(self.set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&source_info);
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
            tear_probe: encode_tear_probe(source.tear_probe),
        };
        // SAFETY: the caller guarantees the set is idle and the command buffer is recording.
        unsafe {
            device.update_descriptor_sets(std::slice::from_ref(&write), &[]);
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
                &[self.set],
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
    /// Zero when disabled, or `(frame & 0x7fff_ffff) + 1` so `tear_probe - 1` is the counter.
    tear_probe: u32,
}

fn encode_tear_probe(frame: Option<u32>) -> u32 {
    frame.map_or(0, |counter| (counter & 0x7fff_ffff) + 1)
}

impl PushConstants {
    const SIZE: u32 = 104;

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
            self.tear_probe.to_ne_bytes(),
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
    use std::{io::ErrorKind, path::Path, process::Command};

    use super::{Foveation, NV12_SHADER, P010_SHADER, PushConstants, encode_tear_probe};

    #[test]
    fn push_constants_pack_tear_probe() {
        assert_eq!(PushConstants::SIZE, 104);
        assert_eq!(encode_tear_probe(None), 0);
        assert_eq!(encode_tear_probe(Some(0)), 1);
        assert_eq!(encode_tear_probe(Some(15)), 16);
        let wrapped = encode_tear_probe(Some(u32::MAX));
        assert_ne!(wrapped, 0);
        assert_eq!((wrapped - 1) & 15, 15);

        let constants = PushConstants {
            warp: Foveation::IDENTITY.shader_warp(),
            source_size: [1920.0, 1080.0],
            picture_max: [1919, 1079],
            source_max: [1919, 1079],
            srgb_source: 1,
            resample: 0,
            alpha_band: [i32::MAX, 0, 0, 0],
            alpha_source: 0,
            tear_probe: encode_tear_probe(Some(7)),
        };
        let bytes = constants.to_bytes();
        assert_eq!(bytes.len(), 104);
        assert_eq!(bytes[100..104], 8u32.to_ne_bytes());
    }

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
}
