//! Decoded Android hardware buffers imported as Vulkan images through
//! `VK_ANDROID_external_memory_android_hardware_buffer`, so the renderer
//! samples the decoder's buffers in place.
//!
//! The Quest's decoders write formats only the driver knows, which Vulkan
//! names by an external format. A `Y'CbCr` conversion created for that
//! external format samples them, and a conversion must be the immutable
//! sampler of its descriptor set layout, so each [`Sampling`] has its own
//! conversion, sampler and pipeline. A stream that changes from 8-bit to
//! 10-bit gets a new pipeline. The old one, and the images sampled with it,
//! are destroyed once the GPU has finished a draw that sampled only the new
//! format ([`external_format::is_kept`]).
//!
//! Each buffer is imported once, the first time a frame in it arrives, and
//! the image is kept for later frames in the same buffer. A buffer is known
//! by its `AHardwareBuffer` address. The imported memory holds a reference to
//! the buffer until it is freed (`VkImportAndroidHardwareBufferInfoANDROID`
//! in the Vulkan specification), so no other buffer takes that address while
//! the import lives. Each draw takes the images it samples over from the
//! decoder as [`foreign`] describes.

use std::ptr::NonNull;

use ash::vk::{self, TaggedStructure as _};
use kestrel_decode::{DecodedFrame, HardwareBuffer};

use super::external_format::{self, Sampling};
use super::foreign::{self, FOREIGN_LAYOUT};
use super::gpu::Gpu;
use super::renderer::{Binding, PicturePipeline, PipelineVariant, color_range};
use super::{Call as _, Error};

/// Descriptors one combined image sampler of an external format may take.
/// `vkGetPhysicalDeviceImageFormatProperties2` takes no external format, so
/// the count cannot be queried. Three covers one per plane.
const EXTERNAL_FORMAT_DESCRIPTORS: u32 = 3;

pub(crate) struct HardwareBufferImports {
    device: ash::Device,
    hardware_buffer: ash::android::external_memory_android_hardware_buffer::Device,
    queue_family: u32,
    target_format: vk::Format,
    pipelines: Vec<FormatPipeline>,
    images: Vec<Imported>,
    /// The samplings of the last draw's images, kept to reuse its memory.
    sampled: Vec<Sampling>,
    draws: u64,
}

/// The pipeline that samples buffers of one [`Sampling`]. It is used in
/// every draw that uses one of its images, so it outlives them.
struct FormatPipeline {
    sampling: Sampling,
    pipeline: PicturePipeline,
    last_used: u64,
}

/// One hardware buffer as a sampled image.
struct Imported {
    /// The address of the `AHardwareBuffer`.
    buffer: usize,
    sampling: Sampling,
    extent: vk::Extent2D,
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    /// Cached descriptor set pointing at `view`, owned for this import's lifetime.
    descriptor_set: Option<vk::DescriptorSet>,
    /// `UNDEFINED` until the image has been released to the decoder once.
    foreign_layout: vk::ImageLayout,
    last_used: u64,
}

impl HardwareBufferImports {
    /// Prepares to import hardware buffers on `gpu`, whose device must have
    /// the hardware buffer extensions enabled, and to draw them into images
    /// of `target_format`.
    pub fn new(gpu: &Gpu, target_format: vk::Format) -> Self {
        Self {
            device: gpu.device.clone(),
            hardware_buffer: ash::android::external_memory_android_hardware_buffer::Device::load(
                &gpu.instance,
                &gpu.device,
            ),
            queue_family: gpu.queue_family,
            target_format,
            pipelines: Vec::new(),
            images: Vec::new(),
            sampled: Vec::new(),
            draws: 0,
        }
    }

    /// Imports `buffer`, which holds `frame`, if it has not been seen, and
    /// prepares a binding using its cached descriptor set (or `eye`'s fallback
    /// set). Returns the image's index for
    /// [`acquire_barrier`](Self::acquire_barrier) and
    /// [`release_barrier`](Self::release_barrier), valid until
    /// [`finish_draw`](Self::finish_draw), and what the eye's draw binds.
    ///
    /// No submitted work may use the images or pipelines.
    pub fn prepare(
        &mut self,
        eye: usize,
        frame: &DecodedFrame,
        buffer: &HardwareBuffer,
        variant: PipelineVariant,
    ) -> Result<(usize, Binding), Error> {
        let address = buffer.as_ptr().addr();
        let index =
            if let Some(index) = self.images.iter().position(|image| image.buffer == address) {
                index
            } else {
                let imported = self.create(buffer)?;
                tracing::debug!(
                    "imported hardware buffer {address:#x} ({}x{}, external format {:#x})",
                    imported.extent.width,
                    imported.extent.height,
                    imported.sampling.external_format
                );
                self.images.push(imported);
                self.images.len() - 1
            };
        let image = &mut self.images[index];
        image.last_used = self.draws;
        let image_size = [image.extent.width, image.extent.height];
        external_format::check_crop([frame.width, frame.height], image_size)?;
        let pipeline = self
            .pipelines
            .iter_mut()
            .find(|pipeline| pipeline.sampling == image.sampling)
            .expect("a pipeline outlives the images it samples");
        pipeline.last_used = self.draws;
        let set = if let Some(set) = image.descriptor_set {
            set
        } else {
            pipeline
                .pipeline
                .write_descriptor_uncached(&self.device, eye, image.view);
            pipeline.pipeline.eye_set(eye)
        };
        Ok((index, pipeline.pipeline.binding(set, image_size, variant)))
    }

