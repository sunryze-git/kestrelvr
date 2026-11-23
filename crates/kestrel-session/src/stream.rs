//! The network side: one headset's transport session and the thread that
//! applies its events.

use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroI64;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use kestrel_proto::control::{
    BitrateMode, Capabilities, Codec, CodecSet, FecSet, Hello, Settings, TrackingSet,
};
use kestrel_proto::feedback::{FeedbackRecord, FrameTimes};
use kestrel_proto::input::InputRecord;
use kestrel_proto::{DEFAULT_PORT, ViewSize};
use kestrel_transport::{
    ClockOffset, Error, Eye, Server, ServerConfig, ServerEvent, ServerSession, monotonic_ns,
};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tracing::{info, warn};

use crate::HEAD_POSES;
use crate::ffi::StreamConfig;
use crate::telemetry::{ClientTimes, Telemetry};

/// Eye size when the headset reports none: the Quest 2's.
const DEFAULT_EYE_SIZE: ViewSize = ViewSize {
    width: 1832,
    height: 1920,
};

const REFRESH_MILLIHERTZ: u32 = 90_000;

/// Fixed bitrate of each eye's stream.
const BITRATE_BPS: u64 = 50_000_000;

/// How long the event thread waits for an event before checking whether a
/// telemetry summary is due.
const IDLE_POLL: Duration = Duration::from_millis(500);

#[derive(Debug, Parser)]
#[command(
    version,
    about = "KestrelVR session: Monado's OpenXR service streaming to one headset"
)]
struct Args {
    /// TCP address headsets connect to; UDP binds a free port on the same IP.
    #[arg(long, env = "KESTREL_LISTEN", default_value_t = SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_PORT)))]
    listen: SocketAddr,
}

/// One headset's stream and what the encoders and the event thread share.
#[derive(Debug)]
pub struct Stream {
    session: Arc<ServerSession>,
    state: Arc<StreamState>,
    config: StreamConfig,
}

#[derive(Debug)]
struct StreamState {
    /// The headset is reachable. Frames are not encoded while it is away.
    link_up: AtomicBool,
    /// Make the next frame of each eye a keyframe.
    keyframe_wanted: [AtomicBool; 2],
    /// The session is shutting down on Monado's request, so a closed stream
    /// must not stop Monado again.
    ending: AtomicBool,
    telemetry: Mutex<Telemetry>,
}

