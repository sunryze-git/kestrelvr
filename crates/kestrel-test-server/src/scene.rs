//! Moving test content on the GPU. Each eye has a canvas image, uploaded
//! once, that repeats every [`PERIOD`] pixels in both directions. A frame is
//! one image copy of an eye-sized window of the canvas at a moving offset,
//! so the content scrolls without CPU work per frame.

use std::slice;
use std::sync::Arc;

use ash::vk;
use kestrel_encode::{Device, InputImage};
use kestrel_transport::Eye;

use crate::Error;

/// The pattern repeats after this many pixels.
pub const PERIOD: u32 = 512;

const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// One eye's canvas and the encoder input image it is copied into.
pub struct EyeScene {
    device: Arc<Device>,
    extent: vk::Extent2D,
    canvas: (vk::Image, vk::DeviceMemory),
    target: (vk::Image, vk::DeviceMemory),
    pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
}

impl std::fmt::Debug for EyeScene {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EyeScene")
            .field("extent", &self.extent)
            .finish_non_exhaustive()
    }
}

impl EyeScene {
    /// Draws `eye`'s canvas for `width` by `height` frames and uploads it.
    pub fn new(device: &Arc<Device>, eye: Eye, width: u32, height: u32) -> Result<Self, Error> {
        let vk_device = device.device();
        let extent = vk::Extent2D { width, height };
        let canvas_extent = vk::Extent2D {
            width: width + PERIOD,
            height: height + PERIOD,
        };
        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(device.compute_queue().family_index);
        // SAFETY: valid create infos on a live device. `Drop` destroys what
        // `scene` holds; a failure here leaks objects of a device that is
        // about to be dropped.
        let mut scene = unsafe {
            let pool = vk_device
                .create_command_pool(&pool_info, None)
                .map_err(vulkan("vkCreateCommandPool"))?;
            let command_buffer = vk_device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .map_err(vulkan("vkAllocateCommandBuffers"))?[0];
            let fence = vk_device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .map_err(vulkan("vkCreateFence"))?;
            Self {
                device: Arc::clone(device),
                extent,
                canvas: create_image(
                    device,
                    canvas_extent,
                    vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC,
                )?,
                target: create_image(
                    device,
                    extent,
                    vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
                )?,
                pool,
                command_buffer,
                fence,
            }
        };
        scene.upload(&draw_canvas(eye, canvas_extent), canvas_extent)?;
        Ok(scene)
    }

