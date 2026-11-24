//! PipeWire devices: on the PC the virtual sink apps play into and the
//! virtual source they record the headset's microphone from, on the
//! headset its playback and capture streams.
//!
//! Each runs a PipeWire main loop on its own thread and moves samples on
//! PipeWire's data thread, where nothing may block, allocate or log. The
//! sink and the source are streams with the `Audio/Sink` and `Audio/Source`
//! media classes, so they belong to this process's PipeWire connection and
//! disappear with it, also when the process crashes.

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

/// Node name of the session's microphone source.
pub const SOURCE_NODE_NAME: &str = "kestrelvr.microphone";

/// What PipeWire shows for the session's microphone source.
pub const SOURCE_DESCRIPTION: &str = "KestrelVR headset microphone";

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
                    if read_quantum(stream, &mut samples) {
                        let now = stream.time().map_or(0, |time| time.now());
                        on_samples(&samples, u64::try_from(now).unwrap_or(0));
                    }
                })
                .register()?;
            connect(&stream, Direction::Input, StreamFlags::empty())?;
            Ok((stream, listener))
        })?;
        Ok(Self { _running: running })
    }
}

/// A virtual source apps record from like from any input device. Dropping
/// it removes the source.
#[derive(Debug)]
pub struct VirtualSource {
    _running: Running,
}

impl VirtualSource {
    /// Creates a source with the node name `name`, shown as `description`,
    /// usually [`SOURCE_NODE_NAME`] and [`SOURCE_DESCRIPTION`]. `fill` runs
    /// on PipeWire's data thread for each quantum with zeroed interleaved
    /// stereo samples to fill at 48 kHz and the time of the graph cycle
    /// they enter the graph in, on `CLOCK_MONOTONIC` in nanoseconds. It must
    /// not block, allocate or log. [`pull_from`] fills from a [`Playout`].
    ///
    /// The source runs in every graph cycle, also while nothing records
    /// from it, so a jitter buffer behind it keeps its pace.
    ///
    /// # Errors
    ///
    /// Fails if PipeWire is not running or refuses the stream.
    pub fn start(
        name: &str,
        description: &str,
        fill: impl FnMut(&mut [f32], u64) + Send + 'static,
    ) -> Result<Self, Error> {
        let (name, description) = (name.to_owned(), description.to_owned());
        let running = Running::start("kestrel-audio-source", move |core| {
            let stream = StreamRc::new(
                core.clone(),
                &description,
                properties! {
                    *pw::keys::MEDIA_CLASS => "Audio/Source",
                    *pw::keys::NODE_NAME => name.as_str(),
                    *pw::keys::NODE_DESCRIPTION => description.as_str(),
                    *pw::keys::NODE_LATENCY => NODE_LATENCY,
                    *pw::keys::NODE_ALWAYS_PROCESS => "true",
                },
            )?;
            let mut fill = fill;
            let mut samples = Vec::with_capacity(RESERVED_SAMPLES);
            let listener = stream
                .add_local_listener::<()>()
                .state_changed(|_, (), old, new| log_state(&old, &new))
                .process(move |stream, ()| {
                    write_quantum(stream, &mut samples, |_| 0, &mut fill);
                })
                .register()?;
            connect(&stream, Direction::Output, StreamFlags::empty())?;
            Ok((stream, listener))
        })?;
        Ok(Self { _running: running })
    }
}

/// A [`VirtualSource`] or [`Playback`] fill that pulls from `playout`. A
/// cycle that finds the buffer locked plays silence instead of waiting; the
/// network thread holds the lock only to store a packet.
pub fn pull_from(playout: Arc<Mutex<Playout>>) -> impl FnMut(&mut [f32], u64) + Send + 'static {
    move |samples, played_ns| match playout.try_lock() {
        Ok(mut playout) => playout.pull(samples, played_ns),
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().pull(samples, played_ns),
        Err(TryLockError::WouldBlock) => {}
    }
}

/// The headset's microphone: a capture stream on the default input device.
#[derive(Debug)]
pub struct Capture {
    _running: Running,
    input_delay_ns: Arc<AtomicI64>,
}

