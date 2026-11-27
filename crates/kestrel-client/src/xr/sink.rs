//! The OpenXR frame loop: `xrWaitFrame`, drawing into the swapchains and
//! `xrEndFrame` with a projection layer, and with the lobby's quad layers
//! on top where it has a panel.

use std::f32::consts::FRAC_PI_2;
use std::fmt;
use std::thread;
use std::time::Duration;

use ash::vk::{self, Handle as _};
use kestrel_proto::ViewSize;
use kestrel_proto::feedback;
use kestrel_proto::frame::{FrameFlags, FrameMetadata};
use openxr as xr;

use super::input::to_posef;
#[cfg(feature = "lobby")]
use super::panel::Panel;
use super::renderer::{Picture, Renderer, Target, color_range};
use super::{Call as _, Error};
use crate::sink::{EyeView, FrameSink, FrameTiming, PictureError, SinkError};

pub(crate) const VIEW_CONFIGURATION: xr::ViewConfigurationType =
    xr::ViewConfigurationType::PRIMARY_STEREO;

/// How often a session that is not running checks for events.
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How far from 1 the length of a pose's orientation may be.
const QUATERNION_TOLERANCE: f32 = 0.01;

/// One eye's image as drawn into its swapchain: 8-bit sRGB-encoded RGB,
/// row by row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EyeImage {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// What the frame loop did, for logs and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameCounts {
    /// `xrWaitFrame` calls.
    pub waited: u64,
    /// `xrEndFrame` calls that submitted the projection layer.
    pub projected: u64,
    /// `xrEndFrame` calls without a projection layer, because the runtime
    /// asked not to render, an eye had no picture yet or the server sent an
    /// unusable pose or field of view. The lobby's quads may still be shown.
    pub empty: u64,
}

impl fmt::Display for FrameCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} frames waited, {} ended with a projection layer, {} ended without one",
            self.waited, self.projected, self.empty
        )
    }
}

/// Shows the stream in the headset. Create it with
/// [`Headset::new`](super::Headset::new).
pub struct XrSink {
    instance: xr::Instance,
    session: xr::Session<xr::Vulkan>,
    waiter: xr::FrameWaiter,
    stream: xr::FrameStream<xr::Vulkan>,
    space: xr::Space,
    blend_modes: Vec<xr::EnvironmentBlendMode>,
    /// Show the room behind the lobby where the runtime can.
    passthrough: bool,
    swapchains: [EyeSwapchain; 2],
    eye_images: EyeImages,
    renderer: Renderer,
    #[cfg(feature = "lobby")]
    panel: Option<Panel>,
    events: xr::EventDataBuffer,
    running: bool,
    session_state: xr::SessionState,
    should_render: bool,
    capture: Capture,
    counts: FrameCounts,
}

/// One eye's swapchain and a view of each of its images.
pub(crate) struct EyeSwapchain {
    pub swapchain: xr::Swapchain<xr::Vulkan>,
    pub targets: Vec<Target>,
    pub device: ash::Device,
    extent: vk::Extent2D,
}

/// What the eye swapchains are created with.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EyeImages {
    pub format: vk::Format,
    pub usage: xr::SwapchainUsageFlags,
    /// The largest width and height the runtime allows both views.
    pub max_size: (u32, u32),
}

impl EyeImages {
    /// The swapchain size for eye images of `size`: the same, within the
    /// runtime's largest.
    pub(crate) fn extent(&self, size: ViewSize) -> vk::Extent2D {
        vk::Extent2D {
            width: u32::from(size.width).min(self.max_size.0),
            height: u32::from(size.height).min(self.max_size.1),
        }
    }

    /// Swapchains of `extent` for both eyes.
    pub(crate) fn swapchains(
        &self,
        device: &ash::Device,
        session: &xr::Session<xr::Vulkan>,
        extent: vk::Extent2D,
    ) -> Result<[EyeSwapchain; 2], Error> {
        let create = || EyeSwapchain::new(device, session, self.format, self.usage, extent);
        Ok([create()?, create()?])
    }
}

#[derive(Debug, Default)]
enum Capture {
    /// The swapchains cannot be copied from.
    #[default]
    Unavailable,
    Idle,
    Requested,
    Done([EyeImage; 2]),
}

/// What [`XrSink`] is built from.
pub(crate) struct SinkParts {
    pub instance: xr::Instance,
    pub session: xr::Session<xr::Vulkan>,
    pub waiter: xr::FrameWaiter,
    pub stream: xr::FrameStream<xr::Vulkan>,
    pub space: xr::Space,
    pub blend_modes: Vec<xr::EnvironmentBlendMode>,
    pub swapchains: [EyeSwapchain; 2],
    pub eye_images: EyeImages,
    pub renderer: Renderer,
}

