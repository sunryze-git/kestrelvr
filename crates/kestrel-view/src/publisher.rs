//! The `kestrelvr.view` node.
//!
//! The producer writes a frame into a slot and publishes it. The loop
//! thread then triggers a graph cycle, since the node drives its own
//! graph, and copies the newest published slot into a PipeWire buffer. The
//! two threads share the slots, the newest frame's mark and the negotiated
//! format. Neither thread ever holds the mark's lock while acquiring a
//! slot's lock.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::properties::properties;
use pw::spa::param::ParamType;
use pw::spa::utils::{Direction, Fraction};
use pw::stream::{Stream, StreamFlags, StreamRc, StreamState};

use crate::format::{self, Negotiated};
use crate::thread::LoopThread;
use crate::{Error, MIN_SIZE, NODE_DESCRIPTION, NODE_NAME, Size};

/// What the publisher offers.
#[derive(Debug, Clone, Copy)]
pub struct PublisherConfig {
    /// The largest frame a consumer may ask for, usually the eye image's
    /// size.
    pub max_size: Size,
}

/// The `kestrelvr.view` node. Its thread runs a PipeWire main loop; the
/// node goes away when this drops.
pub struct Publisher<S> {
    shared: Arc<Shared<S>>,
    producer: Mutex<Producer>,
    thread: LoopThread,
}

impl<S> std::fmt::Debug for Publisher<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Publisher")
            .field("slots", &self.shared.slots.len())
            .field("streaming", &self.shared.streaming.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<S: AsRef<[u8]> + Send + 'static> Publisher<S> {
    /// Creates the node. `slots` hold the frames: at least 2. Each must hold
    /// `size.bytes()` for any size it is handed in a [`Request`]; the
    /// caller grows a slot when a request's size needs it (see
    /// [`Request::slot_mut`]).
    ///
    /// # Errors
    ///
    /// Fails with fewer than 2 slots, or if PipeWire is not running or
    /// refuses the stream.
    pub fn start(config: PublisherConfig, slots: Vec<S>) -> Result<Self, Error> {
        if slots.len() < 2 {
            return Err(Error::TooFewSlots(slots.len()));
        }
        let max_size = Size {
            width: config.max_size.width.max(MIN_SIZE.width),
            height: config.max_size.height.max(MIN_SIZE.height),
        };
        let producer = Mutex::new(Producer {
            last_slot: slots.len() - 1,
            sequence: 0,
            pacer: Pacer::default(),
        });
        let shared = Arc::new(Shared {
            slots: slots.into_iter().map(Mutex::new).collect(),
            ready: Mutex::new(None),
            format: Mutex::new(None),
            streaming: AtomicBool::new(false),
        });
        let thread = LoopThread::start(
            "kestrel-view",
            {
                let shared = Arc::clone(&shared);
                move |_, core| build_stream(core, shared, max_size)
            },
            |(stream, _): &(StreamRc, _)| {
                if let Err(error) = stream.trigger_process() {
                    tracing::debug!("cannot trigger a VR View frame: {error}");
                }
            },
        )?;
        Ok(Self {
            shared,
            producer,
            thread,
        })
    }

    /// A slot to write the next frame into, while a consumer streams, the
    /// negotiated frame interval has passed and a slot is free. It only
    /// try-locks the format, the producer state and the slots, so it never
    /// waits for the loop thread to copy a frame.
    #[must_use]
    pub fn request(&self) -> Option<Request<'_, S>> {
        if !self.is_streaming() {
            return None;
        }
        let negotiated = (*self.shared.format.try_lock().ok()?)?;
        let producer = self.producer.try_lock().ok()?;
        let interval = frame_interval(negotiated.max_framerate);
        if !producer.pacer.is_due(Instant::now(), interval) {
            return None;
        }
        for index in slot_order(producer.last_slot, self.shared.slots.len()) {
            let Ok(slot) = self.shared.slots[index].try_lock() else {
                continue;
            };
            let mut ready = lock(&self.shared.ready);
            if ready.is_some_and(|frame| frame.slot == index) {
                *ready = None;
            }
            drop(ready);
            return Some(Request {
                thread: &self.thread,
                ready: &self.shared.ready,
                producer,
                slot,
                index,
                size: negotiated.size,
                interval,
            });
        }
        None
    }

    /// Whether a consumer streams.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.shared.streaming.load(Ordering::Acquire)
    }
}

/// A slot to write the next frame into, from [`Publisher::request`].
pub struct Request<'a, S> {
    thread: &'a LoopThread,
    ready: &'a Mutex<Option<ReadyFrame>>,
    producer: MutexGuard<'a, Producer>,
    slot: MutexGuard<'a, S>,
    index: usize,
    size: Size,
    interval: Duration,
}

