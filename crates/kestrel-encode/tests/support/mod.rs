//! Helpers shared by the GPU tests and the `quality` example.

use std::{slice, sync::Arc};

use ash::vk;
use kestrel_encode::{BitDepth, Device, InputImage};

/// BT.709 Y', Pb and Pr of an 8-bit RGB pixel, each component in 0..1 or -0.5..0.5.
pub fn bt709(pixel: &[u8]) -> (f64, f64, f64) {
    let [r, g, b] = [pixel[0], pixel[1], pixel[2]].map(|value| f64::from(value) / 255.0);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    (y, (b - y) / 1.8556, (r - y) / 1.5748)
}

/// The largest code at `depth`.
pub fn code_max(depth: BitDepth) -> f64 {
    match depth {
        BitDepth::Eight => 255.0,
        BitDepth::Ten => 1023.0,
    }
}

/// The full range code of `value * max + offset` (ITU-T H.273), clamped to the code range.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=1023 first"
)]
fn code(value: f64, offset: f64, max: f64) -> u16 {
    (value * max + offset).round().clamp(0.0, max) as u16
}

/// Planar YUV 4:2:0 codes, BT.709 full range at `depth`, of `width` by `height` RGBA pixels, as
/// the encoder's conversion shader computes them: each chroma sample is the mean of a 2x2
/// block's. Both sides must be even.
pub fn yuv420_codes(rgba: &[u8], width: usize, height: usize, depth: BitDepth) -> Vec<u16> {
    let max = code_max(depth);
    let chroma_offset = f64::midpoint(max, 1.0);
    let mut yuv = Vec::with_capacity(width * height * 3 / 2);
    yuv.extend(
        rgba.as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| code(bt709(pixel).0, 0.0, max)),
    );
    let mut cr = Vec::with_capacity(width * height / 4);
    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(2) {
            let (mut blue, mut red) = (0.0, 0.0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let offset = ((y + dy) * width + x + dx) * 4;
                let (_, pb, pr) = bt709(&rgba[offset..offset + 4]);
                blue += pb / 4.0;
                red += pr / 4.0;
            }
            yuv.push(code(blue, chroma_offset, max));
            cr.push(code(red, chroma_offset, max));
        }
    }
    yuv.extend_from_slice(&cr);
    yuv
}

/// Codes as ffmpeg's raw `yuv420p` at 8 bits or `yuv420p10le` at 10.
pub fn to_bytes(codes: &[u16], depth: BitDepth) -> Vec<u8> {
    match depth {
        BitDepth::Eight => codes
            .iter()
            .map(|&code| u8::try_from(code).expect("8-bit codes fit in a byte"))
            .collect(),
        BitDepth::Ten => codes.iter().flat_map(|code| code.to_le_bytes()).collect(),
    }
}

/// ffmpeg's name of the raw planar format [`to_bytes`] writes.
pub fn raw_pix_fmt(depth: BitDepth) -> &'static str {
    match depth {
        BitDepth::Eight => "yuv420p",
        BitDepth::Ten => "yuv420p10le",
    }
}

/// A sampled RGBA image on the device and the staging buffer that fills it.
pub struct Upload {
    device: Arc<Device>,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    staging: vk::Buffer,
    staging_memory: vk::DeviceMemory,
    mapping: *mut u8,
    pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    format: vk::Format,
    extent: vk::Extent2D,
}