impl Stream {
    /// Listens on `--listen` or `KESTREL_LISTEN` and waits for a headset to
    /// start a session. The server must outlive the stream, so that a
    /// headset that loses its link can resume.
    ///
    /// # Errors
    ///
    /// Fails if the sockets cannot be bound or the session cannot start.
    pub fn start() -> Result<(Self, Server)> {
        let args = Args::parse();
        let mut server_config = ServerConfig::new(
            args.listen,
            Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::REED_SOLOMON_GF8,
                tracking: TrackingSet::empty(),
            },
        );
        server_config.name = Some("kestrel-session".into());
        let server = Server::bind(server_config)
            .with_context(|| format!("cannot listen on {}", args.listen))?;
        info!(
            "waiting for a headset on {} (UDP {})",
            server.local_addr(),
            server.udp_addr()
        );
        let incoming = loop {
            match server.accept() {
                Ok(incoming) if incoming.capabilities().codecs.contains(CodecSet::H265) => {
                    break incoming;
                }
                Ok(incoming) => warn!(
                    "turned away {}: it cannot decode H.265",
                    incoming.peer_addr()
                ),
                Err(error @ Error::VersionMismatch { .. }) => warn!("{error}"),
                Err(error) => return Err(error).context("cannot accept headsets"),
            }
        };
        let config = stream_config(incoming.hello());
        info!(
            "{} connected from {}; streaming {}x{} per eye at {} Hz",
            incoming
                .hello()
                .device_name
                .as_deref()
                .unwrap_or("a headset"),
            incoming.peer_addr(),
            config.eye_width,
            config.eye_height,
            f64::from(config.refresh_millihertz) / 1000.0
        );
        let (session, events) = incoming
            .accept(settings(&config))
            .context("cannot start the session")?;
        let session = Arc::new(session);
        let state = Arc::new(StreamState {
            link_up: AtomicBool::new(true),
            keyframe_wanted: [AtomicBool::new(false), AtomicBool::new(false)],
            ending: AtomicBool::new(false),
            telemetry: Mutex::new(Telemetry::new(monotonic_ns())),
        });
        thread::Builder::new()
            .name("kestrel-events".into())
            .spawn({
                let session = Arc::downgrade(&session);
                let state = Arc::clone(&state);
                move || handle_events(&events, &session, &state)
            })
            .context("cannot start the event thread")?;
        Ok((
            Self {
                session,
                state,
                config,
            },
            server,
        ))
    }

    pub fn config(&self) -> StreamConfig {
        self.config
    }

    /// Encoder settings for each eye.
    pub fn encoder_config(&self) -> kestrel_encode::Config {
        kestrel_encode::Config {
            width: self.config.eye_width,
            height: self.config.eye_height,
            frame_rate: self.config.refresh_millihertz.div_ceil(1000),
            bitrate: BITRATE_BPS,
        }
    }

    pub fn session(&self) -> &ServerSession {
        &self.session
    }

    pub fn is_link_up(&self) -> bool {
        self.state.link_up.load(Ordering::Relaxed)
    }

    /// Whether the next frame of `eye` must be a keyframe. Clears the
    /// request.
    pub fn take_keyframe_request(&self, eye: Eye) -> bool {
        self.state.keyframe_wanted[eye as usize].swap(false, Ordering::Relaxed)
    }

    /// `server_ns` on the headset's clock, or unchanged before the first
    /// clock sync.
    pub fn to_xr_time(&self, server_ns: u64) -> i64 {
        self.session
            .clock_offset()
            .map_or(server_ns.cast_signed(), |clock| clock.to_xr_time(server_ns))
    }

    pub fn telemetry(&self) -> MutexGuard<'_, Telemetry> {
        self.state.telemetry()
    }

    /// Marks the shutdown as Monado's, before the stream is dropped.
    pub fn end(&self) {
        self.state.ending.store(true, Ordering::Relaxed);
    }
}

