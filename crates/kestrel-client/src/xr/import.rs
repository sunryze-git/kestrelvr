//! Decoded dmabufs imported as Vulkan images, so the renderer samples the
//! decoder's buffers in place.
//!
//! Each buffer is imported once, the first time a frame in it arrives, and
//! the image is kept for later frames in the same buffer. A buffer is known by
//! the inode of its dmabuf, which every frame's file descriptor shares and
//! which `kestrel-decode` checks is distinct per buffer. Images of buffers that no frame
//! has used for a while are destroyed.
//!
//! The decoder writes a buffer outside Vulkan, so the renderer acquires the
//! image from `VK_QUEUE_FAMILY_FOREIGN_EXT` before sampling it and releases it
//! back afterwards, within the same submission.

use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, IntoRawFd as _, OwnedFd};

use ash::vk::{self, TaggedStructure as _};
use kestrel_decode::{DRM_FORMAT_MOD_LINEAR, DecodedFrame, Dmabuf};

use super::gpu::Gpu;
use super::picture::PictureFormat;
use super::renderer::color_range;
use super::{Call as _, Error};

/// Draws after which an image no frame has used is destroyed. The decoders
/// cycle through about ten buffers each, so a buffer in use comes back well
/// within this.
pub(crate) const IDLE_DRAWS: u64 = 120;

/// The layout the image is in while the decoder owns it.
const FOREIGN_LAYOUT: vk::ImageLayout = vk::ImageLayout::GENERAL;

pub(crate) struct Imports {
    device: ash::Device,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    queue_family: u32,
    external_memory_fd: ash::khr::external_memory_fd::Device,
    /// By [`PictureFormat::index`]: the conversion pictures of the format are
    /// sampled through and the format features it needs of every sampled
    /// image, or `None` where the renderer cannot sample the format.
    conversions: [Option<Conversion>; 2],
    images: Vec<Imported>,
    draws: u64,
}

/// One dmabuf as a sampled image.
struct Imported {
    buffer: BufferId,
    layout: Layout,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    /// `UNDEFINED` until the image has been released to the decoder once.
    foreign_layout: vk::ImageLayout,
    last_used: u64,
}

/// Identifies a dmabuf: the device and inode of its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BufferId {
    device: u64,
    inode: u64,
}

/// A `Y'CbCr` conversion and the format features it needs of every image
/// sampled through it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Conversion {
    pub conversion: vk::SamplerYcbcrConversion,
    pub features: vk::FormatFeatureFlags,
}

/// Everything about a picture's layout that the image is created with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    format: PictureFormat,
    width: u32,
    height: u32,
    modifier: u64,
    /// Offset and stride of each plane.
    planes: [(u32, u32); 2],
}

impl Imports {
    /// Prepares to import dmabufs on `gpu`, whose device must have the
    /// dmabuf extensions enabled, sampled through `conversions`, by
    /// [`PictureFormat::index`].
    pub fn new(gpu: &Gpu, conversions: [Option<Conversion>; 2]) -> Self {
        Self {
            device: gpu.device.clone(),
            instance: gpu.instance.clone(),
            physical_device: gpu.physical_device,
            queue_family: gpu.queue_family,
            external_memory_fd: ash::khr::external_memory_fd::Device::load(
                &gpu.instance,
                &gpu.device,
            ),
            conversions,
            images: Vec::new(),
            draws: 0,
        }
    }

    /// The image of `frame`'s dmabuf, imported now if its buffer has not
    /// been seen with this layout. Returns its index for
    /// [`record_acquire`](Self::record_acquire),
    /// [`record_release`](Self::record_release) and [`view`](Self::view),
    /// valid until [`finish_draw`](Self::finish_draw), and its format.
    ///
    /// No submitted work may use the images.
    pub fn import(
        &mut self,
        frame: &DecodedFrame,
        dmabuf: &Dmabuf,
    ) -> Result<(usize, PictureFormat), Error> {
        let layout = picture_layout(frame, dmabuf)?;
        let buffer = buffer_id(&dmabuf.fd)?;
        let index = match self.images.iter().position(|image| image.buffer == buffer) {
            Some(index) if self.images[index].layout == layout => index,
            found => {
                let imported = self.create(buffer, layout, &dmabuf.fd)?;
                tracing::debug!(
                    "imported {} dmabuf {}:{} ({}x{}, modifier {:#x})",
                    layout.format.name(),
                    buffer.device,
                    buffer.inode,
                    layout.width,
                    layout.height,
                    layout.modifier
                );
                if let Some(index) = found {
                    let old = std::mem::replace(&mut self.images[index], imported);
                    // SAFETY: the caller guarantees the GPU is done with the images.
                    unsafe { old.destroy(&self.device) };
                    index
                } else {
                    self.images.push(imported);
                    self.images.len() - 1
                }
            }
        };
        self.images[index].last_used = self.draws;
        Ok((index, layout.format))
    }

