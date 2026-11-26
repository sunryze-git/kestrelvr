//! The AAudio streams.
//!
//! Each stream belongs to a thread of its own, which opens it and reopens
//! it when AAudio reports an error such as a disconnected device. AAudio
//! forbids stopping, closing or reopening a stream from its error callback,
//! so the callback only tells that thread. Samples move in the data
//! callback on AAudio's real-time thread, where nothing may block, allocate
//! or log.

use std::ffi::{CStr, c_char};
use std::slice;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioError, AudioFormat, AudioInputPreset,
    AudioPerformanceMode, AudioSharingMode, AudioStream, AudioStreamBuilder,
    AudioStreamErrorCallback, AudioUsage, Clockid,
};

use super::stream_time::{self, FrameTime};
use crate::{CHANNELS, Error, Playout, SAMPLE_RATE, frames_to_ns, pull_from};

/// How often a stream that failed is opened again.
const RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Frames of a mono capture buffer converted to stereo at a time, with
/// room allocated before the stream starts.
const STEREO_FRAMES: usize = 8192;

/// The permission an app needs to record audio.
const RECORD_AUDIO: &CStr = c"android.permission.RECORD_AUDIO";

/// Results of `APermissionManager_checkPermission`, from
/// `<android/permission_manager.h>`.
const PERMISSION_MANAGER_PERMISSION_GRANTED: i32 = 0;
const PERMISSION_MANAGER_PERMISSION_DENIED: i32 = -1;
const PERMISSION_MANAGER_STATUS_OK: i32 = 0;

// In libandroid from API level 31. The `ndk` crate does not wrap it.
#[link(name = "android")]
unsafe extern "C" {
    fn APermissionManager_checkPermission(
        permission: *const c_char,
        pid: libc::pid_t,
        uid: libc::uid_t,
        out_result: *mut i32,
    ) -> i32;
}

/// The headset's playback stream: plays what a [`Playout`] produces on the
/// default output device. Dropping it closes the stream.
#[derive(Debug)]
pub struct Playback {
    _running: Running,
    output_delay_ns: Arc<AtomicI64>,
}

impl Playback {
    /// Starts playing `playout` on the default output, in AAudio's
    /// low-latency mode. It asks for an exclusive stream and takes a shared
    /// one if that fails.
    ///
    /// # Errors
    ///
    /// Fails if AAudio opens no stream of 48 kHz stereo `f32` samples or
    /// does not start it.
    pub fn start(playout: Arc<Mutex<Playout>>) -> Result<Self, Error> {
        let delay = Arc::new(AtomicI64::new(0));
        let shared_delay = Arc::clone(&delay);
        let running = Running::start("kestrel-audio-out", move |on_error| {
            open_playback(&playout, &shared_delay, on_error)
        })?;
        Ok(Self {
            _running: running,
            output_delay_ns: delay,
        })
    }

    /// How long a sample written now takes to reach the output device, from
    /// AAudio's last timestamp, in nanoseconds.
    #[must_use]
    pub fn output_delay_ns(&self) -> i64 {
        self.output_delay_ns.load(Ordering::Relaxed)
    }
}

/// The headset's microphone: a capture stream on the default input
/// device. Dropping it closes the stream.
#[derive(Debug)]
pub struct Capture {
    _running: Running,
    input_delay_ns: Arc<AtomicI64>,
}

impl Capture {
    /// Starts recording the default input with the voice communication
    /// preset. `on_samples` runs on AAudio's data thread with each buffer
    /// of interleaved stereo samples at 48 kHz and when its first sample
    /// was captured, on `CLOCK_MONOTONIC` in nanoseconds. A mono input
    /// fills both channels. It must not block, allocate or log.
    ///
    /// The app needs the `android.permission.RECORD_AUDIO` runtime
    /// permission, which the caller requests from the user beforehand.
    ///
    /// # Errors
    ///
    /// [`Error::MicrophonePermission`] if the app lacks that permission.
    /// Fails if AAudio opens no input stream of 48 kHz `f32` samples or
    /// does not start it.
    pub fn start(on_samples: impl FnMut(&[f32], u64) + Send + 'static) -> Result<Self, Error> {
        check_record_permission()?;
        let delay = Arc::new(AtomicI64::new(0));
        let shared_delay = Arc::clone(&delay);
        let on_samples = Arc::new(Mutex::new(on_samples));
        let running = Running::start("kestrel-audio-mic", move |on_error| {
            open_capture(&on_samples, &shared_delay, on_error)
        })?;
        Ok(Self {
            _running: running,
            input_delay_ns: delay,
        })
    }

