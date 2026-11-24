//! Headset lobby spike (docs/spikes/headset-lobby.md): an egui UI, drawn by
//! [`painter::Painter`] on the client's Vulkan device into a swapchain of its
//! own and shown as an `XrCompositionLayerQuad`. A controller's aim ray is
//! the egui pointer and its trigger the primary button.

mod painter;
mod pointer;

use std::sync::Arc;
use std::time::{Duration, Instant};

use ash::vk;
pub use egui;
use egui::{Color32, Id, LayerId, Order, Pos2, Rect, Stroke, ViewportId};
pub use pointer::{PointerInput, QuadPlacement, RayPointer};

use self::painter::{HostBuffer, Painter};
use super::gpu::Gpu;
use super::renderer::{Target, color_range};
use super::sink::{EyeSwapchain, XrSink};
use super::{Call as _, Error};
use crate::FrameTiming;

/// How long a frame's GPU work may take before the lobby gives up.
const GPU_TIMEOUT: Duration = Duration::from_secs(1);

/// The pointer's dot, in points.
const POINTER_RADIUS: f32 = 6.0;

/// How the lobby is set up.
#[derive(Debug, Clone)]
pub struct LobbyOptions {
    /// Swapchain width and height in pixels.
    pub size_px: [u32; 2],
    /// Pixels per egui point.
    pub pixels_per_point: f32,
    /// Quad width and height in metres.
    pub size_m: [f32; 2],
    /// A TrueType or OpenType font for all text.
    pub font: Vec<u8>,
    /// Create the swapchain so that [`Lobby::capture_next_frame`] works.
    pub capture: bool,
}

/// What one lobby frame cost and drew.
#[derive(Debug, Clone, Copy, Default)]
pub struct LobbyFrame {
    /// `egui::Context::run_ui`: input, layout and shapes.
    pub run_ui: Duration,
    /// `egui::Context::tessellate`.
    pub tessellate: Duration,
    /// Acquiring the swapchain image and waiting until it can be drawn into.
    pub acquire: Duration,
    /// Copying meshes and texture changes into buffers the GPU reads.
    pub prepare: Duration,
    /// Recording the command buffer and `vkQueueSubmit2`.
    pub submit: Duration,
    /// `vkWaitForFences` on the submission.
    pub wait: Duration,
    /// GPU time from before the texture copies to after the draw, from
    /// timestamp queries. `None` where the queue has no timestamps.
    pub gpu: Option<Duration>,
    pub vertices: usize,
    pub indices: usize,
    pub draws: usize,
    pub uploaded_bytes: usize,
    /// Whether the runtime asked for this frame to be rendered. The quad is
    /// drawn and submitted either way.
    pub should_render: bool,
    /// Where the pointer was on the quad, in points.
    pub pointer: Option<Pos2>,
}

/// The quad's image as read back: sRGB-encoded RGBA with premultiplied
/// alpha, row by row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LobbyImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The lobby's quad layer. Create it with
/// [`Headset::lobby`](super::Headset::lobby).
pub struct Lobby {
    context: egui::Context,
    painter: Painter,
    swapchain: EyeSwapchain,
    format: vk::Format,
    extent: vk::Extent2D,
    pixels_per_point: f32,
    max_texture_side: usize,
    placement: QuadPlacement,
    pointer: RayPointer,
    device: ash::Device,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    /// Two timestamps per frame; null where the queue has none.
    query_pool: vk::QueryPool,
    timestamp_period_ns: f64,
    /// Where [`capture_next_frame`](Self::capture_next_frame) copies to;
    /// `None` unless the swapchain can be copied from.
    read_back: Option<HostBuffer>,
    capture: Capture,
    started: Instant,
}

#[derive(Debug, Default)]
enum Capture {
    #[default]
    Idle,
    Requested,
    Done(LobbyImage),
}

