use std::mem;
use std::net::SocketAddr;
use std::num::NonZeroI64;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use kestrel_decode::{DecodeError, Decoder};
use kestrel_proto::control::{Codec, CodecSet, Settings};
use kestrel_proto::feedback::{AudioCapture, AudioPlayback, DisplayTiming};
use kestrel_proto::input::InputRecord;
use kestrel_transport::{
    AudioPacket, ClientConfig, ClientEvent, CloseCause, Eye, PairingCode, ReassemblyStats,
    ReceivedFrame, SessionInfo,
};

use crate::error::Error;
use crate::pose::{self, PoseSource};
use crate::sink::{EyeFrame, EyeView, FrameSink, FrameTiming, PictureError};
use crate::stats::{DisplayStats, FrameOutcome, FrameRecord};
use crate::worker::{Report, Shared, Slot, Worker};

/// A frame stamped for later than this after the display time being
/// composed is shown at once rather than held: its display time cannot be
/// right, as before the server's first clock sync.
const MAX_WAIT_NS: i64 = 100_000_000;

/// How long after its first frame a 10-bit decoder must return a picture
/// before the client falls back to 8-bit.
const TEN_BIT_FIRST_PICTURE_WITHIN: Duration = Duration::from_secs(3);

/// Opens a decoder for a codec. Called on a decoder thread whenever a
/// session starts or changes codec.
pub type DecoderFactory =
    Arc<dyn Fn(kestrel_decode::Codec) -> Result<Box<dyn Decoder>, DecodeError> + Send + Sync>;

/// Where the connection stands.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Reaching the server for the first time.
    Connecting,
    /// Pairing: the user types this code on the PC.
    Pairing(PairingCode),
    /// A session is running with these settings.
    Streaming(SessionInfo),
    /// The link was lost; the transport is reconnecting and resumes the
    /// session if the server still holds it.
    Reconnecting,
    /// The session ended for good.
    Closed(CloseCause),
}

/// The headset client: transport, a decoder thread per eye, and the render
/// loop step that presents decoded frames and sends poses.
#[derive(Debug)]
pub struct Client {
    transport: Arc<kestrel_transport::Client>,
    events: Receiver<ClientEvent>,
    shared: Shared,
    reports: Receiver<Report>,
    eyes: [EyeState; 2],
    state: State,
    generation: u64,
    /// The codec the running decoders were opened for.
    decoder_codec: Option<Codec>,
    /// The failure of the current decoders, returned by every `run_frame`
    /// until they restart.
    decoder_failure: Option<(Eye, DecodeError)>,
    /// The codecs offered to the server.
    codecs: CodecSet,
    /// Why 10-bit video failed, after which the client offers 8-bit only.
    ten_bit_failure: Option<String>,
    /// Predicted display time of the previous present.
    last_display_time: Option<i64>,
    records: Vec<FrameRecord>,
    input: Vec<InputRecord>,
    audio: Option<Receiver<AudioPacket>>,
}

/// The audio output stream of a [`Client`], for the platform's audio
/// output to play on its own thread. It does not keep the client's
/// transport running: once the [`Client`] is dropped, `packets` ends.
#[derive(Debug)]
pub struct AudioLink {
    /// Packets in the order they arrived.
    pub packets: Receiver<AudioPacket>,
    transport: Weak<kestrel_transport::Client>,
}

impl AudioLink {
    /// Tells the server when the headset plays a sample, for its latency
    /// measurement.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped or the datagram cannot be sent.
    pub fn send_playback(&self, playback: AudioPlayback) -> Result<(), Error> {
        let transport = self
            .transport
            .upgrade()
            .ok_or(kestrel_transport::Error::SessionClosed)?;
        Ok(transport.send_audio_playback(playback)?)
    }
}

/// The microphone stream of a [`Client`], for the platform's audio input
/// to send from its own thread. Like [`AudioLink`], it does not keep the
/// client's transport running.
#[derive(Debug, Clone)]
pub struct MicrophoneLink {
    transport: Weak<kestrel_transport::Client>,
}