    /// Copies the window at `offset`, each coordinate below [`PERIOD`], into
    /// the encoder input image and waits for the copy.
    pub fn render(&mut self, offset: (u32, u32)) -> Result<InputImage, Error> {
        let region = vk::ImageCopy::default()
            .src_subresource(COLOR_LAYER)
            .src_offset(vk::Offset3D {
                x: i32::try_from(offset.0 % PERIOD).unwrap_or(0),
                y: i32::try_from(offset.1 % PERIOD).unwrap_or(0),
                z: 0,
            })
            .dst_subresource(COLOR_LAYER)
            .extent(vk::Extent3D {
                width: self.extent.width,
                height: self.extent.height,
                depth: 1,
            });
        let (target, canvas) = (self.target.0, self.canvas.0);
        self.submit(|device, commands| {
            let to_copy = barrier(
                target,
                (
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                ),
                (
                    vk::PipelineStageFlags2::ALL_COMMANDS,
                    vk::AccessFlags2::NONE,
                ),
                (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_WRITE,
                ),
            );
            let to_shader = barrier(
                target,
                (
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                ),
                (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_WRITE,
                ),
                (
                    vk::PipelineStageFlags2::COMPUTE_SHADER,
                    vk::AccessFlags2::SHADER_SAMPLED_READ,
                ),
            );
            // SAFETY: the command buffer is recording and both images are
            // live; the canvas stays in TRANSFER_SRC_OPTIMAL after upload.
            unsafe {
                device.cmd_pipeline_barrier2(
                    commands,
                    &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_copy)),
                );
                device.cmd_copy_image(
                    commands,
                    canvas,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    target,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
                device.cmd_pipeline_barrier2(
                    commands,
                    &vk::DependencyInfo::default()
                        .image_memory_barriers(slice::from_ref(&to_shader)),
                );
            }
        })?;
        Ok(InputImage {
            image: target,
            format: FORMAT,
            extent: self.extent,
            array_layer: 0,
            layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            wait: None,
            foveation: None,
            alpha: false,
            qp_ramp: None,
            tear_probe: None,
        })
    }

    /// Fills the canvas from `pixels` through a staging buffer and leaves
    /// it in `TRANSFER_SRC_OPTIMAL`.
    fn upload(&mut self, pixels: &[u8], extent: vk::Extent2D) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let vk_device = device.device();
        let buffer_info = vk::BufferCreateInfo::default()
            .size(pixels.len() as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC);
        // SAFETY: a valid create info; the buffer and its memory are freed
        // below after the copy has completed.
        let (staging, memory) = unsafe {
            let staging = vk_device
                .create_buffer(&buffer_info, None)
                .map_err(vulkan("vkCreateBuffer"))?;
            let memory = allocate(
                &device,
                vk_device.get_buffer_memory_requirements(staging),
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            vk_device
                .bind_buffer_memory(staging, memory, 0)
                .map_err(vulkan("vkBindBufferMemory"))?;
            let mapping = vk_device
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .map_err(vulkan("vkMapMemory"))?;
            slice::from_raw_parts_mut(mapping.cast::<u8>(), pixels.len()).copy_from_slice(pixels);
            (staging, memory)
        };
        let canvas = self.canvas.0;
        let result = self.submit(|device, commands| {
            let to_copy = barrier(
                canvas,
                (
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                ),
                (
                    vk::PipelineStageFlags2::ALL_COMMANDS,
                    vk::AccessFlags2::NONE,
                ),
                (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_WRITE,
                ),
            );
            let to_source = barrier(
                canvas,
                (
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                ),
                (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_WRITE,
                ),
                (
                    vk::PipelineStageFlags2::COPY,
                    vk::AccessFlags2::TRANSFER_READ,
                ),
            );
            let region = vk::BufferImageCopy::default()
                .image_subresource(COLOR_LAYER)
                .image_extent(vk::Extent3D {
                    width: extent.width,
                    height: extent.height,
                    depth: 1,
                });
            // SAFETY: the command buffer is recording; the buffer holds the
            // whole canvas.
            unsafe {
                device.cmd_pipeline_barrier2(
                    commands,
                    &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_copy)),
                );
                device.cmd_copy_buffer_to_image(
                    commands,
                    staging,
                    canvas,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
                device.cmd_pipeline_barrier2(
                    commands,
                    &vk::DependencyInfo::default()
                        .image_memory_barriers(slice::from_ref(&to_source)),
                );
            }
        });
        // SAFETY: `submit` waited for the copy, or failed before submitting.
        unsafe {
            vk_device.destroy_buffer(staging, None);
            vk_device.free_memory(memory, None);
        }
        result
    }

    /// Records commands with `record`, submits them to the compute queue
    /// and waits for them.
    fn submit(
        &mut self,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer),
    ) -> Result<(), Error> {
        let device = self.device.device();
        // SAFETY: the command buffer is idle: every submission is waited for.
        unsafe {
            device
                .begin_command_buffer(self.command_buffer, &vk::CommandBufferBeginInfo::default())
                .map_err(vulkan("vkBeginCommandBuffer"))?;
        }
        record(device, self.command_buffer);
        // SAFETY: as above.
        unsafe {
            device
                .end_command_buffer(self.command_buffer)
                .map_err(vulkan("vkEndCommandBuffer"))?;
        }
        let commands = [vk::CommandBufferSubmitInfo::default().command_buffer(self.command_buffer)];
        let submit = vk::SubmitInfo2::default().command_buffer_infos(&commands);
        let queue = self.device.compute_queue();
        let mut result = Ok(());
        queue.lock.with_queue(&mut || {
            // SAFETY: the queue lock is held and the submission's objects
            // are live.
            result =
                unsafe { device.queue_submit2(queue.handle, slice::from_ref(&submit), self.fence) };
        });
        result.map_err(vulkan("vkQueueSubmit2"))?;
        // SAFETY: the fence belongs to this device and was just submitted.
        unsafe {
            device
                .wait_for_fences(&[self.fence], true, u64::MAX)
                .map_err(vulkan("vkWaitForFences"))?;
            device
                .reset_fences(&[self.fence])
                .map_err(vulkan("vkResetFences"))
        }
    }
}

