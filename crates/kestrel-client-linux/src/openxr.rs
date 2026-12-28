//! OpenXR mode: presents the stream in the headset through the OpenXR
//! runtime, as on the Steam Frame, and sends its head and controller poses.

use std::path::PathBuf;

use anyhow::Context;
use kestrel_client_core::display::{DrmPanels, PanelSource as _};
use kestrel_client_core::settings;
use kestrel_client_core::{EyeView, FrameSink, FrameTiming, SinkError};
use kestrel_client_xr::{self as xr, Headset, HeadsetOptions, XrSink};
use kestrel_proto::ViewSize;
use kestrel_proto::control::{BlendSet, Capabilities, FecSet, Settings};
use kestrel_transport::{ClientKeys, Eye};

use crate::console::{self, Snapshot};
use crate::discover::Target;
use crate::snapshot;
use crate::telemetry::Telemetry;
use crate::{Args, Decoders, client_config, connect, play};

/// Saves the images the sink drew into its swapchains.
struct CapturingSink<'a> {
    sink: &'a mut XrSink,
    snapshot: Option<PathBuf>,
}

impl FrameSink for CapturingSink<'_> {
    fn set_refresh_rate(&mut self, millihertz: u32) {
        self.sink.set_refresh_rate(millihertz);
    }

    fn set_eye_size(&mut self, size: ViewSize) {
        self.sink.set_eye_size(size);
    }

    fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
        self.sink.wait_frame()
    }

    fn present(
        &mut self,
        timing: &FrameTiming,
        eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        let composited = self.sink.present(timing, eyes)?;
        if let Some(dir) = &self.snapshot
            && let Some(images) = self.sink.take_capture()
        {
            for (eye, image) in Eye::BOTH.into_iter().zip(images) {
                let path = snapshot::save_rgb(dir, eye, image.width, image.height, &image.rgb)?;
                println!("saved {}", path.display());
            }
            self.snapshot = None;
        }
        Ok(composited)
    }

    fn wait_idle(&mut self) {
        self.sink.wait_idle();
    }
}

impl Snapshot for CapturingSink<'_> {
    fn snapshot_next(&mut self, dir: PathBuf) {
        self.sink.capture_next_frame();
        self.snapshot = Some(dir);
    }
}

/// Starts the OpenXR session, then streams until the session ends or, with
/// a frame check, until it is done. Without a frame check, the runtime ending
/// the session is a normal exit; with one, it is an error, since the check
/// did not finish.
pub fn run(
    args: &Args,
    target: &Target,
    keys: ClientKeys,
    choices: &Settings,
    decoders: Decoders,
    telemetry: Telemetry,
) -> anyhow::Result<()> {
    let mut headset = Headset::new(&HeadsetOptions {
        capture: args.snapshot.is_some(),
        panels: DrmPanels::system().eye_sizes(),
    })
    .context("cannot start the OpenXR session")?;
    // xrLocateViews needs the view configuration passed to xrBeginSession.
    // Complete the first frame before asking for the views to send in Hello.
    if let Err(error) = headset
        .sink
        .wait_frame()
        .and_then(|timing| headset.sink.present(&timing, [None, None]))
    {
        return session_result(args, Err(kestrel_client_core::Error::Sink(error).into()));
    }
    let choices = &settings::headset_defaults(*choices);
    let audio = args.audio();
    let mut config = client_config(
        args,
        target,
        keys,
        Capabilities {
            codecs: decoders.codecs(|memory| headset.draws_ten_bit(memory)),
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: headset.tracking(),
            audio: args.audio_set(audio.as_ref()),
        },
        choices,
        headset.eye_base().size,
        headset.refresh_rates_millihertz().to_vec(),
    );
    if let Some(chosen) = choices
        .refresh_millihertz
        .filter(|rate| headset.refresh_rates_millihertz().contains(rate))
    {
        headset.sink.set_refresh_rate(chosen);
    }
    config.display_refresh_millihertz = headset.sink.display_refresh_millihertz();
    if let Some(views) = headset.sink.eye_views() {
        config.eye_fovs = Some(views.fovs);
        config.ipd_micrometers = views.ipd_micrometers;
    }
    config.device_name = Some(headset.system_name().to_owned());
    if args.passthrough && headset.sink.has_passthrough() {
        config.blend = BlendSet::ALPHA_BLEND;
    }
    config.vendor_id = Some(headset.vendor_id());
    config.clock = headset.clock();
    let mut client = connect(config, target, decoders.factory)?;
    // Declared after `headset`, so the audio threads stop before the
    // instance their clock calls into is destroyed.
    let _playing = play(audio, &mut client, headset.clock());
    let _microphone = args.microphone(&client, headset.clock());

    let mut sink = CapturingSink {
        sink: &mut headset.sink,
        snapshot: None,
    };
    let result = console::run(
        client,
        &mut sink,
        &mut headset.poses,
        telemetry,
        args.snapshot.clone(),
    );
    if sink.snapshot.is_some() {
        tracing::warn!("no snapshot saved: no frame was drawn since the request");
    }
    tracing::info!("OpenXR frames: {}", headset.sink.counts());
    session_result(args, result)
}

fn session_result(args: &Args, result: anyhow::Result<()>) -> anyhow::Result<()> {
    match result {
        Err(error) if args.frames.is_none() && session_ended(&error) => {
            tracing::info!("the OpenXR runtime ended the session");
            Ok(())
        }
        other => other,
    }
}

/// Whether the client stopped because the runtime ended the session, which
/// is how a user quits from the headset.
fn session_ended(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<kestrel_client_core::Error>(),
        Some(kestrel_client_core::Error::Sink(sink))
            if matches!(sink.downcast_ref::<xr::Error>(), Some(xr::Error::SessionEnded))
    )
}