impl MicrophoneLink {
    /// Whether the server wants the microphone now. The microphone stays
    /// closed while it does not (protocol.md section 4.9).
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.transport
            .upgrade()
            .is_some_and(|transport| transport.microphone_on())
    }

    /// Whether the client has stopped, so nothing more can be sent.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.transport.strong_count() == 0
    }

    /// Sends one Opus packet of 10 ms in two channels.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped, the server has turned the
    /// microphone off, or the datagram cannot be sent.
    pub fn send(&self, sequence: u32, timestamp: u32, opus: &[u8]) -> Result<(), Error> {
        Ok(self
            .transport()?
            .send_microphone(sequence, timestamp, opus)?)
    }

    /// Tells the server when the headset captured a sample, for its latency
    /// measurement.
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped or the datagram cannot be sent.
    pub fn send_capture(&self, capture: AudioCapture) -> Result<(), Error> {
        Ok(self.transport()?.send_audio_capture(capture)?)
    }

    fn transport(&self) -> Result<Arc<kestrel_transport::Client>, kestrel_transport::Error> {
        self.transport
            .upgrade()
            .ok_or(kestrel_transport::Error::SessionClosed)
    }
}

#[derive(Debug)]
struct EyeState {
    frames: Arc<Mutex<Receiver<ReceivedFrame>>>,
    worker: Option<Worker>,
    slot: Slot,
    /// The frame presented last, kept alive for the sink.
    shown: Option<EyeFrame>,
    display: DisplayStats,
}

impl Client {
    /// Starts connecting to `config.server` in the background. The
    /// capabilities in `config` must name only codecs `decoders` can open.
    ///
    /// # Errors
    ///
    /// Fails if the transport cannot bind its socket or start its threads.
    pub fn connect(config: ClientConfig, decoders: DecoderFactory) -> Result<Self, Error> {
        let clock = config.clock.clone();
        let codecs = config.capabilities.codecs;
        let (transport, receivers) = kestrel_transport::Client::connect(config)?;
        let transport = Arc::new(transport);
        let (reports_sender, reports) = mpsc::channel();
        let eye = |frames| EyeState {
            frames: Arc::new(Mutex::new(frames)),
            worker: None,
            slot: Slot::default(),
            shown: None,
            display: DisplayStats::default(),
        };
        Ok(Self {
            transport: Arc::clone(&transport),
            events: receivers.events,
            shared: Shared {
                transport,
                clock,
                decoders,
                reports: reports_sender,
            },
            reports,
            eyes: [eye(receivers.left), eye(receivers.right)],
            state: State::Connecting,
            generation: 0,
            decoder_codec: None,
            decoder_failure: None,
            codecs,
            ten_bit_failure: None,
            last_display_time: None,
            records: Vec::new(),
            input: Vec::new(),
            audio: Some(receivers.audio),
        })
    }

    /// The audio output stream, once. Packets arrive only when the
    /// capabilities in the config include audio output and the server
    /// agrees.
    pub fn take_audio(&mut self) -> Option<AudioLink> {
        self.audio.take().map(|packets| AudioLink {
            packets,
            transport: Arc::downgrade(&self.transport),
        })
    }

    /// The microphone stream. Packets are sent only when the capabilities
    /// in the config include the microphone and the server turns it on.
    #[must_use]
    pub fn microphone(&self) -> MicrophoneLink {
        MicrophoneLink {
            transport: Arc::downgrade(&self.transport),
        }
    }

    /// Asks the server to change the stream's settings, and asks again at
    /// the start of each new session. The answer, which may differ, shows
    /// in [`State::Streaming`] once a later [`run_frame`](Self::run_frame)
    /// handles it. Fields the server's protocol version lacks are left out
    /// ([`settings::Setting::is_offered_by`](crate::settings::Setting::is_offered_by)).
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped.
    pub fn request_settings(&self, settings: Settings) -> Result<(), Error> {
        Ok(self.transport.request_settings(settings)?)
    }

    /// The bound UDP address.
    #[must_use]
    pub fn local_udp_addr(&self) -> SocketAddr {
        self.transport.local_udp_addr()
    }

    #[must_use]
    pub fn state(&self) -> &State {
        &self.state
    }

    /// Why 10-bit video failed on this headset, if it did. The client then
    /// streams 8-bit for the rest of its run.
    #[must_use]
    pub fn ten_bit_failure(&self) -> Option<&str> {
        self.ten_bit_failure.as_deref()
    }

    /// What became of each eye's frames in the transport's reassembly, left
    /// first.
    #[must_use]
    pub fn reassembly_stats(&self) -> [ReassemblyStats; 2] {
        self.transport.reassembly_stats()
    }

