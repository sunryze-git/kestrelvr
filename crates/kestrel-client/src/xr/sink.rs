//! The OpenXR frame loop: `xrWaitFrame`, drawing into the swapchains and
//! `xrEndFrame` with a projection layer.

use std::f32::consts::FRAC_PI_2;
use std::fmt;
use std::thread;
use std::time::Duration;

use kestrel_proto::frame::FrameMetadata;
use openxr as xr;

use super::input::to_posef;
use super::renderer::{Picture, Renderer, Target};
use super::{Call as _, Error};
use crate::sink::{EyeView, FrameSink, FrameTiming, SinkError};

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
    /// `xrEndFrame` calls without layers, because the runtime asked not to
    /// render, an eye had no picture yet or the server sent an unusable
    /// pose or field of view.
    pub empty: u64,
}

impl fmt::Display for FrameCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} frames waited, {} ended with a projection layer, {} ended without layers",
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
    blend_mode: xr::EnvironmentBlendMode,
    swapchains: [EyeSwapchain; 2],
    renderer: Renderer,
    events: xr::EventDataBuffer,
    running: bool,
    should_render: bool,
    /// Rates `XR_FB_display_refresh_rate` offers, in Hz; empty without it.
    refresh_rates: Vec<f32>,
    capture: Capture,
    counts: FrameCounts,
}

/// One eye's swapchain and a view of each of its images.
pub(crate) struct EyeSwapchain {
    pub swapchain: xr::Swapchain<xr::Vulkan>,
    pub targets: Vec<Target>,
    pub device: ash::Device,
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
    pub blend_mode: xr::EnvironmentBlendMode,
    pub swapchains: [EyeSwapchain; 2],
    pub renderer: Renderer,
    pub refresh_rates: Vec<f32>,
    pub capture: bool,
}

impl XrSink {
    pub(crate) fn new(parts: SinkParts) -> Self {
        Self {
            instance: parts.instance,
            session: parts.session,
            waiter: parts.waiter,
            stream: parts.stream,
            space: parts.space,
            blend_mode: parts.blend_mode,
            swapchains: parts.swapchains,
            renderer: parts.renderer,
            events: xr::EventDataBuffer::new(),
            running: false,
            should_render: false,
            refresh_rates: parts.refresh_rates,
            capture: if parts.capture {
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
                _ => {}
            }
        }
        Ok(self.running)
    }

    fn end_without_layers(&mut self, display_time: xr::Time) -> Result<i64, Error> {
        self.stream
            .end(display_time, self.blend_mode, &[])
            .call("xrEndFrame")?;
        self.counts.empty += 1;
        Ok(super::now(&self.instance))
    }

    fn end_with_layer(
        &mut self,
        display_time: xr::Time,
        eyes: [EyeView<'_>; 2],
    ) -> Result<i64, Error> {
        let [left, right] = &mut self.swapchains;
        let targets = [left.acquire()?, right.acquire()?];
        let pictures = eyes.map(|view| {
            Some(Picture {
                frame: &view.frame.decoded,
                is_new: view.is_new,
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
        let composited = super::now(&self.instance);

        let views = [0, 1].map(|index| {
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
        });
        let layer = xr::CompositionLayerProjection::new()
            .space(&self.space)
            .views(&views);
        self.stream
            .end(display_time, self.blend_mode, &[&layer])
            .call("xrEndFrame")?;
        self.counts.projected += 1;
        Ok(composited)
    }
}

/// What the headset lobby spike needs from the frame loop
/// (docs/spikes/headset-lobby.md).
#[cfg(feature = "lobby")]
impl XrSink {
    pub(crate) fn session(&self) -> &xr::Session<xr::Vulkan> {
        &self.session
    }

    /// Whether the runtime asked for the frame `wait_frame` began to be
    /// rendered.
    pub(crate) fn should_render(&self) -> bool {
        self.should_render
    }

    /// Ends the frame with one quad layer that shows the whole of
    /// `swapchain`'s released image at `pose`, `size_m` metres wide and high,
    /// blended with its premultiplied alpha.
    pub(crate) fn end_with_quad(
        &mut self,
        display_time: i64,
        swapchain: &xr::Swapchain<xr::Vulkan>,
        extent: ash::vk::Extent2D,
        pose: &kestrel_proto::Pose,
        size_m: [f32; 2],
    ) -> Result<(), Error> {
        let layer = xr::CompositionLayerQuad::new()
            .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
            .space(&self.space)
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
            .pose(to_posef(pose))
            .size(xr::Extent2Df {
                width: size_m[0],
                height: size_m[1],
            });
        self.stream
            .end(
                xr::Time::from_nanos(display_time),
                self.blend_mode,
                &[&layer],
            )
            .call("xrEndFrame")
    }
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

impl FrameSink for XrSink {
    fn set_refresh_rate(&mut self, millihertz: u32) {
        #[expect(
            clippy::cast_precision_loss,
            reason = "refresh rates in millihertz are far below f32's integer precision"
        )]
        let wanted = millihertz as f32 / 1000.0;
        let Some(&rate) = self
            .refresh_rates
            .iter()
            .find(|rate| (*rate - wanted).abs() < 0.5)
        else {
            if !self.refresh_rates.is_empty() {
                tracing::warn!(
                    "the server streams at {wanted} Hz, which the headset does not offer; it \
                     offers {:?} Hz",
                    self.refresh_rates
                );
            }
            return;
        };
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
        let composited = match eyes {
            [Some(left), Some(right)] if self.should_render && views_are_valid(&[left, right]) => {
                self.end_with_layer(display_time, [left, right])?
            }
            _ => self.end_without_layers(display_time)?,
        };
        Ok(composited)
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
