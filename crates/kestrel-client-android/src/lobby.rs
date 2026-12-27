//! The lobby ([docs/lobby.md]) and the stream in the headset, run by
//! `kestrel_client_lobby::driver` with the runtime's recommended eye size,
//! `MediaCodec` decoders and AAudio ([docs/quest.md]).
//!
//! [docs/lobby.md]: ../../../docs/lobby.md
//! [docs/quest.md]: ../../../docs/quest.md

use std::sync::Arc;

use anyhow::Context as _;
use kestrel_client_core::{DecoderFactory, settings};
use kestrel_client_lobby::driver;
use kestrel_client_xr::{self as xr, Headset, HeadsetOptions, PictureMemory};
use kestrel_decode::mediacodec::{MediaCodecDecoder, MediaCodecOptions};
use kestrel_decode::{Codec, DecodeError, Decoder};
use kestrel_proto::ViewSize;
use kestrel_proto::control::{CodecSet, Settings};
use kestrel_transport::ClientKeys;

use crate::activity::Activity;
use crate::assets;
use crate::audio::AAudio;

/// Shows the lobby and streams until the activity is destroyed or the
/// OpenXR runtime ends the session.
pub fn run(activity: &Activity<'_>) -> anyhow::Result<()> {
    let app = activity.app();
    // Android creates the internal data directory with mode 0771, which the key store refuses,
    // so the client keeps its files in a directory the key store creates with mode 0700.
    let config_dir = app
        .internal_data_path()
        .context("the app has no internal data directory; reinstall the app")?
        .join("config");
    let keys = ClientKeys::open(&config_dir)?;
    let fonts = assets::fonts(app)?;
    // SAFETY: `vm_as_ptr` returns the process's `JavaVM`, and `activity_as_ptr` a global
    // reference to the activity that `app` keeps until it is dropped. `headset` is dropped when
    // this function returns, before `android_main` drops `app`.
    let platform = unsafe { xr::AndroidActivity::new(app.vm_as_ptr(), app.activity_as_ptr()) };
    let mut headset = Headset::new(&HeadsetOptions {
        capture: false,
        // The eye size base is the runtime's recommended size (docs/quest.md, "Eye size base").
        panels: Vec::new(),
        activity: platform,
    })
    .context("cannot start the OpenXR session")?;
    let choices = settings::load(&config_dir).unwrap_or_else(|error| {
        tracing::warn!("{error}; streaming with the PC's settings");
        Settings::default()
    });
    let codecs = codecs(&headset);
    let decoders = decoders(headset.eye_base().size);
    driver::run(
        &mut headset,
        driver::Setup {
            config_dir,
            keys,
            fonts,
            choices,
            codecs,
            decoders,
            audio: AAudio,
            offer_microphone: false,
            mdns_interface: None,
            udp_port: None,
            advertised_udp_port: None,
        },
        |timeout| activity.poll(timeout),
    )?;
    Ok(())
}

/// The codecs the headset has a `MediaCodec` decoder for, 10-bit ones only
/// where the renderer draws hardware buffers. A 10-bit stream the decoder or
/// renderer then fails on falls back to 8-bit (docs/client.md, "10-bit
/// pictures").
fn codecs(headset: &Headset) -> CodecSet {
    let ten_bit = headset.draws_ten_bit(PictureMemory::HardwareBuffer);
    let codecs = [
        (Codec::H265, CodecSet::H265, false),
        (Codec::H265Main10, CodecSet::H265_10BIT, true),
        (Codec::Av1, CodecSet::AV1, false),
        (Codec::Av1TenBit, CodecSet::AV1_10BIT, true),
    ]
    .into_iter()
    .filter(|&(codec, _, is_ten_bit)| {
        (ten_bit || !is_ten_bit) && MediaCodecDecoder::has_decoder(codec)
    })
    .fold(CodecSet::empty(), |codecs, (_, set, _)| codecs | set);
    tracing::info!("offering codecs {codecs:?}");
    codecs
}

/// Opens `MediaCodec` decoders configured for `eye_size`. They follow the
/// size in the stream when the PC sends another.
fn decoders(eye_size: ViewSize) -> DecoderFactory {
    let options = MediaCodecOptions {
        width: eye_size.width.into(),
        height: eye_size.height.into(),
    };
    Arc::new(
        move |codec: Codec| -> Result<Box<dyn Decoder>, DecodeError> {
            Ok(Box::new(MediaCodecDecoder::open(codec, &options)?))
        },
    )
}
