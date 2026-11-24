//! PipeWire devices: the virtual sink apps on the PC play into, and the
//! headset's playback stream.
//!
//! Each runs a PipeWire main loop on its own thread and moves samples on
//! PipeWire's data thread, where nothing may block, allocate or log. The sink is a stream with the `Audio/Sink` media
//! class, so it belongs to this process's PipeWire connection and
//! disappears with it, also when the process crashes.

use std::io::Cursor;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::{self, JoinHandle};

use pipewire as pw;
use pw::properties::properties;
use pw::spa::param::ParamType;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Object, Pod, Value};
use pw::spa::utils::{Direction, SpaTypes};
use pw::stream::{Stream, StreamFlags, StreamRc, StreamState};

use crate::{CHANNELS, Error, Playout, SAMPLE_RATE};

/// Node name of the session's sink, for `wpctl` and `pw-link`.
pub const SINK_NODE_NAME: &str = "kestrelvr.headset";

/// What PipeWire shows for the session's sink.
pub const SINK_DESCRIPTION: &str = "KestrelVR headset";

/// Quantum both streams ask the graph for: 5.3 ms, below one packet.
const NODE_LATENCY: &str = "256/48000";

const SAMPLE_BYTES: usize = size_of::<f32>();

/// Samples reserved for a quantum, so that the callbacks do not allocate
/// for quanta up to 8192 frames.
const RESERVED_SAMPLES: usize = 8192 * CHANNELS;

/// The "KestrelVR headset" sink. Apps play into it like into any output
/// device. Dropping it removes the sink.
#[derive(Debug)]
pub struct VirtualSink {
    _running: Running,
}

impl VirtualSink {
    /// Creates a sink with the node name `name`, shown as `description`,
    /// usually [`SINK_NODE_NAME`] and [`SINK_DESCRIPTION`]. `on_samples`
    /// runs on PipeWire's data thread with each quantum of interleaved
    /// stereo samples at 48 kHz and the time of the graph cycle that
    /// delivered it, on `CLOCK_MONOTONIC` in nanoseconds. It must not block,
    /// allocate or log.
    ///
    /// # Errors
    ///
    /// Fails if PipeWire is not running or refuses the stream.
    pub fn start(
        name: &str,
        description: &str,
        on_samples: impl FnMut(&[f32], u64) + Send + 'static,
    ) -> Result<Self, Error> {
        let (name, description) = (name.to_owned(), description.to_owned());
        let running = Running::start("kestrel-audio-sink", move |core| {
            let stream = StreamRc::new(
                core.clone(),
                &description,
                properties! {
                    *pw::keys::MEDIA_CLASS => "Audio/Sink",
                    *pw::keys::NODE_NAME => name.as_str(),
                    *pw::keys::NODE_DESCRIPTION => description.as_str(),
                    *pw::keys::NODE_LATENCY => NODE_LATENCY,
                },
            )?;
            let mut on_samples = on_samples;
            let mut samples = Vec::with_capacity(RESERVED_SAMPLES);
            let listener = stream
                .add_local_listener::<()>()
                .state_changed(|_, (), old, new| log_state(&old, &new))
                .process(move |stream, ()| {
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    let Some(data) = buffer.datas_mut().first_mut() else {
                        return;
                    };
                    let size = data.chunk().size() as usize;
                    let offset = data.chunk().offset() as usize;
                    let Some(bytes) = data.data() else {
                        return;
                    };
                    let Some(bytes) = bytes.get(offset..offset + size) else {
                        return;
                    };
                    samples.clear();
                    samples.extend(bytes.as_chunks::<SAMPLE_BYTES>().0.iter().map(|sample| {
                        f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]])
                    }));
                    let now = stream.time().map_or(0, |time| time.now());
                    on_samples(&samples, u64::try_from(now).unwrap_or(0));
                })
                .register()?;
            connect(&stream, Direction::Input, StreamFlags::empty())?;
            Ok((stream, listener))
        })?;
        Ok(Self { _running: running })
    }
}

/// The headset's playback stream: plays what a [`Playout`] produces on the
/// default output device.
#[derive(Debug)]
pub struct Playback {
    _running: Running,
    output_delay_ns: Arc<AtomicI64>,
}

