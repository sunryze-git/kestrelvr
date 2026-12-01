//! The VR View ([docs/view.md](../../../docs/view.md)): one eye of each
//! frame, before the foveation warp, scaled on the GPU into the
//! `kestrelvr.view` PipeWire node while a consumer streams from it.

use std::mem;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use ash::vk;
use kestrel_encode::{Device, InputImage, ViewBuffer, ViewCrop, ViewScaler, ViewSource};
use kestrel_proto::Fov;
use kestrel_session_link::ViewEye;
use kestrel_view::{NODE_DESCRIPTION, NODE_NAME, Publisher, PublisherConfig, Request, Size};
use tracing::{info, warn};

use crate::encode::input_image;
use crate::{ffi, foveation};

/// How long [`PendingView::finish`] waits for the scale, on the
/// compositor thread after the encoders have returned.
const SCALE_TIMEOUT: Duration = Duration::from_millis(100);

/// How long dropping the view waits for a scale that outlived
/// [`SCALE_TIMEOUT`].
const DROP_TIMEOUT: Duration = Duration::from_secs(1);

/// Frames in the node's slots: one the GPU writes while the node's thread
/// sends the other.
const SLOTS: usize = 2;

/// The VR View: one eye of each frame, scaled into the
/// `kestrelvr.view` node while a consumer streams.
#[derive(Debug)]
pub struct VrView {
    scaler: ViewScaler,
    publisher: Publisher<ViewSlot>,
    device: Arc<Device>,
    /// The target of a scale that outlived its wait. No frame is captured
    /// until the GPU is done with it.
    stalled: Option<Arc<ViewBuffer>>,
    /// Whether a skipped frame was logged.
    warned: bool,
}

impl VrView {
    /// Creates the GPU pass and the `kestrelvr.view` node, which offers
    /// sizes up to `eye_extent`.
    ///
    /// # Errors
    ///
    /// Fails if the pass cannot be created or PipeWire is not running.
    pub fn start(device: &Arc<Device>, eye_extent: vk::Extent2D) -> Result<Self> {
        let scaler = ViewScaler::new(device).context("cannot create the VR View's GPU pass")?;
        let config = PublisherConfig {
            max_size: Size {
                width: eye_extent.width,
                height: eye_extent.height,
            },
        };
        let slots = (0..SLOTS).map(|_| ViewSlot::default()).collect();
        let publisher = Publisher::start(config, slots)
            .with_context(|| format!("cannot create the PipeWire node {NODE_NAME}"))?;
        info!("created the PipeWire video source \"{NODE_DESCRIPTION}\" ({NODE_NAME})");
        Ok(Self {
            scaler,
            publisher,
            device: Arc::clone(device),
            stalled: None,
            warned: false,
        })
    }

    /// Submits the scale of `frame`'s eye, as `eye` gives it, when the node
    /// wants a frame. `eye` runs only then.
    /// The returned pending view must be finished after the encoders have
    /// returned and before `submit_frame` returns, since the GPU reads the
    /// eye image until then.
    ///
    /// # Errors
    ///
    /// Fails if the scale cannot be submitted or a stalled one failed. The
    /// view is then broken and should be dropped.
    pub fn capture(
        &mut self,
        frame: &ffi::Frame,
        eye: impl FnOnce() -> ViewEye,
    ) -> Result<Option<PendingView<'_>>> {
        let Self {
            scaler,
            publisher,
            device,
            stalled,
            warned,
        } = self;
        if let Some(target) = stalled {
            match scaler.wait(target, Duration::ZERO) {
                Ok(()) => *stalled = None,
                Err(kestrel_encode::Error::Timeout(_)) => return Ok(None),
                Err(error) => {
                    return Err(error).context("the VR View's stalled GPU pass failed");
                }
            }
        }
        let Some(mut request) = publisher.request() else {
            return Ok(None);
        };
        let size = request.size();
        let target = request
            .slot_mut()
            .target(device, size)
            .context("cannot allocate the VR View's frame")?;
        let eye_image = &frame.eyes[eye().index()];
        let source = view_source(eye_image);
        let output = vk::Extent2D {
            width: size.width,
            height: size.height,
        };
        let crop = ViewCrop::around(source.extent, output, forward_center(&eye_image.fov));
        // SAFETY: Monado hands over images with SAMPLED usage on the session's
        // device, owned by the main queue's family, which is the compute queue.
        // The app's writes completed before `layer_commit`, and the squasher's
        // were submitted to that queue before this. `submit_frame`'s caller
        // keeps the image unmodified until it returns, and the pending view
        // waits for the pass before then. `target` is kept alive in the slot,
        // and in `stalled` if the wait times out.
        unsafe { scaler.submit(&source, crop, output, &target) }
            .context("cannot submit the VR View's GPU pass")?;
        Ok(Some(PendingView {
            request: Some(request),
            target,
            scaler,
            stalled,
            warned,
        }))
    }
}

