//! One encoder thread and one sender thread per eye. Each encoder thread
//! encodes its eye of a committed frame, reports when the GPU is done with
//! the swapchain image, and hands the bitstream to its sender thread over a
//! bounded channel so GPU encoding overlaps with FEC, crypto and paced sends.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail};
use ash::vk::{self, Handle as _};
use kestrel_encode::{BitDepth, Codec, Device, EncodedFrame, Encoder, FrameType, InputImage};
use kestrel_proto::feedback;
use kestrel_proto::frame::{Foveation, FrameFlags, FrameMetadata};
use kestrel_proto::{Fov, Pose};
use kestrel_transport::{Eye, monotonic_ns};
use tracing::{error, info, warn};

use crate::ffi;
use crate::recovery::{Answer, InFlight, Recovery};
use crate::stream::{Connection, Stream};
use crate::telemetry::EyeFrame;

/// Encoded frames buffered per eye between the encoder and sender threads.
/// Capacity 1 lets frame N+1 finish encoding while frame N is still pacing
/// over UDP, while bounding queued latency under a network stall to one frame.
const SEND_QUEUE_CAPACITY: usize = 1;

/// An eye's share of a committed frame.
struct Job {
    input: InputImage,
    pose: Pose,
    fov: Fov,
    display_time_ns: u64,
    commit_ns: u64,
    /// The app ended the frame with `ALPHA_BLEND`.
    alpha_blend: bool,
}

/// The encoder and sender threads of both eyes.
#[derive(Debug)]
pub struct EyeEncoders {
    stream: Arc<Stream>,
    /// Left first.
    threads: [EyeThread; 2],
}

#[derive(Debug)]
struct EyeThread {
    /// Dropping it stops the encoder thread, which then drops its sender
    /// channel and stops the sender thread.
    jobs: Option<SyncSender<Job>>,
    /// One message per job, once the GPU has read the image.
    gpu_done: Receiver<()>,
    encode_handle: Option<JoinHandle<()>>,
    send_handle: Option<JoinHandle<()>>,
}

impl Drop for EyeThread {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(handle) = self.encode_handle.take()
            && handle.join().is_err()
        {
            warn!("an encoder thread panicked");
        }
        if let Some(handle) = self.send_handle.take()
            && handle.join().is_err()
        {
            warn!("a sender thread panicked");
        }
    }
}

fn start_eye_thread(
    eye: Eye,
    device: &Arc<Device>,
    stream: &Arc<Stream>,
    queues: usize,
) -> Result<EyeThread> {
    let (jobs, job_receiver) = mpsc::sync_channel(1);
    let (gpu_done_sender, gpu_done) = mpsc::sync_channel(1);
    let (send_jobs, send_receiver) = mpsc::sync_channel(SEND_QUEUE_CAPACITY);
    let send_handle = thread::Builder::new()
        .name(format!("kestrel-send-{eye:?}").to_lowercase())
        .spawn(move || send_loop(eye, &send_receiver))
        .context("cannot start a sender thread")?;
    let worker = Worker {
        eye,
        device: Arc::clone(device),
        queue: eye as usize % queues,
        encoder: None,
        stream: Arc::clone(stream),
        sent_to: Weak::new(),
        recovery: Arc::new(Mutex::new(Recovery::default())),
        skips_connection: false,
        gpu_done: gpu_done_sender,
        send_jobs,
    };
    let encode_handle = match thread::Builder::new()
        .name(format!("kestrel-encode-{eye:?}").to_lowercase())
        .spawn(move || worker.run(&job_receiver))
        .context("cannot start an encoder thread")
    {
        Ok(handle) => handle,
        Err(error) => {
            // `worker` was moved into the failed spawn and dropped, closing `send_jobs`.
            let _ = send_handle.join();
            return Err(error);
        }
    };
    Ok(EyeThread {
        jobs: Some(jobs),
        gpu_done,
        encode_handle: Some(encode_handle),
        send_handle: Some(send_handle),
    })
}

impl EyeEncoders {
    /// Starts an encoder thread and sender thread per eye on `device`, each
    /// encoder on its own encode queue where the device has two. A thread
    /// creates its encoder for the first headset and again for one that needs
    /// other encoder settings.
    ///
    /// # Errors
    ///
    /// Fails if a thread cannot start.
    pub fn start(device: &Arc<Device>, stream: &Arc<Stream>) -> Result<Self> {
        let queues = device.encode_queues().len();
        let [left, right] = Eye::BOTH;
        let left_thread = start_eye_thread(left, device, stream, queues)?;
        let right_thread = start_eye_thread(right, device, stream, queues)?;
        Ok(Self {
            stream: Arc::clone(stream),
            threads: [left_thread, right_thread],
        })
    }