    /// Checks that the GPU imports linear dmabufs of `format` and samples
    /// them through the format's conversion, at any size the format allows.
    pub fn supports(&self, format: PictureFormat) -> Result<(), Error> {
        self.check_modifier(format, DRM_FORMAT_MOD_LINEAR)?;
        self.importable(format, DRM_FORMAT_MOD_LINEAR).map(|_| ())
    }

    pub fn view(&self, index: usize) -> vk::ImageView {
        self.images[index].view
    }

    /// Records taking image `index` over from the decoder, ready to be
    /// sampled by the fragment shader.
    ///
    /// # Safety
    ///
    /// `command_buffer` must be recording on the renderer's queue.
    pub unsafe fn record_acquire(&self, command_buffer: vk::CommandBuffer, index: usize) {
        let image = &self.images[index];
        let barrier = vk::ImageMemoryBarrier2::default()
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(image.foreign_layout)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .dst_queue_family_index(self.queue_family)
            .image(image.image)
            .subresource_range(color_range());
        // SAFETY: the caller guarantees the command buffer is recording.
        unsafe {
            self.device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
            );
        }
    }

    /// Records handing image `index` back to the decoder after the draws
    /// that sample it.
    ///
    /// # Safety
    ///
    /// `command_buffer` must be recording on the renderer's queue, after
    /// [`record_acquire`](Self::record_acquire) for the same image.
    pub unsafe fn record_release(&self, command_buffer: vk::CommandBuffer, index: usize) {
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .new_layout(FOREIGN_LAYOUT)
            .src_queue_family_index(self.queue_family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .image(self.images[index].image)
            .subresource_range(color_range());
        // SAFETY: the caller guarantees the command buffer is recording.
        unsafe {
            self.device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[barrier]),
            );
        }
    }

    /// Called once the GPU has finished a draw that sampled `sampled`: notes the
    /// images' layout and destroys images no frame has used for a while.
    pub fn finish_draw(&mut self, sampled: impl IntoIterator<Item = usize>) {
        for index in sampled {
            self.images[index].foreign_layout = FOREIGN_LAYOUT;
        }
        self.draws += 1;
        let now = self.draws;
        let device = &self.device;
        self.images.retain(|image| {
            let keep = now - image.last_used <= IDLE_DRAWS;
            if !keep {
                // SAFETY: the GPU has finished every draw that used the image.
                unsafe { image.destroy(device) };
            }
            keep
        });
    }

    /// The number of images imported and not yet destroyed.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.images.len()
    }

    fn create(&self, buffer: BufferId, layout: Layout, fd: &OwnedFd) -> Result<Imported, Error> {
        self.check_support(&layout)?;
        let mut imported = Imported {
            buffer,
            layout,
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            foreign_layout: vk::ImageLayout::UNDEFINED,
            last_used: self.draws,
        };
        match self.create_objects(&mut imported, fd) {
            Ok(()) => Ok(imported),
            Err(error) => {
                // SAFETY: no work was submitted with the objects.
                unsafe { imported.destroy(&self.device) };
                Err(error)
            }
        }
    }

    fn create_objects(&self, imported: &mut Imported, fd: &OwnedFd) -> Result<(), Error> {
        let device = &self.device;
        let layout = &imported.layout;
        let plane_layouts = layout.planes.map(|(offset, stride)| vk::SubresourceLayout {
            offset: offset.into(),
            size: 0,
            row_pitch: stride.into(),
            array_pitch: 0,
            depth_pitch: 0,
        });
        let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(layout.modifier)
            .plane_layouts(&plane_layouts);
        let mut external_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        // External images must start out UNDEFINED; the first acquire says
        // so too.
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(layout.format.vk_format())
            .extent(vk::Extent3D {
                width: layout.width,
                height: layout.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push(&mut external_info)
            .push(&mut modifier_info);
        // SAFETY: `image_info` and its chain are valid; `check_support` found the format,
        // modifier and size importable.
        imported.image = unsafe { device.create_image(&image_info, None) }.call("vkCreateImage")?;

        let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: `fd` is an open dmabuf; the call does not take it over.
        unsafe {
            self.external_memory_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd.as_raw_fd(),
                &mut fd_properties,
            )
        }
        .call("vkGetMemoryFdPropertiesKHR")?;
        // SAFETY: the image is valid.
        let requirements = unsafe { device.get_image_memory_requirements(imported.image) };
        let types = fd_properties.memory_type_bits & requirements.memory_type_bits;
        if types == 0 {
            return Err(Error::Unsupported(
                "no memory type of the headset GPU can hold both the decoded dmabuf and an image"
                    .to_owned(),
            ));
        }
        let duplicate = fd.try_clone().map_err(|error| {
            Error::Unsupported(format!("cannot duplicate a dmabuf descriptor: {error}"))
        })?;
        let raw_fd = duplicate.into_raw_fd();
        let mut import_info = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw_fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(imported.image);
        let allocate_info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(types.trailing_zeros())
            .push(&mut import_info)
            .push(&mut dedicated);
        // SAFETY: `allocate_info` and its chain are valid. On success the memory owns
        // `raw_fd`.
        match unsafe { device.allocate_memory(&allocate_info, None) } {
            Ok(memory) => imported.memory = memory,
            Err(result) => {
                // SAFETY: the failed import left `raw_fd` with us, and nothing else uses it.
                drop(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                return Err(Error::Vulkan {
                    call: "vkAllocateMemory",
                    result,
                });
            }
        }
        // SAFETY: the memory was imported for this image and is not bound.
        unsafe { device.bind_image_memory(imported.image, imported.memory, 0) }
            .call("vkBindImageMemory")?;

        let mut conversion = vk::SamplerYcbcrConversionInfo::default()
            .conversion(self.conversion(layout.format)?.conversion);
        let view_info = vk::ImageViewCreateInfo::default()
            .image(imported.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(layout.format.vk_format())
            .subresource_range(color_range())
            .push(&mut conversion);
        // SAFETY: `view_info` and its chain are valid.
        imported.view =
            unsafe { device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;
        Ok(())
    }

    /// The conversion of `format`, or why the renderer cannot sample it.
    fn conversion(&self, format: PictureFormat) -> Result<Conversion, Error> {
        self.conversions[format.index()].ok_or_else(|| {
            Error::Unsupported(format!(
                "the headset GPU cannot sample {} pictures through a Y'CbCr conversion",
                format.name()
            ))
        })
    }

    /// Checks that the GPU samples `layout`'s format in its modifier the way
    /// the conversion needs and imports it from a dmabuf at `layout`'s size.
    fn check_support(&self, layout: &Layout) -> Result<(), Error> {
        self.check_modifier(layout.format, layout.modifier)?;
        let max = self.importable(layout.format, layout.modifier)?;
        if layout.width > max.width || layout.height > max.height {
            return Err(Error::Unsupported(format!(
                "the headset GPU cannot import a {}x{} {} dmabuf with modifier {:#x} (largest \
                 {}x{})",
                layout.width,
                layout.height,
                layout.format.name(),
                layout.modifier,
                max.width,
                max.height
            )));
        }
        Ok(())
    }

    /// Checks that the GPU lists `modifier` for `format` with two memory
    /// planes and the features the format's conversion needs.
    fn check_modifier(&self, format: PictureFormat, modifier: u64) -> Result<(), Error> {
        let required = self.conversion(format)?.features;
        let name = format.name();
        let properties = modifier_properties(&self.instance, self.physical_device, format)
            .into_iter()
            .find(|properties| properties.drm_format_modifier == modifier)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "the headset GPU cannot use {name} images with DRM format modifier \
                     {modifier:#x}"
                ))
            })?;
        if properties.drm_format_modifier_plane_count != 2
            || !properties
                .drm_format_modifier_tiling_features
                .contains(required)
        {
            return Err(Error::Unsupported(format!(
                "the headset GPU cannot sample {name} images with DRM format modifier \
                 {modifier:#x} through the Y'CbCr conversion (format features {:?}, {} memory \
                 planes)",
                properties.drm_format_modifier_tiling_features,
                properties.drm_format_modifier_plane_count
            )));
        }
        Ok(())
    }

    /// The largest `format` image in `modifier` the GPU imports from a
    /// dmabuf, or why it imports none.
    fn importable(&self, format: PictureFormat, modifier: u64) -> Result<vk::Extent3D, Error> {
        let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let format_info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format.vk_format())
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .push(&mut modifier_info)
            .push(&mut external_info);
        let mut external_properties = vk::ExternalImageFormatProperties::default();
        let mut properties = vk::ImageFormatProperties2::default().push(&mut external_properties);
        // SAFETY: the structures are valid for reading and writing.
        unsafe {
            self.instance.get_physical_device_image_format_properties2(
                self.physical_device,
                &format_info,
                &mut properties,
            )
        }
        .call("vkGetPhysicalDeviceImageFormatProperties2")?;
        let max = properties.image_format_properties.max_extent;
        let importable = external_properties
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE);
        if !importable {
            return Err(Error::Unsupported(format!(
                "the headset GPU cannot import {} dmabufs with modifier {modifier:#x}",
                format.name()
            )));
        }
        Ok(max)
    }
}

