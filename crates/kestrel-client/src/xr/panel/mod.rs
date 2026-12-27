//! The lobby's panel: egui output drawn by [`painter::Painter`] into a
//! swapchain of its own and shown as an `XrCompositionLayerQuad`, and the
//! controller's aim ray shown as a thin quad in front of it
//! ([docs/lobby.md]).
//!
//! The panel draws only when the lobby hands it new output. In frames
//! between, [`XrSink`](super::XrSink) submits the quad with the image
//! released last, so the GPU and the swapchain sit idle while nothing
//! changes. A draw is submitted without waiting for the GPU. The next draw
//! first waits for the previous draw's fence, which by then has long
//! signalled.
//!
//! [docs/lobby.md]: ../../../../../docs/lobby.md

mod painter;

use std::time::{Duration, Instant};

use ash::vk;
use egui::{ClippedPrimitive, TextureId, TexturesDelta};
use kestrel_proto::Pose;
use openxr as xr;

use self::painter::Painter;
use super::gpu::Gpu;
use super::input::to_posef;
use super::memory::ReadBack;
use super::renderer::Target;
use super::sink::EyeSwapchain;
use super::{Call as _, Error};

/// How long a draw's GPU work may take before the panel gives up.
const GPU_TIMEOUT: Duration = Duration::from_secs(1);

/// The aim ray's colour: white at 38% opacity, as linear values premultiplied
/// by alpha.
const RAY_COLOR: [f32; 4] = [0.38, 0.38, 0.38, 0.38];

/// The aim ray's image in pixels. The quad stretches it.
pub(crate) const RAY_EXTENT: vk::Extent2D = vk::Extent2D {
    width: 4,
    height: 4,
};

/// How the panel is set up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelOptions {
    /// Swapchain width and height in pixels.
    pub size_px: [u32; 2],
    /// Create the swapchain so that [`Panel::capture_next_draw`] works.
    pub capture: bool,
}

/// Where a quad is shown, in the session's reference space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadPose {
    /// Centre and orientation. The image faces +Z, with +X to its right and
    /// +Y up.
    pub pose: Pose,
    /// Width and height in metres.
    pub size_m: [f32; 2],
}

/// What one draw cost.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DrawStats {
    /// Waiting for the previous draw's fence.
    pub wait: Duration,
    /// Copying meshes and texture changes into buffers the GPU reads.
    pub prepare: Duration,
    /// Acquiring the swapchain image, recording, `vkQueueSubmit2` and
    /// releasing the image.
    pub submit: Duration,
    /// GPU time of the previous draw, from timestamp queries. `None` where
    /// the queue has no timestamps.
    pub previous_gpu: Option<Duration>,
    pub vertices: usize,
    pub draws: usize,
}

/// The panel's image as read back: 8-bit sRGB-encoded RGBA. The colour is
/// linear colour premultiplied by alpha, then encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl PanelImage {
    /// The image with straight alpha, as PNG files hold it.
    #[must_use]
    pub fn straight_alpha(&self) -> Vec<u8> {
        self.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[red, green, blue, alpha]| {
                let unpremultiply = |value: u8| {
                    if alpha == 0 {
                        return 0;
                    }
                    let linear =
                        srgb_to_linear(f32::from(value) / 255.0) * 255.0 / f32::from(alpha);
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "the value is rounded and clamped to 0..=255 first"
                    )]
                    let byte = (linear_to_srgb(linear.min(1.0)) * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    byte
                };
                [
                    unpremultiply(red),
                    unpremultiply(green),
                    unpremultiply(blue),
                    alpha,
                ]
            })
            .collect()
    }
}

fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> f32 {
    if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

/// The lobby panel and the aim ray. Create it with
/// [`Headset::add_panel`](super::Headset::add_panel); [`XrSink`](super::XrSink)
/// shows it.
pub struct Panel {
    painter: Painter,
    quad: EyeSwapchain,
    ray: EyeSwapchain,
    format: vk::Format,
    extent: vk::Extent2D,
    device: ash::Device,
    queue: vk::Queue,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    /// Whether a submission may still be running.
    submitted: bool,
    /// Two timestamps per draw; null where the queue has none.
    query_pool: vk::QueryPool,
    timestamp_period_ns: f64,
    max_texture_side: usize,
    /// Textures egui freed in the last draw, destroyed once it finished.
    freed: Vec<TextureId>,
    /// Whether the quad's swapchain holds a released image.
    drawn: bool,
    capture: Capture,
    /// Where the panel is shown, or `None` while hidden.
    shown: Option<QuadPose>,
    /// Where the aim ray is shown, or `None` while hidden.
    ray_pose: Option<QuadPose>,
}

#[derive(Debug, Default)]
enum Capture {
    /// The swapchain cannot be copied from.
    #[default]
    Unavailable,
    Idle,
    Requested,
    Done(PanelImage),
}

impl Panel {
    pub(crate) fn new(
        gpu: &Gpu,
        quad: EyeSwapchain,
        ray: EyeSwapchain,
        format: vk::Format,
        options: PanelOptions,
    ) -> Result<Self, Error> {
        let [width, height] = options.size_px;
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
        let mut panel = Self {
            painter: Painter::new(gpu, format)?,
            quad,
            ray,
            format,
            extent: vk::Extent2D { width, height },
            device: gpu.device.clone(),
            queue: gpu.queue,
            memory_properties,
            command_pool: vk::CommandPool::null(),
            command_buffer: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            submitted: false,
            query_pool: vk::QueryPool::null(),
            timestamp_period_ns: f64::from(properties.limits.timestamp_period),
            max_texture_side: properties.limits.max_image_dimension2_d as usize,
            freed: Vec::new(),
            drawn: false,
            capture: if options.capture {
                Capture::Idle
            } else {
                Capture::Unavailable
            },
            shown: None,
            ray_pose: None,
        };
        // On failure, dropping `panel` destroys what was created.
        panel.create(gpu.queue_family, has_timestamps)?;
        panel.fill_ray()?;
        Ok(panel)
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

    /// The swapchain size in pixels.
    #[must_use]
    pub fn size_px(&self) -> [u32; 2] {
        [self.extent.width, self.extent.height]
    }

    /// The most texture side the GPU takes, for egui's font atlas.
    #[must_use]
    pub fn max_texture_side(&self) -> usize {
        self.max_texture_side
    }

    /// Shows the panel at `pose` from the next frame on, once it has been
    /// drawn, or hides it.
    pub fn show(&mut self, pose: Option<QuadPose>) {
        self.shown = pose;
    }

    /// Shows the aim ray at `pose` from the next frame on, or hides it.
    pub fn show_ray(&mut self, pose: Option<QuadPose>) {
        self.ray_pose = pose;
    }

    /// Copies the panel's image back after the next draw. Does nothing
    /// unless the panel was created with [`PanelOptions::capture`].
    pub fn capture_next_draw(&mut self) {
        if !matches!(self.capture, Capture::Unavailable) {
            self.capture = Capture::Requested;
        }
    }

    /// The image copied back since [`capture_next_draw`](Self::capture_next_draw).
    pub fn take_capture(&mut self) -> Option<PanelImage> {
        match std::mem::take(&mut self.capture) {
            Capture::Done(image) => {
                self.capture = Capture::Idle;
                Some(image)
            }
            other => {
                self.capture = other;
                None
            }
        }
    }

    /// Draws egui's tessellated output into the next swapchain image and
    /// releases it, without waiting for the GPU unless a capture was
    /// requested. Clears `textures` once applied.
    ///
    /// # Errors
    ///
    /// Fails if a Vulkan or OpenXR call fails or the previous draw did not
    /// finish within a second.
    pub fn draw(
        &mut self,
        textures: &mut TexturesDelta,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
    ) -> Result<DrawStats, Error> {
        let drawn = self.draw_frame(textures, primitives, pixels_per_point);
        self.freed.extend(textures.free.iter().copied());
        textures.clear();
        drawn
    }

    fn draw_frame(
        &mut self,
        textures: &TexturesDelta,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
    ) -> Result<DrawStats, Error> {
        let mut stats = DrawStats::default();
        let started = Instant::now();
        stats.previous_gpu = self.wait()?;
        stats.wait = started.elapsed();

        let started = Instant::now();
        let prepared = self
            .painter
            .prepare(textures, primitives, pixels_per_point, self.extent)?;
        stats.prepare = started.elapsed();
        stats.vertices = prepared.vertices;
        stats.draws = prepared.draws;

        let started = Instant::now();
        let target = self.quad.acquire()?;
        let read_back = match self.capture {
            Capture::Requested => Some(ReadBack::new(
                &self.device,
                &self.memory_properties,
                self.extent,
            )?),
            _ => None,
        };
        let submitted = self
            .record(|device, command_buffer, painter| {
                // SAFETY: `record` passes a recording command buffer on the painter's queue, and
                // the target is a swapchain image of the painter's format.
                unsafe { painter.record(command_buffer, target) };
                if let Some(read_back) = &read_back {
                    // SAFETY: the command buffer is recording, after the draw into `target`.
                    unsafe { read_back.record_copy(device, command_buffer, target) };
                }
            })
            .and_then(|()| self.submit());
        // Released even when drawing failed, so the swapchain stays usable.
        let released = self
            .quad
            .swapchain
            .release_image()
            .call("xrReleaseSwapchainImage");
        stats.submit = started.elapsed();
        let drawn = submitted.and(released);
        if let Some(read_back) = read_back {
            let image = drawn.and_then(|()| self.wait()).map(|_| PanelImage {
                width: self.extent.width,
                height: self.extent.height,
                // SAFETY: the wait above saw the copy finish.
                rgba: unsafe { read_back.srgb_rgba(self.format) },
            });
            read_back.destroy(&self.device);
            self.capture = Capture::Done(image?);
        } else {
            drawn?;
        }
        self.drawn = true;
        Ok(stats)
    }

    /// The quad layers to submit, panel first.
    pub(crate) fn layers<'a>(
        &'a self,
        space: &'a xr::Space,
    ) -> impl Iterator<Item = xr::CompositionLayerQuad<'a, xr::Vulkan>> + 'a {
        let panel = self
            .shown
            .filter(|_| self.drawn)
            .map(|pose| quad_layer(space, &self.quad.swapchain, self.extent, &pose));
        let ray = self
            .ray_pose
            .map(|pose| quad_layer(space, &self.ray.swapchain, RAY_EXTENT, &pose));
        panel.into_iter().chain(ray)
    }

    /// Records commands with `record` between the two timestamps.
    fn record(
        &self,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer, &Painter),
    ) -> Result<(), Error> {
        let device = &self.device;
        let command_buffer = self.command_buffer;
        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: `wait` saw the previous submission finish, so the buffer is not in use.
        unsafe { device.begin_command_buffer(command_buffer, &begin_info) }
            .call("vkBeginCommandBuffer")?;
        let has_queries = self.query_pool != vk::QueryPool::null();
        if has_queries {
            // SAFETY: the command buffer is recording and the pool holds two queries.
            unsafe {
                device.cmd_reset_query_pool(command_buffer, self.query_pool, 0, 2);
                device.cmd_write_timestamp2(
                    command_buffer,
                    vk::PipelineStageFlags2::NONE,
                    self.query_pool,
                    0,
                );
            }
        }
        record(device, command_buffer, &self.painter);
        if has_queries {
            // SAFETY: as above.
            unsafe {
                device.cmd_write_timestamp2(
                    command_buffer,
                    vk::PipelineStageFlags2::ALL_COMMANDS,
                    self.query_pool,
                    1,
                );
            }
        }
        // SAFETY: the command buffer is recording.
        unsafe { device.end_command_buffer(command_buffer) }.call("vkEndCommandBuffer")
    }

    fn submit(&mut self) -> Result<(), Error> {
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
                .call("vkQueueSubmit2")?;
        }
        self.submitted = true;
        Ok(())
    }

    /// Waits for the last submission, then frees what it used. Returns its
    /// GPU time.
    fn wait(&mut self) -> Result<Option<Duration>, Error> {
        if !self.submitted {
            return Ok(None);
        }
        let timeout = u64::try_from(GPU_TIMEOUT.as_nanos()).unwrap_or(u64::MAX);
        // SAFETY: the fence belongs to the device, and `submit` submitted it.
        match unsafe { self.device.wait_for_fences(&[self.fence], true, timeout) } {
            Err(vk::Result::TIMEOUT) => {
                return Err(Error::Unsupported(format!(
                    "drawing the lobby took longer than {GPU_TIMEOUT:?}; the GPU may be hung"
                )));
            }
            other => other.call("vkWaitForFences")?,
        }
        self.submitted = false;
        self.painter.finish(&self.freed);
        self.freed.clear();
        self.gpu_time()
    }

    /// The time between the two timestamps of the finished submission.
    fn gpu_time(&self) -> Result<Option<Duration>, Error> {
        if self.query_pool == vk::QueryPool::null() {
            return Ok(None);
        }
        let mut ticks = [0u64; 2];
        // SAFETY: the submission that wrote both queries finished.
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
            reason = "a draw's GPU time is a small positive number of nanoseconds"
        )]
        let nanos = (ticks[1].wrapping_sub(ticks[0]) as f64 * self.timestamp_period_ns) as u64;
        Ok(Some(Duration::from_nanos(nanos)))
    }

    /// Clears the ray's swapchain image to the ray colour once, which every
    /// frame then shows.
    fn fill_ray(&mut self) -> Result<(), Error> {
        let target = self.ray.acquire()?;
        let recorded = self
            .record(|device, command_buffer, _| {
                // SAFETY: `record` passes a recording command buffer, and the target is a colour
                // attachment of the ray's swapchain.
                unsafe { record_clear(device, command_buffer, target, RAY_COLOR) };
            })
            .and_then(|()| self.submit())
            .and_then(|()| self.wait().map(|_| ()));
        let released = self
            .ray
            .swapchain
            .release_image()
            .call("xrReleaseSwapchainImage");
        recorded.and(released)
    }
}