    /// Hands both eyes to their threads and waits until the GPU has read
    /// both images. Skips the frame while no headset is reachable.
    ///
    /// # Errors
    ///
    /// Fails if an encoder thread has stopped.
    pub fn encode(&self, frame: &ffi::Frame) -> Result<()> {
        if !self.stream.is_link_up() {
            return Ok(());
        }
        let commit_ns = monotonic_ns();
        let display_time_ns = u64::try_from(frame.display_time_ns).unwrap_or(commit_ns);
        let mut sent = [false; 2];
        for ((slot, thread), eye) in sent.iter_mut().zip(&self.threads).zip(&frame.eyes) {
            let job = Job {
                input: input_image(eye),
                pose: Pose {
                    orientation: eye.pose.orientation,
                    position: eye.pose.position,
                },
                fov: Fov {
                    angle_left: eye.fov.angle_left,
                    angle_right: eye.fov.angle_right,
                    angle_up: eye.fov.angle_up,
                    angle_down: eye.fov.angle_down,
                },
                display_time_ns,
                commit_ns,
                alpha_blend: frame.alpha_blend,
            };
            *slot = thread
                .jobs
                .as_ref()
                .is_some_and(|jobs| jobs.send(job).is_ok());
        }
        // Waits for every eye that took its job, even if the other did not,
        // so that no thread still reads an image when this returns.
        let mut all_done = true;
        for (thread, was_sent) in self.threads.iter().zip(sent) {
            all_done &= was_sent && thread.gpu_done.recv().is_ok();
        }
        if !all_done {
            bail!("an encoder thread has stopped");
        }
        Ok(())
    }
}

impl Drop for EyeEncoders {
    fn drop(&mut self) {
        // Close both job channels first so both eyes stop in parallel.
        for thread in &mut self.threads {
            drop(thread.jobs.take());
        }
        for thread in &mut self.threads {
            if let Some(handle) = thread.encode_handle.take()
                && handle.join().is_err()
            {
                warn!("an encoder thread panicked");
            }
        }
        for thread in &mut self.threads {
            if let Some(handle) = thread.send_handle.take()
                && handle.join().is_err()
            {
                warn!("a sender thread panicked");
            }
        }
    }
}

pub(crate) fn input_image(eye: &ffi::EyeImage) -> InputImage {
    InputImage {
        image: vk::Image::from_raw(eye.image),
        format: vk::Format::from_raw(eye.format),
        extent: vk::Extent2D {
            width: eye.width,
            height: eye.height,
        },
        array_layer: eye.array_layer,
        layout: vk::ImageLayout::from_raw(eye.layout),
        // Monado's waiter thread has waited for the app's rendering before
        // the frame reaches the compositor.
        wait: None,
        foveation: None,
        alpha: false,
        qp_ramp: None,
    }
}

/// What a frame was encoded with, for its metadata and telemetry.
#[derive(Clone, Copy)]
struct Sent {
    foveation: Option<Foveation>,
    /// The picture's alpha band holds the frame's alpha.
    alpha_blend: bool,
    encode_start_ns: u64,
    encode_end_ns: u64,
    /// The encoder's bitrate and frame rate for the frame.
    bitrate_bps: u64,
    frame_rate: u32,
}

/// An encoded eye frame handed to the per-eye sender thread for FEC,
/// encryption and paced UDP transmission.
struct SendJob {
    connection: Arc<Connection>,
    recovery: Arc<Mutex<Recovery>>,
    ticket: InFlight,
    frame: EncodedFrame,
    pose: Pose,
    fov: Fov,
    display_time_ns: u64,
    commit_ns: u64,
    sent: Sent,
}

struct Worker {
    eye: Eye,
    device: Arc<Device>,
    /// The encoder's index in [`Device::encode_queues`].
    queue: usize,
    /// The encoder and the settings it was created with, from the first
    /// headset on.
    encoder: Option<(Encoder, kestrel_encode::Config)>,
    stream: Arc<Stream>,
    /// The connection of the last frame. A new one starts with a keyframe.
    sent_to: Weak<Connection>,
    /// The frames sent to `sent_to`, shared with the sender thread for
    /// recovery tracking. Replaced on a new connection so in-flight frames of
    /// an old connection never touch the new one's state.
    recovery: Arc<Mutex<Recovery>>,
    /// Whether no encoder could be created for `sent_to`, whose connection
    /// is ending.
    skips_connection: bool,
    gpu_done: SyncSender<()>,
    send_jobs: SyncSender<SendJob>,
}