impl Drop for Imports {
    fn drop(&mut self) {
        for image in &self.images {
            // SAFETY: the renderer waits for every draw, so no GPU work uses the images.
            unsafe { image.destroy(&self.device) };
        }
    }
}

impl Imported {
    /// # Safety
    ///
    /// No submitted work may use the image, and it must not be used again.
    unsafe fn destroy(&self, device: &ash::Device) {
        // SAFETY: the caller guarantees the objects are idle; null handles are ignored, and
        // freeing the memory closes its dmabuf descriptor.
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// The modifiers the GPU supports for `format`, with their features.
pub(crate) fn modifier_properties(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    format: PictureFormat,
) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut properties = vk::FormatProperties2::default().push(&mut list);
    // SAFETY: `properties` and its chain are valid for writing; the list pointer is null, so
    // only the count is written.
    unsafe {
        instance.get_physical_device_format_properties2(
            physical_device,
            format.vk_format(),
            &mut properties,
        );
    }
    let mut modifiers = vec![
        vk::DrmFormatModifierPropertiesEXT::default();
        list.drm_format_modifier_count as usize
    ];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut modifiers);
    let mut properties = vk::FormatProperties2::default().push(&mut list);
    // SAFETY: the list points at `modifiers`, which has room for the count reported above.
    unsafe {
        instance.get_physical_device_format_properties2(
            physical_device,
            format.vk_format(),
            &mut properties,
        );
    }
    let count = list.drm_format_modifier_count as usize;
    modifiers.truncate(count);
    modifiers
}