impl std::fmt::Debug for Panel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Panel")
            .field("extent", &self.extent)
            .field("shown", &self.shown)
            .finish_non_exhaustive()
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        // Monado's client compositor submits work on xrReleaseSwapchainImage
        // and destroys it with the swapchain without waiting for it.
        // SAFETY: the queue is only used from the thread that drives the session.
        if let Err(error) = unsafe { self.device.queue_wait_idle(self.queue) } {
            tracing::warn!("vkQueueWaitIdle failed: {error}");
        }
        self.painter.finish(&self.freed);
        // SAFETY: the queue is idle, so the GPU uses none of these objects. Null handles are
        // ignored.
        unsafe {
            self.device.destroy_query_pool(self.query_pool, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.command_pool, None);
        }
    }
}

fn quad_layer<'a>(
    space: &'a xr::Space,
    swapchain: &'a xr::Swapchain<xr::Vulkan>,
    extent: vk::Extent2D,
    pose: &QuadPose,
) -> xr::CompositionLayerQuad<'a, xr::Vulkan> {
    // The images hold colour premultiplied by alpha, so the unpremultiplied
    // flag stays off.
    xr::CompositionLayerQuad::new()
        .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
        .space(space)
        .eye_visibility(xr::EyeVisibility::BOTH)
        .sub_image(
            xr::SwapchainSubImage::new()
                .swapchain(swapchain)
                .image_rect(xr::Rect2Di {
                    offset: xr::Offset2Di { x: 0, y: 0 },
                    extent: xr::Extent2Di {
                        width: i32::try_from(extent.width).unwrap_or(i32::MAX),
                        height: i32::try_from(extent.height).unwrap_or(i32::MAX),
                    },
                }),
        )
        .pose(to_posef(&pose.pose))
        .size(xr::Extent2Df {
            width: pose.size_m[0],
            height: pose.size_m[1],
        })
}