impl Worker {
    fn run(mut self, jobs: &Receiver<Job>) {
        for job in jobs {
            let Some(connection) = self.stream.connection() else {
                let _ = self.gpu_done.send(());
                continue;
            };
            // `self.sent_to` keeps the old ArcInner allocation alive until
            // overwritten, so pointer equality uniquely identifies the same
            // connection without bumping weak refcounts on every frame.
            let new_connection = !std::ptr::eq(self.sent_to.as_ptr(), Arc::as_ptr(&connection));
            if new_connection {
                self.sent_to = Arc::downgrade(&connection);
                self.recovery = Arc::new(Mutex::new(Recovery::default()));
                self.skips_connection = self
                    .follow_connection(&connection)
                    .inspect_err(|error| {
                        error!("{error:#}; ending the headset's connection");
                        connection.encoder_failed(self.eye);
                    })
                    .is_err();
            }
            let Some((encoder, _)) = self.encoder.as_mut().filter(|_| !self.skips_connection)
            else {
                let _ = self.gpu_done.send(());
                continue;
            };
            let wanted = connection.take_wanted(self.eye);
            let answer = self
                .recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .answer(&wanted.requests, |number| encoder.holds(number));
            if wanted.keyframe || new_connection {
                encoder.request_idr();
            } else {
                match answer {
                    Some(Answer::Keyframe) => encoder.request_idr(),
                    Some(Answer::Recover(number)) => encoder.request_recovery(number),
                    None => {}
                }
            }
            follow_bitrate(encoder, &connection);
            follow_frame_rate(encoder, &connection, self.eye);
            let (warp, sent_warp) = connection.foveation(self.eye, &job.fov, job.display_time_ns);
            let alpha_blend = job.alpha_blend && encoder.config().alpha_band.is_some();
            let input = InputImage {
                foveation: warp,
                alpha: alpha_blend,
                qp_ramp: connection
                    .qp_ramp(warp.as_ref())
                    .filter(|_| encoder.config().qp_ramp),
                ..job.input
            };
            let encode_start_ns = monotonic_ns();
            // SAFETY: the compositor passes a live image of the session's
            // device, created with SAMPLED usage, in the layout it names and
            // owned by the main queue family, which is the encoder's compute
            // queue. The app's writes have completed, and the compositor
            // submitted its own to that queue before the frame.
            // `EyeEncoders::encode` keeps the image unmodified until this
            // thread reports below that the encode has returned.
            let result = unsafe { encoder.encode(&input) };
            let encode_end_ns = monotonic_ns();
            let _ = self.gpu_done.send(());
            let config = encoder.config();
            match result {
                Ok(frame) => {
                    let keyframe = frame.frame_type == FrameType::Idr;
                    let ticket = self
                        .recovery
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .begin_send(keyframe);
                    let send_job = SendJob {
                        connection,
                        recovery: Arc::clone(&self.recovery),
                        ticket,
                        frame,
                        pose: job.pose,
                        fov: job.fov,
                        display_time_ns: job.display_time_ns,
                        commit_ns: job.commit_ns,
                        sent: Sent {
                            foveation: sent_warp,
                            alpha_blend,
                            encode_start_ns,
                            encode_end_ns,
                            bitrate_bps: config.bitrate,
                            frame_rate: config.frame_rate,
                        },
                    };
                    if let Err(error) = self.send_jobs.send(send_job) {
                        let job = error.0;
                        job.recovery
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .cancel_send(job.ticket);
                        warn!("the {:?} eye sender thread has stopped", self.eye);
                    }
                }
                Err(error) => {
                    self.recovery
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .cancel_pending_answer();
                    warn!("cannot encode the {:?} eye: {error}", self.eye);
                }
            }
        }
    }

