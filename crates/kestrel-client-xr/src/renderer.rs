//! Draws decoded eye pictures into colour images such as swapchain images.
//!
//! Each eye's picture lives in a `G8_B8R8_2PLANE_420_UNORM` image, or a
//! `G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16` image for a 10-bit stream, that
//! the fragment shader samples through a `VkSamplerYcbcrConversion`, undoing
//! the frame's foveation warp. Each format has its own conversion and
//! pipeline. Frames in system memory, from the `ffmpeg` decoder, are copied
//! into an image of the renderer's through a staging buffer. Frames in
//! dmabufs, from the `v4l2` decoder, are sampled where the decoder wrote them
//! (the `import` module), and so are frames in Android hardware buffers, from
//! the `mediacodec` decoder (the `hardware_buffer` module). Normal draws
//! submit asynchronously so the GPU overlaps with compositor submission and
//! `xrWaitFrame`, and the CPU waits for the previous submission in
//! [`Renderer::finish_pending`] before starting the next draw or dropping
//! shown frames. Read-back draws wait synchronously before returning pixels.

use std::io::Cursor;
use std::time::Duration;

use ash::vk::{self, TaggedStructure as _};
#[cfg(target_os = "linux")]
use kestrel_decode::DRM_FORMAT_MOD_LINEAR;
use kestrel_decode::{DecodedFrame, FrameStorage};
use kestrel_foveation::{Foveation, ShaderWarp};
use kestrel_proto::control::AlphaFormat;
use kestrel_proto::frame::AlphaBand;

use super::gpu::Gpu;
#[cfg(target_os = "android")]
use super::hardware_buffer::HardwareBufferImports;
#[cfg(target_os = "linux")]
use super::import::{self, Imports};
use super::memory::{self, HostBuffer, ReadBack};
use super::picture::{Conversion, PictureFormat, PictureMemory};
use super::sink::EyeImage;
use super::{Call as _, Error};

/// SPIR-V for `shaders/eye.vert` and `shaders/eye.frag`, checked in so the
/// crate builds without a shader compiler. Regenerate them from the
/// repository root with
/// `glslangValidator --target-env vulkan1.3 -o crates/kestrel-client-xr/src/shaders/eye.vert.spv crates/kestrel-client-xr/src/shaders/eye.vert`,
/// and the same for `eye.frag`; the `spirv_matches_source` test fails until
/// they are.
const VERTEX_SHADER: &[u8] = include_bytes!("shaders/eye.vert.spv");
const FRAGMENT_SHADER: &[u8] = include_bytes!("shaders/eye.frag.spv");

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
    /// The warp the frame was encoded through, from its metadata.
    pub foveation: Option<Foveation>,
    /// The alpha band below the picture's colour.
    pub alpha: Option<AlphaFormat>,
    /// Draw the band's alpha. Otherwise the picture is opaque.
    pub alpha_blended: bool,
}

/// Bytes of `eye.frag`'s push constants: the warp with inverse scale, the
/// alpha band's layout with inverse scale, the picture's sizes and the
/// inverse size of the image it is sampled from.
const PUSH_CONSTANTS_SIZE: u32 = 88;

/// Valid specialization combinations of `(warped, show_band, alpha, cubic)`.
/// `show_band` only applies when `warped` is set, so 3 * 2 * 2 = 12 variants.
const PIPELINE_VARIANTS: usize = 12;

/// Descriptor sets reserved per [`PicturePipeline`] for imported dmabufs and
/// hardware buffers so steady-state draws avoid `vkUpdateDescriptorSets`.
const CACHED_IMPORT_SETS: u32 = 32;

/// Foveation warp specialization of `eye.frag`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum WarpMode {
    #[default]
    None,
    Warp,
    WarpWithBand,
}

/// Flags selecting one specialized variant of `eye.frag`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PipelineVariant {
    pub warp: WarpMode,
    pub alpha: bool,
    pub cubic: bool,
}

impl PipelineVariant {
    const fn index(self) -> usize {
        let warp_mode = match self.warp {
            WarpMode::None => 0,
            WarpMode::Warp => 1,
            WarpMode::WarpWithBand => 2,
        };
        warp_mode + (self.alpha as usize) * 3 + (self.cubic as usize) * 6
    }

    const fn spec_bytes(self) -> [u8; 16] {
        let warped = !matches!(self.warp, WarpMode::None);
        let show_band = matches!(self.warp, WarpMode::WarpWithBand);
        let values = [
            if warped { vk::TRUE } else { vk::FALSE },
            if show_band { vk::TRUE } else { vk::FALSE },
            if self.alpha { vk::TRUE } else { vk::FALSE },
            if self.cubic { vk::TRUE } else { vk::FALSE },
        ];
        let mut bytes = [0u8; 16];
        let mut i = 0;
        while i < 4 {
            let word = values[i].to_ne_bytes();
            bytes[i * 4] = word[0];
            bytes[i * 4 + 1] = word[1];
            bytes[i * 4 + 2] = word[2];
            bytes[i * 4 + 3] = word[3];
            i += 1;
        }
        bytes
    }
}

const ALL_VARIANTS: [PipelineVariant; PIPELINE_VARIANTS] = [
    PipelineVariant {
        warp: WarpMode::None,
        alpha: false,
        cubic: false,
    },
    PipelineVariant {
        warp: WarpMode::Warp,
        alpha: false,
        cubic: false,
    },
    PipelineVariant {
        warp: WarpMode::WarpWithBand,
        alpha: false,
        cubic: false,
    },
    PipelineVariant {
        warp: WarpMode::None,
        alpha: true,
        cubic: false,
    },
    PipelineVariant {
        warp: WarpMode::Warp,
        alpha: true,
        cubic: false,
    },
    PipelineVariant {
        warp: WarpMode::WarpWithBand,
        alpha: true,
        cubic: false,
    },
    PipelineVariant {
        warp: WarpMode::None,
        alpha: false,
        cubic: true,
    },
    PipelineVariant {
        warp: WarpMode::Warp,
        alpha: false,
        cubic: true,
    },
    PipelineVariant {
        warp: WarpMode::WarpWithBand,
        alpha: false,
        cubic: true,
    },
    PipelineVariant {
        warp: WarpMode::None,
        alpha: true,
        cubic: true,
    },
    PipelineVariant {
        warp: WarpMode::Warp,
        alpha: true,
        cubic: true,
    },
    PipelineVariant {
        warp: WarpMode::WarpWithBand,
        alpha: true,
        cubic: true,
    },
];

#[cfg(target_os = "linux")]
const SHOWN_STORAGE: &str = "the OpenXR renderer shows frames in system memory or dmabufs";
#[cfg(target_os = "android")]
const SHOWN_STORAGE: &str = "the OpenXR renderer shows frames in system memory or hardware buffers";
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SHOWN_STORAGE: &str = "the OpenXR renderer shows frames in system memory";

pub(crate) struct Renderer {
    device: ash::Device,
    queue: vk::Queue,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    target_format: vk::Format,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    /// Two GPU timestamp queries (`TOP_OF_PIPE` and `BOTTOM_OF_PIPE`), when
    /// the graphics queue family reports timestamp support.
    timestamps: Option<TimestampQueries>,
    /// The asynchronous submission currently running on the GPU, if any.
    in_flight: Option<InFlight>,
    /// By [`PictureFormat::index`]. NV12's is always there, and P010's where
    /// the GPU samples P010.
    pipelines: [Option<PicturePipeline>; 2],
    textures: [Option<Texture>; 2],
    /// `None` where the GPU cannot import dmabufs.
    #[cfg(target_os = "linux")]
    imports: Option<Imports>,
    /// `None` where the GPU cannot import hardware buffers.
    #[cfg(target_os = "android")]
    hardware_buffers: Option<HardwareBufferImports>,
    /// Tint each warped picture's full-resolution band and mark its center.
    show_band: bool,
    /// The display's refresh interval, once the frame loop knows it.
    frame_period: Option<Duration>,
    filter_budget: FilterBudget,
}

/// GPU timestamp query pool and conversion parameters for measuring draw time.
struct TimestampQueries {
    pool: vk::QueryPool,
    /// Nanoseconds per timestamp tick (`VkPhysicalDeviceLimits::timestampPeriod`).
    period_ns: f32,
    /// Number of valid low bits in each counter reading (`timestampValidBits`).
    valid_bits: u32,
}

/// An asynchronous draw submitted to the GPU whose fence has not been waited
/// on yet.
struct InFlight {
    sources: [Option<Source>; 2],
    frame_period: Option<Duration>,
}

/// Whether draws can afford the Catmull-Rom filter. A draw that takes most of the
/// refresh interval misses refreshes, so the filter goes when the smoothed draw time
/// passes [`MOST_DRAW_SHARE`] of the interval and returns below [`LEAST_DRAW_SHARE`].
/// On a Steam Frame at 2704x2704 the draw took 6.7 ms without the filter and 8.0 ms
/// with it, of 8.3 ms at 120 Hz (results/reconstruction.md).
#[derive(Debug, Clone, Copy, PartialEq)]
struct FilterBudget {
    /// The smoothed time of a draw, as a share of the refresh interval. It starts at 0,
    /// so that a slow first draw does not turn the filter off.
    draw_share: f32,
    sharp: bool,
}

/// The share of the refresh interval above which the filter is turned off.
const MOST_DRAW_SHARE: f32 = 0.75;
/// The share below which it is turned on again. The filter added a fifth to the draw
/// time, so a draw at this share stays under [`MOST_DRAW_SHARE`] with it.
const LEAST_DRAW_SHARE: f32 = 0.5;
/// The weight of a new draw in the smoothed draw time, about a second of draws.
const DRAW_SMOOTHING: f32 = 0.01;

impl FilterBudget {
    const fn new() -> Self {
        Self {
            draw_share: 0.0,
            sharp: true,
        }
    }

    /// Takes a draw that lasted `draw` of a refresh interval of `period`, and returns
    /// whether the filter was turned on or off by it.
    fn record(&mut self, draw: Duration, period: Duration) -> Option<bool> {
        if period.is_zero() {
            return None;
        }
        let taken = draw.as_secs_f32() / period.as_secs_f32();
        self.draw_share += DRAW_SMOOTHING * (taken - self.draw_share);
        let smoothed = self.draw_share;
        let sharp = if self.sharp {
            smoothed <= MOST_DRAW_SHARE
        } else {
            smoothed < LEAST_DRAW_SHARE
        };
        (sharp != self.sharp).then(|| {
            self.sharp = sharp;
            sharp
        })
    }
}

/// Where an eye's picture is sampled from in a draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The eye's texture, after copying the staged picture into it if
    /// `copy` is set.
    Texture { copy: bool },
    /// An imported dmabuf, by its index in [`Imports`].
    #[cfg(target_os = "linux")]
    Dmabuf(usize),
    /// An imported hardware buffer, by its index in
    /// [`HardwareBufferImports`].
    #[cfg(target_os = "android")]
    HardwareBuffer(usize),
}

/// An eye's picture, ready to draw.
#[derive(Debug, Clone, Copy)]
struct Prepared {
    source: Source,
    binding: Binding,
}

/// What an eye's draw binds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Binding {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
    /// The size of the image the picture is sampled from, in texels. A
    /// decoder's buffer can be larger than its picture.
    image_size: [u32; 2],
}

/// What draws pictures of one format: the `Y'CbCr` conversion and sampler
/// they are sampled through, per-eye and cached import descriptor sets, and
/// the specialized pipeline variants.
pub(crate) struct PicturePipeline {
    pub conversion: Conversion,
    /// The largest picture the GPU copies into an image of this format.
    max_upload_extent: vk::Extent2D,
    sampler: vk::Sampler,
    /// Whether the sampler filters linearly, not to the nearest texel.
    filters_linearly: bool,
    set_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    sets: [vk::DescriptorSet; 2],
    /// The image view currently written to `sets[eye]`, to skip redundant
    /// `vkUpdateDescriptorSets` calls.
    bound_views: [vk::ImageView; 2],
    /// Descriptor sets returned by evicted imports, ready for reuse.
    free_import_sets: Vec<vk::DescriptorSet>,
    /// Number of import descriptor sets allocated from `descriptor_pool`.
    allocated_import_sets: u32,
    pipeline_layout: vk::PipelineLayout,
    pipelines: [vk::Pipeline; PIPELINE_VARIANTS],
}

/// Decoded planes in system memory, of either format.
struct Planes<'a> {
    format: PictureFormat,
    y: &'a [u8],
    uv: &'a [u8],
    y_stride: usize,
    uv_stride: usize,
}

impl<'a> Planes<'a> {
    fn of(storage: &'a FrameStorage) -> Option<Self> {
        let (format, y, uv, y_stride, uv_stride) = match storage {
            FrameStorage::Cpu(planes) => (
                PictureFormat::Nv12,
                &planes.y,
                &planes.uv,
                planes.y_stride,
                planes.uv_stride,
            ),
            FrameStorage::CpuP010(planes) => (
                PictureFormat::P010,
                &planes.y,
                &planes.uv,
                planes.y_stride,
                planes.uv_stride,
            ),
            _ => return None,
        };
        Some(Self {
            format,
            y,
            uv,
            y_stride,
            uv_stride,
        })
    }
}

/// One eye's picture on the GPU and the staging buffer it is copied through.
struct Texture {
    format: PictureFormat,
    frame_id: u64,
    extent: vk::Extent2D,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    view: vk::ImageView,
    staging: HostBuffer,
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
            timestamps: None,
            in_flight: None,
            pipelines: [None, None],
            textures: [None, None],
            #[cfg(target_os = "linux")]
            imports: None,
            #[cfg(target_os = "android")]
            hardware_buffers: None,
            show_band: false,
            frame_period: None,
            filter_budget: FilterBudget::new(),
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