/// Clears `target` to `color`, leaving it in `COLOR_ATTACHMENT_OPTIMAL`.
///
/// # Safety
///
/// `command_buffer` must be recording, and `target` must be a colour
/// attachment.
unsafe fn record_clear(
    device: &ash::Device,
    command_buffer: vk::CommandBuffer,
    target: Target,
    color: [f32; 4],
) {
    let to_attachment = vk::ImageMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
        .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
        .old_layout(vk::ImageLayout::UNDEFINED)
        .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .image(target.image)
        .subresource_range(super::renderer::color_range());
    let attachments = [vk::RenderingAttachmentInfo::default()
        .image_view(target.view)
        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue {
            color: vk::ClearColorValue { float32: color },
        })];
    let rendering = vk::RenderingInfo::default()
        .render_area(vk::Rect2D {
            offset: vk::Offset2D::default(),
            extent: target.extent,
        })
        .layer_count(1)
        .color_attachments(&attachments);
    // SAFETY: the caller guarantees the command buffer and target.
    unsafe {
        device.cmd_pipeline_barrier2(
            command_buffer,
            &vk::DependencyInfo::default().image_memory_barriers(&[to_attachment]),
        );
        device.cmd_begin_rendering(command_buffer, &rendering);
        device.cmd_end_rendering(command_buffer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_backs_become_straight_alpha() {
        // Opaque pixels keep their colour. A pixel at alpha 128 holding
        // linear 0.25, encoded as 137, is linear 0.498 straight, encoded as
        // 187.
        let image = PanelImage {
            width: 3,
            height: 1,
            rgba: vec![36, 39, 43, 255, 137, 137, 137, 128, 0, 0, 0, 0],
        };
        assert_eq!(
            image.straight_alpha(),
            [36, 39, 43, 255, 187, 187, 187, 128, 0, 0, 0, 0]
        );
    }

    /// A session on Android needs the app's activity, which a test does not
    /// have, so this test runs on the desktop only.
    #[cfg(not(target_os = "android"))]
    mod headset {
        use std::path::PathBuf;
        use std::time::Instant;

        use super::*;
        use crate::lobby::raster::{Canvas, Textures, save_png};
        use crate::lobby::{Fonts, LobbyUi, scenes};
        use crate::xr::{Headset, HeadsetOptions};
        use kestrel_client_core::FrameSink as _;

        /// One frame's lobby work.
        #[derive(Default)]
        struct FrameCost {
            /// egui's input, layout, shapes and tessellation, when it drew.
            ui: Option<Duration>,
            draw: Option<DrawStats>,
        }

        /// Times in milliseconds: median, 95th percentile and maximum.
        fn summary(mut values: Vec<Duration>) -> String {
            if values.is_empty() {
                return "-".to_owned();
            }
            values.sort_unstable();
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "indexes into a short list"
            )]
            let at = |quantile: f64| {
                let index = ((values.len() - 1) as f64 * quantile).round() as usize;
                format!("{:.3}", values[index].as_secs_f64() * 1000.0)
            };
            format!("{} / {} / {}", at(0.5), at(0.95), at(1.0))
        }

        fn report(name: &str, costs: &[FrameCost]) {
            let drawn: Vec<&FrameCost> = costs.iter().filter(|cost| cost.ui.is_some()).collect();
            let cpu = drawn
                .iter()
                .map(|cost| {
                    let draw = cost.draw.unwrap_or_default();
                    cost.ui.unwrap_or_default() + draw.prepare + draw.submit
                })
                .collect();
            let gpu = drawn
                .iter()
                .filter_map(|cost| cost.draw.and_then(|draw| draw.previous_gpu))
                .collect();
            let wait = drawn
                .iter()
                .filter_map(|cost| cost.draw.map(|draw| draw.wait))
                .collect();
            println!(
                "{name}: {} of {} frames drawn; CPU {} ms, GPU {} ms, fence wait {} ms \
                 (median / p95 / max)",
                drawn.len(),
                costs.len(),
                summary(cpu),
                summary(gpu),
                summary(wait),
            );
        }

        /// Runs each lobby screen through the panel on the headset: the scene's
        /// frames, then a read back of the panel saved as a PNG in
        /// `KESTREL_LOBBY_SHOTS`, compared with the CPU render of the same
        /// output. Then times frames on a still screen, the searching list and
        /// a pointer sweeping the panel. Needs an OpenXR runtime; on the desktop
        /// run it with `monado-service` (docs/lobby.md).
        #[test]
        #[ignore = "needs an OpenXR runtime"]
        fn lobby_screens_on_the_headset() {
            let fonts = Fonts::load().expect("the lobby's fonts");
            let shots = std::env::var_os("KESTREL_LOBBY_SHOTS").map(PathBuf::from);
            if let Some(dir) = &shots {
                std::fs::create_dir_all(dir).expect("the shots directory can be created");
            }
            let mut headset = Headset::new(&HeadsetOptions::default()).expect("an OpenXR session");
            headset
                .add_panel(PanelOptions {
                    size_px: LobbyUi::size_px(),
                    capture: true,
                })
                .expect("the panel");
            let [width, height] = LobbyUi::size_px().map(|side| side as usize);
            let config = tempfile::tempdir().expect("a temporary directory");
            let started = Instant::now();
            for mut scene in scenes::all(config.path(), started) {
                let mut frames = scenes::frames(&mut scene, &fonts, started);
                let mut cpu = Textures::default();
                let count = frames.len();
                let panel = headset.sink.panel_mut().expect("the panel");
                let mut last = None;
                for (index, frame) in frames.iter_mut().enumerate() {
                    if index + 1 == count {
                        panel.capture_next_draw();
                        let mut canvas = Canvas::new(width, height);
                        // The CPU render needs the textures before this frame's
                        // changes are cleared by the panel.
                        let mut copy = frame.textures.clone();
                        copy.free.clear();
                        cpu.apply(&mut copy);
                        canvas.draw(&cpu, &frame.primitives, frame.pixels_per_point);
                        last = Some(canvas);
                    } else {
                        cpu.apply(&mut frame.textures.clone());
                    }
                    panel
                        .draw(
                            &mut frame.textures,
                            &frame.primitives,
                            frame.pixels_per_point,
                        )
                        .expect("the panel draws");
                }
                panel.show(Some(QuadPose {
                    pose: scenes::placement().pose,
                    size_m: scenes::placement().size_m,
                }));
                let image = panel.take_capture().expect("the last draw was read back");
                let timing = headset.sink.wait_frame().expect("a frame");
                headset
                    .sink
                    .present(&timing, [None, None])
                    .expect("the frame ends with the panel");
                let straight = image.straight_alpha();
                let canvas = last.expect("the scene drew");
                let mut differ = 0usize;
                let mut most = 0u8;
                for (index, pixel) in straight.as_chunks::<4>().0.iter().enumerate() {
                    let expected = canvas.srgba(index % width, index / width);
                    let difference = pixel
                        .iter()
                        .zip(expected)
                        .map(|(a, b)| a.abs_diff(b))
                        .max()
                        .unwrap_or(0);
                    if difference > 2 {
                        differ += 1;
                    }
                    most = most.max(difference);
                }
                println!(
                    "{}: {differ} of {} pixels differ from the CPU render by more than 2, \
                     at most by {most}",
                    scene.name,
                    width * height
                );
                // The GPU's rasterisation and filtering differ from the CPU
                // render's at some edges, so up to 1% of the pixels may differ.
                assert!(
                    differ < width * height / 100,
                    "{}: {differ} pixels differ",
                    scene.name
                );
                if let Some(dir) = &shots {
                    save_png(
                        &dir.join(format!("{}.png", scene.name)),
                        image.width,
                        image.height,
                        &straight,
                    );
                }
            }
            timed_frames(&mut headset, &fonts, config.path());
        }

        /// Times the lobby's frames as lobby mode runs them.
        fn timed_frames(headset: &mut Headset, fonts: &Fonts, config: &std::path::Path) {
            let started = Instant::now();
            let mut scenes = scenes::all(config, started);
            for (name, index, sweep) in [
                ("settings, pointer still", 6, false),
                ("PCs, searching", 0, false),
                ("PCs, pointer sweeping", 0, true),
            ] {
                let scene = &mut scenes[index];
                let mut ui = LobbyUi::new(fonts, 8192, Instant::now());
                let mut costs = Vec::new();
                let placement = scenes::placement();
                for frame in 0..300u16 {
                    let timing = headset.sink.wait_frame().expect("a frame");
                    let pointer = if sweep {
                        let phase = f32::from(frame) / 40.0;
                        Some(egui::pos2(
                            640.0 + 500.0 * phase.sin(),
                            400.0 + 300.0 * (2.0 * phase).sin(),
                        ))
                    } else {
                        scene.pointer
                    };
                    let input = scenes::input(pointer, false);
                    let mut output = ui.frame(&mut scene.lobby, &input, Instant::now());
                    let mut cost = FrameCost::default();
                    let panel = headset.sink.panel_mut().expect("the panel");
                    if let Some(drawn) = &mut output.drawn {
                        cost.ui = Some(output.run + output.tessellate);
                        cost.draw = Some(
                            panel
                                .draw(
                                    &mut drawn.textures,
                                    &drawn.primitives,
                                    drawn.pixels_per_point,
                                )
                                .expect("the panel draws"),
                        );
                    }
                    panel.show(Some(QuadPose {
                        pose: placement.pose,
                        size_m: placement.size_m,
                    }));
                    panel.show_ray(output.ray.map(|(pose, size_m)| QuadPose { pose, size_m }));
                    headset
                        .sink
                        .present(&timing, [None, None])
                        .expect("the frame ends with the panel");
                    costs.push(cost);
                }
                report(name, &costs);
            }
        }
    }
}
