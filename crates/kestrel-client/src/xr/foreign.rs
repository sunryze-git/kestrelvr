//! Decoder buffers imported as Vulkan images: what dmabufs on Linux and
//! hardware buffers on Android share.
//!
//! The decoder writes a buffer outside Vulkan, so the renderer acquires the
//! image from `VK_QUEUE_FAMILY_FOREIGN_EXT` before sampling it and releases it
//! back afterwards, within the same submission.

use ash::vk;

use super::renderer::color_range;

/// Draws after which an image no frame has used is destroyed. The decoders
/// cycle through about ten buffers each, so a buffer in use comes back well
/// within this.
pub(crate) const IDLE_DRAWS: u64 = 120;

/// The layout the image is in while the decoder owns it.
pub(crate) const FOREIGN_LAYOUT: vk::ImageLayout = vk::ImageLayout::GENERAL;

/// Whether an image last used in draw `last_used` has gone unused too long
/// by draw `now`.
pub(crate) fn is_idle(last_used: u64, now: u64) -> bool {
    now - last_used > IDLE_DRAWS
}

/// Records taking `image` over from the decoder, ready to be sampled by the
/// fragment shader. `foreign_layout` is `UNDEFINED` until the image has been
/// released to the decoder once.
///
/// # Safety
///
/// `command_buffer` must be recording on a queue of `queue_family`.
pub(crate) unsafe fn record_acquire(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    image: vk::Image,
    foreign_layout: vk::ImageLayout,
    queue_family: u32,
) {
    let barrier = vk::ImageMemoryBarrier2::default()
        .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
        .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
        .old_layout(foreign_layout)
        .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
        .dst_queue_family_index(queue_family)
        .image(image)
        .subresource_range(color_range());
    // SAFETY: the caller guarantees the command buffer is recording.
    unsafe {
        device.cmd_pipeline_barrier2(
            command_buffer,
            &vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
        );
    }
}

/// Records handing `image` back to the decoder after the draws that sample
/// it.
///
/// # Safety
///
/// `command_buffer` must be recording on a queue of `queue_family`, after
/// [`record_acquire`] for the same image.
pub(crate) unsafe fn record_release(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    image: vk::Image,
    queue_family: u32,
) {
    let barrier = vk::ImageMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
        .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        .new_layout(FOREIGN_LAYOUT)
        .src_queue_family_index(queue_family)
        .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
        .image(image)
        .subresource_range(color_range());
    // SAFETY: the caller guarantees the command buffer is recording.
    unsafe {
        device.cmd_pipeline_barrier2(
            command_buffer,
            &vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_go_idle_after_idle_draws() {
        assert!(!is_idle(5, 5));
        assert!(!is_idle(5, 5 + IDLE_DRAWS));
        assert!(is_idle(5, 6 + IDLE_DRAWS));
    }
}