        // SAFETY: `physical_device` belongs to `instance`.
        let properties = unsafe {
            gpu.instance
                .get_physical_device_properties(gpu.physical_device)
        };
        // SAFETY: `physical_device` belongs to `instance`.
        let families = unsafe {
            gpu.instance
                .get_physical_device_queue_family_properties(gpu.physical_device)
        };
        let valid_bits = families
            .get(gpu.queue_family as usize)
            .map_or(0, |family| family.timestamp_valid_bits);
        let period_ns = properties.limits.timestamp_period;
        if valid_bits > 0 && period_ns.is_finite() && period_ns > 0.0 {
            let query_info = vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2);
            // SAFETY: `query_info` is valid.
            let pool =
                unsafe { device.create_query_pool(&query_info, None) }.call("vkCreateQueryPool")?;
            self.timestamps = Some(TimestampQueries {
                pool,
                period_ns,
                valid_bits,
            });
        }

        self.pipelines[PictureFormat::Nv12.index()] = Some(PicturePipeline::new(
            gpu,
            PictureFormat::Nv12,
            self.target_format,
        )?);
        self.pipelines[PictureFormat::P010.index()] =
            PicturePipeline::new(gpu, PictureFormat::P010, self.target_format)
                .inspect_err(|error| tracing::info!("no 10-bit pictures: {error}"))
                .ok();
        #[cfg(target_os = "linux")]
        if gpu.imports_buffers {
            let conversions = self
                .pipelines
                .each_ref()
                .map(|pipeline| pipeline.as_ref().map(|pipeline| pipeline.conversion));
            self.imports = Some(Imports::new(gpu, conversions));
        }
        #[cfg(target_os = "android")]
        if gpu.imports_buffers {
            self.hardware_buffers = Some(HardwareBufferImports::new(gpu, self.target_format));
        }
        Ok(())
    }

    /// Whether the renderer draws `format` pictures that a decoder leaves in
    /// `memory`.
    pub fn samples(&self, format: PictureFormat, memory: PictureMemory) -> bool {
        let has_pipeline = self.pipelines[format.index()].is_some();
        match memory {
            PictureMemory::System => has_pipeline,
            #[cfg(target_os = "linux")]
            PictureMemory::Dmabuf => {
                has_pipeline
                    && self.imports.as_ref().is_some_and(|imports| {
                        imports
                            .supports(format)
                            .inspect_err(|error| tracing::info!("{error}"))
                            .is_ok()
                    })
            }
            // The decoder's external format is known only from its first
            // buffer, which then gets a pipeline of its own.
            #[cfg(target_os = "android")]
            PictureMemory::HardwareBuffer => self.hardware_buffers.is_some(),
            #[cfg(not(target_os = "linux"))]
            PictureMemory::Dmabuf => false,
            #[cfg(not(target_os = "android"))]
            PictureMemory::HardwareBuffer => false,
        }
    }

    /// The pipeline of `format`, or why the renderer cannot draw it.
    fn pipeline(&self, format: PictureFormat) -> Result<&PicturePipeline, Error> {
        self.pipelines[format.index()].as_ref().ok_or_else(|| {
            Error::Unsupported(format!(
                "the headset GPU cannot sample {} pictures through a Y'CbCr conversion",
                format.name()
            ))
        })
    }

    fn pipeline_mut(&mut self, format: PictureFormat) -> Result<&mut PicturePipeline, Error> {
        self.pipelines[format.index()].as_mut().ok_or_else(|| {
            Error::Unsupported(format!(
                "the headset GPU cannot sample {} pictures through a Y'CbCr conversion",
                format.name()
            ))
        })
    }

    /// Tints the full-resolution band of each warped picture drawn from now
    /// on, with a dot at its center, or stops.
    pub fn show_band(&mut self, on: bool) {
        self.show_band = on;
    }

    /// Tells the renderer the display's refresh interval, which its draws have to fit.
    pub fn set_frame_period(&mut self, period: Duration) {
        self.frame_period = Some(period);
    }

    /// Draws each eye's picture into its target, or clears the target to
    /// black where an eye has none. Without `read_back`, submits
    /// asynchronously so GPU work overlaps with `xrEndFrame` and
    /// `xrWaitFrame`; call [`finish_pending`](Self::finish_pending) or
    /// [`wait_idle`](Self::wait_idle) before dropping sampled frames. With
    /// `read_back`, waits for the GPU and returns what the targets hold.
    pub fn draw(
        &mut self,
        pictures: [Option<Picture<'_>>; 2],
        targets: [Target; 2],
        read_back: bool,
    ) -> Result<Option<[EyeImage; 2]>, Error> {
        self.draw_pictures(pictures, targets, read_back)
    }

    /// Waits for any asynchronous draw in flight to finish on the GPU,
    /// finalises its imported buffers and updates the filter budget from its
    /// GPU timestamp duration.
    pub fn finish_pending(&mut self) -> Result<(), Error> {
        let Some(in_flight) = self.in_flight.take() else {
            return Ok(());
        };
        self.wait_fence()?;
        self.finish_imports(in_flight.sources);
        if let Some(period) = in_flight.frame_period
            && let Some(gpu_time) = self.read_gpu_time()
        {
            self.record_draw_time(gpu_time, period);
        }
        Ok(())
    }

    fn record_draw_time(&mut self, draw: Duration, period: Duration) {
        if let Some(sharp) = self.filter_budget.record(draw, period) {
            let period_ms = period.as_secs_f32() * 1000.0;
            if sharp {
                tracing::info!(
                    "draws leave room in the {period_ms:.1} ms refresh interval; enlarging \
                     pictures with the Catmull-Rom filter again"
                );
            } else {
                tracing::info!(
                    "draws take most of the {period_ms:.1} ms refresh interval; enlarging \
                     pictures with the bilinear filter"
                );
            }
        }
    }

    fn read_gpu_time(&self) -> Option<Duration> {
        let timestamps = self.timestamps.as_ref()?;
        let mut values = [0u64; 2];
        // SAFETY: the fence for the submission that wrote queries 0 and 1 has signalled.
        let result = unsafe {
            self.device.get_query_pool_results(
                timestamps.pool,
                0,
                &mut values,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
            )
        };
        match result {
            Ok(()) => timestamp_duration(
                values[0],
                values[1],
                timestamps.valid_bits,
                timestamps.period_ns,
            ),
            Err(error) => {
                tracing::debug!("vkGetQueryPoolResults failed: {error}");
                None
            }
        }
    }

    fn draw_pictures(
        &mut self,
        pictures: [Option<Picture<'_>>; 2],
        targets: [Target; 2],
        read_back: bool,
    ) -> Result<Option<[EyeImage; 2]>, Error> {
        // Ensure the previous submission finished before reusing the command
        // buffer, descriptor sets, textures, imports or query pool.
        self.finish_pending()?;

        // Everything that can fail on the host happens before recording, so a
        // failure never leaves the command buffer recording.
        let layouts = pictures.map(|picture| picture.map(PictureLayout::of));
        let mut prepared = [None; 2];
        for (eye, picture) in pictures.iter().enumerate() {
            if let Some(picture) = picture {
                let layout = layouts[eye].expect("layout exists for picture");
                let warp = match (layout.warp.is_some(), self.show_band) {
                    (false, _) => WarpMode::None,
                    (true, false) => WarpMode::Warp,
                    (true, true) => WarpMode::WarpWithBand,
                };
                let variant = PipelineVariant {
                    warp,
                    alpha: layout.alpha_blended && layout.band.is_some(),
                    cubic: self.filter_budget.sharp,
                };
                prepared[eye] = Some(
                    self.prepare(eye, *picture, variant)
                        .map_err(|error| Error::Picture(Box::new(error)))?,
                );
            }
        }
        let read_backs = if read_back {
            Some(self.read_back_buffers(targets)?)
        } else {
            None
        };

        let sources = prepared.map(|prepared| prepared.map(|prepared| prepared.source));
        let submitted = self
            .record(prepared, layouts, targets, read_backs.as_ref())
            .and_then(|()| self.submit());
        if submitted.is_ok() {
            self.in_flight = Some(InFlight {
                sources,
                frame_period: self.frame_period,
            });
        }
        let Some(buffers) = read_backs else {
            submitted?;
            return Ok(None);
        };
        let drawn = submitted.and_then(|()| self.finish_pending());
        let images = drawn.as_ref().ok().map(|()| {
            buffers.each_ref().map(|buffer| {
                // SAFETY: the draw and its copies finished.
                let rgba = unsafe { buffer.srgb_rgba(self.target_format) };
                eye_image(buffer.extent(), &rgba)
            })
        });
        for buffer in buffers {
            buffer.destroy(&self.device);
        }
        drawn?;
        Ok(images)
    }

    /// Tells the imports that the GPU has finished a draw that sampled
    /// `sources`.
    fn finish_imports(&mut self, sources: [Option<Source>; 2]) {
        #[cfg(target_os = "linux")]
        if let Some(imports) = &mut self.imports {
            imports.finish_draw(
                sources.into_iter().filter_map(|source| match source {
                    Some(Source::Dmabuf(index)) => Some(index),
                    _ => None,
                }),
                &mut self.pipelines,
            );
        }
        #[cfg(target_os = "android")]
        if let Some(imports) = &mut self.hardware_buffers {
            imports.finish_draw(sources.into_iter().filter_map(|source| match source {
                Some(Source::HardwareBuffer(index)) => Some(index),
                _ => None,
            }));
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = sources;
    }

    fn record(
        &self,
        prepared: [Option<Prepared>; 2],
        layouts: [Option<PictureLayout>; 2],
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
        if let Some(timestamps) = &self.timestamps {
            // SAFETY: the command buffer is recording, the previous submission finished, and the
            // pool holds two timestamp queries.
            unsafe {
                device.cmd_reset_query_pool(command_buffer, timestamps.pool, 0, 2);
                device.cmd_write_timestamp2(
                    command_buffer,
                    vk::PipelineStageFlags2::TOP_OF_PIPE,
                    timestamps.pool,
                    0,
                );
            }
        }
        let sources = prepared.map(|prepared| prepared.map(|prepared| prepared.source));
        for (eye, source) in sources.into_iter().enumerate() {
            if let (Some(Source::Texture { copy: true }), Some(texture)) =
                (source, &self.textures[eye])
            {
                // SAFETY: the command buffer is recording and the GPU is idle.
                unsafe { texture.record_copy(device, command_buffer) };
            }
        }
        // Batch both target transitions and any foreign acquires into a single
        // pipeline barrier before the eye draws.
        let range = color_range();
        let mut pre_barriers = [vk::ImageMemoryBarrier2::default(); 4];
        let mut pre_count = 0;
        for target in &targets {
            // Every pixel is either overwritten by the full-screen triangle or cleared.
            pre_barriers[pre_count] = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .image(target.image)
                .subresource_range(range);
            pre_count += 1;
        }
        let same_foreign = sources[0].is_some() && sources[0] == sources[1];
        for (eye, source) in sources.into_iter().enumerate() {
            if eye == 1 && same_foreign {
                continue;
            }
            if let Some(barrier) = self.acquire_barrier(source) {
                pre_barriers[pre_count] = barrier;
                pre_count += 1;
            }
        }
        // SAFETY: the command buffer is recording on the renderer's queue.
        unsafe {
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&pre_barriers[..pre_count]),
            );
        }
        for (eye, target) in targets.iter().enumerate() {
            let binding = prepared[eye].map(|prepared| prepared.binding);
            self.record_draw(*target, binding, layouts[eye]);
        }
        let mut post_barriers = [vk::ImageMemoryBarrier2::default(); 2];
        let mut post_count = 0;
        for (eye, source) in sources.into_iter().enumerate() {
            if eye == 1 && same_foreign {
                continue;
            }
            if let Some(barrier) = self.release_barrier(source) {
                post_barriers[post_count] = barrier;
                post_count += 1;
            }
        }
        if post_count > 0 {
            // SAFETY: the command buffer is recording, after the acquires and draws.
            unsafe {
                device.cmd_pipeline_barrier2(
                    command_buffer,
                    &vk::DependencyInfo::default()
                        .image_memory_barriers(&post_barriers[..post_count]),
                );
            }
        }
        if let Some(timestamps) = &self.timestamps {
            // SAFETY: the command buffer is recording, outside rendering, after the draws and
            // releases.
            unsafe {
                device.cmd_write_timestamp2(
                    command_buffer,
                    vk::PipelineStageFlags2::BOTTOM_OF_PIPE,
                    timestamps.pool,
                    1,
                );
            }
        }
        for (buffer, target) in read_backs.into_iter().flatten().zip(targets) {
            // SAFETY: the command buffer is recording, after the draws.
            unsafe { buffer.record_copy(device, command_buffer, target) };
        }
        // SAFETY: the command buffer is recording.
        unsafe { device.end_command_buffer(command_buffer) }.call("vkEndCommandBuffer")
    }

    fn acquire_barrier(&self, source: Option<Source>) -> Option<vk::ImageMemoryBarrier2<'static>> {
        match source {
            #[cfg(target_os = "linux")]
            Some(Source::Dmabuf(index)) => self
                .imports
                .as_ref()
                .map(|imports| imports.acquire_barrier(index)),
            #[cfg(target_os = "android")]
            Some(Source::HardwareBuffer(index)) => self
                .hardware_buffers
                .as_ref()
                .map(|imports| imports.acquire_barrier(index)),
            _ => None,
        }
    }

    fn release_barrier(&self, source: Option<Source>) -> Option<vk::ImageMemoryBarrier2<'static>> {
        match source {
            #[cfg(target_os = "linux")]
            Some(Source::Dmabuf(index)) => self
                .imports
                .as_ref()
                .map(|imports| imports.release_barrier(index)),
            #[cfg(target_os = "android")]
            Some(Source::HardwareBuffer(index)) => self
                .hardware_buffers
                .as_ref()
                .map(|imports| imports.release_barrier(index)),
            _ => None,
        }
    }

    fn submit(&self) -> Result<(), Error> {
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
                .call("vkQueueSubmit2")
        }
    }

    fn wait_fence(&self) -> Result<(), Error> {
        let timeout = u64::try_from(GPU_TIMEOUT.as_nanos()).unwrap_or(u64::MAX);
        // SAFETY: the fence was submitted by `submit`.
        match unsafe { self.device.wait_for_fences(&[self.fence], true, timeout) } {
            Err(vk::Result::TIMEOUT) => Err(Error::Unsupported(format!(
                "drawing a frame took longer than {GPU_TIMEOUT:?}; the GPU may be hung"
            ))),
            other => other.call("vkWaitForFences"),
        }
    }

    /// Makes `picture` ready to sample for `eye` and selects its descriptor set
    /// and specialized pipeline variant.
    fn prepare(
        &mut self,
        eye: usize,
        picture: Picture<'_>,
        variant: PipelineVariant,
    ) -> Result<Prepared, Error> {
        let frame = picture.frame;
        let picture_size = [frame.width, frame.height];
        #[cfg(target_os = "android")]
        if let FrameStorage::HardwareBuffer(buffer) = &frame.storage {
            let imports = self.hardware_buffers.as_mut().ok_or_else(|| {
                Error::Unsupported(
                    "the headset GPU cannot sample decoded hardware buffers; it lacks \
                     VK_ANDROID_external_memory_android_hardware_buffer"
                        .to_owned(),
                )
            })?;
            let (index, binding) = imports.prepare(eye, frame, buffer, variant)?;
            return Ok(Prepared {
                source: Source::HardwareBuffer(index),
                binding,
            });
        }
        #[cfg(target_os = "linux")]
        if let FrameStorage::Dmabuf(dmabuf) = &frame.storage {
            let imports = self.imports.as_mut().ok_or_else(|| {
                Error::Unsupported(
                    "the headset GPU cannot sample decoded dmabufs; it lacks one of \
                     VK_KHR_external_memory_fd, VK_EXT_external_memory_dma_buf, \
                     VK_EXT_image_drm_format_modifier and VK_EXT_queue_family_foreign"
                        .to_owned(),
                )
            })?;
            let (index, format, cached_set) = imports.import(frame, dmabuf, &mut self.pipelines)?;
            let set = if let Some(set) = cached_set {
                set
            } else {
                let view = imports.view(index);
                let device = self.device.clone();
                let pipeline = self.pipeline_mut(format)?;
                pipeline.write_descriptor_uncached(&device, eye, view);
                pipeline.eye_set(eye)
            };
            let binding = self.pipeline(format)?.binding(set, picture_size, variant);
            return Ok(Prepared {
                source: Source::Dmabuf(index),
                binding,
            });
        }
        let planes = Planes::of(&frame.storage)
            .ok_or_else(|| Error::Unsupported(SHOWN_STORAGE.to_owned()))?;
        let copy = self.stage(eye, picture, &planes)?;
        let view = self.textures[eye]
            .as_ref()
            .expect("staging creates the texture")
            .view;
        let device = self.device.clone();
        let pipeline = self.pipeline_mut(planes.format)?;
        pipeline.write_descriptor(&device, eye, view);
        let set = pipeline.eye_set(eye);
        let binding = pipeline.binding(set, picture_size, variant);
        Ok(Prepared {
            source: Source::Texture { copy },
            binding,
        })
    }

    /// Copies `planes` into the eye's staging buffer if they differ from the
    /// picture in the eye's texture, creating the texture at the picture's
    /// size and format. Returns whether the copy into the texture must be
    /// recorded.
    fn stage(
        &mut self,
        eye: usize,
        picture: Picture<'_>,
        planes: &Planes<'_>,
    ) -> Result<bool, Error> {
        let frame = picture.frame;
        let extent = vk::Extent2D {
            width: frame.width,
            height: frame.height,
        };
        let format = planes.format;
        let current = self.textures[eye].as_ref().map(|texture| {
            (
                texture.frame_id,
                (texture.extent, texture.format),
                texture.staging.len(),
            )
        });
        if !picture.is_new
            && current.is_some_and(|(id, kind, _)| id == frame.frame_id && kind == (extent, format))
        {
            return Ok(false);
        }
        check_planes(planes, extent)?;
        let staging_len = staging_layout(planes).1;
        if current.is_none_or(|(_, kind, len)| kind != (extent, format) || len < staging_len) {
            if let Some(old) = self.textures[eye].take() {
                if let Some(pipeline) = &mut self.pipelines[old.format.index()] {
                    pipeline.invalidate_bound_view(eye);
                }
                old.destroy(&self.device);
            }
            self.textures[eye] = Some(Texture::new(self, format, extent, staging_len)?);
        }
        let texture = self.textures[eye]
            .as_mut()
            .expect("the texture was created above");
        texture.stage(frame.frame_id, planes);
        Ok(true)
    }

    /// Records a draw into `target`: the picture `binding` samples, laid out
    /// as `layout` says, or a clear to black without one.
    fn record_draw(&self, target: Target, binding: Option<Binding>, layout: Option<PictureLayout>) {
        let device = &self.device;
        let command_buffer = self.command_buffer;
        // Full-screen draws overwrite every pixel of the target, avoiding a
        // redundant tile clear on mobile GPUs.
        let load_op = if binding.is_some() {
            vk::AttachmentLoadOp::DONT_CARE
        } else {
            vk::AttachmentLoadOp::CLEAR
        };
        let attachments = [vk::RenderingAttachmentInfo::default()
            .image_view(target.view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(load_op)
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
        // descriptor set are valid, and the set points at the picture `prepare` made ready.
        unsafe {
            device.cmd_begin_rendering(command_buffer, &rendering);
            if let Some(binding) = binding {
                device.cmd_push_constants(
                    command_buffer,
                    binding.layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &push_constants(layout.unwrap_or_default(), binding.image_size),
                );
                device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    binding.pipeline,
                );
                device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    binding.layout,
                    0,
                    &[binding.set],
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
        let new =
            |target: Target| ReadBack::new(&self.device, &self.memory_properties, target.extent);
        let first = new(targets[0])?;
        match new(targets[1]) {
            Ok(second) => Ok([first, second]),
            Err(error) => {
                first.destroy(&self.device);
                Err(error)
            }
        }
    }

    /// Waits until the queue has finished all submitted work, including work
    /// the OpenXR runtime submitted to it, and finishes any in-flight draw.
    pub fn wait_idle(&mut self) {
        if let Err(error) = self.finish_pending() {
            tracing::warn!("pending draw failed while waiting for idle: {error}");
        }
        // SAFETY: the queue is only used from the thread that drives the session.
        if let Err(error) = unsafe { self.device.queue_wait_idle(self.queue) } {
            tracing::warn!("vkQueueWaitIdle failed: {error}");
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        if self.in_flight.is_some() {
            self.wait_idle();
        }
        let device = &self.device;
        for texture in self.textures.iter_mut().filter_map(Option::take) {
            texture.destroy(device);
        }
        // The imported images use the conversions destroyed below.
        #[cfg(target_os = "linux")]
        {
            self.imports = None;
        }
        #[cfg(target_os = "android")]
        {
            self.hardware_buffers = None;
        }
        for pipeline in self.pipelines.iter().flatten() {
            pipeline.destroy(device);
        }
        // SAFETY: any in-flight draw was waited on above, so the GPU uses none of these objects.
        // Null handles are ignored.
        unsafe {
            if let Some(timestamps) = self.timestamps.take() {
                device.destroy_query_pool(timestamps.pool, None);
            }
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.command_pool, None);
        }
    }
}

impl PicturePipeline {
    /// Creates the conversion, sampler, descriptor sets and pipeline that
    /// draw `format` pictures into images of `target_format`.
    fn new(gpu: &Gpu, format: PictureFormat, target_format: vk::Format) -> Result<Self, Error> {
        let sampling = picture_sampling(gpu, format)?;
        let conversion_info = vk::SamplerYcbcrConversionCreateInfo::default()
            .format(format.vk_format())
            .ycbcr_model(vk::SamplerYcbcrModelConversion::YCBCR_709)
            .ycbcr_range(vk::SamplerYcbcrRange::ITU_FULL)
            .x_chroma_offset(sampling.chroma_offset)
            .y_chroma_offset(sampling.chroma_offset)
            .chroma_filter(sampling.filter);
        let upload = image_support(gpu, format, None)?;
        let mut pipeline = Self::with_conversion(
            &gpu.device,
            target_format,
            &conversion_info,
            combined_image_sampler_descriptor_count(gpu, format, upload.descriptor_count),
        )?;
        pipeline.conversion.features = sampling.features;
        pipeline.max_upload_extent = vk::Extent2D {
            width: upload.max_extent.width,
            height: upload.max_extent.height,
        };
        Ok(pipeline)
    }

    /// Creates the conversion `conversion_info` describes and the sampler,
    /// descriptor sets and pipeline that draw through it into images of
    /// `target_format`. One combined image sampler of the picture format
    /// takes `descriptor_count` descriptors. Nothing is uploaded into images
    /// of the format.
    pub(crate) fn with_conversion(
        device: &ash::Device,
        target_format: vk::Format,
        conversion_info: &vk::SamplerYcbcrConversionCreateInfo<'_>,
        descriptor_count: u32,
    ) -> Result<Self, Error> {
        let mut pipeline = Self {
            conversion: Conversion {
                conversion: vk::SamplerYcbcrConversion::null(),
                features: vk::FormatFeatureFlags::empty(),
            },
            max_upload_extent: vk::Extent2D::default(),
            sampler: vk::Sampler::null(),
            filters_linearly: false,
            set_layout: vk::DescriptorSetLayout::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            sets: [vk::DescriptorSet::null(); 2],
            bound_views: [vk::ImageView::null(); 2],
            free_import_sets: Vec::new(),
            allocated_import_sets: 0,
            pipeline_layout: vk::PipelineLayout::null(),
            pipelines: [vk::Pipeline::null(); PIPELINE_VARIANTS],
        };
        if let Err(error) =
            pipeline.create(device, target_format, conversion_info, descriptor_count)
        {
            pipeline.destroy(device);
            return Err(error);
        }
        Ok(pipeline)
    }

    fn create(
        &mut self,
        device: &ash::Device,
        target_format: vk::Format,
        conversion_info: &vk::SamplerYcbcrConversionCreateInfo<'_>,
        descriptor_count: u32,
    ) -> Result<(), Error> {
        let filter = conversion_info.chroma_filter;
        // SAFETY: `conversion_info` and its chain are valid and the device enables
        // samplerYcbcrConversion.
        self.conversion.conversion =
            unsafe { device.create_sampler_ycbcr_conversion(conversion_info, None) }
                .call("vkCreateSamplerYcbcrConversion")?;
        let mut conversion =
            vk::SamplerYcbcrConversionInfo::default().conversion(self.conversion.conversion);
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
        self.filters_linearly = filter == vk::Filter::LINEAR;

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

        let total_sets = 2 + CACHED_IMPORT_SETS;
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: total_sets * descriptor_count,
        }];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(total_sets)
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
        let push_constant_ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: PUSH_CONSTANTS_SIZE,
        }];
        let layout_info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(&push_constant_ranges);
        // SAFETY: `layout_info` and what it points to are valid.
        self.pipeline_layout = unsafe { device.create_pipeline_layout(&layout_info, None) }
            .call("vkCreatePipelineLayout")?;
        self.pipelines = create_pipelines(
            device,
            self.pipeline_layout,
            target_format,
            self.filters_linearly,
        )?;
        Ok(())
    }

    /// What an eye's draw binds for `set` and `variant`, sampling an image of
    /// `image_size` texels.
    pub(crate) fn binding(
        &self,
        set: vk::DescriptorSet,
        image_size: [u32; 2],
        variant: PipelineVariant,
    ) -> Binding {
        let effective = PipelineVariant {
            cubic: variant.cubic && self.filters_linearly,
            ..variant
        };
        Binding {
            pipeline: self.pipelines[effective.index()],
            layout: self.pipeline_layout,
            set,
            image_size,
        }
    }

    pub(crate) fn eye_set(&self, eye: usize) -> vk::DescriptorSet {
        self.sets[eye]
    }

    /// Points `eye`'s descriptor set at `view` if it does not already point
    /// there. `view` must have been created with this pipeline's conversion.
    pub(crate) fn write_descriptor(
        &mut self,
        device: &ash::Device,
        eye: usize,
        view: vk::ImageView,
    ) {
        if self.bound_views[eye] == view {
            return;
        }
        write_image_descriptor(device, self.sets[eye], view);
        self.bound_views[eye] = view;
    }

    /// Points `eye`'s descriptor set at `view` without caching `view` in
    /// `bound_views`, for transient fallback imports whose `VkImageView` can
    /// be destroyed and its raw handle reused without notifying this pipeline.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn write_descriptor_uncached(
        &mut self,
        device: &ash::Device,
        eye: usize,
        view: vk::ImageView,
    ) {
        write_image_descriptor(device, self.sets[eye], view);
        self.bound_views[eye] = vk::ImageView::null();
    }

    /// Clears the cached view for `eye` when the previously bound texture is
    /// destroyed, so a reused `VkImageView` handle cannot skip an update.
    fn invalidate_bound_view(&mut self, eye: usize) {
        self.bound_views[eye] = vk::ImageView::null();
    }

    /// Allocates or reuses a descriptor set bound once to an imported `view`.
    /// Returns `None` if all [`CACHED_IMPORT_SETS`] are currently in use.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn acquire_import_set(
        &mut self,
        device: &ash::Device,
        view: vk::ImageView,
    ) -> Option<vk::DescriptorSet> {
        let set = if let Some(reused) = self.free_import_sets.pop() {
            reused
        } else if self.allocated_import_sets < CACHED_IMPORT_SETS {
            let set_layouts = [self.set_layout];
            let allocate_info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.descriptor_pool)
                .set_layouts(&set_layouts);
            // SAFETY: the pool was sized for `2 + CACHED_IMPORT_SETS` sets.
            let allocated = unsafe { device.allocate_descriptor_sets(&allocate_info) }.ok()?;
            self.allocated_import_sets += 1;
            allocated[0]
        } else {
            return None;
        };
        write_image_descriptor(device, set, view);
        Some(set)
    }

    /// Returns a descriptor set from an evicted import to the free list.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn release_import_set(&mut self, set: vk::DescriptorSet) {
        self.free_import_sets.push(set);
    }

    /// Destroys the objects, which no submitted work may use. Views created
    /// with the conversion must be gone.
    pub(crate) fn destroy(&self, device: &ash::Device) {
        // SAFETY: no submitted work uses the objects; null handles are ignored.
        unsafe {
            for pipeline in self.pipelines {
                device.destroy_pipeline(pipeline, None);
            }
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_sampler(self.sampler, None);
            device.destroy_sampler_ycbcr_conversion(self.conversion.conversion, None);
        }
    }
}