impl XrSink {
    pub(crate) fn new(parts: SinkParts) -> Self {
        Self {
            instance: parts.instance,
            session: parts.session,
            waiter: parts.waiter,
            stream: parts.stream,
            space: parts.space,
            blend_modes: parts.blend_modes,
            passthrough: false,
            swapchains: parts.swapchains,
            eye_images: parts.eye_images,
            renderer: parts.renderer,
            #[cfg(feature = "lobby")]
            panel: None,
            events: xr::EventDataBuffer::new(),
            running: false,
            session_state: xr::SessionState::UNKNOWN,
            should_render: false,
            capture: if parts
                .eye_images
                .usage
                .contains(xr::SwapchainUsageFlags::TRANSFER_SRC)
            {
                Capture::Idle
            } else {
                Capture::Unavailable
            },
            counts: FrameCounts::default(),
        }
    }

    #[must_use]
    pub fn counts(&self) -> FrameCounts {
        self.counts
    }

    /// Whether the runtime blends layers with the room behind the display
    /// (`XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND`).
    #[must_use]
    pub fn has_passthrough(&self) -> bool {
        self.blend_modes
            .contains(&xr::EnvironmentBlendMode::ALPHA_BLEND)
    }

    /// Shows the room behind frames without a projection layer, such as
    /// the lobby's, where the runtime can. Frames with a projection layer
    /// show it where the app on the PC alpha-blended the frame.
    pub fn set_passthrough(&mut self, on: bool) {
        self.passthrough = on;
    }

    /// Whether the session is visible without input focus: the runtime
    /// shows its own menu over it, which has the controllers.
    #[must_use]
    pub fn runtime_has_controllers(&self) -> bool {
        self.session_state == xr::SessionState::VISIBLE
    }

    /// Whether the runtime asked for the frame [`wait_frame`](FrameSink::wait_frame)
    /// began to be rendered.
    #[must_use]
    pub fn should_render(&self) -> bool {
        self.should_render
    }

    /// Tints the full-resolution band of each foveated frame shown from now
    /// on, with a dot at its center, or stops.
    pub fn show_foveation_band(&mut self, on: bool) {
        self.renderer.show_band(on);
    }

    /// Copies both swapchain images back after the next frame that is
    /// submitted with a projection layer. Does nothing unless the headset
    /// was created with [`HeadsetOptions::capture`](super::HeadsetOptions).
    pub fn capture_next_frame(&mut self) {
        if !matches!(self.capture, Capture::Unavailable) {
            self.capture = Capture::Requested;
        }
    }

    /// The images copied back since [`capture_next_frame`](Self::capture_next_frame).
    pub fn take_capture(&mut self) -> Option<[EyeImage; 2]> {
        match std::mem::replace(&mut self.capture, Capture::Idle) {
            Capture::Done(images) => Some(images),
            other => {
                self.capture = other;
                None
            }
        }
    }

