//! Device memory, mapped buffers and read backs, shared by the eye renderer
//! and the lobby panel.

use std::ptr::NonNull;

use ash::vk;

use super::renderer::{Target, color_range};
use super::{Call as _, Error};

/// The index of a memory type that `requirements` allow and that has
/// `flags`.
pub(crate) fn memory_type(
    properties: &vk::PhysicalDeviceMemoryProperties,
    requirements: &vk::MemoryRequirements,
    flags: vk::MemoryPropertyFlags,
) -> Result<u32, Error> {
    (0..properties.memory_type_count)
        .find(|&index| {
            requirements.memory_type_bits & (1 << index) != 0
                && properties.memory_types[index as usize]
                    .property_flags
                    .contains(flags)
        })
        .ok_or_else(|| Error::Unsupported(format!("the GPU has no {flags:?} memory")))
}

pub(crate) fn allocate(
    device: &ash::Device,
    properties: &vk::PhysicalDeviceMemoryProperties,
    requirements: &vk::MemoryRequirements,
    flags: vk::MemoryPropertyFlags,
) -> Result<vk::DeviceMemory, Error> {
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type(properties, requirements, flags)?);
    // SAFETY: `info` is valid.
    unsafe { device.allocate_memory(&info, None) }.call("vkAllocateMemory")
}

/// A host-visible, coherent buffer, mapped for its whole life. Its owner
/// destroys it with [`destroy`](Self::destroy) once no submitted work uses
/// it.
#[derive(Debug)]
pub(crate) struct HostBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: NonNull<u8>,
    len: usize,
}

impl HostBuffer {
    pub fn new(
        device: &ash::Device,
        properties: &vk::PhysicalDeviceMemoryProperties,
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
                properties,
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

    pub fn buffer(&self) -> vk::Buffer {
        self.buffer
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// The buffer's bytes, to write.
    ///
    /// # Safety
    ///
    /// No submitted work may read or write the buffer while the slice lives.
    pub unsafe fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the mapping holds `len` bytes, and the caller guarantees that the GPU does not
        // use them.
        unsafe { std::slice::from_raw_parts_mut(self.mapped.as_ptr(), self.len) }
    }

    /// The buffer's bytes, to read.
    ///
    /// # Safety
    ///
    /// No submitted work may write the buffer while the slice lives.
    pub unsafe fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping holds `len` bytes, and the caller guarantees no GPU writes.
        unsafe { std::slice::from_raw_parts(self.mapped.as_ptr(), self.len) }
    }

    pub fn destroy(self, device: &ash::Device) {
        // SAFETY: the owner guarantees that no submitted work uses the buffer. Freeing mapped
        // memory unmaps it.
        unsafe {
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// A host-visible copy of a colour target.
#[derive(Debug)]
pub(crate) struct ReadBack {
    buffer: HostBuffer,
    extent: vk::Extent2D,
}

impl ReadBack {
    pub fn new(
        device: &ash::Device,
        properties: &vk::PhysicalDeviceMemoryProperties,
        extent: vk::Extent2D,
    ) -> Result<Self, Error> {
        let len = extent.width as usize * extent.height as usize * 4;
        let buffer = HostBuffer::new(device, properties, len, vk::BufferUsageFlags::TRANSFER_DST)?;
        Ok(Self { buffer, extent })
    }

    /// Records the copy of `target` into the buffer, leaving the target in
    /// `COLOR_ATTACHMENT_OPTIMAL`.
    ///
    /// # Safety
    ///
    /// `command_buffer` must be recording, after the commands that draw
    /// `target`, whose extent must be the read back's.
    pub unsafe fn record_copy(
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
            .buffer(self.buffer.buffer())
            .size(vk::WHOLE_SIZE);
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(target.extent.into());
        // SAFETY: the caller guarantees the command buffer is recording and the extent; the buffer
        // holds the whole image.
        unsafe {
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_transfer]),
            );
            device.cmd_copy_image_to_buffer(
                command_buffer,
                target.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.buffer.buffer(),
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

    pub fn extent(&self) -> vk::Extent2D {
        self.extent
    }

    /// The copied pixels as 8-bit sRGB-encoded RGBA, alpha as stored.
    ///
    /// # Safety
    ///
    /// The copy must have finished.
    pub unsafe fn srgb_rgba(&self, format: vk::Format) -> Vec<u8> {
        // SAFETY: the caller guarantees that the copy finished, so nothing writes the buffer.
        let pixels = unsafe { self.buffer.bytes() };
        srgb_pixels(format, pixels).flatten().collect()
    }

    pub fn destroy(self, device: &ash::Device) {
        self.buffer.destroy(device);
    }
}

/// Converts 4-byte pixels of a swapchain `format` to sRGB-encoded RGBA.
/// UNORM swapchains hold linear values, as the renderers write them.
pub(crate) fn srgb_pixels(format: vk::Format, pixels: &[u8]) -> impl Iterator<Item = [u8; 4]> + '_ {
    let bgr = matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::B8G8R8A8_UNORM
    );
    let linear = matches!(
        format,
        vk::Format::R8G8B8A8_UNORM | vk::Format::B8G8R8A8_UNORM
    );
    let encode = move |value: u8| {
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
        .map(move |&[first, green, third, alpha]| {
            let [red, blue] = if bgr { [third, first] } else { [first, third] };
            [encode(red), encode(green), encode(blue), alpha]
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swapchain_pixels_become_srgb_rgba() {
        let pixels = [10, 20, 30, 255, 0, 255, 128, 64];
        let convert = |format| srgb_pixels(format, &pixels).collect::<Vec<_>>();
        assert_eq!(
            convert(vk::Format::R8G8B8A8_SRGB),
            [[10, 20, 30, 255], [0, 255, 128, 64]]
        );
        assert_eq!(
            convert(vk::Format::B8G8R8A8_SRGB),
            [[30, 20, 10, 255], [128, 255, 0, 64]]
        );
        assert_eq!(
            convert(vk::Format::R8G8B8A8_UNORM),
            [[56, 79, 96, 255], [0, 255, 188, 64]]
        );
    }
}