fn write_image_descriptor(device: &ash::Device, set: vk::DescriptorSet, view: vk::ImageView) {
    let image_info = [vk::DescriptorImageInfo::default()
        .image_view(view)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let write = vk::WriteDescriptorSet::default()
        .dst_set(set)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .image_info(&image_info);
    // SAFETY: no submitted command buffer uses the set; each draw waits for the GPU.
    unsafe { device.update_descriptor_sets(&[write], &[]) };
}

fn create_pipelines(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    target_format: vk::Format,
    filters_linearly: bool,
) -> Result<[vk::Pipeline; PIPELINE_VARIANTS], Error> {
    let vertex = shader_module(device, VERTEX_SHADER)?;
    let fragment = match shader_module(device, FRAGMENT_SHADER) {
        Ok(module) => module,
        Err(error) => {
            // SAFETY: no pipeline uses the module.
            unsafe { device.destroy_shader_module(vertex, None) };
            return Err(error);
        }
    };
    let count = if filters_linearly {
        PIPELINE_VARIANTS
    } else {
        6
    };
    let spec_entries = [0u32, 1, 2, 3].map(|constant_id| vk::SpecializationMapEntry {
        constant_id,
        offset: constant_id * 4,
        size: 4,
    });
    let spec_data = ALL_VARIANTS.map(PipelineVariant::spec_bytes);
    let spec_infos: [vk::SpecializationInfo<'_>; PIPELINE_VARIANTS] = std::array::from_fn(|i| {
        vk::SpecializationInfo::default()
            .map_entries(&spec_entries)
            .data(&spec_data[i])
    });
    let stage_arrays: [[vk::PipelineShaderStageCreateInfo<'_>; 2]; PIPELINE_VARIANTS] =
        std::array::from_fn(|i| {
            [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(vertex)
                    .name(c"main"),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(fragment)
                    .name(c"main")
                    .specialization_info(&spec_infos[i]),
            ]
        });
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
    let formats = [target_format];
    let mut renderings = [vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&formats); PIPELINE_VARIANTS];
    let create_infos: Vec<vk::GraphicsPipelineCreateInfo<'_>> = renderings[..count]
        .iter_mut()
        .enumerate()
        .map(|(i, rendering)| {
            vk::GraphicsPipelineCreateInfo::default()
                .stages(&stage_arrays[i])
                .vertex_input_state(&vertex_input)
                .input_assembly_state(&input_assembly)
                .viewport_state(&viewport)
                .rasterization_state(&rasterization)
                .multisample_state(&multisample)
                .color_blend_state(&blend)
                .dynamic_state(&dynamic)
                .layout(layout)
                .push(rendering)
        })
        .collect();
    // SAFETY: default create info is valid; failure falls back to null cache.
    let cache =
        unsafe { device.create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None) }
            .unwrap_or(vk::PipelineCache::null());
    // SAFETY: `create_infos` and everything they point to are valid.
    let created = unsafe { device.create_graphics_pipelines(cache, &create_infos, None) };
    // SAFETY: the cache and modules are only needed during pipeline creation.
    unsafe {
        device.destroy_pipeline_cache(cache, None);
        device.destroy_shader_module(vertex, None);
        device.destroy_shader_module(fragment, None);
    }
    let built = match created {
        Ok(built) => built,
        Err((partial, result)) => {
            for pipeline in partial {
                // SAFETY: no work was submitted with the partially built pipelines.
                unsafe { device.destroy_pipeline(pipeline, None) };
            }
            return Err(Error::Vulkan {
                call: "vkCreateGraphicsPipelines",
                result,
            });
        }
    };
    let mut pipelines = [vk::Pipeline::null(); PIPELINE_VARIANTS];
    pipelines[..count].copy_from_slice(&built);
    Ok(pipelines)
}