    /// Handles pending runtime events and returns whether the session is
    /// running.
    fn poll_events(&mut self) -> Result<bool, Error> {
        while let Some(event) = self
            .instance
            .poll_event(&mut self.events)
            .call("xrPollEvent")?
        {
            match event {
                xr::Event::SessionStateChanged(change) => {
                    let state = change.state();
                    tracing::info!("OpenXR session state {state:?}");
                    self.session_state = state;
                    match state {
                        xr::SessionState::READY => {
                            self.session
                                .begin(VIEW_CONFIGURATION)
                                .call("xrBeginSession")?;
                            self.running = true;
                        }
                        xr::SessionState::STOPPING => {
                            self.session.end().call("xrEndSession")?;
                            self.running = false;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => {
                            return Err(Error::SessionEnded);
                        }
                        _ => {}
                    }
                }
                xr::Event::InstanceLossPending(_) => return Err(Error::SessionEnded),
                xr::Event::DisplayRefreshRateChangedFB(change) => tracing::info!(
                    "the display refresh rate changed from {} to {} Hz",
                    change.from_display_refresh_rate(),
                    change.to_display_refresh_rate()
                ),
                _ => {}
            }
        }
        Ok(self.running)
    }

    /// The blend mode for a frame with or without the stream's projection
    /// layer, which may be alpha-blended: the room shows behind the lobby
    /// and behind the stream's alpha-blended frames.
    fn blend_mode(&self, projected: bool, alpha_blended: bool) -> xr::EnvironmentBlendMode {
        let shows_room = if projected {
            alpha_blended
        } else {
            self.passthrough
        };
        if shows_room && self.has_passthrough() {
            return xr::EnvironmentBlendMode::ALPHA_BLEND;
        }
        if self.blend_modes.contains(&xr::EnvironmentBlendMode::OPAQUE) {
            return xr::EnvironmentBlendMode::OPAQUE;
        }
        self.blend_modes[0]
    }

    /// Draws each eye's picture into its swapchain, when there are both,
    /// then ends the frame with the projection layer and the lobby's quads.
    fn end(
        &mut self,
        display_time: xr::Time,
        eyes: Option<[EyeView<'_>; 2]>,
    ) -> Result<i64, Error> {
        let alpha_blended =
            self.has_passthrough() && eyes.is_some_and(|eyes| eyes.iter().all(is_alpha_blended));
        let targets = match eyes {
            Some(eyes) => Some(self.draw_eyes(eyes, alpha_blended)?),
            None => None,
        };
        let composited = super::now(&self.instance);
        let views = eyes.zip(targets).map(|(eyes, targets)| {
            [0, 1].map(|index| {
                let metadata = &eyes[index].frame.metadata;
                let target = &targets[index];
                xr::CompositionLayerProjectionView::new()
                    .pose(to_posef(&metadata.view_pose))
                    .fov(xr::Fovf {
                        angle_left: metadata.fov.angle_left,
                        angle_right: metadata.fov.angle_right,
                        angle_up: metadata.fov.angle_up,
                        angle_down: metadata.fov.angle_down,
                    })
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[index].swapchain)
                            .image_rect(xr::Rect2Di {
                                offset: xr::Offset2Di { x: 0, y: 0 },
                                extent: xr::Extent2Di {
                                    width: i32::try_from(target.extent.width).unwrap_or(i32::MAX),
                                    height: i32::try_from(target.extent.height).unwrap_or(i32::MAX),
                                },
                            }),
                    )
            })
        });
        let projection = views.as_ref().map(|views| {
            let flags = if alpha_blended {
                xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
            } else {
                xr::CompositionLayerFlags::EMPTY
            };
            xr::CompositionLayerProjection::new()
                .layer_flags(flags)
                .space(&self.space)
                .views(views)
        });
        let mut layers: Vec<&xr::CompositionLayerBase<'_, xr::Vulkan>> = Vec::new();
        if let Some(projection) = &projection {
            layers.push(projection);
        }
        #[cfg(feature = "lobby")]
        let quads: Vec<_> = self
            .panel
            .iter()
            .flat_map(|panel| panel.layers(&self.space))
            .collect();
        #[cfg(feature = "lobby")]
        layers.extend(quads.iter().map(|quad| &**quad));
        let blend_mode = self.blend_mode(projection.is_some(), alpha_blended);
        self.stream
            .end(display_time, blend_mode, &layers)
            .call("xrEndFrame")?;
        if projection.is_some() {
            self.counts.projected += 1;
        } else {
            self.counts.empty += 1;
        }
        Ok(composited)
    }

    /// Draws both eyes, with their alpha where the frame is `alpha_blended`.
    fn draw_eyes(
        &mut self,
        eyes: [EyeView<'_>; 2],
        alpha_blended: bool,
    ) -> Result<[Target; 2], Error> {
        let [left, right] = &mut self.swapchains;
        let targets = [left.acquire()?, right.acquire()?];
        let pictures = eyes.map(|view| {
            Some(Picture {
                frame: &view.frame.decoded,
                is_new: view.is_new,
                foveation: view.frame.metadata.foveation,
                alpha: view.alpha,
                alpha_blended,
            })
        });
        let read_back = matches!(self.capture, Capture::Requested);
        let drawn = self.renderer.draw(pictures, targets, read_back);
        // Released even when drawing failed, so the swapchains stay usable.
        let released = self.swapchains.each_mut().map(|eye| {
            eye.swapchain
                .release_image()
                .call("xrReleaseSwapchainImage")
        });
        for result in released {
            result?;
        }
        if let Some(images) = drawn? {
            self.capture = Capture::Done(images);
        }
        Ok(targets)
    }
}

#[cfg(feature = "lobby")]
impl XrSink {
    pub(crate) fn add_panel(&mut self, panel: Panel) {
        self.panel = Some(panel);
    }

    /// The lobby's panel, once [`Headset::add_panel`](super::Headset::add_panel)
    /// added it.
    pub fn panel_mut(&mut self) -> Option<&mut Panel> {
        self.panel.as_mut()
    }