    /// What each eye showed at each display refresh, left first.
    #[must_use]
    pub fn display_stats(&self) -> [DisplayStats; 2] {
        self.eyes.each_ref().map(|eye| eye.display)
    }

    /// Records of the frames finished since the last call.
    pub fn take_records(&mut self) -> Vec<FrameRecord> {
        mem::take(&mut self.records)
    }

    /// Runs one iteration of the render loop: handles connection events and
    /// passes haptics to `poses`, waits for the sink's next frame, presents
    /// the newest decoded frame of each eye, reports their stage times, then
    /// samples `poses` at the predicted display time and sends them.
    ///
    /// The loop keeps presenting while no session runs, so the sink can show
    /// the connection state.
    ///
    /// If 10-bit video fails to decode or draw, the client logs why, keeps
    /// it as [`ten_bit_failure`](Self::ten_bit_failure), and starts a new
    /// session that offers 8-bit only and asks for 8-bit AV1 or H.265. The
    /// state is [`State::Reconnecting`] until that session starts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Closed`] once the session has ended for good, on
    /// this call and every later one. Also fails if a decoder fails in a way
    /// a keyframe does not fix, on this call and every later one until the
    /// decoders restart, or the sink fails.
    pub fn run_frame(
        &mut self,
        sink: &mut dyn FrameSink,
        poses: &mut dyn PoseSource,
    ) -> Result<(), Error> {
        self.handle_events(sink, poses)?;
        self.handle_reports()?;

        let timing = sink.wait_frame().map_err(Error::Sink)?;
        let latch_time = self.shared.clock.now();
        let new = [0, 1].map(|index| self.take_due(index, &timing));
        self.count_refresh(&timing, &new);
        let alpha = match &self.state {
            State::Streaming(info) => info.settings.alpha,
            _ => None,
        };
        let views = [0, 1].map(|index| match &new[index] {
            Some(frame) => Some(EyeView {
                frame,
                is_new: true,
                alpha,
            }),
            None => self.eyes[index].shown.as_ref().map(|frame| EyeView {
                frame,
                is_new: false,
                alpha,
            }),
        });
        let composited = match sink.present(&timing, views) {
            Ok(composited) => composited,
            Err(error) => match error.downcast::<PictureError>() {
                Ok(failure) if self.decodes_ten_bit() => {
                    return self.give_up_ten_bit(failure.to_string());
                }
                Ok(failure) => return Err(Error::Sink(failure)),
                Err(error) => return Err(Error::Sink(error)),
            },
        };
        self.send_display_timing(&timing, latch_time);

        for (eye, frame) in self.eyes.iter_mut().zip(new) {
            let Some(mut frame) = frame else { continue };
            frame.times.composited = NonZeroI64::new(composited);
            frame.times.displayed = NonZeroI64::new(timing.predicted_display_time);
            self.shared.send_frame_times(frame.times);
            self.records.push(FrameRecord::new(
                frame.eye,
                frame.frame_index,
                FrameOutcome::Presented,
                &frame.metadata,
                frame.times,
            ));
            if let (Some(previous), Some(worker)) = (eye.shown.replace(frame), &eye.worker) {
                worker.recycle(previous);
            }
        }

        self.input.clear();
        poses.sample(timing.predicted_display_time, &mut self.input);
        if let State::Streaming(info) = &self.state {
            let tracking = info.capabilities.tracking;
            self.input
                .retain(|record| pose::is_agreed(record, tracking));
            if !self.input.is_empty()
                && let Err(error) = self.transport.send_input(&self.input)
            {
                tracing::debug!("poses not sent: {error}");
            }
        }
        Ok(())
    }

    /// Takes the frames of eye `index` that are due at `timing` from its
    /// slot and returns the newest. The older ones count as superseded.
    /// Frames for later display times stay.
    fn take_due(&mut self, index: usize, timing: &FrameTiming) -> Option<EyeFrame> {
        let due_by = timing.predicted_display_time + timing.predicted_display_period_ns / 2;
        let untrusted_after = timing.predicted_display_time + MAX_WAIT_NS;
        let mut newest = None;
        let mut superseded = Vec::new();
        {
            let mut slot = self.eyes[index]
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            while let Some(frame) = slot.pop_front_if(|frame| {
                let display_time = frame.metadata.display_time;
                display_time <= due_by || display_time > untrusted_after
            }) {
                superseded.extend(newest.replace(frame));
            }
        }
        for frame in superseded {
            self.shared.send_frame_times(frame.times);
            self.records.push(FrameRecord::new(
                frame.eye,
                frame.frame_index,
                FrameOutcome::Superseded,
                &frame.metadata,
                frame.times,
            ));
            if let Some(worker) = &self.eyes[index].worker {
                worker.recycle(frame);
            }
        }
        newest
    }