impl StreamState {
    fn telemetry(&self) -> MutexGuard<'_, Telemetry> {
        self.telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The headset's eye size, rounded down to even sizes for the encoder, at
/// 90 Hz.
fn stream_config(hello: &Hello) -> StreamConfig {
    let reported = hello.view_size;
    let size = if reported.width == 0 || reported.height == 0 {
        DEFAULT_EYE_SIZE
    } else {
        reported
    };
    StreamConfig {
        eye_width: u32::from(size.width & !1),
        eye_height: u32::from(size.height & !1),
        refresh_millihertz: REFRESH_MILLIHERTZ,
    }
}

/// H.265 at a fixed bitrate.
fn settings(config: &StreamConfig) -> Settings {
    Settings {
        codec: Some(Codec::H265),
        view_size: Some(ViewSize {
            width: u16::try_from(config.eye_width).unwrap_or(u16::MAX),
            height: u16::try_from(config.eye_height).unwrap_or(u16::MAX),
        }),
        refresh_millihertz: Some(config.refresh_millihertz),
        bitrate_bps: Some(BITRATE_BPS),
        bitrate_mode: Some(BitrateMode::Fixed),
    }
}

fn handle_events(
    events: &Receiver<ServerEvent>,
    session: &Weak<ServerSession>,
    state: &StreamState,
) {
    loop {
        match events.recv_timeout(IDLE_POLL) {
            Ok(event) => {
                if handle_event(event, session, state).is_break() {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        state.telemetry().report_if_due(monotonic_ns());
    }
}

/// Applies one event. Breaks once the session has closed.
fn handle_event(
    event: ServerEvent,
    session: &Weak<ServerSession>,
    state: &StreamState,
) -> ControlFlow<()> {
    let clock = || session.upgrade().and_then(|session| session.clock_offset());
    match event {
        ServerEvent::Input(InputRecord::HeadPose(head)) => {
            // Samples before the first clock sync cannot be placed in time.
            if let Some(clock) = clock() {
                let at_ns = clock.to_server_ns(head.time).cast_signed();
                HEAD_POSES
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(at_ns, &head.pose);
            }
        }
        ServerEvent::Feedback(FeedbackRecord::FrameTimes(times)) => {
            if let (Some(eye), Some(clock)) = (Eye::from_stream(times.stream), clock()) {
                state.telemetry().record_client(
                    eye,
                    times.frame_index,
                    client_times(&times, clock),
                );
            }
        }
        ServerEvent::IdrRequested { eye, frame_index } => {
            info!("{eye:?} eye asked for a keyframe after frame {frame_index:?}");
            state.keyframe_wanted[eye as usize].store(true, Ordering::Relaxed);
        }
        ServerEvent::LinkLost => {
            info!("link lost; pausing encoding until the headset resumes");
            state.link_up.store(false, Ordering::Relaxed);
        }
        ServerEvent::Resumed => {
            info!("headset resumed");
            for wanted in &state.keyframe_wanted {
                wanted.store(true, Ordering::Relaxed);
            }
            state.link_up.store(true, Ordering::Relaxed);
        }
        ServerEvent::Closed(cause) => {
            state.link_up.store(false, Ordering::Relaxed);
            if !state.ending.load(Ordering::Relaxed) {
                info!("stream closed ({cause:?}); stopping the session");
                stop_monado();
            }
            return ControlFlow::Break(());
        }
        ServerEvent::Input(_) | ServerEvent::Feedback(_) | ServerEvent::SettingsRequested(_) => {}
    }
    ControlFlow::Continue(())
}

fn client_times(times: &FrameTimes, clock: ClockOffset) -> ClientTimes {
    let server_ns = |stage: Option<NonZeroI64>| stage.map(|time| clock.to_server_ns(time.get()));
    ClientTimes {
        received_ns: server_ns(times.reassembled),
        decode_start_ns: server_ns(times.decode_start),
        decode_end_ns: server_ns(times.decode_end),
    }
}

/// Asks Monado's IPC main loop to shut down: its SIGTERM handler sets a flag
/// that the loop polls.
fn stop_monado() {
    if let Err(error) = kill(Pid::this(), Signal::SIGTERM) {
        warn!("cannot stop the session with SIGTERM: {error}");
    }
}

#[cfg(test)]
mod tests {
    use kestrel_proto::control::ProtocolVersion;

    use super::*;

    fn hello(width: u16, height: u16) -> Hello {
        Hello {
            version: ProtocolVersion { major: 0, minor: 0 },
            capabilities: Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::REED_SOLOMON_GF8,
                tracking: TrackingSet::empty(),
            },
            device_name: None,
            view_size: ViewSize { width, height },
            refresh_rates_millihertz: vec![72_000, 90_000],
        }
    }

    #[test]
    fn stream_follows_the_headset_eye_size_rounded_to_even() {
        let config = stream_config(&hello(2161, 2160));
        assert_eq!(
            config,
            StreamConfig {
                eye_width: 2160,
                eye_height: 2160,
                refresh_millihertz: 90_000,
            }
        );
        assert_eq!(
            settings(&config),
            Settings {
                codec: Some(Codec::H265),
                view_size: Some(ViewSize {
                    width: 2160,
                    height: 2160
                }),
                refresh_millihertz: Some(90_000),
                bitrate_bps: Some(50_000_000),
                bitrate_mode: Some(BitrateMode::Fixed),
            }
        );
    }

    #[test]
    fn missing_eye_size_falls_back_to_quest_2() {
        let config = stream_config(&hello(0, 1920));
        assert_eq!((config.eye_width, config.eye_height), (1832, 1920));
    }
}