    pub(crate) fn session(&self) -> &xr::Session<xr::Vulkan> {
        &self.session
    }
}

/// Whether the server alpha-blended the eye's frame and its picture carries
/// the alpha.
fn is_alpha_blended(eye: &EyeView<'_>) -> bool {
    eye.alpha.is_some() && eye.frame.metadata.flags.contains(FrameFlags::ALPHA_BLEND)
}

/// Whether the runtime accepts the pose and field of view the server sent
/// with each eye. It rejects the layer otherwise, which would end the client.
fn views_are_valid(eyes: &[EyeView<'_>; 2]) -> bool {
    eyes.iter().all(|eye| view_is_valid(&eye.frame.metadata))
}

fn view_is_valid(metadata: &FrameMetadata) -> bool {
    {
        let pose = &metadata.view_pose;
        let fov = &metadata.fov;
        let norm = pose
            .orientation
            .iter()
            .map(|component| component * component)
            .sum::<f32>()
            .sqrt();
        let angles = [
            fov.angle_left,
            fov.angle_right,
            fov.angle_up,
            fov.angle_down,
        ];
        pose.position.iter().all(|value| value.is_finite())
            && (norm - 1.0).abs() < QUATERNION_TOLERANCE
            && angles.iter().all(|angle| angle.abs() < FRAC_PI_2)
            && fov.angle_left < fov.angle_right
            && fov.angle_down < fov.angle_up
    }
}

impl XrSink {
    /// The rates `XR_FB_display_refresh_rate` offers now, in Hz; empty
    /// without it. SteamVR lists only the rate it displays at, which
    /// changes when it switches the display to the client's own rate.
    fn refresh_rates(&self) -> Vec<f32> {
        if self.instance.exts().fb_display_refresh_rate.is_none() {
            return Vec::new();
        }
        self.session
            .enumerate_display_refresh_rates()
            .inspect_err(|error| tracing::warn!("xrEnumerateDisplayRefreshRatesFB failed: {error}"))
            .unwrap_or_default()
    }

    /// The rate the runtime says the display refreshes at, in millihertz,
    /// through `XR_FB_display_refresh_rate`.
    #[must_use]
    pub fn display_refresh_millihertz(&self) -> Option<u32> {
        self.instance.exts().fb_display_refresh_rate?;
        let hz = self
            .session
            .get_display_refresh_rate()
            .inspect_err(|error| tracing::warn!("xrGetDisplayRefreshRateFB failed: {error}"))
            .ok()?;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "display refresh rates are small positive numbers"
        )]
        let millihertz = (hz * 1000.0).round() as u32;
        (millihertz > 0).then_some(millihertz)
    }
}

impl FrameSink for XrSink {
    fn set_eye_size(&mut self, size: ViewSize) {
        let extent = self.eye_images.extent(size);
        if self.swapchains[0].extent == extent {
            return;
        }
        let created = self
            .eye_images
            .swapchains(&self.swapchains[0].device, &self.session, extent);
        match created {
            Ok(swapchains) => {
                // Monado's client compositor may still have work queued that uses the
                // swapchains this replaces.
                self.renderer.wait_idle();
                self.swapchains = swapchains;
                tracing::info!("eye swapchains {}x{}", extent.width, extent.height);
            }
            Err(error) => tracing::warn!(
                "cannot create eye swapchains of {}x{}, so the stream is scaled to the \
                 ones in use: {error}",
                extent.width,
                extent.height
            ),
        }
    }

    fn set_refresh_rate(&mut self, millihertz: u32) {
        #[expect(
            clippy::cast_precision_loss,
            reason = "refresh rates in millihertz are far below f32's integer precision"
        )]
        let wanted = millihertz as f32 / 1000.0;
        let offered = self.refresh_rates();
        let Some(&rate) = offered.iter().find(|rate| (*rate - wanted).abs() < 0.5) else {
            if !offered.is_empty() {
                tracing::warn!(
                    "cannot switch the display to {wanted} Hz; the runtime offers {offered:?} Hz"
                );
            }
            return;
        };
        if self
            .display_refresh_millihertz()
            .is_some_and(|current| feedback::same_refresh_rate(current, millihertz))
        {
            return;
        }
        match self.session.request_display_refresh_rate(rate) {
            Ok(()) => tracing::info!("display refresh rate set to {rate} Hz"),
            Err(error) => {
                tracing::warn!("cannot set the display refresh rate to {rate} Hz: {error}");
            }
        }
    }

    fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
        while !self.poll_events()? {
            thread::sleep(IDLE_POLL_INTERVAL);
        }
        let state = self.waiter.wait().call("xrWaitFrame")?;
        self.stream.begin().call("xrBeginFrame")?;
        self.counts.waited += 1;
        self.should_render = state.should_render;
        Ok(FrameTiming {
            predicted_display_time: state.predicted_display_time.as_nanos(),
            predicted_display_period_ns: state.predicted_display_period.as_nanos(),
        })
    }

    fn present(
        &mut self,
        timing: &FrameTiming,
        eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        let display_time = xr::Time::from_nanos(timing.predicted_display_time);
        if let Ok(period_ns) = u64::try_from(timing.predicted_display_period_ns) {
            self.renderer
                .set_frame_period(Duration::from_nanos(period_ns));
        }
        let eyes = match eyes {
            [Some(left), Some(right)] if self.should_render && views_are_valid(&[left, right]) => {
                Some([left, right])
            }
            _ => None,
        };
        self.end(display_time, eyes).map_err(|error| match error {
            Error::Picture(_) => Box::new(PictureError(error.to_string())) as SinkError,
            other => Box::new(other),
        })
    }
}