    /// Adds the present at `timing` of the `new` frames, and the refreshes
    /// the render loop missed since the previous one, to the display counts.
    /// Counting starts with the first frame shown in either eye.
    fn count_refresh(&mut self, timing: &FrameTiming, new: &[Option<EyeFrame>; 2]) {
        let previous = self
            .last_display_time
            .replace(timing.predicted_display_time);
        let shown_before = self.eyes.iter().any(|eye| eye.shown.is_some());
        if !shown_before && new.iter().all(Option::is_none) {
            return;
        }
        let period = timing.predicted_display_period_ns;
        let missed = match previous {
            Some(previous) if shown_before && period > 0 => {
                let refreshes = (timing.predicted_display_time - previous + period / 2) / period;
                u64::try_from(refreshes - 1).unwrap_or(0)
            }
            _ => 0,
        };
        for (eye, frame) in self.eyes.iter_mut().zip(new) {
            eye.display.add_present(missed, frame.is_some());
        }
    }

    /// Tells a server that paces to it when this frame took the decoded
    /// frames and when it will be shown.
    fn send_display_timing(&self, timing: &FrameTiming, latch_time: i64) {
        if !matches!(self.state, State::Streaming(_)) {
            return;
        }
        let sent = self.transport.send_display_timing(DisplayTiming {
            predicted_display_time: timing.predicted_display_time,
            predicted_display_period_ns: timing.predicted_display_period_ns,
            latch_time,
        });
        if let Err(error) = sent {
            tracing::debug!("display timing not sent: {error}");
        }
    }

    fn handle_events(
        &mut self,
        sink: &mut dyn FrameSink,
        poses: &mut dyn PoseSource,
    ) -> Result<(), Error> {
        if let State::Closed(cause) = &self.state {
            return Err(Error::Closed(cause.clone()));
        }
        while let Ok(event) = self.events.try_recv() {
            match event {
                ClientEvent::Connected { info, resumed } => {
                    tracing::info!(
                        "{} session with {}: {:?}",
                        if resumed { "resumed" } else { "started" },
                        info.server_name.as_deref().unwrap_or("the server"),
                        info.settings
                    );
                    if let Some(refresh) = info.settings.refresh_millihertz {
                        sink.set_refresh_rate(refresh);
                    }
                    if let Some(size) = info.settings.view_size {
                        sink.set_eye_size(size);
                    }
                    // A resumed session continues the same streams, and the
                    // transport passes on frames from the resumed stream's
                    // keyframe before this event is handled. Restarting the
                    // decoders here would throw that keyframe away.
                    if !resumed
                        || self.decoder_codec != info.settings.codec
                        || self.decoder_failure.is_some()
                    {
                        self.start_decoders(info.settings.codec)?;
                    }
                    self.state = State::Streaming(info);
                }
                ClientEvent::PairingCode(code) => self.state = State::Pairing(code),
                ClientEvent::Paired { server_name } => {
                    tracing::info!(
                        "paired with {}",
                        server_name.as_deref().unwrap_or("the server")
                    );
                    self.state = State::Connecting;
                }
                ClientEvent::Settings(settings) => self.apply_settings(settings, sink)?,
                ClientEvent::Haptics(haptics) => poses.haptics(&haptics),
                ClientEvent::LinkLost => {
                    tracing::info!("link lost; reconnecting");
                    self.state = State::Reconnecting;
                }
                ClientEvent::Closed(cause) => {
                    self.stop_decoders();
                    self.state = State::Closed(cause.clone());
                    return Err(Error::Closed(cause));
                }
            }
        }
        Ok(())
    }

    fn apply_settings(
        &mut self,
        settings: Settings,
        sink: &mut dyn FrameSink,
    ) -> Result<(), Error> {
        let State::Streaming(info) = &mut self.state else {
            return Ok(());
        };
        let current = &mut info.settings;
        if let Some(refresh) = settings.refresh_millihertz
            && current.refresh_millihertz != Some(refresh)
        {
            sink.set_refresh_rate(refresh);
        }
        if let Some(size) = settings.view_size
            && current.view_size != Some(size)
        {
            sink.set_eye_size(size);
        }
        let codec_changed = settings.codec.is_some() && settings.codec != current.codec;
        *current = current.merged(settings);
        if codec_changed {
            for eye in &mut self.eyes {
                eye.shown = None;
            }
            self.start_decoders(settings.codec)?;
        }
        Ok(())
    }