    /// How long ago a sample that reaches the stream now was captured, from
    /// AAudio's last timestamp, in nanoseconds.
    #[must_use]
    pub fn input_delay_ns(&self) -> i64 {
        self.input_delay_ns.load(Ordering::Relaxed)
    }
}

/// Makes the error callback of the next stream.
type ErrorCallbacks<'a> = &'a dyn Fn() -> AudioStreamErrorCallback;

fn open_playback(
    playout: &Arc<Mutex<Playout>>,
    delay: &Arc<AtomicI64>,
    on_error: ErrorCallbacks<'_>,
) -> Result<AudioStream, Error> {
    let open = |sharing| {
        let mut fill = pull_from(Arc::clone(playout));
        let delay = Arc::clone(delay);
        let configured = builder(AudioDirection::Output, CHANNELS)?
            .sharing_mode(sharing)
            .usage(AudioUsage::Game)
            .data_callback(Box::new(move |stream, data, frames| {
                let frames = usize::try_from(frames).unwrap_or(0);
                // SAFETY: AAudio passes a buffer of `frames` frames in the
                // stream's format, which `open_checked` confirmed as
                // `CHANNELS` interleaved `f32` samples per frame.
                let samples =
                    unsafe { slice::from_raw_parts_mut(data.cast::<f32>(), frames * CHANNELS) };
                samples.fill(0.0);
                let now_ns = monotonic_ns();
                let output_delay = stream_time::output_delay_ns(
                    timestamp(stream),
                    stream.frames_written(),
                    i64::from(stream.buffer_size_in_frames()),
                    now_ns,
                );
                delay.store(output_delay, Ordering::Relaxed);
                fill(samples, u64::try_from(now_ns + output_delay).unwrap_or(0));
                AudioCallbackResult::Continue
            }))
            .error_callback(on_error());
        open_checked(configured, CHANNELS)
    };
    open(AudioSharingMode::Exclusive).or_else(|error| {
        tracing::debug!("no exclusive AAudio output ({error}); asking for a shared one");
        open(AudioSharingMode::Shared)
    })
}

fn open_capture<F>(
    on_samples: &Arc<Mutex<F>>,
    delay: &Arc<AtomicI64>,
    on_error: ErrorCallbacks<'_>,
) -> Result<AudioStream, Error>
where
    F: FnMut(&[f32], u64) + Send + 'static,
{
    let open = |channels: usize| {
        let on_samples = Arc::clone(on_samples);
        let delay = Arc::clone(delay);
        let mut stereo = vec![0.0; STEREO_FRAMES * CHANNELS];
        let mut first_read_frame = stream_time::FirstReadFrame::default();
        // The voice communication preset asks Android for echo
        // cancellation and noise suppression. Input effects do not run on
        // exclusive (MMAP) streams, so capture stays shared. Whether the
        // Quest applies them is not tested.
        let configured = builder(AudioDirection::Input, channels)?
            .sharing_mode(AudioSharingMode::Shared)
            .input_preset(AudioInputPreset::VoiceCommunication)
            .data_callback(Box::new(move |stream, data, frames| {
                let frame_count = usize::try_from(frames).unwrap_or(0);
                // SAFETY: AAudio passes a buffer of `frames` frames in the
                // stream's format, which `open_checked` confirmed as
                // `channels` interleaved `f32` samples per frame.
                let input = unsafe {
                    slice::from_raw_parts(data.cast::<f32>().cast_const(), frame_count * channels)
                };
                let now_ns = monotonic_ns();
                let input_delay = stream_time::input_delay_ns(
                    timestamp(stream),
                    first_read_frame.of(stream.frames_read(), i64::from(frames)),
                    i64::from(frames),
                    now_ns,
                );
                delay.store(input_delay, Ordering::Relaxed);
                let captured_ns = u64::try_from(now_ns - input_delay).unwrap_or(0);
                let mut on_samples = match on_samples.try_lock() {
                    Ok(on_samples) => on_samples,
                    Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                    // Only one stream exists at a time, so nothing else
                    // holds the lock.
                    Err(TryLockError::WouldBlock) => return AudioCallbackResult::Continue,
                };
                if channels == CHANNELS {
                    on_samples(input, captured_ns);
                } else {
                    let mut converted = 0;
                    for chunk in input.chunks(STEREO_FRAMES * channels) {
                        let frames = stream_time::to_stereo(chunk, channels, &mut stereo);
                        on_samples(
                            &stereo[..frames * CHANNELS],
                            captured_ns + frames_to_ns(converted),
                        );
                        converted += frames as u64;
                    }
                }
                AudioCallbackResult::Continue
            }))
            .error_callback(on_error());
        open_checked(configured, channels)
    };
    open(CHANNELS).or_else(|error| {
        tracing::debug!("no stereo AAudio input ({error}); asking for mono");
        open(1)
    })
}

