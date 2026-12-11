use kestrel_decode::DecodedFrame;
use kestrel_proto::control::AlphaFormat;
use kestrel_proto::feedback::FrameTimes;
use kestrel_proto::frame::FrameMetadata;
use kestrel_proto::{Fov, ViewSize};
use kestrel_transport::Eye;

/// A failure the sink reports, such as a lost window or OpenXR session.
pub type SinkError = Box<dyn std::error::Error + Send + Sync>;

/// The sink's failure to draw a decoded picture, such as a dmabuf it cannot
/// import. A sink returns it as its [`SinkError`], so that the client can
/// stop using 10-bit video when a 10-bit picture fails.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PictureError(pub String);

/// When the frame being composed will be shown, as `xrWaitFrame` reports
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameTiming {
    /// `XrTime` at which the composed image is expected on the display.
    pub predicted_display_time: i64,
    /// Time between display refreshes in nanoseconds.
    pub predicted_display_period_ns: i64,
}

/// How the headset's display shows each eye, for `Hello`. The server
/// renders the stream for these views.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EyeViews {
    /// Each eye's field of view, left first.
    pub fovs: [Fov; 2],
    /// The distance between the eyes in micrometers, if the runtime knows
    /// where the eyes are.
    pub ipd_micrometers: Option<u32>,
}

/// One eye's decoded frame and what the server said about it.
#[derive(Debug)]
pub struct EyeFrame {
    pub eye: Eye,
    pub frame_index: u32,
    /// Display time, pose and field of view the server rendered it for. A
    /// projection layer submits the pose so the runtime reprojects it.
    pub metadata: FrameMetadata,
    pub decoded: DecodedFrame,
    pub(crate) times: FrameTimes,
    /// The decoder worker that produced it, so it is recycled only into
    /// that decoder.
    pub(crate) generation: u64,
}

/// The frame a sink shows for one eye.
#[derive(Debug, Clone, Copy)]
pub struct EyeView<'a> {
    pub frame: &'a EyeFrame,
    /// Whether the frame arrived since the previous [`FrameSink::present`].
    /// A sink that keeps its own copy of the image only needs to update it
    /// when this is set.
    pub is_new: bool,
    /// The alpha band below the picture's colour, from the session's
    /// `Settings`. Frames with `FrameFlags::ALPHA_BLEND` hold their alpha
    /// there.
    pub alpha: Option<AlphaFormat>,
}

/// Where decoded eye images are shown: an OpenXR swapchain on a headset, a
/// window on the desktop.
pub trait FrameSink {
    /// Called when the session's display refresh rate is known or changes.
    fn set_refresh_rate(&mut self, _millihertz: u32) {}

    /// Called when the size of the eye images the session streams is known
    /// or changes.
    fn set_eye_size(&mut self, _size: ViewSize) {}

    /// The eyes' views as the display shows them now, or `None` if the sink
    /// does not know them.
    fn eye_views(&self) -> Option<EyeViews> {
        None
    }

    /// The display's refresh rate in millihertz, once it runs at the rate
    /// last passed to [`set_refresh_rate`](Self::set_refresh_rate), or
    /// `None` if the sink does not know it yet.
    fn settled_refresh_millihertz(&self) -> Option<u32> {
        None
    }

    /// Blocks until the next frame should be composed, like `xrWaitFrame`.
    ///
    /// # Errors
    ///
    /// Returns the sink's failure; the client passes it to the caller.
    fn wait_frame(&mut self) -> Result<FrameTiming, SinkError>;

    /// Composes the eye images and submits them for display. An eye is
    /// `None` until its first frame is decoded. A frame stays valid until a
    /// newer frame of the same eye has been presented, or until
    /// [`wait_idle`](Self::wait_idle) returns, so the sink may keep reading it
    /// on the GPU until then.
    ///
    /// Returns the `XrTime` at which composition finished.
    ///
    /// # Errors
    ///
    /// Returns the sink's failure; the client passes it to the caller.
    fn present(
        &mut self,
        timing: &FrameTiming,
        eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError>;

    /// Waits for any asynchronous presentation work that still reads previously
    /// presented frames to finish. The client calls this before dropping shown
    /// frames outside the normal presentation cycle.
    fn wait_idle(&mut self) {}
}