impl<S> std::fmt::Debug for Request<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("slot", &self.index)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl<S> Request<'_, S> {
    /// The negotiated frame size.
    #[must_use]
    pub fn size(&self) -> Size {
        self.size
    }

    /// The slot, to write the frame into or to grow it to `size().bytes()`.
    pub fn slot_mut(&mut self) -> &mut S {
        &mut self.slot
    }

    /// Hands the slot's first `size().bytes()` to the node as the newest
    /// frame. Dropping a request without publishing sends nothing.
    pub fn publish(self) {
        let Self {
            thread,
            ready,
            mut producer,
            slot,
            index,
            size,
            interval,
        } = self;
        producer.sequence += 1;
        producer.last_slot = index;
        producer.pacer.published(Instant::now(), interval);
        // Release the slot before exposing it in `ready` so the PipeWire loop
        // thread never hits `try_lock` contention on a newly published frame.
        // Holding `producer` until `ready` is written prevents another producer
        // request from reusing the slot in between.
        drop(slot);
        *lock(ready) = Some(ReadyFrame {
            slot: index,
            size,
            sequence: producer.sequence,
        });
        drop(producer);
        thread.wake();
    }
}

/// What the producer and the loop thread share.
struct Shared<S> {
    slots: Vec<Mutex<S>>,
    /// The newest published frame. Cleared when the producer takes its
    /// slot again.
    ready: Mutex<Option<ReadyFrame>>,
    /// The format a consumer negotiated, `None` while there is none.
    format: Mutex<Option<Negotiated>>,
    streaming: AtomicBool,
}

/// A published frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReadyFrame {
    slot: usize,
    size: Size,
    sequence: u64,
}

/// The producer's side: which slot it published last and when the next
/// frame is due.
#[derive(Debug)]
struct Producer {
    last_slot: usize,
    sequence: u64,
    pacer: Pacer,
}

/// The loop thread's side.
struct Sender<S> {
    shared: Arc<Shared<S>>,
    /// Thread-local mirror of the negotiated size so `send_ready_frame` does
    /// not contend on `shared.format`.
    format_size: Option<Size>,
    last_sent: u64,
}

fn build_stream<S: AsRef<[u8]> + Send + 'static>(
    core: &pw::core::CoreRc,
    shared: Arc<Shared<S>>,
    max_size: Size,
) -> Result<(StreamRc, pw::stream::StreamListener<Sender<S>>), Error> {
    let stream = StreamRc::new(
        core.clone(),
        NODE_DESCRIPTION,
        properties! {
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::NODE_NAME => NODE_NAME,
            *pw::keys::NODE_DESCRIPTION => NODE_DESCRIPTION,
        },
    )?;
    let listener = stream
        .add_local_listener_with_user_data(Sender {
            shared,
            format_size: None,
            last_sent: 0,
        })
        .state_changed(|_, sender, old, new| {
            match &new {
                StreamState::Error(error) => tracing::warn!("the VR View's node failed: {error}"),
                new => tracing::debug!("the VR View's node went from {old:?} to {new:?}"),
            }
            sender
                .shared
                .streaming
                .store(new == StreamState::Streaming, Ordering::Release);
        })
        .param_changed(|stream, sender, id, param| {
            if id == ParamType::Format.as_raw() {
                format_changed(stream, sender, param);
            }
        })
        .process(|stream, sender| send_ready_frame(stream, sender))
        .register()?;
    let formats = format::publisher_formats(max_size)?;
    stream.connect(
        Direction::Output,
        None,
        StreamFlags::DRIVER | StreamFlags::MAP_BUFFERS,
        &mut formats
            .iter()
            .map(|bytes| format::pod(bytes))
            .collect::<Result<Vec<_>, _>>()?,
    )?;
    Ok((stream, listener))
}

fn format_changed<S>(stream: &Stream, sender: &mut Sender<S>, param: Option<&pw::spa::pod::Pod>) {
    let negotiated = match param.map(Negotiated::parse) {
        None => None,
        Some(Ok(negotiated)) => Some(negotiated),
        Some(Err(error)) => {
            tracing::warn!("the VR View's consumer sent a format it cannot use: {error}");
            None
        }
    };
    sender.format_size = negotiated.map(|format| format.size);
    *lock(&sender.shared.format) = negotiated;
    let Some(negotiated) = negotiated else {
        return;
    };
    tracing::debug!(
        "the VR View streams {}x{} at up to {}/{} frames per second",
        negotiated.size.width,
        negotiated.size.height,
        negotiated.max_framerate.num,
        negotiated.max_framerate.denom
    );
    let result = format::buffers(negotiated.size).and_then(|buffers| {
        stream.update_params(&mut [format::pod(&buffers)?])?;
        Ok(())
    });
    if let Err(error) = result {
        tracing::warn!("cannot set the VR View's buffers: {error}");
    }
}