/// The layout of an NV12 or P010 frame in a dmabuf, or why the renderer
/// cannot sample it.
fn picture_layout(frame: &DecodedFrame, dmabuf: &Dmabuf) -> Result<Layout, Error> {
    let format = PictureFormat::of_drm_fourcc(dmabuf.fourcc);
    let (Some(format), [luma, chroma]) = (format, dmabuf.planes.as_slice()) else {
        let fourcc = String::from_utf8_lossy(&dmabuf.fourcc.to_le_bytes()).into_owned();
        return Err(Error::Unsupported(format!(
            "the renderer samples NV12 and P010 dmabufs in two planes, not {fourcc} in {}",
            dmabuf.planes.len()
        )));
    };
    let planes = [(luma.offset, luma.stride), (chroma.offset, chroma.stride)];
    let (width, height) = (frame.width, frame.height);
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(Error::Unsupported(format!(
            "a decoded {} picture of {width}x{height} has no whole chroma samples",
            format.name()
        )));
    }
    Ok(Layout {
        format,
        width,
        height,
        modifier: dmabuf.modifier,
        planes,
    })
}

fn buffer_id(fd: &OwnedFd) -> Result<BufferId, Error> {
    let stat = nix::sys::stat::fstat(fd.as_fd())
        .map_err(|error| Error::Unsupported(format!("cannot stat a dmabuf: {error}")))?;
    Ok(BufferId {
        device: stat.st_dev,
        inode: stat.st_ino,
    })
}