/// A stream builder for 48 kHz `f32` samples in `channels` channels and
/// low latency.
fn builder(direction: AudioDirection, channels: usize) -> Result<AudioStreamBuilder, Error> {
    Ok(AudioStreamBuilder::new()?
        .direction(direction)
        .sample_rate(SAMPLE_RATE.cast_signed())
        .channel_count(i32::try_from(channels).unwrap_or(i32::MAX))
        .format(AudioFormat::PCM_Float)
        .performance_mode(AudioPerformanceMode::LowLatency))
}

/// Opens `builder`'s stream and checks that it has the sample rate, format
/// and channel count the data callbacks rely on.
fn open_checked(builder: AudioStreamBuilder, channels: usize) -> Result<AudioStream, Error> {
    let stream = builder.open_stream()?;
    let format = (
        stream.sample_rate(),
        stream.format(),
        usize::try_from(stream.channel_count()),
    );
    if format
        != (
            SAMPLE_RATE.cast_signed(),
            AudioFormat::PCM_Float,
            Ok(channels),
        )
    {
        return Err(Error::AAudio(format!(
            "the stream has {} Hz, {:?} samples and {} channels instead of {SAMPLE_RATE} Hz, \
             f32 samples and {channels} channels",
            stream.sample_rate(),
            stream.format(),
            stream.channel_count()
        )));
    }
    Ok(stream)
}

/// The stream's last timestamp, if AAudio has one yet.
fn timestamp(stream: &AudioStream) -> Option<FrameTime> {
    stream
        .timestamp(Clockid::Monotonic)
        .ok()
        .map(|timestamp| FrameTime {
            frame: timestamp.frame_position,
            time_ns: timestamp.time_nanoseconds,
        })
}

fn monotonic_ns() -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid `timespec` to write, and `CLOCK_MONOTONIC`
    // always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) };
    time.tv_sec * 1_000_000_000 + time.tv_nsec
}

/// Fails with [`Error::MicrophonePermission`] if the app may not record
/// audio, so that the error names the permission instead of whatever AAudio
/// returns for the input stream.
fn check_record_permission() -> Result<(), Error> {
    let mut result = PERMISSION_MANAGER_PERMISSION_DENIED;
    // SAFETY: the permission name is a NUL-terminated string that outlives
    // the call, and `result` is a valid `i32` to write. `getpid` and
    // `getuid` cannot fail.
    let status = unsafe {
        APermissionManager_checkPermission(
            RECORD_AUDIO.as_ptr(),
            libc::getpid(),
            libc::getuid(),
            &raw mut result,
        )
    };
    if status != PERMISSION_MANAGER_STATUS_OK {
        tracing::warn!(
            "cannot check the microphone permission (status {status}); opening the microphone anyway"
        );
        return Ok(());
    }
    if result == PERMISSION_MANAGER_PERMISSION_GRANTED {
        Ok(())
    } else {
        Err(Error::MicrophonePermission)
    }
}

