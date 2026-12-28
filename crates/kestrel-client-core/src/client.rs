use std::collections::VecDeque;
use std::mem;
use std::net::SocketAddr;
use std::num::NonZeroI64;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use kestrel_decode::{DecodeError, Decoder};
use kestrel_proto::control::{AlphaFormat, Apps, Codec, CodecSet, Settings};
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
use crate::worker::{Report, SLOT_FRAMES, Shared, Slot, Worker};

/// A frame stamped for later than this after the display time being
/// composed is shown at once rather than held: its display time cannot be
/// right, as before the server's first clock sync.
const MAX_WAIT_NS: i64 = 100_000_000;

/// How long a due frame waits for a matching frame in the other eye before
/// being shown alone.
const PAIR_WAIT_NS: i64 = 30_000_000;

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
    /// Queued pictures keep this layout while the link is down.
    alpha: Option<AlphaFormat>,
    /// The failure of the current decoders, returned by every `run_frame`
    /// until they restart.
    decoder_failure: Option<(Eye, DecodeError)>,
    /// The codecs offered to the server.
    codecs: CodecSet,
    /// Why 10-bit video failed, after which the client offers 8-bit only.
    ten_bit_failure: Option<String>,
    /// The apps the PC can start, as it last said in this session.
    apps: Option<Apps>,
    /// Predicted display time of the previous present.
    last_display_time: Option<i64>,
    /// Reusable buffer for frames finished since the last `take_records` /
    /// `drain_records`.
    records: Vec<FrameRecord>,
    /// Reusable buffer for frames superseded while picking the next pair.
    superseded: [Vec<EyeFrame>; 2],
    /// Reusable buffer for pose samples.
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
    /// The frame presented last and its layout, even if the next stream
    /// has different settings.
    shown: Option<(EyeFrame, Option<AlphaFormat>)>,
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
            slot: Arc::new(Mutex::new(VecDeque::with_capacity(SLOT_FRAMES))),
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
            alpha: None,
            decoder_failure: None,
            codecs,
            ten_bit_failure: None,
            apps: None,
            last_display_time: None,
            records: Vec::with_capacity(16),
            superseded: [
                Vec::with_capacity(SLOT_FRAMES),
                Vec::with_capacity(SLOT_FRAMES),
            ],
            input: Vec::with_capacity(16),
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

    /// The apps the PC can start and whether one runs, from a PC of
    /// protocol 1.12 or later, as a later [`run_frame`](Self::run_frame)
    /// received them. `None` until the PC sends them in this session.
    #[must_use]
    pub fn apps(&self) -> Option<&Apps> {
        self.apps.as_ref()
    }

    /// Asks the PC to start the app with `id` from [`apps`](Self::apps).
    ///
    /// # Errors
    ///
    /// Fails if the client has stopped.
    pub fn start_app(&self, id: &str) -> Result<(), Error> {
        Ok(self.transport.start_app(id)?)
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

    /// Drains the records of frames finished since the last call, reusing the
    /// internal buffer across frames.
    pub fn drain_records(&mut self) -> std::vec::Drain<'_, FrameRecord> {
        self.records.drain(..)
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
        self.handle_reports(sink)?;

        let timing = sink.wait_frame().map_err(Error::Sink)?;
        let latch_time = self.shared.clock.now();
        let new = self.choose_frames(&timing);
        self.count_refresh(&timing, &new);
        let views = [0, 1].map(|index| match &new[index] {
            Some(frame) => Some(EyeView {
                frame,
                is_new: true,
                alpha: self.alpha,
            }),
            None => self.eyes[index]
                .shown
                .as_ref()
                .map(|(frame, alpha)| EyeView {
                    frame,
                    is_new: false,
                    alpha: *alpha,
                }),
        });
        let composited = match sink.present(&timing, views) {
            Ok(composited) => composited,
            Err(error) => match error.downcast::<PictureError>() {
                Ok(failure) if self.decodes_ten_bit() => {
                    return self.give_up_ten_bit(failure.to_string(), sink);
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
            if let (Some((previous, _)), Some(worker)) =
                (eye.shown.replace((frame, self.alpha)), &eye.worker)
            {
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

    /// Takes due frames for both eyes from their slots, pairing them by
    /// display time so both eyes present the same render frame together.
    /// Older frames before the chosen ones count as superseded, and newer
    /// unpaired frames stay in their slots.
    fn choose_frames(&mut self, timing: &FrameTiming) -> [Option<EyeFrame>; 2] {
        let shown = self.eyes.each_ref().map(|eye| {
            eye.shown
                .as_ref()
                .map(|(frame, _)| frame.metadata.display_time)
        });
        let chosen = choose_from_slots(
            [&self.eyes[0].slot, &self.eyes[1].slot],
            shown,
            timing,
            &mut self.superseded,
        );
        for index in [0, 1] {
            for frame in self.superseded[index].drain(..) {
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
        }
        chosen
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
                    if !resumed {
                        self.apps = None;
                    }
                    self.alpha = info.settings.alpha;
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
                ClientEvent::Apps(apps) => self.apps = Some(apps),
                ClientEvent::Haptics(haptics) => poses.haptics(&haptics),
                ClientEvent::LinkLost => {
                    tracing::info!("link lost; reconnecting");
                    self.state = State::Reconnecting;
                }
                ClientEvent::Closed(cause) => {
                    sink.wait_idle();
                    for eye in &mut self.eyes {
                        eye.shown = None;
                    }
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
        self.alpha = current.alpha;
        if codec_changed {
            sink.wait_idle();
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

    fn handle_reports(&mut self, sink: &mut dyn FrameSink) -> Result<(), Error> {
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
                    return self
                        .give_up_ten_bit(format!("the {eye} eye's decoder: {reason}"), sink);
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
    fn give_up_ten_bit(&mut self, reason: String, sink: &mut dyn FrameSink) -> Result<(), Error> {
        let eight_bit = if self.decoder_codec == Some(Codec::Av1TenBit)
            && self.codecs.contains(CodecSet::AV1)
        {
            Codec::Av1
        } else {
            Codec::H265
        };
        tracing::warn!("10-bit video failed on this headset ({reason}); reconnecting for 8-bit");
        sink.wait_idle();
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

/// Locks both eye slots, selects the best due pair or solo frame, and writes
/// superseded frames into `superseded` without heap allocation when `superseded`
/// has capacity for a slot.
pub(crate) fn choose_from_slots(
    eye_slots: [&Slot; 2],
    shown: [Option<i64>; 2],
    timing: &FrameTiming,
    superseded: &mut [Vec<EyeFrame>; 2],
) -> [Option<EyeFrame>; 2] {
    superseded[0].clear();
    superseded[1].clear();
    let mut chosen = [None, None];
    let mut left = eye_slots[0].lock().unwrap_or_else(PoisonError::into_inner);
    let mut right = eye_slots[1].lock().unwrap_or_else(PoisonError::into_inner);
    if left.is_empty() && right.is_empty() {
        return chosen;
    }
    let mut left_times = [0i64; SLOT_FRAMES];
    let mut left_len = 0;
    for frame in left.iter().take(SLOT_FRAMES) {
        left_times[left_len] = frame.metadata.display_time;
        left_len += 1;
    }
    let mut right_times = [0i64; SLOT_FRAMES];
    let mut right_len = 0;
    for frame in right.iter().take(SLOT_FRAMES) {
        right_times[right_len] = frame.metadata.display_time;
        right_len += 1;
    }
    let picked = select_frames(
        [&left_times[..left_len], &right_times[..right_len]],
        shown,
        timing,
    );
    let slots = [&mut *left, &mut *right];
    for index in [0, 1] {
        if let Some(pick) = picked[index] {
            if pick > 0 {
                superseded[index].extend(slots[index].drain(..pick));
            }
            chosen[index] = slots[index].pop_front();
        }
    }
    chosen
}

/// Picks which queued frame (by index in each eye's slot) to present at
/// `timing`. Prefers the newest due pair whose display times are within a
/// quarter refresh period. If neither eye is due and a slot is full, take
/// the oldest matching pair before another decoded picture displaces it.
/// A due frame shows alone only when its partner cannot arrive.
pub(crate) fn select_frames(
    slots: [&[i64]; 2],
    shown: [Option<i64>; 2],
    timing: &FrameTiming,
) -> [Option<usize>; 2] {
    let period = timing.predicted_display_period_ns.max(0);
    let due_by = timing.predicted_display_time.saturating_add(period / 2);
    let untrusted_after = timing.predicted_display_time.saturating_add(MAX_WAIT_NS);
    let pair_tolerance = period / 4;
    let is_due = |display_time: i64| display_time <= due_by || display_time > untrusted_after;
    let due_len = [
        slots[0].iter().take_while(|&&t| is_due(t)).count(),
        slots[1].iter().take_while(|&&t| is_due(t)).count(),
    ];

    // After a stall the PC can predict farther ahead than the slots
    // hold. Waiting for those timestamps would evict every pair in turn.
    if due_len == [0, 0] && slots.iter().any(|slot| slot.len() == SLOT_FRAMES) {
        for (li, &left) in slots[0].iter().enumerate() {
            if let Some(ri) = slots[1]
                .iter()
                .position(|&right| frames_pair(left, right, pair_tolerance))
            {
                return [Some(li), Some(ri)];
            }
        }
    }

    let mut best_pair: Option<(usize, usize, i64)> = None;
    for (li, &lt) in slots[0][..due_len[0]].iter().enumerate() {
        for (ri, &rt) in slots[1][..due_len[1]].iter().enumerate() {
            if frames_pair(lt, rt, pair_tolerance) {
                let pair_time = lt.max(rt);
                if best_pair.is_none_or(|(best_li, best_ri, best_time)| {
                    (pair_time, li + ri) >= (best_time, best_li + best_ri)
                }) {
                    best_pair = Some((li, ri, pair_time));
                }
            }
        }
    }
    if let Some((li, ri, _)) = best_pair {
        return [Some(li), Some(ri)];
    }

    let newest_trusted = [0, 1].map(|eye| {
        shown[eye]
            .into_iter()
            .chain(slots[eye].iter().copied())
            .filter(|&t| t <= untrusted_after)
            .max()
    });
    [0, 1].map(|eye| {
        let other_newest = newest_trusted[1 - eye];
        (0..due_len[eye]).rev().find(|&index| {
            let display_time = slots[eye][index];
            display_time > untrusted_after
                || timing.predicted_display_time.saturating_sub(display_time) >= PAIR_WAIT_NS
                || other_newest
                    .is_some_and(|other| other > display_time.saturating_add(pair_tolerance))
        })
    })
}

fn frames_pair(left_time: i64, right_time: i64, tolerance: i64) -> bool {
    left_time.abs_diff(right_time) <= u64::try_from(tolerance).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD_NS: i64 = 11_111_111;

    fn timing(display_time: i64) -> FrameTiming {
        FrameTiming {
            predicted_display_time: display_time,
            predicted_display_period_ns: PERIOD_NS,
        }
    }

    #[test]
    fn pairs_due_frames_within_a_quarter_period() {
        let t0 = 1_000_000_000;
        let t1 = t0 + PERIOD_NS;
        let t2 = t1 + PERIOD_NS;

        // Single pair within quarter period.
        assert_eq!(
            select_frames([&[t0], &[t0 + PERIOD_NS / 4]], [None, None], &timing(t0)),
            [Some(0), Some(0)]
        );

        // Two due pairs pick the newest and leave nothing behind.
        assert_eq!(
            select_frames([&[t0, t1], &[t0, t1]], [None, None], &timing(t1)),
            [Some(1), Some(1)]
        );

        // A newer unpaired frame in one slot stays for the next refresh.
        assert_eq!(
            select_frames([&[t0, t1], &[t0]], [None, None], &timing(t1)),
            [Some(0), Some(0)]
        );

        // A future frame past due_by is not paired yet.
        assert_eq!(
            select_frames([&[t0, t2], &[t0, t2]], [None, None], &timing(t0)),
            [Some(0), Some(0)]
        );
    }

    #[test]
    fn full_slots_show_the_oldest_matching_pair_before_it_gets_evicted() {
        let now = 1_000_000_000;
        // After a stall, the PC can keep rendering seven periods ahead
        // even once both decoders have caught up.
        let times = [7, 8, 9, 10].map(|n| now + n * PERIOD_NS);
        let pick =
            |left: &[i64], right: &[i64]| select_frames([left, right], [None, None], &timing(now));
        assert_eq!(pick(&times[..3], &times[..3]), [None, None]);
        assert_eq!(pick(&times, &times), [Some(0), Some(0)]);
        assert_eq!(pick(&times[1..], &times), [Some(0), Some(1)]);
        assert_eq!(pick(&times, &[]), [None, None]);
        let later = times.map(|t| t + PERIOD_NS / 2);
        assert_eq!(pick(&times, &later), [None, None]);
    }

    #[test]
    fn waits_for_a_delayed_partner() {
        let t0 = 1_000_000_000;
        let t1 = t0 + PERIOD_NS;
        assert_eq!(
            select_frames([&[t1], &[]], [Some(t0), Some(t0)], &timing(t1)),
            [None, None]
        );
        // Outside quarter period does not pair: the other eye already has a
        // newer trusted frame past `t1 + period / 4`, so `t1` shows alone while
        // the newer right frame waits for its partner.
        assert_eq!(
            select_frames(
                [&[t1], &[t1 + PERIOD_NS / 4 + 1]],
                [Some(t0), Some(t0)],
                &timing(t1),
            ),
            [Some(0), None]
        );
    }

    #[test]
    fn shows_alone_when_the_other_eye_moved_past_the_pair() {
        let t0 = 1_000_000_000;
        let t1 = t0 + PERIOD_NS;
        let t2 = t1 + PERIOD_NS;

        // Other eye already has a newer trusted frame in its slot (even if not due yet).
        assert_eq!(
            select_frames([&[t1], &[t2]], [Some(t0), Some(t0)], &timing(t1)),
            [Some(0), None]
        );

        // Other eye already presented a newer trusted frame.
        assert_eq!(
            select_frames([&[t1], &[]], [Some(t0), Some(t2)], &timing(t1)),
            [Some(0), None]
        );
    }

    #[test]
    fn shows_alone_after_the_pair_wait_elapses() {
        let t0 = 1_000_000_000;
        let t1 = t0 + PERIOD_NS;
        let at_timeout = t0 + PAIR_WAIT_NS;

        // Just under 30 ms still waits.
        assert_eq!(
            select_frames([&[t0], &[]], [None, None], &timing(at_timeout - 1)),
            [None, None]
        );

        // At 30 ms shows the timed-out frame alone, leaving a newer waiting frame in the slot.
        assert_eq!(
            select_frames([&[t0, t1], &[]], [None, None], &timing(at_timeout)),
            [Some(0), None]
        );
    }

    #[test]
    fn shows_untrusted_timestamps_at_once() {
        let now = 1_000_000_000;
        let far = now + MAX_WAIT_NS + 1_000_000;

        // Single eye with an untrusted display time shows immediately.
        assert_eq!(
            select_frames([&[far], &[]], [None, None], &timing(now)),
            [Some(0), None]
        );

        // Matching untrusted display times still pair.
        assert_eq!(
            select_frames([&[far], &[far]], [None, None], &timing(now)),
            [Some(0), Some(0)]
        );

        // An untrusted frame in the other eye does not count as a newer trusted frame.
        assert_eq!(
            select_frames([&[now], &[far]], [None, None], &timing(now)),
            [None, Some(0)]
        );
    }
}