impl Drop for VrView {
    fn drop(&mut self) {
        let Some(target) = self.stalled.take() else {
            return;
        };
        if let Err(error) = self.scaler.wait(&target, DROP_TIMEOUT) {
            warn!("the VR View's GPU pass is still running ({error}); leaking its frame");
            mem::forget(target);
        }
    }
}

/// A scale submitted by [`VrView::capture`].
#[derive(Debug)]
pub struct PendingView<'a> {
    /// Taken when the frame is published or skipped.
    request: Option<Request<'a, ViewSlot>>,
    target: Arc<ViewBuffer>,
    scaler: &'a mut ViewScaler,
    stalled: &'a mut Option<Arc<ViewBuffer>>,
    warned: &'a mut bool,
}

impl PendingView<'_> {
    /// Waits for the scale and publishes the frame. If the GPU does not
    /// finish in time, skips the frame and logs a warning the first time.
    pub fn finish(mut self) {
        let request = self.request.take();
        if self.wait()
            && let Some(request) = request
        {
            request.publish();
        }
    }

    /// Whether the pass completed. Otherwise keeps the target for the next
    /// capture to wait on.
    fn wait(&mut self) -> bool {
        match self.scaler.wait(&self.target, SCALE_TIMEOUT) {
            Ok(()) => true,
            Err(error) => {
                if !mem::replace(self.warned, true) {
                    warn!("the VR View skipped a frame: {error}");
                }
                *self.stalled = Some(Arc::clone(&self.target));
                false
            }
        }
    }
}

impl Drop for PendingView<'_> {
    fn drop(&mut self) {
        if self.request.is_some() {
            self.wait();
        }
    }
}

/// One of the node's frames: GPU memory the pass writes into, allocated
/// for the first request and grown when a consumer asks for a larger
/// size.
#[derive(Debug, Default)]
struct ViewSlot {
    buffer: Option<Arc<ViewBuffer>>,
}

impl ViewSlot {
    /// The slot's buffer, replaced by one of `size` if it is smaller.
    fn target(&mut self, device: &Arc<Device>, size: Size) -> Result<Arc<ViewBuffer>> {
        if let Some(buffer) = &self.buffer
            && buffer.len() >= size.bytes()
        {
            return Ok(Arc::clone(buffer));
        }
        let len = u64::try_from(size.bytes())?;
        let buffer = Arc::new(ViewBuffer::new(device, len)?);
        self.buffer = Some(Arc::clone(&buffer));
        Ok(buffer)
    }
}

impl AsRef<[u8]> for ViewSlot {
    fn as_ref(&self) -> &[u8] {
        self.buffer.as_deref().map_or(&[], AsRef::as_ref)
    }
}

fn view_source(eye: &ffi::EyeImage) -> ViewSource {
    let InputImage {
        image,
        format,
        extent,
        array_layer,
        layout,
        ..
    } = input_image(eye);
    ViewSource {
        image,
        format,
        extent,
        array_layer,
        layout,
    }
}

/// Where the eye looks straight ahead in its image, so that the crop keeps
/// what the wearer looks at.
fn forward_center(fov: &ffi::Fov) -> [f32; 2] {
    let fov = Fov {
        angle_left: fov.angle_left,
        angle_right: fov.angle_right,
        angle_up: fov.angle_up,
        angle_down: fov.angle_down,
    };
    foveation::image_position(&fov, [0.0, 0.0, -1.0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_slot_holds_no_bytes() {
        assert_eq!(ViewSlot::default().as_ref(), [0_u8; 0]);
    }
}