/// Copies the newest published frame into a buffer, if it was not sent yet
/// and a buffer is free.
fn send_ready_frame<S: AsRef<[u8]>>(stream: &Stream, sender: &mut Sender<S>) {
    let shared = &*sender.shared;
    let Some(frame) = *lock(&shared.ready) else {
        return;
    };
    if frame.sequence <= sender.last_sent || sender.format_size != Some(frame.size) {
        return;
    }
    let Ok(slot) = shared.slots[frame.slot].try_lock() else {
        return;
    };
    if *lock(&shared.ready) != Some(frame) {
        return;
    }
    let Some(pixels) = slot.as_ref().get(..frame.size.bytes()) else {
        tracing::debug!("a VR View slot is smaller than its frame");
        return;
    };
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let written = data
        .data()
        .and_then(|out| out.get_mut(..pixels.len()))
        .map(|out| out.copy_from_slice(pixels))
        .is_some();
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = i32::try_from(frame.size.stride()).unwrap_or(0);
    *chunk.size_mut() = if written {
        u32::try_from(pixels.len()).unwrap_or(0)
    } else {
        0
    };
    if written {
        sender.last_sent = frame.sequence;
    }
}

/// The slots to try for the next frame: each once, starting after the one
/// published last.
fn slot_order(last_slot: usize, count: usize) -> impl Iterator<Item = usize> {
    (1..=count).map(move |offset| (last_slot + offset) % count)
}

/// The shortest time between frames at `max_framerate`. Zero for an
/// unlimited rate.
fn frame_interval(max_framerate: Fraction) -> Duration {
    if max_framerate.num == 0 {
        return Duration::ZERO;
    }
    Duration::from_nanos(
        u64::from(max_framerate.denom) * 1_000_000_000 / u64::from(max_framerate.num),
    )
}

/// Spaces published frames to an interval on average.
///
/// Frames are due on a grid one interval apart, so a 90 Hz producer at a
/// 60 Hz maximum sends two of every three frames instead of every other
/// one. A frame counts as due up to a quarter interval early, because the
/// producer's frame times jitter, and the grid never falls more than half
/// an interval behind the last frame, so a stalled producer sends no burst
/// when it resumes.
#[derive(Debug, Default)]
struct Pacer {
    due: Option<Instant>,
}

impl Pacer {
    fn is_due(&self, now: Instant, interval: Duration) -> bool {
        self.due.is_none_or(|due| now + interval / 4 >= due)
    }

    fn published(&mut self, now: Instant, interval: Duration) {
        let earliest = now + interval / 2;
        self.due = Some(
            self.due
                .map_or(now + interval, |due| (due + interval).max(earliest)),
        );
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_tried_after_the_last_published_one() {
        assert_eq!(slot_order(0, 3).collect::<Vec<_>>(), [1, 2, 0]);
        assert_eq!(slot_order(2, 3).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(slot_order(1, 2).collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn the_frame_interval_follows_the_maximum_frame_rate() {
        assert_eq!(
            frame_interval(Fraction { num: 60, denom: 1 }),
            Duration::from_nanos(16_666_666)
        );
        assert_eq!(
            frame_interval(Fraction {
                num: 30000,
                denom: 1001
            }),
            Duration::from_nanos(33_366_666)
        );
        assert_eq!(
            frame_interval(Fraction { num: 0, denom: 1 }),
            Duration::ZERO
        );
    }

    /// The frames a producer at `producer_hz` publishes in one second at a
    /// maximum of `max_hz`.
    fn paced_frames(producer_hz: u32, max_hz: u32) -> usize {
        let start = Instant::now();
        let interval = frame_interval(Fraction {
            num: max_hz,
            denom: 1,
        });
        let mut pacer = Pacer::default();
        let mut published = 0;
        for frame in 0..producer_hz {
            let now = start + Duration::from_secs(1) * frame / producer_hz;
            if pacer.is_due(now, interval) {
                pacer.published(now, interval);
                published += 1;
            }
        }
        published
    }

    #[test]
    fn the_pacer_keeps_to_the_maximum_frame_rate() {
        assert_eq!(paced_frames(90, 60), 60);
        assert_eq!(paced_frames(120, 60), 60);
        assert_eq!(paced_frames(72, 60), 60);
        assert_eq!(paced_frames(90, 30), 30);
        assert_eq!(paced_frames(45, 60), 45);
    }

    #[test]
    fn the_pacer_sends_no_burst_after_a_stall() {
        let start = Instant::now();
        let interval = Duration::from_millis(10);
        let mut pacer = Pacer::default();
        pacer.published(start, interval);
        let resumed = start + Duration::from_secs(1);
        assert!(pacer.is_due(resumed, interval));
        pacer.published(resumed, interval);
        assert!(!pacer.is_due(resumed + Duration::from_millis(1), interval));
        assert!(pacer.is_due(resumed + Duration::from_millis(5), interval));
    }
}