impl Upload {
    /// Creates a `width` by `height` image of `format`, which has 4 bytes per pixel.
    pub fn new(device: &Arc<Device>, width: u32, height: u32, format: vk::Format) -> Self {
        let vk_device = device.device();
        let size = u64::from(width) * u64::from(height) * 4;
        let extent = vk::Extent3D {
            width,
            height,
            depth: 1,
        };
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(extent)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST);
        let buffer_info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC);
        // SAFETY: valid create infos on a live device; the objects are destroyed in `drop`.
        unsafe {
            let image = vk_device
                .create_image(&image_info, None)
                .expect("create image");
            let requirements = vk_device.get_image_memory_requirements(image);
            let image_memory =
                allocate(device, requirements, vk::MemoryPropertyFlags::DEVICE_LOCAL);
            vk_device
                .bind_image_memory(image, image_memory, 0)
                .expect("bind image memory");

            let staging = vk_device
                .create_buffer(&buffer_info, None)
                .expect("create buffer");
            let requirements = vk_device.get_buffer_memory_requirements(staging);
            let staging_memory = allocate(
                device,
                requirements,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            );
            vk_device
                .bind_buffer_memory(staging, staging_memory, 0)
                .expect("bind buffer memory");
            let mapping = vk_device
                .map_memory(
                    staging_memory,
                    0,
                    vk::WHOLE_SIZE,
                    vk::MemoryMapFlags::empty(),
                )
                .expect("map staging memory")
                .cast::<u8>();

            let pool = vk_device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(device.compute_queue().family_index),
                    None,
                )
                .expect("create command pool");
            let command_buffer = vk_device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .expect("allocate command buffer")[0];
            let fence = vk_device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .expect("create fence");
            Self {
                device: Arc::clone(device),
                image,
                image_memory,
                staging,
                staging_memory,
                mapping,
                pool,
                command_buffer,
                fence,
                format,
                extent: vk::Extent2D { width, height },
            }
        }
    }

    /// The staging memory: rows of the image's pixels, tightly packed.
    pub fn pixels(&mut self) -> &mut [u8] {
        let size = self.extent.width as usize * self.extent.height as usize * 4;
        // SAFETY: the mapping covers `size` bytes and the previous copy has completed.
        unsafe { slice::from_raw_parts_mut(self.mapping, size) }
    }

    /// Copies the staging memory into the image and waits for the copy.
    pub fn copy(&mut self) {
        let device = self.device.device();
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let to_transfer = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(self.image)
            .subresource_range(range);
        let to_shader = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(self.image)
            .subresource_range(range);
        let vk::Extent2D { width, height } = self.extent;
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            });
        // SAFETY: the command buffer is idle; the objects are live.
        unsafe {
            device
                .begin_command_buffer(self.command_buffer, &vk::CommandBufferBeginInfo::default())
                .expect("begin command buffer");
            device.cmd_pipeline_barrier2(
                self.command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_transfer)),
            );
            device.cmd_copy_buffer_to_image(
                self.command_buffer,
                self.staging,
                self.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
            device.cmd_pipeline_barrier2(
                self.command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_shader)),
            );
            device
                .end_command_buffer(self.command_buffer)
                .expect("end command buffer");
        }
        let commands = [vk::CommandBufferSubmitInfo::default().command_buffer(self.command_buffer)];
        let submit = vk::SubmitInfo2::default().command_buffer_infos(&commands);
        let queue = self.device.compute_queue();
        let mut result = Ok(());
        queue.lock.with_queue(&mut || {
            // SAFETY: the lock is held and the submission's objects are live.
            result =
                unsafe { device.queue_submit2(queue.handle, slice::from_ref(&submit), self.fence) };
        });
        result.expect("submit upload");
        // SAFETY: the fence belongs to this device.
        unsafe {
            device
                .wait_for_fences(&[self.fence], true, u64::MAX)
                .expect("wait for upload");
            device.reset_fences(&[self.fence]).expect("reset fence");
        }
    }

    /// The image as the encoder's input, once copied.
    pub fn input(&self) -> InputImage {
        InputImage {
            image: self.image,
            format: self.format,
            extent: self.extent,
            array_layer: 0,
            layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            wait: None,
            foveation: None,
            alpha: false,
            qp_ramp: None,
            tear_probe: None,
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let device = self.device.device();
        // SAFETY: the last copy was waited for and the encoder has finished reading the image.
        unsafe {
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.pool, None);
            device.destroy_buffer(self.staging, None);
            device.free_memory(self.staging_memory, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.image_memory, None);
        }
    }
}

fn allocate(
    device: &Device,
    requirements: vk::MemoryRequirements,
    flags: vk::MemoryPropertyFlags,
) -> vk::DeviceMemory {
    // SAFETY: the physical device belongs to the instance.
    let properties = unsafe {
        device
            .instance()
            .get_physical_device_memory_properties(device.physical_device())
    };
    let memory_type = (0..properties.memory_type_count)
        .find(|&index| {
            requirements.memory_type_bits & (1 << index) != 0
                && properties.memory_types[index as usize]
                    .property_flags
                    .contains(flags)
        })
        .expect("a memory type with the requested flags");
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type);
    // SAFETY: `info` names a memory type of this device.
    unsafe { device.device().allocate_memory(&info, None) }.expect("allocate memory")
}