impl Capture {
    /// Starts recording under the application name `name` from the node
    /// named `target`, or from the default input. With a `target` that
    /// does not exist, the session manager removes the stream instead of
    /// recording the default input. `on_samples` runs on
    /// PipeWire's data thread with each quantum of interleaved stereo
    /// samples at 48 kHz and when its first sample was captured, on
    /// `CLOCK_MONOTONIC` in nanoseconds: the graph cycle's time less the
    /// delay from the device that PipeWire reports. It must not block,
    /// allocate or log.
    ///
    /// # Errors
    ///
    /// Fails if PipeWire is not running or refuses the stream.
    pub fn start(
        name: &str,
        target: Option<&str>,
        on_samples: impl FnMut(&[f32], u64) + Send + 'static,
    ) -> Result<Self, Error> {
        let name = name.to_owned();
        let target = target.map(str::to_owned);
        let delay = Arc::new(AtomicI64::new(0));
        let shared_delay = Arc::clone(&delay);
        let running = Running::start("kestrel-audio-in", move |core| {
            let stream = StreamRc::new(core.clone(), &name, {
                let mut properties = properties! {
                    *pw::keys::MEDIA_TYPE => "Audio",
                    *pw::keys::MEDIA_CATEGORY => "Capture",
                    *pw::keys::MEDIA_ROLE => "Communication",
                    *pw::keys::APP_NAME => name.as_str(),
                    *pw::keys::NODE_LATENCY => NODE_LATENCY,
                };
                if let Some(target) = &target {
                    properties.insert(*pw::keys::TARGET_OBJECT, target.as_str());
                    // Without this, WirePlumber links a stream whose target
                    // does not exist to the default input: a real
                    // microphone.
                    properties.insert("node.dont-fallback", "true");
                }
                properties
            })?;
            let mut on_samples = on_samples;
            let mut samples = Vec::with_capacity(RESERVED_SAMPLES);
            let listener = stream
                .add_local_listener::<()>()
                .state_changed(|_, (), old, new| log_state(&old, &new))
                .process(move |stream, ()| {
                    let (cycle_ns, input_delay) = stream
                        .time()
                        .map_or((0, 0), |time| (time.now(), device_delay_ns(&time)));
                    shared_delay.store(input_delay, Ordering::Relaxed);
                    if read_quantum(stream, &mut samples) {
                        let captured_ns = u64::try_from(cycle_ns - input_delay).unwrap_or(0);
                        on_samples(&samples, captured_ns);
                    }
                })
                .register()?;
            connect(&stream, Direction::Input, StreamFlags::AUTOCONNECT)?;
            Ok((stream, listener))
        })?;
        Ok(Self {
            _running: running,
            input_delay_ns: delay,
        })
    }

    /// How long ago a sample that reaches the stream now was captured, as
    /// PipeWire last reported it, in nanoseconds.
    #[must_use]
    pub fn input_delay_ns(&self) -> i64 {
        self.input_delay_ns.load(Ordering::Relaxed)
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
            let mut fill = pull_from(playout);
            let listener = stream
                .add_local_listener::<()>()
                .state_changed(|_, (), old, new| log_state(&old, &new))
                .process(move |stream, ()| {
                    // What is written now plays one device delay after the
                    // cycle's start.
                    let output_delay =
                        write_quantum(stream, &mut samples, device_delay_ns, &mut fill);
                    shared_delay.store(output_delay, Ordering::Relaxed);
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

/// Copies the samples of the stream's next buffer into `samples`. Returns
/// `false` if there was no buffer.
fn read_quantum(stream: &Stream, samples: &mut Vec<f32>) -> bool {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return false;
    };
    let Some(data) = buffer.datas_mut().first_mut() else {
        return false;
    };
    let size = data.chunk().size() as usize;
    let offset = data.chunk().offset() as usize;
    let Some(bytes) = data.data() else {
        return false;
    };
    let Some(bytes) = bytes.get(offset..offset + size) else {
        return false;
    };
    samples.clear();
    samples.extend(
        bytes
            .as_chunks::<SAMPLE_BYTES>()
            .0
            .iter()
            .map(|sample| f32::from_le_bytes(*sample)),
    );
    true
}

/// Fills the stream's next buffer with `fill`, which gets the samples'
/// time: the cycle's time plus `delay_ns`. Returns that delay.
fn write_quantum(
    stream: &Stream,
    samples: &mut Vec<f32>,
    delay_ns: impl FnOnce(&pw::stream::Time) -> i64,
    fill: &mut impl FnMut(&mut [f32], u64),
) -> i64 {
    let (cycle_ns, delay) = stream
        .time()
        .map_or((0, 0), |time| (time.now(), delay_ns(&time)));
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return delay;
    };
    let requested = usize::try_from(buffer.requested()).unwrap_or(0);
    let Some(data) = buffer.datas_mut().first_mut() else {
        return delay;
    };
    let stride = CHANNELS * SAMPLE_BYTES;
    let Some(bytes) = data.data() else {
        return delay;
    };
    let capacity = bytes.len() / stride;
    let frames = if requested == 0 {
        capacity
    } else {
        requested.min(capacity)
    };
    samples.clear();
    samples.resize(frames * CHANNELS, 0.0);
    fill(samples, u64::try_from(cycle_ns + delay).unwrap_or(0));
    for (out, sample) in bytes
        .as_chunks_mut::<SAMPLE_BYTES>()
        .0
        .iter_mut()
        .zip(samples.iter())
    {
        out.copy_from_slice(&sample.to_le_bytes());
    }
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = i32::try_from(stride).unwrap_or(0);
    *chunk.size_mut() = u32::try_from(frames * stride).unwrap_or(0);
    delay
}

/// The delay between this cycle and the device: for output, from writing a
/// sample to the device playing it; for input, from the device capturing a
/// sample to the stream reading it. The graph's delay plus what the
/// stream's resampler holds.
fn device_delay_ns(time: &pw::stream::Time) -> i64 {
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