impl Lobby {
    pub(crate) fn new(
        gpu: &Gpu,
        swapchain: EyeSwapchain,
        format: vk::Format,
        options: LobbyOptions,
    ) -> Result<Self, Error> {
        let LobbyOptions {
            size_px: [width, height],
            pixels_per_point,
            size_m,
            font,
            capture,
        } = options;
        let device = &gpu.device;
        // SAFETY: `physical_device` belongs to `instance`.
        let (properties, families, memory_properties) = unsafe {
            (
                gpu.instance
                    .get_physical_device_properties(gpu.physical_device),
                gpu.instance
                    .get_physical_device_queue_family_properties(gpu.physical_device),
                gpu.instance
                    .get_physical_device_memory_properties(gpu.physical_device),
            )
        };
        let has_timestamps = families
            .get(gpu.queue_family as usize)
            .is_some_and(|family| family.timestamp_valid_bits > 0);
        #[expect(
            clippy::cast_precision_loss,
            reason = "image sizes are far below f32's integer precision"
        )]
        let size_points = egui::vec2(
            width as f32 / pixels_per_point,
            height as f32 / pixels_per_point,
        );
        let extent = vk::Extent2D { width, height };
        let read_back = if capture {
            Some(HostBuffer::new(
                device,
                &memory_properties,
                width as usize * height as usize * 4,
                vk::BufferUsageFlags::TRANSFER_DST,
            )?)
        } else {
            None
        };
        let mut lobby = Self {
            context: egui::Context::default(),
            painter: Painter::new(gpu, format)?,
            swapchain,
            format,
            extent,
            pixels_per_point,
            max_texture_side: properties.limits.max_image_dimension2_d as usize,
            placement: QuadPlacement {
                pose: kestrel_proto::Pose {
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    position: [0.0, 1.5, -1.2],
                },
                size_m,
                size_points,
            },
            pointer: RayPointer::default(),
            device: device.clone(),
            queue: gpu.queue,
            command_pool: vk::CommandPool::null(),
            command_buffer: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            query_pool: vk::QueryPool::null(),
            timestamp_period_ns: f64::from(properties.limits.timestamp_period),
            read_back,
            capture: Capture::Idle,
            started: Instant::now(),
        };
        // On failure, dropping `lobby` destroys what was created.
        lobby.create(gpu.queue_family, has_timestamps)?;
        let mut fonts = egui::FontDefinitions::empty();
        fonts
            .font_data
            .insert("ui".to_owned(), Arc::new(egui::FontData::from_owned(font)));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.insert(family, vec!["ui".to_owned()]);
        }
        lobby.context.set_fonts(fonts);
        Ok(lobby)
    }

    fn create(&mut self, queue_family: u32, has_timestamps: bool) -> Result<(), Error> {
        let device = &self.device;
        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(queue_family);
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
        if has_timestamps {
            let query_info = vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2);
            // SAFETY: `query_info` is valid.
            self.query_pool =
                unsafe { device.create_query_pool(&query_info, None) }.call("vkCreateQueryPool")?;
        }
        Ok(())
    }

    /// Where the quad is shown and how big it is.
    #[must_use]
    pub fn placement(&self) -> &QuadPlacement {
        &self.placement
    }

    /// Moves the quad. Its size in points stays as the swapchain sets it.
    pub fn place(&mut self, pose: kestrel_proto::Pose) {
        self.placement.pose = pose;
    }

    /// Copies the quad's image back after the next frame. Does nothing
    /// unless the lobby was created with [`LobbyOptions::capture`].
    pub fn capture_next_frame(&mut self) {
        if self.read_back.is_some() {
            self.capture = Capture::Requested;
        }
    }

    /// The image copied back since [`capture_next_frame`](Self::capture_next_frame).
    pub fn take_capture(&mut self) -> Option<LobbyImage> {
        match std::mem::take(&mut self.capture) {
            Capture::Done(image) => Some(image),
            other => {
                self.capture = other;
                None
            }
        }
    }

    /// Runs `ui` with `input` as the pointer, draws the result into the
    /// quad's swapchain and ends the frame [`XrSink`]'s `wait_frame` began
    /// with the quad layer.
    ///
    /// # Errors
    ///
    /// Fails if a Vulkan or OpenXR call fails or the GPU does not finish the
    /// draw within a second.
    pub fn frame(
        &mut self,
        sink: &mut XrSink,
        timing: &FrameTiming,
        input: PointerInput,
        mut ui: impl FnMut(&mut egui::Ui),
    ) -> Result<LobbyFrame, Error> {
        let mut events = Vec::new();
        let pointer = self.pointer.update(&self.placement, input, &mut events);
        #[expect(
            clippy::cast_precision_loss,
            reason = "display periods are far below f32's integer precision"
        )]
        let predicted_dt = timing.predicted_display_period_ns as f32 / 1e9;
        let mut raw_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.placement.size_points)),
            time: Some(self.started.elapsed().as_secs_f64()),
            predicted_dt,
            max_texture_side: Some(self.max_texture_side),
            events,
            focused: true,
            ..Default::default()
        };
        raw_input
            .viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(self.pixels_per_point);

        let mut frame = LobbyFrame {
            should_render: sink.should_render(),
            pointer,
            ..LobbyFrame::default()
        };
        let started = Instant::now();
        let output = self.context.run_ui(raw_input, |root| {
            ui(root);
            if let Some(position) = pointer {
                root.ctx()
                    .layer_painter(LayerId::new(Order::Debug, Id::unique("lobby pointer")))
                    .circle(
                        position,
                        POINTER_RADIUS,
                        Color32::WHITE,
                        Stroke::new(1.5, Color32::BLACK),
                    );
            }
        });
        frame.run_ui = started.elapsed();
        let started = Instant::now();
        let primitives = self
            .context
            .tessellate(output.shapes, output.pixels_per_point);
        frame.tessellate = started.elapsed();

        let mut textures = output.textures_delta;
        let drawn = self.draw(&textures, &primitives, output.pixels_per_point, &mut frame);
        textures.clear();
        drawn?;
        sink.end_with_quad(
            timing.predicted_display_time,
            &self.swapchain.swapchain,
            self.extent,
            &self.placement.pose,
            self.placement.size_m,
        )?;
        Ok(frame)
    }

    fn draw(
        &mut self,
        textures: &egui::TexturesDelta,
        primitives: &[egui::ClippedPrimitive],
        pixels_per_point: f32,
        frame: &mut LobbyFrame,
    ) -> Result<(), Error> {
        let started = Instant::now();
        let target = self.swapchain.acquire()?;
        frame.acquire = started.elapsed();
        let drawn = self.draw_into(target, textures, primitives, pixels_per_point, frame);
        // Released even when drawing failed, so the swapchain stays usable.
        let released = self
            .swapchain
            .swapchain
            .release_image()
            .call("xrReleaseSwapchainImage");
        if drawn.is_ok() {
            self.painter.finish(&textures.free);
        }
        drawn.and(released)
    }

    fn draw_into(
        &mut self,
        target: Target,
        textures: &egui::TexturesDelta,
        primitives: &[egui::ClippedPrimitive],
        pixels_per_point: f32,
        frame: &mut LobbyFrame,
    ) -> Result<(), Error> {
        let started = Instant::now();
        let prepared = self
            .painter
            .prepare(textures, primitives, pixels_per_point, self.extent)?;
        frame.prepare = started.elapsed();
        frame.vertices = prepared.vertices;
        frame.indices = prepared.indices;
        frame.draws = prepared.draws;
        frame.uploaded_bytes = prepared.uploaded_bytes;

        let started = Instant::now();
        let read_back = matches!(self.capture, Capture::Requested)
            .then_some(self.read_back.as_ref())
            .flatten();
        self.record(target, read_back.map(HostBuffer::buffer))?;
        self.submit()?;
        frame.submit = started.elapsed();
        let started = Instant::now();
        self.wait()?;
        frame.wait = started.elapsed();
        frame.gpu = self.gpu_time()?;
        if let Some(buffer) = read_back {
            self.capture = Capture::Done(LobbyImage {
                width: self.extent.width,
                height: self.extent.height,
                rgba: srgb_rgba(self.format, buffer.bytes()),
            });
        }
        Ok(())
    }

    fn record(&self, target: Target, read_back: Option<vk::Buffer>) -> Result<(), Error> {
        let device = &self.device;
        let command_buffer = self.command_buffer;
        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: the previous submission finished, so the buffer is not in use. The query pool,
        // painter and target belong to the device, and the queue is a graphics queue.
        unsafe {
            device
                .begin_command_buffer(command_buffer, &begin_info)
                .call("vkBeginCommandBuffer")?;
            if self.query_pool != vk::QueryPool::null() {
                device.cmd_reset_query_pool(command_buffer, self.query_pool, 0, 2);
                device.cmd_write_timestamp2(
                    command_buffer,
                    vk::PipelineStageFlags2::NONE,
                    self.query_pool,
                    0,
                );
            }
            self.painter.record(command_buffer, target);
            if self.query_pool != vk::QueryPool::null() {
                device.cmd_write_timestamp2(
                    command_buffer,
                    vk::PipelineStageFlags2::ALL_COMMANDS,
                    self.query_pool,
                    1,
                );
            }
            if let Some(buffer) = read_back {
                record_copy(device, command_buffer, target, buffer);
            }
            device
                .end_command_buffer(command_buffer)
                .call("vkEndCommandBuffer")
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

    fn wait(&self) -> Result<(), Error> {
        let timeout = u64::try_from(GPU_TIMEOUT.as_nanos()).unwrap_or(u64::MAX);
        // SAFETY: the fence belongs to the device, and `submit` submitted it.
        match unsafe { self.device.wait_for_fences(&[self.fence], true, timeout) } {
            Err(vk::Result::TIMEOUT) => Err(Error::Unsupported(format!(
                "drawing the lobby took longer than {GPU_TIMEOUT:?}; the GPU may be hung"
            ))),
            other => other.call("vkWaitForFences"),
        }
    }

    /// The time between the two timestamps of the finished frame.
    fn gpu_time(&self) -> Result<Option<Duration>, Error> {
        if self.query_pool == vk::QueryPool::null() {
            return Ok(None);
        }
        let mut ticks = [0u64; 2];
        // SAFETY: the frame that wrote both queries finished.
        unsafe {
            self.device.get_query_pool_results(
                self.query_pool,
                0,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64,
            )
        }
        .call("vkGetQueryPoolResults")?;
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a frame's GPU time is a small positive number of nanoseconds"
        )]
        let nanos = (ticks[1].wrapping_sub(ticks[0]) as f64 * self.timestamp_period_ns) as u64;
        Ok(Some(Duration::from_nanos(nanos)))
    }
}