    /// Creates the encoder for `connection`, unless the one there is was
    /// created with the settings it needs.
    fn follow_connection(&mut self, connection: &Connection) -> Result<()> {
        let wanted = connection.encoder_config();
        if self
            .encoder
            .as_ref()
            .is_some_and(|(_, created)| *created == wanted)
        {
            return Ok(());
        }
        // The old encoder's GPU memory is freed before the new one takes its
        // own.
        self.encoder = None;
        let codec = match wanted.codec {
            Codec::H265 => "H.265",
            Codec::Av1 => "AV1",
        };
        let bits = match wanted.bit_depth {
            BitDepth::Eight => 8,
            BitDepth::Ten => 10,
        };
        let alpha = if wanted.alpha_band.is_some() {
            "with"
        } else {
            "without"
        };
        info!(
            "{:?} eye encodes {}x{} in {bits}-bit {codec} {alpha} an alpha band at {} frames per \
             second for this headset",
            self.eye, wanted.width, wanted.height, wanted.frame_rate
        );
        let create = |config| Encoder::new(Arc::clone(&self.device), self.queue, config);
        let encoder = match create(wanted) {
            // The limits said the GPU takes a ramp. A driver that refuses one anyway still
            // streams.
            Err(error) if wanted.qp_ramp => {
                warn!(
                    "the {:?} eye encodes without a QP ramp, which its encoder refused: {error}",
                    self.eye
                );
                create(kestrel_encode::Config {
                    qp_ramp: false,
                    ..wanted
                })
            }
            created => created,
        }
        .with_context(|| format!("cannot create the {:?} eye encoder", self.eye))?;
        self.encoder = Some((encoder, wanted));
        Ok(())
    }
}

fn send_loop(eye: Eye, jobs: &Receiver<SendJob>) {
    for job in jobs {
        send_encoded(eye, job);
    }
}

fn send_encoded(eye: Eye, mut job: SendJob) {
    let Sent {
        foveation,
        alpha_blend,
        encode_start_ns,
        encode_end_ns,
        bitrate_bps,
        frame_rate,
    } = job.sent;
    let session = job.connection.session();
    let keyframe = job.frame.frame_type == FrameType::Idr;
    let mut flags = FrameFlags::empty();
    flags.set(FrameFlags::KEYFRAME, keyframe);
    flags.set(FrameFlags::ALPHA_BLEND, alpha_blend);
    let reference = job.frame.reference.and_then(|number| {
        job.recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .frame_index(number)
    });
    let metadata = FrameMetadata {
        display_time: session
            .clock_offset()
            .map_or(job.display_time_ns.cast_signed(), |clock| {
                clock.to_xr_time(job.display_time_ns)
            }),
        view_pose: job.pose,
        fov: job.fov,
        flags,
        reference,
        foveation,
    };
    if let Some(size) = job.connection.padded_frame_size(bitrate_bps, frame_rate)
        && job.frame.data.len() < size
    {
        pad_in_place(&mut job.frame.data, size);
    }
    let recovers = job
        .frame
        .reference
        .is_some_and(|reference| reference + 1 != job.frame.number);
    match session.send_frame(eye, &metadata, &job.frame.data) {
        Ok(frame_index) => {
            let send_done_ns = monotonic_ns();
            job.recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .finish_send(job.ticket, frame_index, job.frame.number);
            if recovers {
                info!(
                    "{eye:?} eye frame {frame_index} recovers from frame {:?}",
                    metadata.reference
                );
            }
            job.connection.telemetry().record(&EyeFrame {
                eye,
                frame_index,
                commit_ns: job.commit_ns,
                display_ns: job.display_time_ns,
                keyframe,
                recovers,
                encode_start_ns,
                encode_end_ns,
                send_done_ns,
                gpu_encode: job.frame.timing.gpu_encode,
                bytes: job.frame.data.len(),
                bitrate_bps,
            });
        }
        Err(error) => {
            job.recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cancel_send(job.ticket);
            warn!("cannot send the {eye:?} eye: {error}");
        }
    }
}

/// Apply cuts immediately so that even a small reduction can drain a queue.
/// Batch small increases to save a rate control command on most frames.
fn follow_bitrate(encoder: &mut Encoder, connection: &Connection) {
    let wanted = connection.session().video_bitrate();
    let current = encoder.config().bitrate;
    let most = connection.encoder_config().bitrate;
    if bitrate_needs_update(current, wanted, most) {
        encoder.set_bitrate(wanted);
    }
}

fn bitrate_needs_update(current: u64, wanted: u64, most: u64) -> bool {
    wanted < current || (wanted > current && (wanted - current > current / 128 || wanted == most))
}