    /// Barrier taking image `index` over from the decoder.
    pub fn acquire_barrier(&self, index: usize) -> vk::ImageMemoryBarrier2<'static> {
        let image = &self.images[index];
        foreign::acquire_barrier(image.image, image.foreign_layout, self.queue_family)
    }

    /// Barrier handing image `index` back to the decoder after the draws that
    /// sample it.
    pub fn release_barrier(&self, index: usize) -> vk::ImageMemoryBarrier2<'static> {
        foreign::release_barrier(self.images[index].image, self.queue_family)
    }

    /// Called once the GPU has finished a draw that sampled `sampled`: notes
    /// the images' layout and destroys the images and pipelines that are
    /// idle or of a replaced format.
    pub fn finish_draw(&mut self, sampled: impl IntoIterator<Item = usize>) {
        self.sampled.clear();
        for index in sampled {
            let image = &mut self.images[index];
            image.foreign_layout = FOREIGN_LAYOUT;
            if !self.sampled.contains(&image.sampling) {
                self.sampled.push(image.sampling);
            }
        }
        self.draws += 1;
        let now = self.draws;
        let device = &self.device;
        let sampled = &self.sampled;
        let pipelines = &mut self.pipelines;
        // Images go first: their views use their pipeline's conversion.
        self.images.retain(|image| {
            let keep = external_format::is_kept(image.last_used, now, &image.sampling, sampled);
            if !keep {
                if let Some(set) = image.descriptor_set
                    && let Some(pipeline) = pipelines
                        .iter_mut()
                        .find(|pipeline| pipeline.sampling == image.sampling)
                {
                    pipeline.pipeline.release_import_set(set);
                }
                // SAFETY: the GPU has finished every draw that used the image.
                unsafe { image.destroy(device) };
            }
            keep
        });
        pipelines.retain(|pipeline| {
            let keep =
                external_format::is_kept(pipeline.last_used, now, &pipeline.sampling, sampled);
            if !keep {
                tracing::debug!(
                    "destroyed the pipeline for external format {:#x}",
                    pipeline.sampling.external_format
                );
                // The GPU has finished every draw that used the pipeline, and its images, whose
                // views use its conversion, were destroyed above.
                pipeline.pipeline.destroy(device);
            }
            keep
        });
    }

    fn create(&mut self, buffer: &HardwareBuffer) -> Result<Imported, Error> {
        let raw = buffer.as_ptr();
        let mut format_properties = vk::AndroidHardwareBufferFormatPropertiesANDROID::default();
        let mut properties =
            vk::AndroidHardwareBufferPropertiesANDROID::default().push(&mut format_properties);
        // SAFETY: `raw` is a live `AHardwareBuffer`, which `buffer` keeps alive, and the
        // structures are valid for writing.
        unsafe {
            self.hardware_buffer
                .get_android_hardware_buffer_properties(raw.cast_const(), &mut properties)
        }
        .call("vkGetAndroidHardwareBufferPropertiesANDROID")?;
        let (allocation_size, memory_type_bits) =
            (properties.allocation_size, properties.memory_type_bits);
        let sampling = Sampling::new(&format_properties)?;
        if memory_type_bits == 0 {
            return Err(Error::Unsupported(
                "no memory type of the headset GPU can hold a decoded hardware buffer".to_owned(),
            ));
        }
        let extent = buffer_extent(buffer)?;
        let conversion = self.pipeline_for(sampling)?;

        let mut imported = Imported {
            buffer: raw.addr(),
            sampling,
            extent,
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            descriptor_set: None,
            foreign_layout: vk::ImageLayout::UNDEFINED,
            last_used: self.draws,
        };
        let memory = Memory {
            buffer: raw,
            size: allocation_size,
            type_index: memory_type_bits.trailing_zeros(),
        };
        match self.create_objects(&mut imported, &memory, conversion) {
            Ok(()) => {
                if let Some(pipeline) = self
                    .pipelines
                    .iter_mut()
                    .find(|pipeline| pipeline.sampling == sampling)
                {
                    imported.descriptor_set = pipeline
                        .pipeline
                        .acquire_import_set(&self.device, imported.view);
                }
                Ok(imported)
            }
            Err(error) => {
                // SAFETY: no work was submitted with the objects.
                unsafe { imported.destroy(&self.device) };
                Err(error)
            }
        }
    }

    /// The conversion of the pipeline for `sampling`, created now if there
    /// is none.
    fn pipeline_for(&mut self, sampling: Sampling) -> Result<vk::SamplerYcbcrConversion, Error> {
        if let Some(pipeline) = self
            .pipelines
            .iter()
            .find(|pipeline| pipeline.sampling == sampling)
        {
            return Ok(pipeline.pipeline.conversion.conversion);
        }
        let mut external_format =
            vk::ExternalFormatANDROID::default().external_format(sampling.external_format);
        let conversion_info = vk::SamplerYcbcrConversionCreateInfo::default()
            .format(sampling.format)
            .ycbcr_model(vk::SamplerYcbcrModelConversion::YCBCR_709)
            .ycbcr_range(vk::SamplerYcbcrRange::ITU_FULL)
            .components(sampling.component_mapping())
            .x_chroma_offset(sampling.x_chroma_offset)
            .y_chroma_offset(sampling.y_chroma_offset)
            .chroma_filter(sampling.filter)
            .push(&mut external_format);
        let pipeline = PicturePipeline::with_conversion(
            &self.device,
            self.target_format,
            &conversion_info,
            EXTERNAL_FORMAT_DESCRIPTORS,
        )?;
        tracing::info!("sampling decoded hardware buffers with {sampling:?}");
        let conversion = pipeline.conversion.conversion;
        self.pipelines.push(FormatPipeline {
            sampling,
            pipeline,
            last_used: self.draws,
        });
        Ok(conversion)
    }

    fn create_objects(
        &self,
        imported: &mut Imported,
        memory: &Memory,
        conversion: vk::SamplerYcbcrConversion,
    ) -> Result<(), Error> {
        let device = &self.device;
        let sampling = &imported.sampling;
        let mut external_format =
            vk::ExternalFormatANDROID::default().external_format(sampling.external_format);
        let mut external_memory = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::ANDROID_HARDWARE_BUFFER_ANDROID);
        // External images must start out UNDEFINED; the first acquire says
        // so too.
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(sampling.format)
            .extent(imported.extent.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push(&mut external_memory)
            .push(&mut external_format);
        // SAFETY: `image_info` and its chain are valid; the extent is the buffer's, as the
        // dedicated import requires.
        imported.image = unsafe { device.create_image(&image_info, None) }.call("vkCreateImage")?;

        let mut import_info =
            vk::ImportAndroidHardwareBufferInfoANDROID::default().buffer(memory.buffer);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(imported.image);
        let allocate_info = vk::MemoryAllocateInfo::default()
            .allocation_size(memory.size)
            .memory_type_index(memory.type_index)
            .push(&mut import_info)
            .push(&mut dedicated);
        // SAFETY: `allocate_info` and its chain are valid, with the size and a memory type that
        // vkGetAndroidHardwareBufferPropertiesANDROID reported for the buffer. The memory takes
        // its own reference to the buffer.
        imported.memory =
            unsafe { device.allocate_memory(&allocate_info, None) }.call("vkAllocateMemory")?;
        // SAFETY: the memory was imported for this image and is not bound.
        unsafe { device.bind_image_memory(imported.image, imported.memory, 0) }
            .call("vkBindImageMemory")?;

        let mut conversion = vk::SamplerYcbcrConversionInfo::default().conversion(conversion);
        let view_info = vk::ImageViewCreateInfo::default()
            .image(imported.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(sampling.format)
            .subresource_range(color_range())
            .push(&mut conversion);
        // SAFETY: `view_info` and its chain are valid; the conversion was created for the
        // image's format.
        imported.view =
            unsafe { device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;
        Ok(())
    }
}

impl Drop for HardwareBufferImports {
    fn drop(&mut self) {
        // SAFETY: the renderer waits for every draw, so no GPU work uses the images or pipelines.
        // The images, whose views use the pipelines' conversions, go first.
        unsafe {
            for image in &self.images {
                image.destroy(&self.device);
            }
        }
        for pipeline in &self.pipelines {
            pipeline.pipeline.destroy(&self.device);
        }
    }
}

/// The memory of a hardware buffer, as Vulkan imports it.
struct Memory {
    buffer: *mut vk::AHardwareBuffer,
    size: vk::DeviceSize,
    type_index: u32,
}

impl Imported {
    /// # Safety
    ///
    /// No submitted work may use the image, and it must not be used again.
    unsafe fn destroy(&self, device: &ash::Device) {
        // SAFETY: the caller guarantees the objects are idle; null handles are ignored, and
        // freeing the memory releases its reference to the buffer.
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// The size of `buffer`, which a dedicated import's image must have. It can
/// be larger than the decoded picture.
fn buffer_extent(buffer: &HardwareBuffer) -> Result<vk::Extent2D, Error> {
    let raw = NonNull::new(buffer.as_ptr()).expect("a HardwareBuffer holds a buffer");
    // SAFETY: `raw` is a live `AHardwareBuffer`, which `buffer` keeps alive while the wrapper,
    // which takes and releases no reference, is used.
    let description =
        unsafe { ndk::hardware_buffer::HardwareBuffer::from_ptr(raw.cast()) }.describe();
    if description.layers != 1 {
        return Err(Error::Unsupported(format!(
            "a decoded hardware buffer has {} layers, and the renderer samples one",
            description.layers
        )));
    }
    Ok(vk::Extent2D {
        width: description.width,
        height: description.height,
    })
}