impl Texture {
    fn new(
        renderer: &Renderer,
        format: PictureFormat,
        extent: vk::Extent2D,
        staging_len: usize,
    ) -> Result<Self, Error> {
        let device = &renderer.device;
        let pipeline = renderer.pipeline(format)?;
        let max = pipeline.max_upload_extent;
        if extent.width > max.width || extent.height > max.height {
            return Err(Error::Unsupported(format!(
                "the headset GPU copies {} pictures up to {}x{}, and this one is {}x{}; lower the \
                 eye size",
                format.name(),
                max.width,
                max.height,
                extent.width,
                extent.height
            )));
        }
        let conversion = pipeline.conversion.conversion;
        let staging = HostBuffer::new(
            device,
            &renderer.memory_properties,
            staging_len,
            vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        let mut texture = Self {
            format,
            frame_id: 0,
            extent,
            image: vk::Image::null(),
            image_memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            staging,
            chroma_offset: 0,
            row_lengths: [0; 2],
        };
        let created = (|| {
            let image_info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format.vk_format())
                .extent(extent.into())
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(format.upload_tiling())
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            // SAFETY: `image_info` is valid; the format's features were checked at startup.
            texture.image =
                unsafe { device.create_image(&image_info, None) }.call("vkCreateImage")?;
            // SAFETY: the image is valid.
            let requirements = unsafe { device.get_image_memory_requirements(texture.image) };
            texture.image_memory = memory::allocate(
                device,
                &renderer.memory_properties,
                &requirements,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            // SAFETY: the memory fits the image and is not bound.
            unsafe { device.bind_image_memory(texture.image, texture.image_memory, 0) }
                .call("vkBindImageMemory")?;
            let mut conversion = vk::SamplerYcbcrConversionInfo::default().conversion(conversion);
            let view_info = vk::ImageViewCreateInfo::default()
                .image(texture.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format.vk_format())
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
    fn stage(&mut self, frame_id: u64, planes: &Planes<'_>) {
        let (chroma_offset, len) = staging_layout(planes);
        assert!(len <= self.staging.len(), "the staging buffer is too small");
        // SAFETY: the GPU is idle, so nothing else reads or writes the buffer.
        let staging = unsafe { self.staging.bytes_mut() };
        staging[..planes.y.len()].copy_from_slice(planes.y);
        staging[chroma_offset..len].copy_from_slice(planes.uv);
        self.frame_id = frame_id;
        self.chroma_offset = chroma_offset as u64;
        let sample_bytes = planes.format.sample_bytes();
        self.row_lengths = [planes.y_stride, planes.uv_stride / 2]
            .map(|bytes| u32::try_from(bytes / sample_bytes).unwrap_or(u32::MAX));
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
        let plane_specs = [
            (vk::ImageAspectFlags::PLANE_0, 0, 1, self.row_lengths[0]),
            (
                vk::ImageAspectFlags::PLANE_1,
                self.chroma_offset,
                2,
                self.row_lengths[1],
            ),
        ];
        let regions = plane_specs.map(|(aspect, offset, divisor, row_length)| {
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
        });
        // SAFETY: the caller guarantees the command buffer is recording and the resources are
        // idle; `Renderer::stage` checked that the regions lie within the staging buffer.
        unsafe {
            device.cmd_pipeline_barrier2(
                command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_transfer]),
            );
            device.cmd_copy_buffer_to_image(
                command_buffer,
                self.staging.buffer(),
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
        // SAFETY: no submitted work uses the texture; null handles are ignored.
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.image_memory, None);
        }
        self.staging.destroy(device);
    }
}

/// `eye.frag`'s push constants for a picture laid out as `layout` says, in
/// an image of `image_size` texels. Reciprocal scale and image size are
/// precomputed on the CPU so the fragment shader multiplies instead of dividing.
fn push_constants(
    layout: PictureLayout,
    image_size: [u32; 2],
) -> [u8; PUSH_CONSTANTS_SIZE as usize] {
    let mut bytes = [0; PUSH_CONSTANTS_SIZE as usize];
    let mut warp = layout.warp.unwrap_or(Foveation::IDENTITY).shader_warp();
    warp.scale = warp.scale.map(|scale| 1.0 / scale);
    bytes[..ShaderWarp::SIZE].copy_from_slice(&warp.to_bytes());
    let band = layout.band.unwrap_or(AlphaBand {
        scale: 1,
        top: layout.height,
        rows: 1,
        strip_width: layout.width,
        alpha_height: 1,
    });
    let inv_u32 = |value: u32| {
        #[expect(
            clippy::cast_precision_loss,
            reason = "picture sizes are far below f32's integer precision"
        )]
        let value = value as f32;
        if value > 0.0 { 1.0 / value } else { 0.0 }
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "picture sizes are far below f32's integer precision"
    )]
    let floats = [
        band.top as f32,
        band.rows as f32,
        band.strip_width as f32,
        inv_u32(band.scale),
        layout.width as f32,
        layout.colour_height as f32,
        layout.height as f32,
        band.alpha_height as f32,
        inv_u32(image_size[0]),
        inv_u32(image_size[1]),
    ];
    for (chunk, value) in bytes[ShaderWarp::SIZE..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(floats)
    {
        *chunk = value.to_ne_bytes();
    }
    bytes
}

/// How a decoded picture is laid out: the warp from the eye to its colour,
/// and the alpha band below the colour.
#[derive(Debug, Clone, Copy, Default)]
struct PictureLayout {
    warp: Option<Foveation>,
    band: Option<AlphaBand>,
    alpha_blended: bool,
    width: u32,
    /// Rows of colour, above the band.
    colour_height: u32,
    /// Rows of the decoded picture.
    height: u32,
}

impl PictureLayout {
    fn of(picture: Picture<'_>) -> Self {
        let (width, height) = (picture.frame.width, picture.frame.height);
        let alpha = picture
            .alpha
            .and_then(|alpha| Some((alpha, alpha.band(width)?)))
            .filter(|(_, band)| band.picture_height() <= height);
        Self {
            warp: picture.foveation,
            band: alpha.map(|(_, band)| band),
            alpha_blended: picture.alpha_blended,
            width,
            colour_height: alpha.map_or(height, |(alpha, _)| alpha.picture_height.into()),
            height,
        }
    }
}

/// An eye's read back as 8-bit sRGB-encoded RGB.
fn eye_image(extent: vk::Extent2D, rgba: &[u8]) -> EyeImage {
    EyeImage {
        width: extent.width,
        height: extent.height,
        rgb: rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[red, green, blue, _]| [red, green, blue])
            .collect(),
    }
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