    fn start_decoders(&mut self, codec: Option<Codec>) -> Result<(), Error> {
        let (decoder_codec, first_picture_within) = match codec {
            Some(Codec::H264) => (kestrel_decode::Codec::H264, None),
            Some(Codec::H265) => (kestrel_decode::Codec::H265, None),
            Some(Codec::H265TenBit) => (
                kestrel_decode::Codec::H265Main10,
                Some(TEN_BIT_FIRST_PICTURE_WITHIN),
            ),
            Some(Codec::Av1) => (kestrel_decode::Codec::Av1, None),
            Some(Codec::Av1TenBit) => (
                kestrel_decode::Codec::Av1TenBit,
                Some(TEN_BIT_FIRST_PICTURE_WITHIN),
            ),
            // A complete Settings always names the codec.
            None => return Ok(()),
        };
        self.stop_decoders();
        self.decoder_failure = None;
        self.decoder_codec = codec;
        self.generation += 1;
        for (eye, state) in Eye::BOTH.into_iter().zip(&mut self.eyes) {
            // A frame decoded by the previous workers must not be presented.
            state
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            state.worker = Some(Worker::spawn(
                eye,
                decoder_codec,
                first_picture_within,
                Arc::clone(&state.frames),
                Arc::clone(&state.slot),
                self.shared.clone(),
                self.generation,
            )?);
        }
        Ok(())
    }

    fn stop_decoders(&mut self) {
        self.decoder_codec = None;
        for eye in &mut self.eyes {
            if let Some(worker) = eye.worker.take() {
                worker.stop();
            }
        }
    }

    fn handle_reports(&mut self) -> Result<(), Error> {
        if let Some((eye, source)) = &self.decoder_failure {
            return Err(Error::Decoder {
                eye: *eye,
                source: source.clone(),
            });
        }
        while let Ok(report) = self.reports.try_recv() {
            match report {
                Report::Record(record) => self.records.push(record),
                // A decoder that was replaced or stopped since.
                Report::Failed { generation, .. }
                    if generation != self.generation || self.decoder_codec.is_none() => {}
                Report::Failed { eye, source, .. } if self.decodes_ten_bit() => {
                    let reason = match source {
                        DecodeError::Backend(reason) => reason,
                        other @ DecodeError::NeedKeyframe { .. } => other.to_string(),
                    };
                    let eye = match eye {
                        Eye::Left => "left",
                        Eye::Right => "right",
                    };
                    return self.give_up_ten_bit(format!("the {eye} eye's decoder: {reason}"));
                }
                Report::Failed { eye, source, .. } => {
                    self.decoder_failure = Some((eye, source.clone()));
                    return Err(Error::Decoder { eye, source });
                }
            }
        }
        Ok(())
    }

    fn decodes_ten_bit(&self) -> bool {
        matches!(
            self.decoder_codec,
            Some(Codec::H265TenBit | Codec::Av1TenBit)
        )
    }

    /// Stops using 10-bit video for `reason`: drops its pictures and starts
    /// a new session that offers 8-bit only and asks for 8-bit AV1 after
    /// AV1 10-bit where this headset decodes it, or else 8-bit H.265.
    fn give_up_ten_bit(&mut self, reason: String) -> Result<(), Error> {
        let eight_bit = if self.decoder_codec == Some(Codec::Av1TenBit)
            && self.codecs.contains(CodecSet::AV1)
        {
            Codec::Av1
        } else {
            Codec::H265
        };
        tracing::warn!("10-bit video failed on this headset ({reason}); reconnecting for 8-bit");
        self.stop_decoders();
        for eye in &mut self.eyes {
            eye.shown = None;
            eye.slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
        self.codecs
            .remove(CodecSet::H265_10BIT | CodecSet::AV1_10BIT);
        self.ten_bit_failure = Some(reason);
        self.state = State::Reconnecting;
        self.transport.start_new_session(
            self.codecs,
            Settings {
                codec: Some(eight_bit),
                ..Settings::default()
            },
        )?;
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop_decoders();
    }
}