impl Drop for EyeScene {
    fn drop(&mut self) {
        let device = self.device.device();
        // SAFETY: every submission was waited for, and the encoder that read
        // the target has finished with it.
        unsafe {
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.pool, None);
            for (image, memory) in [self.canvas, self.target] {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
        }
    }
}

const COLOR_LAYER: vk::ImageSubresourceLayers = vk::ImageSubresourceLayers {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    mip_level: 0,
    base_array_layer: 0,
    layer_count: 1,
};

fn barrier(
    image: vk::Image,
    (old_layout, new_layout): (vk::ImageLayout, vk::ImageLayout),
    (src_stage, src_access): (vk::PipelineStageFlags2, vk::AccessFlags2),
    (dst_stage, dst_access): (vk::PipelineStageFlags2, vk::AccessFlags2),
) -> vk::ImageMemoryBarrier2<'static> {
    vk::ImageMemoryBarrier2::default()
        .src_stage_mask(src_stage)
        .src_access_mask(src_access)
        .dst_stage_mask(dst_stage)
        .dst_access_mask(dst_access)
        .old_layout(old_layout)
        .new_layout(new_layout)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
}

fn vulkan(call: &'static str) -> impl Fn(vk::Result) -> Error {
    move |result| Error::Vulkan { call, result }
}

/// Creates an optimally tiled RGBA image in device-local memory.
///
/// # Safety
///
/// The caller destroys the image and frees the memory.
unsafe fn create_image(
    device: &Device,
    extent: vk::Extent2D,
    usage: vk::ImageUsageFlags,
) -> Result<(vk::Image, vk::DeviceMemory), Error> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(FORMAT)
        .extent(vk::Extent3D {
            width: extent.width,
            height: extent.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage);
    let vk_device = device.device();
    // SAFETY: a valid create info on a live device.
    unsafe {
        let image = vk_device
            .create_image(&info, None)
            .map_err(vulkan("vkCreateImage"))?;
        let memory = allocate(
            device,
            vk_device.get_image_memory_requirements(image),
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        vk_device
            .bind_image_memory(image, memory, 0)
            .map_err(vulkan("vkBindImageMemory"))?;
        Ok((image, memory))
    }
}

/// Allocates memory of a type that satisfies `requirements` and has
/// `flags`.
///
/// # Safety
///
/// The caller frees the memory.
unsafe fn allocate(
    device: &Device,
    requirements: vk::MemoryRequirements,
    flags: vk::MemoryPropertyFlags,
) -> Result<vk::DeviceMemory, Error> {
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
        .ok_or(Error::NoMemoryType(flags))?;
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type);
    // SAFETY: `info` names a memory type of this device.
    unsafe { device.device().allocate_memory(&info, None) }.map_err(vulkan("vkAllocateMemory"))
}

/// RGBA pixels of `eye`'s canvas: soft colour waves, a checkerboard and a
/// grid, all repeating every [`PERIOD`] pixels, tinted warm for the left eye
/// and cool for the right so a swapped eye shows.
fn draw_canvas(eye: Eye, extent: vk::Extent2D) -> Vec<u8> {
    let tint = match eye {
        Eye::Left => [1.0, 0.85, 0.7],
        Eye::Right => [0.7, 0.85, 1.0],
    };
    let mut pixels = Vec::with_capacity(extent.width as usize * extent.height as usize * 4);
    for y in 0..extent.height {
        for x in 0..extent.width {
            let (u, v) = (
                f64::from(x % PERIOD) / f64::from(PERIOD),
                f64::from(y % PERIOD) / f64::from(PERIOD),
            );
            let wave = (std::f64::consts::TAU * (u + v)).sin();
            let checker = if (x / 64 + y / 64) % 2 == 0 {
                0.12
            } else {
                0.0
            };
            let grid = if x % 128 < 3 || y % 128 < 3 {
                0.45
            } else {
                0.0
            };
            let base = [
                0.30 + 0.20 * wave,
                0.35 + 0.20 * (std::f64::consts::TAU * v).cos(),
                0.45 + 0.20 * (std::f64::consts::TAU * u).sin(),
            ];
            for (channel, tint) in base.into_iter().zip(tint) {
                pixels.push(to_u8((channel + checker + grid) * tint));
            }
            pixels.push(255);
        }
    }
    pixels
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=255 first"
)]
fn to_u8(value: f64) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}