impl fmt::Debug for XrSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XrSink")
            .field("running", &self.running)
            .field("counts", &self.counts)
            .finish_non_exhaustive()
    }
}

impl Drop for XrSink {
    fn drop(&mut self) {
        // Monado's client compositor submits a command buffer to the session's
        // queue on xrReleaseSwapchainImage and destroys it with the swapchain
        // without waiting for it.
        self.renderer.wait_idle();
    }
}

impl EyeSwapchain {
    /// Creates a swapchain of `extent` and a view of each of its images.
    pub(crate) fn new(
        device: &ash::Device,
        session: &xr::Session<xr::Vulkan>,
        format: vk::Format,
        usage: xr::SwapchainUsageFlags,
        extent: vk::Extent2D,
    ) -> Result<Self, Error> {
        let swapchain = session
            .create_swapchain(&xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: usage,
                format: u32::try_from(format.as_raw()).expect("swapchain formats are positive"),
                sample_count: 1,
                width: extent.width,
                height: extent.height,
                face_count: 1,
                array_size: 1,
                mip_count: 1,
            })
            .call("xrCreateSwapchain")?;
        let images = swapchain
            .enumerate_images()
            .call("xrEnumerateSwapchainImages")?;
        let mut eye = Self {
            swapchain,
            targets: Vec::with_capacity(images.len()),
            device: device.clone(),
            extent,
        };
        for image in images {
            let image = vk::Image::from_raw(image);
            let view_info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(color_range());
            // SAFETY: the runtime created the image on `device` with `format`. On failure,
            // dropping `eye` destroys the views made so far.
            let view =
                unsafe { device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;
            eye.targets.push(Target {
                image,
                view,
                extent,
            });
        }
        Ok(eye)
    }

    /// Acquires the next image and waits until it can be drawn into.
    pub(crate) fn acquire(&mut self) -> Result<Target, Error> {
        let index = self
            .swapchain
            .acquire_image()
            .call("xrAcquireSwapchainImage")?;
        self.swapchain
            .wait_image(xr::Duration::INFINITE)
            .call("xrWaitSwapchainImage")?;
        Ok(self.targets[index as usize])
    }
}

impl Drop for EyeSwapchain {
    fn drop(&mut self) {
        for target in &self.targets {
            // SAFETY: the renderer waits for every draw, so no GPU work uses the views.
            unsafe { self.device.destroy_image_view(target.view, None) };
        }
    }
}

#[cfg(test)]
mod tests {
    use kestrel_proto::Fov;
    use kestrel_proto::Pose;
    use kestrel_proto::frame::FrameFlags;

    use super::*;

    fn metadata() -> FrameMetadata {
        FrameMetadata {
            display_time: 0,
            view_pose: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.0, 1.6, 0.0],
            },
            fov: Fov {
                angle_left: -0.8,
                angle_right: 0.7,
                angle_up: 0.8,
                angle_down: -0.8,
            },
            flags: FrameFlags::empty(),
            reference: None,
            foveation: None,
        }
    }

    #[test]
    fn accepts_a_normal_view() {
        assert!(view_is_valid(&metadata()));
    }

    #[test]
    fn rejects_what_the_runtime_would_reject() {
        let mut nan = metadata();
        nan.view_pose.position[1] = f32::NAN;
        let mut unnormalized = metadata();
        unnormalized.view_pose.orientation = [0.0; 4];
        let mut inverted = metadata();
        inverted.fov.angle_left = 0.8;
        inverted.fov.angle_right = -0.7;
        let mut wide = metadata();
        wide.fov.angle_up = 2.0;
        for bad in [nan, unnormalized, inverted, wide] {
            assert!(!view_is_valid(&bad), "{bad:?}");
        }
    }
}