impl std::fmt::Debug for Lobby {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lobby")
            .field("extent", &self.extent)
            .field("placement", &self.placement)
            .finish_non_exhaustive()
    }
}

impl Drop for Lobby {
    fn drop(&mut self) {
        // Monado's client compositor submits work on xrReleaseSwapchainImage
        // and destroys it with the swapchain without waiting for it.
        // SAFETY: the queue is only used from the thread that drives the session.
        if let Err(error) = unsafe { self.device.queue_wait_idle(self.queue) } {
            tracing::warn!("vkQueueWaitIdle failed: {error}");
        }
        if let Some(buffer) = self.read_back.take() {
            buffer.destroy(&self.device);
        }
        // SAFETY: the queue is idle, so the GPU uses none of these objects. Null handles are
        // ignored.
        unsafe {
            self.device.destroy_query_pool(self.query_pool, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.command_pool, None);
        }
    }
}

/// Records a copy of `target` into `buffer` after the draw, leaving the
/// target in `COLOR_ATTACHMENT_OPTIMAL`.
///
/// # Safety
///
/// `command_buffer` must be recording, after the commands that draw
/// `target`, and `buffer` must hold the whole image.
unsafe fn record_copy(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    target: Target,
    buffer: vk::Buffer,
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
        .buffer(buffer)
        .size(vk::WHOLE_SIZE);
    let region = vk::BufferImageCopy::default()
        .image_subresource(vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        })
        .image_extent(target.extent.into());
    // SAFETY: the caller guarantees the command buffer is recording and the buffer's size.
    unsafe {
        device.cmd_pipeline_barrier2(
            command_buffer,
            &vk::DependencyInfo::default().image_memory_barriers(&[to_transfer]),
        );
        device.cmd_copy_image_to_buffer(
            command_buffer,
            target.image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            buffer,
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

/// Converts 4-byte pixels of a swapchain `format` to sRGB-encoded RGBA.
/// UNORM swapchains hold linear values, as the eye renderer writes them.
fn srgb_rgba(format: vk::Format, pixels: &[u8]) -> Vec<u8> {
    let bgr = matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::B8G8R8A8_UNORM
    );
    let linear = matches!(
        format,
        vk::Format::R8G8B8A8_UNORM | vk::Format::B8G8R8A8_UNORM
    );
    let encode = |value: u8| {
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
        .flat_map(|&[first, second, third, alpha]| {
            let [red, green, blue] = if bgr {
                [third, second, first]
            } else {
                [first, second, third]
            };
            [encode(red), encode(green), encode(blue), alpha]
        })
        .collect()
}