impl Playback {
    /// Starts playing `playout` under the application name `name`, on the
    /// node named `target`, or on the default output.
    ///
    /// # Errors
    ///
    /// Fails if PipeWire is not running or refuses the stream.
    pub fn start(
        name: &str,
        target: Option<&str>,
        playout: Arc<Mutex<Playout>>,
    ) -> Result<Self, Error> {
        let name = name.to_owned();
        let target = target.map(str::to_owned);
        let delay = Arc::new(AtomicI64::new(0));
        let shared_delay = Arc::clone(&delay);
        let running = Running::start("kestrel-audio-out", move |core| {
            let stream = StreamRc::new(core.clone(), &name, {
                let mut properties = properties! {
                    *pw::keys::MEDIA_TYPE => "Audio",
                    *pw::keys::MEDIA_CATEGORY => "Playback",
                    *pw::keys::MEDIA_ROLE => "Game",
                    *pw::keys::APP_NAME => name.as_str(),
                    *pw::keys::NODE_LATENCY => NODE_LATENCY,
                };
                if let Some(target) = &target {
                    properties.insert(*pw::keys::TARGET_OBJECT, target.as_str());
                }
                properties
            })?;
            let mut samples = Vec::with_capacity(RESERVED_SAMPLES);
            let listener = stream
                .add_local_listener::<()>()
                .state_changed(|_, (), old, new| log_state(&old, &new))
                .process(move |stream, ()| {
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    let requested = usize::try_from(buffer.requested()).unwrap_or(0);
                    let Some(data) = buffer.datas_mut().first_mut() else {
                        return;
                    };
                    let stride = CHANNELS * SAMPLE_BYTES;
                    let Some(bytes) = data.data() else {
                        return;
                    };
                    let capacity = bytes.len() / stride;
                    let frames = if requested == 0 {
                        capacity
                    } else {
                        requested.min(capacity)
                    };
                    // What is written now plays one device delay after
                    // the cycle's start.
                    let (cycle_ns, output_delay) = stream
                        .time()
                        .map_or((0, 0), |time| (time.now(), output_delay_ns(&time)));
                    shared_delay.store(output_delay, Ordering::Relaxed);
                    let played_ns = u64::try_from(cycle_ns + output_delay).unwrap_or(0);
                    samples.clear();
                    samples.resize(frames * CHANNELS, 0.0);
                    // The network thread holds the lock only to store a
                    // packet. A cycle that finds it taken plays silence
                    // instead of waiting.
                    match playout.try_lock() {
                        Ok(mut playout) => playout.pull(&mut samples, played_ns),
                        Err(TryLockError::Poisoned(poisoned)) => {
                            poisoned.into_inner().pull(&mut samples, played_ns);
                        }
                        Err(TryLockError::WouldBlock) => {}
                    }
                    for (out, sample) in bytes
                        .as_chunks_mut::<SAMPLE_BYTES>()
                        .0
                        .iter_mut()
                        .zip(&samples)
                    {
                        out.copy_from_slice(&sample.to_le_bytes());
                    }
                    let chunk = data.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = i32::try_from(stride).unwrap_or(0);
                    *chunk.size_mut() = u32::try_from(frames * stride).unwrap_or(0);
                })
                .register()?;
            connect(&stream, Direction::Output, StreamFlags::AUTOCONNECT)?;
            Ok((stream, listener))
        })?;
        Ok(Self {
            _running: running,
            output_delay_ns: delay,
        })
    }

    /// How long a sample written now takes to reach the output device, as
    /// PipeWire last reported it, in nanoseconds.
    #[must_use]
    pub fn output_delay_ns(&self) -> i64 {
        self.output_delay_ns.load(Ordering::Relaxed)
    }
}

/// Time from writing a sample in this cycle to the device playing it: the
/// graph's delay to the device plus what the stream's resampler holds.
fn output_delay_ns(time: &pw::stream::Time) -> i64 {
    let rate = time.rate();
    let ticks_ns = if rate.denom == 0 {
        0
    } else {
        time.delay() * 1_000_000_000 * i64::from(rate.num) / i64::from(rate.denom)
    };
    let buffered = i64::try_from(time.buffered()).unwrap_or(0);
    ticks_ns + buffered * 1_000_000_000 / i64::from(SAMPLE_RATE)
}

/// A PipeWire main loop on its own thread, holding a stream.
struct Running {
    thread: Option<JoinHandle<()>>,
    quit: pw::channel::Sender<()>,
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running").finish_non_exhaustive()
    }
}

impl Running {
    /// Starts a thread named `name` that connects to PipeWire, builds a
    /// stream with `build` and runs until dropped.
    fn start<S: 'static, L: 'static>(
        name: &str,
        build: impl FnOnce(&pw::core::CoreRc) -> Result<(S, L), Error> + Send + 'static,
    ) -> Result<Self, Error> {
        let (ready, started) = mpsc::channel();
        let (quit, quit_receiver) = pw::channel::channel();
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let run = || -> Result<_, Error> {
                    pw::init();
                    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
                    let context = pw::context::ContextRc::new(&main_loop, None)?;
                    let core = context.connect_rc(None)?;
                    let held = build(&core)?;
                    Ok((main_loop, context, core, held))
                };
                match run() {
                    Ok((main_loop, _context, _core, _held)) => {
                        let quitting = main_loop.clone();
                        let _attached =
                            quit_receiver.attach(main_loop.loop_(), move |()| quitting.quit());
                        let _ = ready.send(Ok(()));
                        main_loop.run();
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })
            .map_err(|error| Error::PipeWire(format!("cannot start a thread: {error}")))?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                thread: Some(thread),
                quit,
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::PipeWire("the PipeWire thread stopped".into()))
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Connects `stream` for 48 kHz stereo `f32` samples. PipeWire converts
/// whatever the graph runs at.
fn connect(stream: &Stream, direction: Direction, flags: StreamFlags) -> Result<(), Error> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(u32::try_from(CHANNELS).unwrap_or(2));
    let mut position = [0; MAX_CHANNELS];
    position[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let format = PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &Value::Object(Object {
            type_: SpaTypes::ObjectParamFormat.as_raw(),
            id: ParamType::EnumFormat.as_raw(),
            properties: info.into(),
        }),
    )
    .map_err(|error| Error::PipeWire(format!("cannot describe the audio format: {error:?}")))?
    .0
    .into_inner();
    let format = Pod::from_bytes(&format)
        .ok_or_else(|| Error::PipeWire("cannot describe the audio format".into()))?;
    stream.connect(
        direction,
        None,
        flags | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut [format],
    )?;
    Ok(())
}

fn log_state(old: &StreamState, new: &StreamState) {
    match new {
        StreamState::Error(error) => tracing::warn!("PipeWire stream failed: {error}"),
        new => tracing::debug!("PipeWire stream went from {old:?} to {new:?}"),
    }
}

impl From<pw::Error> for Error {
    fn from(error: pw::Error) -> Self {
        Self::PipeWire(error.to_string())
    }
}
