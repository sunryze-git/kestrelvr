//! Lobby mode: `kestrel-client --openxr` without a server. The headset
//! shows the lobby ([docs/lobby.md]), which `kestrel_client::lobby::driver`
//! runs with the panels DRM reports, PipeWire audio and the command line's
//! network and audio options.
//!
//! [docs/lobby.md]: ../../../docs/lobby.md

use std::ops::ControlFlow;
use std::thread;
use std::time::Duration;

use anyhow::Context;
use kestrel_client::lobby::Fonts;
use kestrel_client::lobby::driver::{self, StreamAudio};
use kestrel_client::xr::{Headset, HeadsetOptions};
use kestrel_client_core::display::{DrmPanels, PanelSource as _};
use kestrel_client_core::{AudioLink, MicrophoneLink};
use kestrel_transport::{ClientKeys, XrClock, keys};

use crate::audio::{Audio, Playing};
use crate::microphone::Microphone;
use crate::{Args, Decoders, saved_choices};

/// What lobby mode needs from the command line and the build.
pub struct Setup<'a> {
    pub args: &'a Args,
    pub decoders: Decoders,
}

/// Runs the lobby until the OpenXR runtime ends the session.
pub fn run(setup: &Setup<'_>) -> anyhow::Result<()> {
    let args = setup.args;
    let config_dir = keys::default_dir()?;
    let keys = ClientKeys::open(&config_dir)?;
    let fonts = Fonts::load()?;
    let mut headset = Headset::new(&HeadsetOptions {
        capture: false,
        panels: DrmPanels::system().eye_sizes(),
    })
    .context("cannot start the OpenXR session")?;
    let choices = saved_choices(&config_dir);
    let codecs = setup
        .decoders
        .codecs(|memory| headset.draws_ten_bit(memory));
    driver::run(
        &mut headset,
        driver::Setup {
            config_dir,
            keys,
            fonts,
            choices,
            codecs,
            decoders: setup.decoders.factory.clone(),
            audio: PipeWire { args },
            offer_microphone: args.microphone,
            mdns_interface: args.mdns_interface.clone(),
            udp_port: args.udp_port,
            advertised_udp_port: args.advertise_udp_port,
        },
        |timeout| {
            thread::sleep(timeout);
            ControlFlow::Continue(())
        },
    )?;
    Ok(())
}

/// Audio through PipeWire, on the nodes the command line names.
struct PipeWire<'a> {
    args: &'a Args,
}

impl StreamAudio for PipeWire<'_> {
    type Output = Audio;
    type Playing = Playing;
    type Microphone = Microphone;

    fn open_output(&self, buffer: Duration) -> Option<Audio> {
        if self.args.no_audio {
            return None;
        }
        Audio::start(buffer, self.args.audio_output.as_deref())
    }

    fn play(&self, output: Audio, link: AudioLink, clock: XrClock) -> Option<Playing> {
        output.play(link, clock)
    }

    fn start_microphone(&self, link: MicrophoneLink, clock: XrClock) -> Option<Microphone> {
        Microphone::start(link, self.args.microphone_input.clone(), clock)
    }
}