/// Sets the encoder's rate control to the connection's refresh rate, which
/// follows the headset's display.
fn follow_frame_rate(encoder: &mut Encoder, connection: &Connection, eye: Eye) {
    if let Some(refresh_millihertz) = connection.session().settings().refresh_millihertz {
        let wanted = feedback::frame_rate(refresh_millihertz);
        if wanted != encoder.config().frame_rate {
            info!("{eye:?} eye encodes at {wanted} frames per second");
            encoder.set_frame_rate(wanted);
        }
    }
}

/// NAL unit header of H.265 filler data (type 38, layer 0, temporal id 0).
const FILLER_NAL_HEADER: [u8; 2] = [38 << 1, 1];

/// Appends an H.265 filler data NAL unit to `frame` in place so its length
/// reaches `size` bytes, or leaves `frame` alone if the shortfall is too small
/// for one. Decoders skip filler data, as they skip RADV's own CBR filler.
fn pad_in_place(frame: &mut Vec<u8>, size: usize) {
    // Start code, header and the RBSP trailing byte.
    const OVERHEAD: usize = 3 + FILLER_NAL_HEADER.len() + 1;
    if let Some(payload) = size.checked_sub(frame.len() + OVERHEAD) {
        frame.reserve(OVERHEAD + payload);
        frame.extend_from_slice(&[0, 0, 1]);
        frame.extend_from_slice(&FILLER_NAL_HEADER);
        frame.resize(frame.len() + payload, 0xff);
        frame.push(0x80);
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use kestrel_encode::Timing;
    use kestrel_proto::ViewSize;
    use kestrel_proto::control::{AudioSet, Capabilities, CodecSet, FecSet, TrackingSet};
    use kestrel_transport::{
        Client, ClientConfig, ClientEvent, ClientKeys, Server, ServerConfig, ServerKeys,
    };

    use super::*;
    use crate::display::Display;
    use crate::stream::{Listening, StreamOptions};

    #[test]
    fn a_small_rate_cut_reaches_the_encoder_without_waiting_for_another() {
        let most = 60_000_000;
        assert!(bitrate_needs_update(52_500_000, 50_900_000, most));
        assert!(!bitrate_needs_update(50_900_000, 51_000_000, most));
        // A 1% probe must reach the encoder before the controller checks
        // the resulting loss. Stacking three probes can fill a short queue.
        assert!(bitrate_needs_update(50_000_000, 50_500_000, most));
        assert!(bitrate_needs_update(59_000_000, most, most));
        assert!(!bitrate_needs_update(most, most, most));
    }

    fn padded_to(frame: &[u8], size: usize) -> Vec<u8> {
        let mut padded = frame.to_vec();
        pad_in_place(&mut padded, size);
        padded
    }

    #[test]
    fn pads_to_the_size_with_one_filler_unit() {
        let frame = [0, 0, 1, 2, 1, 0xaf, 0x10];
        let padded = padded_to(&frame, 100);
        assert_eq!(padded.len(), 100);
        assert_eq!(&padded[..frame.len()], frame);
        assert_eq!(&padded[frame.len()..frame.len() + 5], [0, 0, 1, 0x4c, 1]);
        assert!(padded[frame.len() + 5..99].iter().all(|&byte| byte == 0xff));
        assert_eq!(padded[99], 0x80);
    }

    #[test]
    fn leaves_frames_too_close_to_the_size() {
        let frame = [7; 96];
        assert_eq!(padded_to(&frame, 100), frame);
        assert_eq!(padded_to(&frame, 90), frame);
        assert_eq!(padded_to(&frame, 102).len(), 102);
    }

    #[test]
    fn decoupled_sender_overlaps_encode_and_send_in_fifo_order() {
        let frames = 10u32;
        let encode_time = Duration::from_millis(4);
        let send_time = Duration::from_millis(3);

        // Baseline: synchronous encode + send on one thread.
        let sync_start = Instant::now();
        for _ in 0..frames {
            thread::sleep(encode_time);
            thread::sleep(send_time);
        }
        let sync_elapsed = sync_start.elapsed();

        // Pipelined: encoder hands encoded frames to a dedicated sender thread
        // over a bounded channel of `SEND_QUEUE_CAPACITY`, matching `Worker`.
        let (send_tx, send_rx) = mpsc::sync_channel::<(u32, InFlight)>(SEND_QUEUE_CAPACITY);
        let recovery = Arc::new(Mutex::new(Recovery::default()));
        let received = Arc::new(Mutex::new(Vec::new()));
        let encode_active = Arc::new(AtomicBool::new(false));
        let overlapped = Arc::new(AtomicBool::new(false));

        let sender = thread::spawn({
            let recovery = Arc::clone(&recovery);
            let received = Arc::clone(&received);
            let encode_active = Arc::clone(&encode_active);
            let overlapped = Arc::clone(&overlapped);
            move || {
                for (index, ticket) in send_rx {
                    // Check at both start and midpoint of sending so OS wakeup
                    // jitter cannot hide concurrent encoding.
                    if encode_active.load(Ordering::Acquire) {
                        overlapped.store(true, Ordering::Relaxed);
                    }
                    thread::sleep(send_time / 2);
                    if encode_active.load(Ordering::Acquire) {
                        overlapped.store(true, Ordering::Relaxed);
                    }
                    thread::sleep(send_time.saturating_sub(send_time / 2));
                    recovery
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .finish_send(ticket, index, u64::from(index));
                    received
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(index);
                }
            }
        });

        let pipe_start = Instant::now();
        for index in 0..frames {
            encode_active.store(true, Ordering::Release);
            thread::sleep(encode_time);
            encode_active.store(false, Ordering::Release);
            let ticket = recovery
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .begin_send(index == 0);
            send_tx.send((index, ticket)).expect("sender running");
        }
        drop(send_tx);
        sender.join().expect("sender finishes");
        let pipe_elapsed = pipe_start.elapsed();

        let order = received.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(*order, (0..frames).collect::<Vec<_>>());
        assert!(
            overlapped.load(Ordering::Relaxed),
            "encode never overlapped with an active send"
        );
        // Synchronous takes ~70 ms; pipelined takes ~43 ms.
        assert!(
            pipe_elapsed < sync_elapsed * 4 / 5,
            "pipelined ({pipe_elapsed:?}) did not significantly beat synchronous ({sync_elapsed:?})"
        );
        for index in 0..frames {
            assert_eq!(
                recovery
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .frame_index(u64::from(index)),
                Some(index)
            );
        }
    }

    struct LoopbackSession {
        stream: Stream,
        connection: Arc<Connection>,
        receivers: kestrel_transport::ClientReceivers,
        _client: Client,
        _dirs: [tempfile::TempDir; 2],
    }

    fn connect_loopback_stream() -> LoopbackSession {
        let server_dir = tempfile::tempdir().expect("server tempdir");
        let client_dir = tempfile::tempdir().expect("client tempdir");
        let server_keys = ServerKeys::open(server_dir.path()).expect("server keys");
        let client_keys = ClientKeys::open(client_dir.path()).expect("client keys");
        server_keys
            .add_headset(client_keys.public_key(), None)
            .expect("pair headset");

        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let caps = Capabilities {
            codecs: CodecSet::H265,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::empty(),
            audio: AudioSet::empty(),
        };
        let mut server_config = ServerConfig::new(loopback, caps, server_keys.clone());
        server_config.pacing = 0.25;
        let server = Server::bind(server_config).expect("server binds");
        let addr = server.local_addr();
        client_keys
            .add_server(&addr.to_string(), None, server_keys.public_key())
            .expect("add server");

        let mut client_config = ClientConfig::new(
            addr,
            caps,
            ViewSize {
                width: 1832,
                height: 1920,
            },
            vec![90_000],
            client_keys,
        );
        client_config.udp_bind = loopback;
        let (client, receivers) = Client::connect(client_config).expect("client starts");

        let stream = Stream::start(
            Listening {
                server: Arc::new(Mutex::new(server)),
                link: None,
            },
            StreamOptions::default(),
            &Display::default(),
            None,
            || {},
        )
        .expect("stream starts");

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receivers.events.recv_timeout(left) {
                Ok(ClientEvent::Connected { .. }) => break,
                Ok(_) => {}
                Err(error) => panic!("client did not connect: {error}"),
            }
        }
        while !stream.is_link_up() {
            assert!(Instant::now() < deadline, "stream link never came up");
            thread::sleep(Duration::from_millis(5));
        }
        let connection = stream.connection().expect("connected");
        LoopbackSession {
            stream,
            connection,
            receivers,
            _client: client,
            _dirs: [server_dir, client_dir],
        }
    }

    fn make_send_job(
        connection: &Arc<Connection>,
        recovery: &Arc<Mutex<Recovery>>,
        number: u64,
        data: Vec<u8>,
        encode_time: Duration,
        encode_start_ns: u64,
        encode_end_ns: u64,
    ) -> SendJob {
        let keyframe = number == 0;
        let ticket = recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .begin_send(keyframe);
        SendJob {
            connection: Arc::clone(connection),
            recovery: Arc::clone(recovery),
            ticket,
            frame: EncodedFrame {
                data,
                frame_type: if keyframe {
                    FrameType::Idr
                } else {
                    FrameType::P
                },
                number,
                reference: number.checked_sub(1),
                timing: Timing {
                    total: encode_time,
                    gpu_convert: None,
                    gpu_encode: None,
                },
            },
            pose: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.0, 1.6, 0.0],
            },
            fov: Fov {
                angle_left: -0.8,
                angle_right: 0.8,
                angle_up: 0.8,
                angle_down: -0.8,
            },
            display_time_ns: encode_end_ns + 20_000_000,
            commit_ns: encode_start_ns,
            sent: Sent {
                foveation: None,
                alpha_blend: false,
                encode_start_ns,
                encode_end_ns,
                bitrate_bps: 60_000_000,
                frame_rate: 90,
            },
        }
    }

    #[test]
    fn send_loop_overlaps_real_paced_transport_with_encoding() {
        let loopback = connect_loopback_stream();
        let connection = &loopback.connection;

        // At 60 Mbit/s and 90 Hz (~83 KB/frame) with 25% pacing, each frame
        // paces over ~2.8 ms on the sender thread.
        let frame_count = 12u64;
        let payload = vec![0x5a_u8; 80_000];
        let encode_time = Duration::from_millis(3);

        // Measure synchronous encode + send_encoded on one thread.
        let sync_recovery = Arc::new(Mutex::new(Recovery::default()));
        let sync_start = Instant::now();
        for number in 0..frame_count {
            let start_ns = monotonic_ns();
            thread::sleep(encode_time);
            let end_ns = monotonic_ns();
            let job = make_send_job(
                connection,
                &sync_recovery,
                number,
                payload.clone(),
                encode_time,
                start_ns,
                end_ns,
            );
            send_encoded(Eye::Left, job);
        }
        let sync_elapsed = sync_start.elapsed();

        // Measure decoupled encode + `send_loop` thread on the right eye.
        let pipe_recovery = Arc::new(Mutex::new(Recovery::default()));
        let (send_tx, send_rx) = mpsc::sync_channel(SEND_QUEUE_CAPACITY);
        let sender = thread::spawn(move || send_loop(Eye::Right, &send_rx));
        let pipe_start = Instant::now();
        for number in 0..frame_count {
            let start_ns = monotonic_ns();
            thread::sleep(encode_time);
            let end_ns = monotonic_ns();
            let job = make_send_job(
                connection,
                &pipe_recovery,
                number,
                payload.clone(),
                encode_time,
                start_ns,
                end_ns,
            );
            send_tx.send(job).expect("sender running");
        }
        drop(send_tx);
        sender.join().expect("sender finishes");
        let pipe_elapsed = pipe_start.elapsed();

        // Verify all pipelined frames arrived in order with valid references
        // and recorded telemetry.
        for expected in 0..u32::try_from(frame_count).expect("small count") {
            let received = loopback
                .receivers
                .right
                .recv_timeout(Duration::from_secs(5))
                .expect("client received right-eye frame");
            assert_eq!(received.frame_index, expected);
            assert_eq!(received.metadata.reference, expected.checked_sub(1));
            assert!(
                connection
                    .telemetry()
                    .sent_frame(Eye::Right, expected)
                    .is_some()
            );
        }
        let count_f64 = f64::from(u32::try_from(frame_count).expect("small count"));
        println!(
            "encode/send overlap ({frame_count} frames, 80 KB, 25% pacing): \
             sync={sync_elapsed:?} ({:.2} ms/frame), pipe={pipe_elapsed:?} ({:.2} ms/frame)",
            sync_elapsed.as_secs_f64() * 1000.0 / count_f64,
            pipe_elapsed.as_secs_f64() * 1000.0 / count_f64,
        );
        assert!(
            pipe_elapsed < sync_elapsed * 4 / 5,
            "pipelined ({pipe_elapsed:?}) did not beat synchronous ({sync_elapsed:?})"
        );
        loopback.stream.end();
    }
}