/// What a stream's thread hears.
enum Event {
    /// AAudio reported `error` on the stream opened as `generation`.
    Failed {
        generation: u64,
        error: AudioError,
    },
    Stop,
}

/// A thread that holds an AAudio stream open until dropped.
struct Running {
    events: Sender<Event>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running").finish_non_exhaustive()
    }
}

impl Running {
    /// Starts a thread named `name` that opens a stream with `open` and
    /// starts it. `open` gets what makes the stream's error callback.
    /// Returns once the first stream runs, or with the error that kept it
    /// from running.
    fn start(
        name: &str,
        open: impl FnMut(ErrorCallbacks<'_>) -> Result<AudioStream, Error> + Send + 'static,
    ) -> Result<Self, Error> {
        let (events, received) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let mut opener = Opener {
            open,
            failures: events.clone(),
            generation: 0,
        };
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || match opener.open_started() {
                Ok(stream) => {
                    let _ = ready.send(Ok(()));
                    opener.keep_open(stream, &received);
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            })
            .map_err(|error| Error::AAudio(format!("cannot start a thread: {error}")))?;
        match started.recv() {
            Ok(Ok(())) => Ok(Self {
                events,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::AAudio("the audio thread stopped".into()))
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.events.send(Event::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Opens the streams of one [`Running`] and tells apart the errors of each
/// stream it opened.
struct Opener<O> {
    open: O,
    failures: Sender<Event>,
    generation: u64,
}

impl<O> Opener<O>
where
    O: FnMut(ErrorCallbacks<'_>) -> Result<AudioStream, Error>,
{
    fn open_started(&mut self) -> Result<AudioStream, Error> {
        self.generation += 1;
        let generation = self.generation;
        let failures = self.failures.clone();
        let on_error = move || -> AudioStreamErrorCallback {
            let failures = failures.clone();
            Box::new(move |_, error| {
                let _ = failures.send(Event::Failed { generation, error });
            })
        };
        let stream = (self.open)(&on_error)?;
        stream.request_start()?;
        tracing::info!(
            direction = ?stream.direction(),
            sharing = ?stream.sharing_mode(),
            performance = ?stream.performance_mode(),
            burst_frames = stream.frames_per_burst(),
            buffer_frames = stream.buffer_size_in_frames(),
            "AAudio stream started"
        );
        Ok(stream)
    }

    /// Keeps a stream running until [`Event::Stop`], opening a new one
    /// whenever the current one fails.
    fn keep_open(&mut self, stream: AudioStream, events: &Receiver<Event>) {
        let mut stream = Some(stream);
        let mut reopen_at = Instant::now();
        loop {
            let event = if stream.is_some() {
                events.recv().unwrap_or(Event::Stop)
            } else {
                match events.recv_timeout(reopen_at.saturating_duration_since(Instant::now())) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => {
                        match self.open_started() {
                            Ok(reopened) => stream = Some(reopened),
                            Err(error) => {
                                tracing::debug!(
                                    "cannot reopen the AAudio stream: {error}; trying again in {} ms",
                                    RETRY_INTERVAL.as_millis()
                                );
                                reopen_at = Instant::now() + RETRY_INTERVAL;
                            }
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => Event::Stop,
                }
            };
            match event {
                Event::Stop => break,
                Event::Failed { generation, error } if generation == self.generation => {
                    if let Some(failed) = stream.take() {
                        tracing::warn!("the AAudio stream failed ({error:?}); reopening it");
                        close(failed);
                        reopen_at = Instant::now();
                    }
                }
                Event::Failed { .. } => {}
            }
        }
        if let Some(stream) = stream {
            close(stream);
        }
    }
}

/// Stops and closes `stream`.
fn close(stream: AudioStream) {
    if let Err(error) = stream.request_stop() {
        tracing::debug!("cannot stop the AAudio stream: {error:?}");
    }
    drop(stream);
}

impl From<AudioError> for Error {
    fn from(error: AudioError) -> Self {
        Self::AAudio(format!("{error:?}"))
    }
}