/// The chroma sample position and filter the GPU supports for `format`, in
/// its upload tiling and, where it imports dmabufs, in the linear layout the
/// `v4l2` decoder outputs. The encoder averages each 2x2 block, so its
/// chroma sits at the midpoint; cosited samples shift chroma by a quarter
/// pixel.
fn picture_sampling(gpu: &Gpu, format: PictureFormat) -> Result<Sampling, Error> {
    // SAFETY: `physical_device` belongs to `instance`.
    let properties = unsafe {
        gpu.instance
            .get_physical_device_format_properties(gpu.physical_device, format.vk_format())
    };
    let uploaded = match format.upload_tiling() {
        vk::ImageTiling::LINEAR => properties.linear_tiling_features,
        _ => properties.optimal_tiling_features,
    };
    let required = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_DST;
    let linear = linear_modifier_features(gpu, format);
    let name = format.name();
    let features = uploaded & linear.unwrap_or(uploaded);
    let chroma_offset = if features.contains(vk::FormatFeatureFlags::MIDPOINT_CHROMA_SAMPLES) {
        vk::ChromaLocation::MIDPOINT
    } else if features.contains(vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES) {
        vk::ChromaLocation::COSITED_EVEN
    } else {
        return Err(Error::Unsupported(format!(
            "the headset GPU cannot sample {name} images through a Y'CbCr conversion (format \
             features {uploaded:?}, linear {linear:?})"
        )));
    };
    if !uploaded.contains(required) {
        return Err(Error::Unsupported(format!(
            "the headset GPU cannot copy into and sample {name} images (format features \
             {uploaded:?})"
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

/// The features of `format` with `DRM_FORMAT_MOD_LINEAR`, if the GPU
/// imports dmabufs and lists that modifier for it.
#[cfg(target_os = "linux")]
fn linear_modifier_features(gpu: &Gpu, format: PictureFormat) -> Option<vk::FormatFeatureFlags> {
    if !gpu.imports_buffers {
        return None;
    }
    import::modifier_properties(&gpu.instance, gpu.physical_device, format)
        .into_iter()
        .find(|properties| properties.drm_format_modifier == DRM_FORMAT_MOD_LINEAR)
        .map(|properties| properties.drm_format_modifier_tiling_features)
}

/// Pictures are sampled from dmabufs only on Linux.
#[cfg(not(target_os = "linux"))]
fn linear_modifier_features(_gpu: &Gpu, _format: PictureFormat) -> Option<vk::FormatFeatureFlags> {
    None
}

/// How many descriptors the implementation uses for one combined image
/// sampler of `format`, given `uploaded` for its upload images; descriptor
/// pools must count them all.
fn combined_image_sampler_descriptor_count(gpu: &Gpu, format: PictureFormat, uploaded: u32) -> u32 {
    #[cfg(target_os = "linux")]
    if gpu.imports_buffers {
        // The linear layout may be missing, which the first import reports.
        let linear = image_support(gpu, format, Some(DRM_FORMAT_MOD_LINEAR))
            .map_or(1, |support| support.descriptor_count);
        return uploaded.max(linear);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (gpu, format);
    uploaded
}

/// What the GPU supports for images of one format and layout.
struct ImageSupport {
    descriptor_count: u32,
    max_extent: vk::Extent3D,
}

/// The support for `format` in upload images, which are copied into and
/// sampled, or for imports with `modifier`, which are only sampled.
fn image_support(
    gpu: &Gpu,
    format: PictureFormat,
    modifier: Option<u64>,
) -> Result<ImageSupport, Error> {
    let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier.unwrap_or_default())
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut format_info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format.vk_format())
        .ty(vk::ImageType::TYPE_2D)
        .tiling(format.upload_tiling())
        .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST);
    if modifier.is_some() {
        format_info = format_info
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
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
    let max_extent = properties.image_format_properties.max_extent;
    Ok(ImageSupport {
        descriptor_count: ycbcr.combined_image_sampler_descriptor_count.max(1),
        max_extent,
    })
}

/// Checks that `planes` hold a whole picture of `extent` that the copy can
/// read.
fn check_planes(planes: &Planes<'_>, extent: vk::Extent2D) -> Result<(), Error> {
    let (width, height) = (extent.width as usize, extent.height as usize);
    let sample_bytes = planes.format.sample_bytes();
    let fits = width.is_multiple_of(2)
        && height.is_multiple_of(2)
        && width > 0
        && height > 0
        && planes.y_stride >= width * sample_bytes
        && planes.y_stride.is_multiple_of(sample_bytes)
        && planes.uv_stride >= width * sample_bytes
        && planes.uv_stride.is_multiple_of(2 * sample_bytes)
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
fn staging_layout(planes: &Planes<'_>) -> (usize, usize) {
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

/// Elapsed GPU time between two `VkQueryType::TIMESTAMP` values, handling
/// counter wraparound at `valid_bits` bits.
fn timestamp_duration(start: u64, end: u64, valid_bits: u32, period_ns: f32) -> Option<Duration> {
    if valid_bits == 0 || valid_bits > 64 || !period_ns.is_finite() || period_ns <= 0.0 {
        return None;
    }
    let mask = if valid_bits == 64 {
        u64::MAX
    } else {
        (1u64 << valid_bits) - 1
    };
    let ticks = end.wrapping_sub(start) & mask;
    #[expect(
        clippy::cast_precision_loss,
        reason = "one frame of GPU timestamp ticks fits within f64 precision"
    )]
    let nanos = ticks as f64 * f64::from(period_ns);
    if !nanos.is_finite() || nanos < 0.0 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "nanos is finite, non-negative and clamped before converting to u64"
    )]
    let nanos = nanos.min(u64::MAX as f64) as u64;
    Some(Duration::from_nanos(nanos))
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

    use kestrel_decode::{
        DRM_FORMAT_NV12, DRM_FORMAT_P010, Dmabuf, DmabufPlane, Nv12Planes, P010Planes,
    };

    use super::*;
    use crate::foreign;

    #[test]
    fn spirv_matches_source() {
        check_spirv(
            &[("eye.vert", VERTEX_SHADER), ("eye.frag", FRAGMENT_SHADER)],
            "src/renderer.rs",
        );
    }

    /// Compiles each shader in `src/shaders` and checks that its
    /// checked-in SPIR-V matches. `module` holds the command that
    /// regenerates them.
    pub(crate) fn check_spirv(shaders: &[(&str, &[u8])], module: &str) {
        for (name, spirv) in shaders {
            let source = format!("{}/src/shaders/{name}", env!("CARGO_MANIFEST_DIR"));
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
                "src/shaders/{name}.spv is stale; regenerate it with the command in {module}"
            );
        }
    }

    #[test]
    fn planes_must_cover_the_picture() {
        let (y, uv) = (vec![0; 64 * 32], vec![0; 64 * 16]);
        let planes = Planes {
            format: PictureFormat::Nv12,
            y: &y,
            uv: &uv,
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

        // The same bytes hold half as many P010 samples per row.
        let p010 = Planes {
            format: PictureFormat::P010,
            ..planes
        };
        assert!(check_planes(&p010, extent(32, 32)).is_ok());
        assert!(check_planes(&p010, extent(34, 32)).is_err());
        let odd_stride = Planes {
            y_stride: 63,
            ..p010
        };
        assert!(check_planes(&odd_stride, extent(30, 32)).is_err());
    }

    #[test]
    fn timestamp_duration_converts_ticks_and_handles_wraparound() {
        // Exact integer tick period.
        assert_eq!(
            timestamp_duration(1_000, 1_500, 64, 10.0),
            Some(Duration::from_nanos(5_000))
        );
        // Fractional tick period (19.2 MHz clock, as on Adreno).
        let period = 1_000_000_000.0 / 19_200_000.0;
        let duration = timestamp_duration(0, 19_200, 48, period).expect("valid duration");
        assert!(
            (duration.as_nanos().abs_diff(1_000_000)) <= 1,
            "{duration:?}"
        );

        // 36-bit counter wraparound.
        let top_36 = (1u64 << 36) - 10;
        assert_eq!(
            timestamp_duration(top_36, 20, 36, 10.0),
            Some(Duration::from_nanos(300))
        );
        // 64-bit counter wraparound.
        assert_eq!(
            timestamp_duration(u64::MAX - 5, 10, 64, 2.0),
            Some(Duration::from_nanos(32))
        );

        // Invalid parameters produce None.
        assert_eq!(timestamp_duration(0, 10, 0, 10.0), None);
        assert_eq!(timestamp_duration(0, 10, 65, 10.0), None);
        assert_eq!(timestamp_duration(0, 10, 64, 0.0), None);
        assert_eq!(timestamp_duration(0, 10, 64, -1.0), None);
        assert_eq!(timestamp_duration(0, 10, 64, f32::NAN), None);
        assert_eq!(timestamp_duration(0, 10, 64, f32::INFINITY), None);
    }

    #[test]
    fn gpu_timestamp_durations_drive_filter_budget() {
        let mut budget = FilterBudget::new();
        let period = Duration::from_micros(8_333);
        let slow_gpu = timestamp_duration(1_000, 1_000 + 800_000, 64, 10.0).expect("8 ms");
        assert!(
            (0..500).any(|_| budget.record(slow_gpu, period) == Some(false)),
            "slow GPU timestamps should turn off the Catmull-Rom filter"
        );
        assert!(!budget.sharp);

        let fast_gpu = timestamp_duration(2_000, 2_000 + 300_000, 64, 10.0).expect("3 ms");
        assert!(
            (0..500).any(|_| budget.record(fast_gpu, period) == Some(true)),
            "fast GPU timestamps should turn the Catmull-Rom filter back on"
        );
        assert!(budget.sharp);
    }

    /// Four flat quadrants of BT.709 full range `Y'CbCr`: the eye picture.
    const QUADRANTS: [[u8; 3]; 4] = [
        [200, 128, 128],
        [81, 90, 240],
        [145, 54, 34],
        [41, 240, 110],
    ];

    /// The quadrants' codes in `format`: [`QUADRANTS`] at 8 bits, and the
    /// same colours at 10.
    fn quadrant_codes(format: PictureFormat) -> [[u16; 3]; 4] {
        QUADRANTS.map(|[y, cb, cr]| match format {
            PictureFormat::Nv12 => [y, cb, cr].map(u16::from),
            PictureFormat::P010 => {
                let scale = |code: u8, offset: f32| {
                    let value = (f32::from(code) - offset) * 1023.0 / 255.0;
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "the codes lie in 0..=1023"
                    )]
                    let code = (value + offset * 4.0).round() as u16;
                    code
                };
                [scale(y, 0.0), scale(cb, 128.0), scale(cr, 128.0)]
            }
        })
    }

    /// R'G'B' of a full range BT.709 `Y'CbCr` triple of `format`'s codes
    /// (ITU-T H.273).
    fn bt709_rgb([y, cb, cr]: [u16; 3], format: PictureFormat) -> [f32; 3] {
        let max = match format {
            PictureFormat::Nv12 => 255.0,
            PictureFormat::P010 => 1023.0,
        };
        let offset = f32::midpoint(max, 1.0);
        let y = f32::from(y) / max;
        let pb = (f32::from(cb) - offset) / max;
        let pr = (f32::from(cr) - offset) / max;
        let r = y + 1.5748 * pr;
        let b = y + 1.8556 * pb;
        let g = (y - 0.2126 * r - 0.0722 * b) / 0.7152;
        [r, g, b].map(|value| value.clamp(0.0, 1.0) * 255.0)
    }

    fn quadrant_frame(width: u32, height: u32) -> DecodedFrame {
        quadrant_frame_in(PictureFormat::Nv12, width, height)
    }

    /// The quadrant picture in system memory as NV12 or P010.
    fn quadrant_frame_in(format: PictureFormat, width: u32, height: u32) -> DecodedFrame {
        let (w, h) = (width as usize, height as usize);
        let codes = quadrant_codes(format);
        let quadrant =
            |x: usize, y: usize| codes[usize::from(x >= w / 2) + 2 * usize::from(y >= h / 2)];
        let mut y_plane = Vec::with_capacity(w * h);
        for y in 0..h {
            y_plane.extend((0..w).map(|x| quadrant(x, y)[0]));
        }
        let mut uv_plane = Vec::with_capacity(w * h / 2);
        for y in 0..h / 2 {
            for x in 0..w / 2 {
                let [_, cb, cr] = quadrant(2 * x, 2 * y);
                uv_plane.extend([cb, cr]);
            }
        }
        let storage = match format {
            PictureFormat::Nv12 => {
                let bytes = |plane: Vec<u16>| {
                    plane
                        .into_iter()
                        .map(|code| u8::try_from(code).expect("8-bit codes"))
                        .collect()
                };
                FrameStorage::Cpu(Nv12Planes {
                    y: bytes(y_plane),
                    uv: bytes(uv_plane),
                    y_stride: w,
                    uv_stride: w,
                })
            }
            PictureFormat::P010 => {
                let bytes = |plane: Vec<u16>| {
                    plane
                        .into_iter()
                        .flat_map(|code| (code << 6).to_le_bytes())
                        .collect()
                };
                FrameStorage::CpuP010(P010Planes {
                    y: bytes(y_plane),
                    uv: bytes(uv_plane),
                    y_stride: 2 * w,
                    uv_stride: 2 * w,
                })
            }
        };
        DecodedFrame {
            frame_id: 1,
            timestamp_us: 0,
            width,
            height,
            decode_start: Instant::now(),
            decode_end: Instant::now(),
            storage,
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
                let memory = memory::allocate(
                    device,
                    &renderer.memory_properties,
                    &requirements,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )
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
        assert_quadrants_of(image, format, PictureFormat::Nv12);
    }

    /// Checks that `image`, drawn into a target of `format` from a picture
    /// of `picture_format`, shows the four quadrants.
    fn assert_quadrants_of(image: &EyeImage, format: vk::Format, picture_format: PictureFormat) {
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
            let expected = bt709_rgb(quadrant_codes(picture_format)[index], picture_format);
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
                foveation: None,
                alpha_blended: false,
                alpha: None,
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

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn draws_p010_pictures_as_bt709_colour() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        for format in TARGET_FORMATS {
            let mut renderer = Renderer::new(&gpu, format).expect("renderer");
            assert!(renderer.samples(PictureFormat::P010, PictureMemory::System));
            let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, TEST_EXTENT));
            let frames = [PictureFormat::Nv12, PictureFormat::P010]
                .map(|picture_format| quadrant_frame_in(picture_format, 128, 96));
            // An eye whose stream turns 10-bit draws through the other pipeline.
            for (frame, picture_format) in frames
                .iter()
                .zip([PictureFormat::Nv12, PictureFormat::P010])
            {
                let picture = Picture {
                    frame,
                    is_new: true,
                    foveation: None,
                    alpha_blended: false,
                    alpha: None,
                };
                let [left, _] = renderer
                    .draw(
                        [Some(picture), None],
                        test_targets.each_ref().map(TestTarget::target),
                        true,
                    )
                    .expect("draw")
                    .expect("read back");
                assert_quadrants_of(&left, format, picture_format);
            }
            for target in test_targets {
                target.destroy(&gpu.device);
            }
        }
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn undoes_the_foveation_warp() {
        // The quadrants meet in the middle of the picture. Undoing a warp
        // centred left of and above the middle moves that point to where
        // the warp took it from.
        let axis = |center| kestrel_foveation::Axis {
            center,
            scale: 0.5,
            fovea: 0.05,
        };
        let foveation = Foveation {
            x: axis(0.3),
            y: axis(0.4),
        };
        let [meet_x, meet_y] = foveation.source_of([0.5, 0.5]);
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        let extent = vk::Extent2D {
            width: 256,
            height: 256,
        };
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, extent));
        let frame = quadrant_frame(128, 128);
        let [left, _] = renderer
            .draw(
                [
                    Some(Picture {
                        frame: &frame,
                        is_new: true,
                        foveation: Some(foveation),
                        alpha_blended: false,
                        alpha: None,
                    }),
                    None,
                ],
                test_targets.each_ref().map(TestTarget::target),
                true,
            )
            .expect("draw")
            .expect("read back");
        let luma = |x: u32, y: u32| left.rgb[3 * (y * left.width + x) as usize];
        // The first column and row whose colour is the right or lower
        // quadrant's, along a row and column through the top-left quadrant.
        let first = |along: &dyn Fn(u32) -> u8| {
            let start = along(0);
            (0..256)
                .find(|&at| along(at).abs_diff(start) > 20)
                .expect("an edge")
        };
        let edge_x = first(&|x| luma(x, 10));
        let edge_y = first(&|y| luma(10, y));
        #[expect(clippy::cast_precision_loss, reason = "positions below 256")]
        let (edge_x, edge_y) = (edge_x as f32 / 256.0, edge_y as f32 / 256.0);
        assert!((edge_x - meet_x).abs() < 3.0 / 256.0, "{edge_x} {meet_x}");
        assert!((edge_y - meet_y).abs() < 3.0 / 256.0, "{edge_y} {meet_y}");
        assert!((meet_x - 0.5).abs() > 0.08 && (meet_y - 0.5).abs() > 0.04);
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }

    #[test]
    fn the_filter_goes_when_draws_fill_the_refresh_interval_and_returns_with_room() {
        let period = Duration::from_micros(8333);
        let ms = |ms: f32| Duration::from_secs_f32(ms / 1000.0);
        let mut budget = FilterBudget::new();
        // A slow first draw changes nothing.
        assert_eq!(budget.record(ms(40.0), period), None);
        // The Steam Frame's draw times at 2704x2704 and 120 Hz.
        let changes: Vec<_> = (0..1000)
            .filter_map(|_| budget.record(ms(8.0), period))
            .collect();
        assert_eq!(changes, [false]);
        assert!((0..1000).all(|_| budget.record(ms(6.7), period).is_none()));
        assert!(!budget.sharp);
        // A smaller picture draws faster.
        let changes: Vec<_> = (0..1000)
            .filter_map(|_| budget.record(ms(3.5), period))
            .collect();
        assert_eq!(changes, [true]);
        // One slow draw does not turn it off.
        assert_eq!(budget.record(ms(20.0), period), None);
        // The same draws fit 90 Hz.
        let mut budget = FilterBudget::new();
        let period = Duration::from_micros(11_111);
        assert!((0..1000).all(|_| budget.record(ms(8.0), period).is_none()));
        assert!(budget.sharp);
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn bilinear_upscaling_keeps_padding_out_of_the_last_row() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        renderer.filter_budget.sharp = false;
        let targets = [0, 1].map(|_| TestTarget::new(&renderer, format, TEST_EXTENT));
        let alpha = AlphaFormat {
            picture_height: 24,
            scale: 2,
        };
        let height = alpha.band(32).expect("alpha band").picture_height();
        let mut frame = quadrant_frame(32, height);
        let FrameStorage::Cpu(planes) = &mut frame.storage else {
            unreachable!()
        };
        planes.y[..32 * 24].fill(192);
        planes.y[32 * 24..].fill(0);
        planes.uv.fill(128);
        let picture = Picture {
            frame: &frame,
            is_new: true,
            foveation: None,
            alpha_blended: false,
            alpha: Some(alpha),
        };
        let [left, _] = renderer
            .draw(
                [Some(picture), None],
                targets.each_ref().map(TestTarget::target),
                true,
            )
            .expect("draw")
            .expect("read back");
        for target in targets {
            target.destroy(&gpu.device);
        }
        let last = &left.rgb[left.rgb.len() - 3 * left.width as usize..];
        assert!(
            last.iter().all(|&v| v.abs_diff(192) <= 2),
            "{:?}",
            &last[..3]
        );
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn enlarges_a_picture_with_a_sharper_edge_than_bilinear() {
        // A grey picture, dark on the left half and light on the right, shown at four
        // times its size. A bilinear filter crosses the edge in steps of a quarter of
        // the difference and stays between the two greys.
        const DARK: u8 = 64;
        const LIGHT: u8 = 192;
        let (width, height) = (64, 64);
        let frame = DecodedFrame {
            frame_id: 1,
            timestamp_us: 0,
            width: 64,
            height: 64,
            decode_start: Instant::now(),
            decode_end: Instant::now(),
            storage: FrameStorage::Cpu(Nv12Planes {
                y: (0..width * height)
                    .map(|at| if at % width < width / 2 { DARK } else { LIGHT })
                    .collect(),
                uv: vec![128; width * height / 2],
                y_stride: width,
                uv_stride: width,
            }),
        };
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        let extent = vk::Extent2D {
            width: 256,
            height: 256,
        };
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, extent));
        let [left, _] = renderer
            .draw(
                [
                    Some(Picture {
                        frame: &frame,
                        is_new: true,
                        foveation: None,
                        alpha_blended: false,
                        alpha: None,
                    }),
                    None,
                ],
                test_targets.each_ref().map(TestTarget::target),
                true,
            )
            .expect("draw")
            .expect("read back");
        let row: Vec<u8> = (0..left.width)
            .map(|x| left.rgb[3 * (128 * left.width + x) as usize])
            .collect();
        assert!(row[0].abs_diff(DARK) <= 2 && row[255].abs_diff(LIGHT) <= 2);
        let steepest = row
            .windows(2)
            .map(|pair| pair[1].abs_diff(pair[0]))
            .max()
            .expect("a row of pixels");
        let bilinear_step = (LIGHT - DARK) / 4;
        assert!(steepest >= bilinear_step + 6, "steepest step {steepest}");
        let darkest = row.iter().copied().min().expect("a row of pixels");
        assert!(darkest <= DARK - 5, "darkest pixel {darkest}");
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn tints_the_band_and_marks_its_center() {
        let axis = |center| kestrel_foveation::Axis {
            center,
            scale: 0.5,
            fovea: 0.1,
        };
        let foveation = Foveation {
            x: axis(0.4),
            y: axis(0.6),
        };
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        let extent = vk::Extent2D {
            width: 256,
            height: 256,
        };
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, extent));
        let frame = quadrant_frame(128, 128);
        let draw = |renderer: &mut Renderer, show: bool| {
            renderer.show_band(show);
            let [left, _] = renderer
                .draw(
                    [
                        Some(Picture {
                            frame: &frame,
                            is_new: true,
                            foveation: Some(foveation),
                            alpha_blended: false,
                            alpha: None,
                        }),
                        None,
                    ],
                    test_targets.each_ref().map(TestTarget::target),
                    true,
                )
                .expect("draw")
                .expect("read back");
            left
        };
        let plain = draw(&mut renderer, false);
        let shown = draw(&mut renderer, true);
        let rgb = |image: &EyeImage, x: u32, y: u32| {
            let at = 3 * (y * image.width + x) as usize;
            [image.rgb[at], image.rgb[at + 1], image.rgb[at + 2]]
        };
        // The band spans 0.3 to 0.5 across and 0.5 to 0.7 down: 77 to 128
        // and 128 to 179 pixels. Its center is at 102, 154.
        assert_eq!(rgb(&shown, 102, 154), [255; 3], "the dot");
        assert_eq!(rgb(&shown, 102, 162), [0; 3], "the dot's ring");
        for (x, y) in [(80, 133), (122, 175), (90, 170)] {
            let [red, green, blue] = rgb(&plain, x, y);
            let [tinted_red, tinted_green, tinted_blue] = rgb(&shown, x, y);
            assert!(
                tinted_red < red || tinted_green > green || tinted_blue < blue,
                "({x}, {y}) is not tinted"
            );
        }
        for (x, y) in [
            (70, 154),
            (135, 154),
            (102, 120),
            (102, 186),
            (10, 10),
            (250, 250),
        ] {
            assert_eq!(rgb(&shown, x, y), rgb(&plain, x, y), "({x}, {y}) changed");
        }
        for target in test_targets {
            target.destroy(&gpu.device);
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
                let memory_type = memory::memory_type(
                    &renderer.memory_properties,
                    &requirements,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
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

    /// The quadrant picture in `format` laid out as the Iris decoder writes
    /// it: rows padded to `stride` bytes and chroma after `coded_height` luma
    /// rows.
    fn padded_picture(
        format: PictureFormat,
        width: u32,
        height: u32,
        stride: u32,
        coded_height: u32,
    ) -> Vec<u8> {
        let frame = quadrant_frame_in(format, width, height);
        let planes = Planes::of(&frame.storage).expect("quadrant frames are in system memory");
        let row = width as usize * format.sample_bytes();
        let (height, stride) = (height as usize, stride as usize);
        let chroma_offset = stride * coded_height as usize;
        let mut bytes = vec![0; chroma_offset + stride * coded_height as usize / 2];
        for line in 0..height {
            bytes[line * stride..][..row].copy_from_slice(&planes.y[line * row..][..row]);
        }
        for line in 0..height / 2 {
            bytes[chroma_offset + line * stride..][..row]
                .copy_from_slice(&planes.uv[line * row..][..row]);
        }
        bytes
    }

    fn padded_nv12(width: u32, height: u32, stride: u32, coded_height: u32) -> Vec<u8> {
        padded_picture(PictureFormat::Nv12, width, height, stride, coded_height)
    }

    fn dmabuf_frame(frame_id: u64, fd: OwnedFd, stride: u32, coded_height: u32) -> DecodedFrame {
        dmabuf_frame_in(DRM_FORMAT_NV12, frame_id, fd, stride, coded_height)
    }

    fn dmabuf_frame_in(
        fourcc: u32,
        frame_id: u64,
        fd: OwnedFd,
        stride: u32,
        coded_height: u32,
    ) -> DecodedFrame {
        DecodedFrame {
            frame_id,
            timestamp_us: 0,
            width: 128,
            height: 96,
            decode_start: Instant::now(),
            decode_end: Instant::now(),
            storage: FrameStorage::Dmabuf(Dmabuf::new(
                fd,
                fourcc,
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
        assert!(gpu.imports_buffers, "the GPU cannot import dmabufs");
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
                foveation: None,
                alpha_blended: false,
                alpha: None,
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

        for _ in 0..=foreign::IDLE_DRAWS {
            renderer
                .draw(
                    [None, None],
                    test_targets.each_ref().map(TestTarget::target),
                    false,
                )
                .expect("draw");
        }
        renderer.finish_pending().expect("finish pending");
        assert_eq!(renderer.imports.as_ref().map(Imports::len), Some(0));

        drop(renderer);
        exported.destroy(&gpu.device);
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn async_draw_leaves_submission_in_flight_until_finished() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        renderer.set_frame_period(Duration::from_millis(11));
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, TEST_EXTENT));
        let frame = quadrant_frame(128, 96);
        let picture = Picture {
            frame: &frame,
            is_new: true,
            foveation: None,
            alpha_blended: false,
            alpha: None,
        };
        let targets = test_targets.each_ref().map(TestTarget::target);

        assert!(renderer.in_flight.is_none());
        let async_out = renderer
            .draw([Some(picture), None], targets, false)
            .expect("async draw");
        assert!(async_out.is_none());
        assert!(renderer.in_flight.is_some());

        renderer.finish_pending().expect("finish pending");
        assert!(renderer.in_flight.is_none());
        if renderer.timestamps.is_some() {
            assert!(
                renderer.filter_budget.draw_share > 0.0,
                "GPU timestamps did not update the filter budget"
            );
        }

        let [left, right] = renderer
            .draw([Some(picture), None], targets, true)
            .expect("read-back draw")
            .expect("read back");
        assert!(renderer.in_flight.is_none());
        assert_quadrants(&left, format);
        assert!(right.rgb.iter().all(|&value| value == 0));

        drop(renderer);
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3 that imports P010 dmabufs"]
    fn samples_p010_dmabufs_in_place() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        assert!(gpu.imports_buffers, "the GPU cannot import dmabufs");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        assert!(renderer.samples(PictureFormat::P010, PictureMemory::Dmabuf));
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, TEST_EXTENT));
        let (stride, coded_height) = (512, 128);
        let bytes = padded_picture(PictureFormat::P010, 128, 96, stride, coded_height);
        let exported = ExportedBuffer::new(&gpu, &renderer, bytes.len());
        exported.write(&gpu.device, &bytes);
        let frame = dmabuf_frame_in(DRM_FORMAT_P010, 1, exported.fd(), stride, coded_height);
        let picture = Picture {
            frame: &frame,
            is_new: true,
            foveation: None,
            alpha_blended: false,
            alpha: None,
        };
        let [_, right] = renderer
            .draw(
                [None, Some(picture)],
                test_targets.each_ref().map(TestTarget::target),
                true,
            )
            .expect("draw")
            .expect("read back");
        assert_quadrants_of(&right, format, PictureFormat::P010);

        drop(renderer);
        exported.destroy(&gpu.device);
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }

    /// 60 frames of H.265 Main at 2160x2160 with an IDR every 30, the clip
    /// `kestrel-probe --decode` checks the decoder with.
    #[cfg(target_os = "linux")]
    const CLIP: &[u8] = include_bytes!("../../kestrel-probe/assets/decode-test.h265");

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

    /// 60 frames of H.265 Main 10 at 2160x2160 from `kestrel-encode`, with an
    /// IDR first and access unit delimiters added (docs/frame.md).
    #[cfg(target_os = "linux")]
    const MAIN_10_CLIP: &[u8] = include_bytes!("../assets/main10-test.h265");

    /// Copies the visible rows of an NV12 or P010 dmabuf into system memory,
    /// read through a CPU mapping bracketed by `DMA_BUF_IOCTL_SYNC`.
    #[cfg(target_os = "linux")]
    fn read_planes(frame: &DecodedFrame) -> FrameStorage {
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
        let format = PictureFormat::of_drm_fourcc(dmabuf.fourcc).expect("an NV12 or P010 dmabuf");
        let width = frame.width as usize * format.sample_bytes();
        let rows = |plane: &DmabufPlane, count: usize| {
            (0..count)
                .flat_map(|row| {
                    let start = plane.offset as usize + row * plane.stride as usize;
                    bytes[start..start + width].iter().copied()
                })
                .collect::<Vec<u8>>()
        };
        let (y, uv) = (
            rows(&dmabuf.planes[0], frame.height as usize),
            rows(&dmabuf.planes[1], frame.height as usize / 2),
        );
        sync(SYNC_READ | SYNC_END);
        // SAFETY: nothing borrows the mapping any more.
        unsafe { munmap(address, length.get()) }.expect("munmap");
        match format {
            PictureFormat::Nv12 => FrameStorage::Cpu(Nv12Planes {
                y,
                uv,
                y_stride: width,
                uv_stride: width,
            }),
            PictureFormat::P010 => FrameStorage::CpuP010(P010Planes {
                y,
                uv,
                y_stride: width,
                uv_stride: width,
            }),
        }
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
        compare_v4l2_pictures_with_uploads(CLIP, kestrel_decode::Codec::H265, DRM_FORMAT_NV12);
    }

    /// [`samples_v4l2_pictures_like_uploaded_copies`] with a Main 10 clip,
    /// whose pictures must come out of the decoder as P010.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a V4L2 H.265 Main 10 decoder and a GPU that imports P010 dmabufs"]
    fn samples_v4l2_main_10_pictures_like_uploaded_copies() {
        use kestrel_decode::v4l2::{V4l2Decoder, V4l2Options};

        let main_10 =
            V4l2Decoder::decodes(kestrel_decode::Codec::H265Main10, &V4l2Options::default());
        eprintln!("the V4L2 decoder reports Main 10 to P010: {main_10:?}");
        compare_v4l2_pictures_with_uploads(
            MAIN_10_CLIP,
            kestrel_decode::Codec::H265Main10,
            DRM_FORMAT_P010,
        );
    }

    #[cfg(target_os = "linux")]
    fn compare_v4l2_pictures_with_uploads(clip: &[u8], codec: kestrel_decode::Codec, fourcc: u32) {
        use kestrel_decode::v4l2::{V4l2Decoder, V4l2Options};
        use kestrel_decode::{AccessUnit, Decoder as _};

        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        assert!(gpu.imports_buffers, "the GPU cannot import dmabufs");
        let format = vk::Format::R8G8B8A8_SRGB;
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        let extent = vk::Extent2D {
            width: 1080,
            height: 1080,
        };
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, extent));
        let targets = test_targets.each_ref().map(TestTarget::target);
        let mut decoder =
            V4l2Decoder::open(codec, &V4l2Options::default()).expect("a V4L2 decoder");
        let mut frames = Vec::new();
        let mut held = std::collections::VecDeque::new();
        let mut compared = 0;
        let mut decode_times = Vec::new();
        for (frame_id, data) in (0..).zip(access_units(clip)) {
            let unit = AccessUnit {
                frame_id,
                timestamp_us: 0,
                data,
            };
            decoder.decode(&unit, &mut frames).expect("decode");
            for frame in frames.drain(..) {
                let FrameStorage::Dmabuf(dmabuf) = &frame.storage else {
                    panic!("the V4L2 decoder returns dmabufs");
                };
                assert_eq!(
                    dmabuf.fourcc.to_le_bytes(),
                    fourcc.to_le_bytes(),
                    "the decoder's output format"
                );
                decode_times.push(frame.decode_time());
                let copy = DecodedFrame {
                    storage: read_planes(&frame),
                    ..frame
                };
                let [sampled, uploaded] = renderer
                    .draw(
                        [&frame, &copy].map(|frame| {
                            Some(Picture {
                                frame,
                                is_new: true,
                                foveation: None,
                                alpha_blended: false,
                                alpha: None,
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
        decode_times.sort();
        eprintln!(
            "compared {compared} pictures; {imports} dmabufs imported; decode time median {:?}, \
             p95 {:?}, max {:?}",
            decode_times[decode_times.len() / 2],
            decode_times[decode_times.len() * 95 / 100],
            decode_times[decode_times.len() - 1]
        );
        assert_eq!(compared, 60);
        // At least the nine frames held or being drawn at a time are in different buffers, and
        // each buffer is imported once.
        assert!((9..=compared / 2).contains(&imports), "{imports} imports");

        drop(renderer);
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }

    struct DrawCase {
        name: &'static str,
        foveation: Option<Foveation>,
        sharp: bool,
        alpha: Option<AlphaFormat>,
        alpha_blended: bool,
    }

    fn time_draw_case(
        renderer: &mut Renderer,
        frame: &DecodedFrame,
        targets: [Target; 2],
        case: &DrawCase,
        period: Option<Duration>,
    ) {
        renderer.filter_budget.sharp = case.sharp;
        let picture = Picture {
            frame,
            is_new: false,
            foveation: case.foveation,
            alpha: case.alpha,
            alpha_blended: case.alpha_blended,
        };
        assert_eq!(
            PictureLayout::of(picture).band.is_some(),
            case.alpha_blended,
            "{} alpha layout",
            case.name
        );
        let initial = Picture {
            is_new: true,
            ..picture
        };
        renderer
            .draw([Some(initial), Some(initial)], targets, false)
            .expect("initial draw");
        renderer.finish_pending().expect("initial finish");
        for _ in 0..10 {
            renderer
                .draw([Some(picture), Some(picture)], targets, false)
                .expect("warmup");
            renderer.finish_pending().expect("warmup finish");
        }
        let count = if period.is_some() { 2700 } else { 100 };
        let mut gpu_us = Vec::with_capacity(count);
        let mut submit_us = Vec::with_capacity(count);
        let mut next = Instant::now();
        for _ in 0..count {
            if let Some(period) = period {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                next += period;
            }
            let start = Instant::now();
            renderer
                .draw([Some(picture), Some(picture)], targets, false)
                .expect("draw");
            submit_us.push(start.elapsed().as_secs_f64() * 1e6);
            renderer.finish_pending().expect("finish");
            if let Some(gpu_time) = renderer.read_gpu_time() {
                gpu_us.push(gpu_time.as_secs_f64() * 1e6);
            }
        }
        gpu_us.sort_by(f64::total_cmp);
        submit_us.sort_by(f64::total_cmp);
        let gpu_median = gpu_us.get(gpu_us.len() / 2).copied().unwrap_or(0.0);
        let gpu_p95 = gpu_us.get(gpu_us.len() * 95 / 100).copied().unwrap_or(0.0);
        let submit_median = submit_us[submit_us.len() / 2];
        println!(
            "{}: GPU median {gpu_median:.1} us, p95 {gpu_p95:.1} us; CPU submit median {submit_median:.1} us",
            case.name
        );
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3; run with --no-capture to see timings"]
    fn gpu_draw_timing_at_headset_resolution() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let format = vk::Format::R8G8B8A8_SRGB;
        let target_extent = vk::Extent2D {
            width: 2704,
            height: 2704,
        };
        let encoded_width = 2028u32;
        let encoded_height = 2028u32;
        let axis = kestrel_foveation::Axis::aligned(target_extent.width, encoded_width, 0.5, 0.15);
        let foveation = Foveation { x: axis, y: axis };

        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        let test_targets = [0, 1].map(|_| TestTarget::new(&renderer, format, target_extent));
        let targets = test_targets.each_ref().map(TestTarget::target);
        let frame = quadrant_frame(encoded_width, encoded_height);
        let alpha_format = AlphaFormat {
            picture_height: u16::try_from(encoded_height).unwrap(),
            scale: AlphaBand::DEFAULT_SCALE,
        };
        let band = alpha_format.band(encoded_width).expect("valid alpha band");
        let with_alpha = quadrant_frame(encoded_width, band.picture_height());
        let cases = [
            DrawCase {
                name: "foveated_cubic_2704",
                foveation: Some(foveation),
                sharp: true,
                alpha: None,
                alpha_blended: false,
            },
            DrawCase {
                name: "foveated_bilinear_2704",
                foveation: Some(foveation),
                sharp: false,
                alpha: None,
                alpha_blended: false,
            },
            DrawCase {
                name: "foveated_cubic_alpha_2704",
                foveation: Some(foveation),
                sharp: true,
                alpha: Some(alpha_format),
                alpha_blended: true,
            },
            DrawCase {
                name: "unfoveated_cubic_2704",
                foveation: None,
                sharp: true,
                alpha: None,
                alpha_blended: false,
            },
        ];
        for case in &cases {
            let picture = if case.alpha.is_some() {
                &with_alpha
            } else {
                &frame
            };
            time_draw_case(&mut renderer, picture, targets, case, None);
        }
        drop(renderer);
        for target in test_targets {
            target.destroy(&gpu.device);
        }
    }

    #[test]
    #[ignore = "needs a Vulkan GPU with P010 sampling and an external power measurement"]
    fn gpu_draw_power_at_90_hz() {
        // Keep the number of draws per second fixed while sampling the headset's power rails.
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let format = vk::Format::R8G8B8A8_SRGB;
        let (extent, frame, foveation) = headset_picture();
        let mut renderer = Renderer::new(&gpu, format).expect("renderer");
        let targets = [0, 1].map(|_| TestTarget::new(&renderer, format, extent));
        let case = DrawCase {
            name: "foveated_p010_90hz_2704",
            foveation: Some(foveation),
            sharp: true,
            alpha: None,
            alpha_blended: false,
        };
        time_draw_case(
            &mut renderer,
            &frame,
            targets.each_ref().map(TestTarget::target),
            &case,
            Some(Duration::from_secs(1) / 90),
        );
        drop(renderer);
        for target in targets {
            target.destroy(&gpu.device);
        }
    }

    fn headset_picture() -> (vk::Extent2D, DecodedFrame, Foveation) {
        let extent = vk::Extent2D {
            width: 2704,
            height: 2704,
        };
        let frame = pattern_frame(PictureFormat::P010, 2024, 2028, 1);
        let foveation = Foveation {
            x: kestrel_foveation::Axis::aligned(extent.width, frame.width, 0.5, 0.15),
            y: kestrel_foveation::Axis::aligned(extent.height, frame.height, 0.5, 0.15),
        };
        (extent, frame, foveation)
    }

    #[test]
    fn push_constants_and_pipeline_variants_layout() {
        for (expected, variant) in ALL_VARIANTS.into_iter().enumerate() {
            assert_eq!(variant.index(), expected);
            let spec = variant.spec_bytes();
            let words: [u32; 4] = std::array::from_fn(|i| {
                u32::from_ne_bytes([
                    spec[i * 4],
                    spec[i * 4 + 1],
                    spec[i * 4 + 2],
                    spec[i * 4 + 3],
                ])
            });
            assert_eq!(words[0] != 0, !matches!(variant.warp, WarpMode::None));
            assert_eq!(
                words[1] != 0,
                matches!(variant.warp, WarpMode::WarpWithBand)
            );
            assert_eq!(words[2] != 0, variant.alpha);
            assert_eq!(words[3] != 0, variant.cubic);
        }
        let axis = kestrel_foveation::Axis {
            center: 0.4,
            scale: 0.5,
            fovea: 0.2,
        };
        let foveation = Foveation { x: axis, y: axis };
        let band = AlphaFormat {
            picture_height: 160,
            scale: 4,
        }
        .band(160)
        .expect("valid alpha band");
        let layout = PictureLayout {
            warp: Some(foveation),
            band: Some(band),
            alpha_blended: true,
            width: 160,
            colour_height: 160,
            height: 176,
        };
        let bytes = push_constants(layout, [192, 200]);
        let f32_at = |offset: usize| {
            f32::from_ne_bytes(bytes[offset..offset + 4].try_into().expect("4 bytes"))
        };
        let expected_warp = foveation.shader_warp();
        assert!((f32_at(40) - 1.0 / expected_warp.scale[0]).abs() < 1e-6);
        assert!((f32_at(44) - 1.0 / expected_warp.scale[1]).abs() < 1e-6);
        assert!((f32_at(60) - 0.25).abs() < 1e-6);
        assert!((f32_at(80) - 1.0 / 192.0).abs() < 1e-6);
        assert!((f32_at(84) - 1.0 / 200.0).abs() < 1e-6);
    }

    /// Pre-optimization `eye.frag` from base commit `a49ef6c`, kept verbatim in
    /// tests to verify <= 1 LSB pixel parity against the specialized shader.
    const REFERENCE_EYE_FRAG: &str = r"#version 460
layout(set = 0, binding = 0) uniform sampler2D picture;
layout(push_constant) uniform PushConstants {
    vec4 sides[2];
    vec2 center;
    vec2 scale;
    uint flags;
    vec4 alpha_band;
    vec4 sizes;
    vec2 image_size;
} pc;
const uint WARPED = 1u;
const uint SHOW_BAND = 2u;
const uint ALPHA = 4u;
const uint CUBIC = 8u;
const float ENLARGED = 0.999;
const vec3 BT709_LUMA = vec3(0.2126, 0.7152, 0.0722);
const vec3 TINT = vec3(0.0, 0.62, 0.36);
const float TINT_SHARE = 0.3;
const float DOT_RADIUS = 7.0;
const float RING_RADIUS = 10.0;
layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;
vec3 srgb_to_linear(vec3 srgb) {
    return mix(
        srgb / 12.92,
        pow((srgb + 0.055) / 1.055, vec3(2.4)),
        greaterThan(srgb, vec3(0.04045)));
}
float warp(float source, float center, float scale, vec4 sides) {
    bool after = source >= center;
    vec2 side = after ? sides.zw : sides.xy;
    float distance = abs(source - center);
    float beyond = max(distance - side.x, 0.0);
    float encoded = distance <= side.x
        ? distance / scale
        : side.x / scale + beyond / (scale * (1.0 + side.y * beyond));
    return center + (after ? encoded : -encoded);
}
vec3 colour_at(vec2 at) {
    vec2 size = pc.image_size;
    vec2 position = at * pc.sizes.xy;
    vec2 covered = max(abs(dFdx(position)), abs(dFdy(position)));
    if ((pc.flags & CUBIC) == 0u || all(greaterThanEqual(covered, vec2(ENLARGED)))) {
        return textureLod(picture, position / size, 0.0).rgb;
    }
    vec2 first = floor(position - 0.5) + 0.5;
    vec2 t = position - first;
    vec2 before = t * (-0.5 + t * (1.0 - 0.5 * t));
    vec2 middle = 1.0 + t * t * (-2.5 + 1.5 * t) + t * (0.5 + t * (2.0 - 1.5 * t));
    vec2 after = t * t * (-0.5 + 0.5 * t);
    vec2 middle_at = first + t * (0.5 + t * (2.0 - 1.5 * t)) / middle;
    vec2 last = pc.sizes.xy - 0.5;
    vec2 xs[3] = vec2[](
        vec2(first.x - 1.0, before.x), vec2(middle_at.x, middle.x), vec2(first.x + 2.0, after.x));
    vec2 ys[3] = vec2[](
        vec2(first.y - 1.0, before.y), vec2(middle_at.y, middle.y), vec2(first.y + 2.0, after.y));
    vec3 sum = vec3(0.0);
    for (int row = 0; row < 3; ++row) {
        for (int column = 0; column < 3; ++column) {
            vec2 texel = clamp(vec2(xs[column].x, ys[row].x), vec2(0.5), last);
            sum += xs[column].y * ys[row].y * textureLod(picture, texel / size, 0.0).rgb;
        }
    }
    return clamp(sum, 0.0, 1.0);
}
vec3 show_band(vec3 shown) {
    vec2 low = pc.center - vec2(pc.sides[0].x, pc.sides[1].x);
    vec2 high = pc.center + vec2(pc.sides[0].z, pc.sides[1].z);
    if (all(greaterThanEqual(uv, low)) && all(lessThanEqual(uv, high))) {
        shown = mix(shown, TINT, TINT_SHARE);
    }
    float distance = length((uv - pc.center) / fwidth(uv));
    if (distance <= DOT_RADIUS) {
        return vec3(1.0);
    }
    if (distance <= RING_RADIUS) {
        return vec3(0.0);
    }
    return shown;
}
float alpha_texel(ivec2 texel) {
    int rows = int(pc.alpha_band.y);
    int strip_width = int(pc.alpha_band.z);
    texel = clamp(texel, ivec2(0), ivec2(strip_width - 1, int(pc.sizes.w) - 1));
    int strip = texel.y / rows;
    vec2 at = vec2(strip * strip_width + texel.x, pc.alpha_band.x + float(texel.y - strip * rows));
    return dot(texture(picture, (at + 0.5) / pc.image_size).rgb, BT709_LUMA);
}
float alpha_at(vec2 at) {
    vec2 texel = at * pc.sizes.xy / pc.alpha_band.w - 0.5;
    ivec2 low = ivec2(floor(texel));
    vec2 weight = texel - vec2(low);
    float top = mix(alpha_texel(low), alpha_texel(low + ivec2(1, 0)), weight.x);
    float bottom = mix(alpha_texel(low + ivec2(0, 1)), alpha_texel(low + ivec2(1, 1)), weight.x);
    return clamp(mix(top, bottom, weight.y), 0.0, 1.0);
}
void main() {
    vec2 at = uv;
    if ((pc.flags & WARPED) != 0u) {
        at = vec2(
            warp(uv.x, pc.center.x, pc.scale.x, pc.sides[0]),
            warp(uv.y, pc.center.y, pc.scale.y, pc.sides[1]));
    }
    vec3 shown = srgb_to_linear(colour_at(at));
    if ((pc.flags & SHOW_BAND) != 0u) {
        shown = show_band(shown);
    }
    color = vec4(shown, (pc.flags & ALPHA) != 0u ? alpha_at(at) : 1.0);
}
";

    fn reference_push_constants(
        layout: PictureLayout,
        show_band: bool,
        cubic: bool,
        image_size: [u32; 2],
    ) -> [u8; 104] {
        let mut bytes = [0u8; 104];
        bytes[..ShaderWarp::SIZE].copy_from_slice(
            &layout
                .warp
                .unwrap_or(Foveation::IDENTITY)
                .shader_warp()
                .to_bytes(),
        );
        let mut flags = 0u32;
        if layout.warp.is_some() {
            flags |= 1;
            if show_band {
                flags |= 2;
            }
        }
        if layout.alpha_blended && layout.band.is_some() {
            flags |= 4;
        }
        if cubic {
            flags |= 8;
        }
        bytes[ShaderWarp::SIZE..ShaderWarp::SIZE + 4].copy_from_slice(&flags.to_ne_bytes());
        let band = layout.band.unwrap_or(AlphaBand {
            scale: 1,
            top: layout.height,
            rows: 1,
            strip_width: layout.width,
            alpha_height: 1,
        });
        #[expect(
            clippy::cast_precision_loss,
            reason = "picture sizes are far below f32's integer precision"
        )]
        let floats = [
            band.top,
            band.rows,
            band.strip_width,
            band.scale,
            layout.width,
            layout.colour_height,
            layout.height,
            band.alpha_height,
            image_size[0],
            image_size[1],
        ]
        .map(|value| value as f32);
        for (chunk, value) in bytes[64..].as_chunks_mut::<4>().0.iter_mut().zip(floats) {
            *chunk = value.to_ne_bytes();
        }
        bytes
    }

    fn compile_reference_fragment_spirv() -> Vec<u8> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let src = dir.join(format!("kestrel-ref-eye-{pid}.frag"));
        let spv = dir.join(format!("kestrel-ref-eye-{pid}.spv"));
        std::fs::write(&src, REFERENCE_EYE_FRAG).expect("write reference glsl");
        let status = Command::new("glslangValidator")
            .args(["--target-env", "vulkan1.3", "-o"])
            .arg(&spv)
            .arg(&src)
            .status()
            .expect("glslangValidator must run inside nix develop");
        let _ = std::fs::remove_file(&src);
        assert!(status.success(), "reference shader failed to compile");
        let compiled = std::fs::read(&spv).expect("read compiled reference spirv");
        let _ = std::fs::remove_file(&spv);
        compiled
    }

    fn pattern_frame(
        format: PictureFormat,
        width: u32,
        height: u32,
        frame_id: u64,
    ) -> DecodedFrame {
        let (w, h) = (width as usize, height as usize);
        let mut y = vec![0u8; w * h];
        for row in 0..h {
            for col in 0..w {
                // High-contrast checkerboard steps plus smooth gradient so
                // Catmull-Rom overshoot, clamping and alpha strips all activate.
                let step = if ((col / 16) + (row / 16)) % 2 == 0 {
                    48u8
                } else {
                    208u8
                };
                let grad = u8::try_from((col * 3 + row * 5) % 40).expect("mod 40 fits u8");
                y[row * w + col] = step.saturating_add(grad);
            }
        }
        let mut uv = vec![128u8; w * (h / 2)];
        for row in 0..(h / 2) {
            for col in 0..(w / 2) {
                let idx = row * w + col * 2;
                uv[idx] = u8::try_from(96 + (col * 64) / (w / 2).max(1)).expect("fits u8");
                uv[idx + 1] = u8::try_from(160 - (row * 64) / (h / 2).max(1)).expect("fits u8");
            }
        }
        let storage = match format {
            PictureFormat::Nv12 => FrameStorage::Cpu(Nv12Planes {
                y,
                uv,
                y_stride: w,
                uv_stride: w,
            }),
            PictureFormat::P010 => {
                let to_p010 = |bytes: &[u8]| -> Vec<u8> {
                    let mut out = Vec::with_capacity(bytes.len() * 2);
                    for &sample in bytes {
                        let v10 = u16::from(sample) << 2;
                        out.extend_from_slice(&(v10 << 6).to_le_bytes());
                    }
                    out
                };
                FrameStorage::CpuP010(P010Planes {
                    y: to_p010(&y),
                    uv: to_p010(&uv),
                    y_stride: w * 2,
                    uv_stride: w * 2,
                })
            }
        };
        DecodedFrame {
            frame_id,
            timestamp_us: 0,
            width,
            height,
            decode_start: Instant::now(),
            decode_end: Instant::now(),
            storage,
        }
    }

    fn read_target_rgba(renderer: &Renderer, target: Target, format: vk::Format) -> Vec<u8> {
        let device = &renderer.device;
        let buffer = ReadBack::new(device, &renderer.memory_properties, target.extent)
            .expect("read back buffer");
        let cmd = renderer.command_buffer;
        // SAFETY: the renderer has waited for any previous submission.
        unsafe {
            device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .expect("begin");
            buffer.record_copy(device, cmd, target);
            device.end_command_buffer(cmd).expect("end");
        }
        renderer.submit().expect("submit readback");
        renderer.wait_fence().expect("wait readback");
        // SAFETY: the copy has completed.
        let rgba = unsafe { buffer.srgb_rgba(format) };
        buffer.destroy(device);
        rgba
    }

    fn create_reference_pipeline(
        device: &ash::Device,
        set_layout: vk::DescriptorSetLayout,
        ref_spirv: &[u8],
        target_format: vk::Format,
    ) -> (vk::PipelineLayout, vk::Pipeline) {
        let set_layouts = [set_layout];
        let ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: 104,
        }];
        let layout_info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&set_layouts)
            .push_constant_ranges(&ranges);
        // SAFETY: valid create info for test pipeline layout.
        let layout = unsafe { device.create_pipeline_layout(&layout_info, None) }
            .expect("reference pipeline layout");
        let vertex = shader_module(device, VERTEX_SHADER).expect("vertex module");
        let fragment = shader_module(device, ref_spirv).expect("reference fragment module");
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
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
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
        let formats = [target_format];
        let mut rendering_info =
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
        let create_info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterization)
            .multisample_state(&multisample)
            .color_blend_state(&blend)
            .dynamic_state(&dynamic)
            .layout(layout)
            .push(&mut rendering_info);
        // SAFETY: valid test pipeline create info.
        let pipeline = unsafe {
            device.create_graphics_pipelines(
                vk::PipelineCache::null(),
                std::slice::from_ref(&create_info),
                None,
            )
        }
        .expect("reference pipeline")[0];
        // SAFETY: modules are no longer needed after pipeline creation.
        unsafe {
            device.destroy_shader_module(vertex, None);
            device.destroy_shader_module(fragment, None);
        }
        (layout, pipeline)
    }

    fn draw_reference_rgba(
        renderer: &Renderer,
        ref_spirv: &[u8],
        picture_format: PictureFormat,
        target: Target,
        target_format: vk::Format,
        push: &[u8; 104],
    ) -> Vec<u8> {
        let device = &renderer.device;
        let pipeline_group = renderer.pipeline(picture_format).expect("pipeline");
        let (layout, pipeline) =
            create_reference_pipeline(device, pipeline_group.set_layout, ref_spirv, target_format);
        let cmd = renderer.command_buffer;
        let area = vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: target.extent,
        };
        #[expect(
            clippy::cast_precision_loss,
            reason = "test target extents fit f32 exactly"
        )]
        let viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: target.extent.width as f32,
            height: target.extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let to_attachment = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .image(target.image)
            .subresource_range(color_range());
        let color_attachments = [vk::RenderingAttachmentInfo::default()
            .image_view(target.view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            })];
        let rendering = vk::RenderingInfo::default()
            .render_area(area)
            .layer_count(1)
            .color_attachments(&color_attachments);
        // SAFETY: GPU is idle and eye 0's texture + descriptor set were prepared by `Renderer::draw`.
        unsafe {
            device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .expect("begin ref");
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&[to_attachment]),
            );
            device.cmd_begin_rendering(cmd, &rendering);
            device.cmd_push_constants(cmd, layout, vk::ShaderStageFlags::FRAGMENT, 0, push);
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                layout,
                0,
                &[pipeline_group.eye_set(0)],
                &[],
            );
            device.cmd_set_viewport(cmd, 0, &[viewport]);
            device.cmd_set_scissor(cmd, 0, &[area]);
            device.cmd_draw(cmd, 3, 1, 0, 0);
            device.cmd_end_rendering(cmd);
            device.end_command_buffer(cmd).expect("end ref");
        }
        renderer.submit().expect("submit ref");
        renderer.wait_fence().expect("wait ref");
        let rgba = read_target_rgba(renderer, target, target_format);
        // SAFETY: wait_fence finished all GPU use of the test pipeline.
        unsafe {
            device.destroy_pipeline(pipeline, None);
            device.destroy_pipeline_layout(layout, None);
        }
        rgba
    }

    struct ParityCase<'a> {
        name: &'static str,
        frame: &'a DecodedFrame,
        picture_format: PictureFormat,
        foveation: Option<Foveation>,
        show_band: bool,
        sharp: bool,
        alpha: Option<AlphaFormat>,
        alpha_blended: bool,
    }

    impl<'a> ParityCase<'a> {
        fn new(
            name: &'static str,
            frame: &'a DecodedFrame,
            picture_format: PictureFormat,
            foveation: Option<Foveation>,
            sharp: bool,
        ) -> Self {
            Self {
                name,
                frame,
                picture_format,
                foveation,
                show_band: false,
                sharp,
                alpha: None,
                alpha_blended: false,
            }
        }
    }

    fn verify_parity_case(
        renderer: &mut Renderer,
        ref_spirv: &[u8],
        opt_targets: [Target; 2],
        ref_target: Target,
        format: vk::Format,
        case: &ParityCase<'_>,
    ) {
        renderer.show_band(case.show_band);
        renderer.filter_budget.sharp = case.sharp;
        let picture = Picture {
            frame: case.frame,
            is_new: true,
            foveation: case.foveation,
            alpha: case.alpha,
            alpha_blended: case.alpha_blended,
        };
        renderer
            .draw([Some(picture), None], opt_targets, false)
            .expect("optimized draw");
        renderer.finish_pending().expect("optimized finish");
        let opt_rgba = read_target_rgba(renderer, opt_targets[0], format);

        let layout = PictureLayout::of(picture);
        let linear = renderer
            .pipeline(case.picture_format)
            .expect("pipeline")
            .filters_linearly;
        let ref_push = reference_push_constants(
            layout,
            case.show_band,
            linear && case.sharp,
            [case.frame.width, case.frame.height],
        );
        let ref_rgba = draw_reference_rgba(
            renderer,
            ref_spirv,
            case.picture_format,
            ref_target,
            format,
            &ref_push,
        );
        assert_eq!(opt_rgba.len(), ref_rgba.len());
        let mut max_diff = 0u8;
        let mut differing_channels = 0usize;
        for (&opt, &reference) in opt_rgba.iter().zip(&ref_rgba) {
            let diff = opt.abs_diff(reference);
            if diff > 0 {
                differing_channels += 1;
                max_diff = max_diff.max(diff);
            }
        }
        println!(
            "pixel_parity/{}: max_diff={max_diff} LSB, differing_channels={differing_channels}/{}",
            case.name,
            opt_rgba.len()
        );
        assert!(
            max_diff <= 1,
            "{} exceeded 1 LSB parity: max_diff={max_diff}, differing_channels={differing_channels}",
            case.name
        );
        if case.alpha_blended {
            let min_a = opt_rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|px| px[3])
                .min()
                .unwrap_or(255);
            let max_a = opt_rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|px| px[3])
                .max()
                .unwrap_or(0);
            assert!(
                max_a.saturating_sub(min_a) > 32,
                "alpha band must vary across pixels: min={min_a}, max={max_a}"
            );
        }
    }

    fn verify_parity_cases(
        gpu: &Gpu,
        mut renderer: Renderer,
        extent: vk::Extent2D,
        cases: &[ParityCase<'_>],
    ) {
        let format = renderer.target_format;
        let targets = [0, 1].map(|_| TestTarget::new(&renderer, format, extent));
        let reference = TestTarget::new(&renderer, format, extent);
        let ref_spirv = compile_reference_fragment_spirv();
        for case in cases {
            verify_parity_case(
                &mut renderer,
                &ref_spirv,
                targets.each_ref().map(TestTarget::target),
                reference.target(),
                format,
                case,
            );
        }
        drop(renderer);
        reference.destroy(&gpu.device);
        for target in targets {
            target.destroy(&gpu.device);
        }
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn headset_power_workload_matches_the_reference_shader() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let renderer = Renderer::new(&gpu, vk::Format::R8G8B8A8_SRGB).expect("renderer");
        let (extent, frame, warp) = headset_picture();
        let case = ParityCase::new(
            "p010_foveated_cubic_2704",
            &frame,
            PictureFormat::P010,
            Some(warp),
            true,
        );
        verify_parity_cases(&gpu, renderer, extent, &[case]);
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3"]
    fn optimized_shader_matches_reference_pixel_parity() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let format = vk::Format::R8G8B8A8_SRGB;
        let extent = vk::Extent2D {
            width: 256,
            height: 256,
        };
        let renderer = Renderer::new(&gpu, format).expect("renderer");

        let warp = Foveation {
            x: kestrel_foveation::Axis::aligned(256, 160, 0.42, 0.25),
            y: kestrel_foveation::Axis::aligned(256, 160, 0.58, 0.25),
        };
        let nv12_small = pattern_frame(PictureFormat::Nv12, 128, 128, 1);
        let nv12_warped = pattern_frame(PictureFormat::Nv12, 160, 160, 2);
        let alpha_format = AlphaFormat {
            picture_height: 160,
            scale: 4,
        };
        let alpha_band = alpha_format.band(160).expect("valid alpha band");
        let nv12_alpha = pattern_frame(PictureFormat::Nv12, 160, alpha_band.picture_height(), 3);
        let p010_warped = pattern_frame(PictureFormat::P010, 160, 160, 4);

        let mut cases = vec![
            ParityCase::new(
                "unfoveated_bilinear",
                &nv12_small,
                PictureFormat::Nv12,
                None,
                false,
            ),
            ParityCase::new(
                "unfoveated_cubic",
                &nv12_small,
                PictureFormat::Nv12,
                None,
                true,
            ),
            ParityCase::new(
                "foveated_bilinear",
                &nv12_warped,
                PictureFormat::Nv12,
                Some(warp),
                false,
            ),
            ParityCase::new(
                "foveated_cubic",
                &nv12_warped,
                PictureFormat::Nv12,
                Some(warp),
                true,
            ),
            ParityCase {
                show_band: true,
                ..ParityCase::new(
                    "foveated_cubic_show_band",
                    &nv12_warped,
                    PictureFormat::Nv12,
                    Some(warp),
                    true,
                )
            },
            ParityCase {
                alpha: Some(alpha_format),
                alpha_blended: true,
                ..ParityCase::new(
                    "foveated_cubic_alpha",
                    &nv12_alpha,
                    PictureFormat::Nv12,
                    Some(warp),
                    true,
                )
            },
        ];
        if renderer.samples(PictureFormat::P010, PictureMemory::System) {
            cases.push(ParityCase::new(
                "p010_foveated_cubic",
                &p010_warped,
                PictureFormat::P010,
                Some(warp),
                true,
            ));
        }
        verify_parity_cases(&gpu, renderer, extent, &cases);
    }

    #[test]
    #[ignore = "needs a GPU with Vulkan 1.3 and P010 sampling"]
    fn half_resolution_p010_alpha_matches_the_reference_shader() {
        let gpu = Gpu::standalone().expect("a Vulkan 1.3 GPU");
        let half = AlphaFormat {
            picture_height: 160,
            scale: 2,
        };
        let height = half.band(160).expect("alpha band").picture_height();
        let frame = pattern_frame(PictureFormat::P010, 160, height, 5);
        let warp = Foveation {
            x: kestrel_foveation::Axis::aligned(256, 160, 0.42, 0.25),
            y: kestrel_foveation::Axis::aligned(256, 160, 0.58, 0.25),
        };
        // The reference's bilinear path reads beyond the last colour row
        // when enlarged. Compare it at native size and test padding separately.
        for (name, size, warp) in [
            ("p010_alpha_bilinear", 160, None),
            ("p010_alpha_cubic", 256, Some(warp)),
        ] {
            let renderer = Renderer::new(&gpu, vk::Format::R8G8B8A8_SRGB).expect("renderer");
            let extent = vk::Extent2D {
                width: size,
                height: size,
            };
            let case = ParityCase {
                alpha: Some(half),
                alpha_blended: true,
                ..ParityCase::new(name, &frame, PictureFormat::P010, warp, warp.is_some())
            };
            verify_parity_cases(&gpu, renderer, extent, &[case]);
        }
    }
}
