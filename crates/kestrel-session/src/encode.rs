//! One encoder thread per eye. Each encodes its eye of a committed frame,
//! reports when the GPU is done with the swapchain image, and then sends the
//! bitstream.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail};
use ash::vk::{self, Handle as _};
use kestrel_encode::{BitDepth, Codec, Device, Encoder, FrameType, InputImage};
use kestrel_proto::feedback;
use kestrel_proto::frame::{Foveation, FrameFlags, FrameMetadata};
use kestrel_proto::{Fov, Pose};
use kestrel_transport::{Eye, monotonic_ns};
use tracing::{error, info, warn};

use crate::ffi;
use crate::recovery::{Answer, Recovery};
use crate::stream::{Connection, Stream};
use crate::telemetry::EyeFrame;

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

/// The encoder threads of both eyes.
#[derive(Debug)]
pub struct EyeEncoders {
    stream: Arc<Stream>,
    /// Left first.
    threads: Vec<EyeThread>,
    /// Per-stereo-frame counter for the diagnostic tear-probe strip, when enabled.
    tear_probe: Option<AtomicU32>,
}

#[derive(Debug)]
struct EyeThread {
    /// Dropping it stops the thread.
    jobs: SyncSender<Job>,
    /// One message per job, once the GPU has read the image.
    gpu_done: Receiver<()>,
    handle: JoinHandle<()>,
}

impl EyeEncoders {
    /// Starts an encoder thread per eye on `device`, each on its own encode
    /// queue where the device has two. A thread creates its encoder for the
    /// first headset and again for one that needs other encoder settings.
    ///
    /// # Errors
    ///
    /// Fails if a thread cannot start.
    pub fn start(device: &Arc<Device>, stream: &Arc<Stream>) -> Result<Self> {
        let queues = device.encode_queues().len();
        let mut threads = Vec::new();
        for eye in Eye::BOTH {
            let (jobs, job_receiver) = mpsc::sync_channel(1);
            let (gpu_done_sender, gpu_done) = mpsc::sync_channel(1);
            let worker = Worker {
                eye,
                device: Arc::clone(device),
                queue: eye as usize % queues,
                encoder: None,
                stream: Arc::clone(stream),
                sent_to: Weak::new(),
                recovery: Recovery::default(),
                skips_connection: false,
                gpu_done: gpu_done_sender,
            };
            let handle = thread::Builder::new()
                .name(format!("kestrel-encode-{eye:?}").to_lowercase())
                .spawn(move || worker.run(&job_receiver))
                .context("cannot start an encoder thread")?;
            threads.push(EyeThread {
                jobs,
                gpu_done,
                handle,
            });
        }
        let tear_probe = tear_probe_enabled(std::env::var("KESTREL_TEAR_PROBE").ok().as_deref())
            .then(|| AtomicU32::new(0));
        if tear_probe.is_some() {
            info!("tear probe overlay enabled");
        }
        Ok(Self {
            stream: Arc::clone(stream),
            threads,
            tear_probe,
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
        let tear_probe = self
            .tear_probe
            .as_ref()
            .map(|counter| counter.fetch_add(1, Ordering::Relaxed));
        let commit_ns = monotonic_ns();
        let display_time_ns = u64::try_from(frame.display_time_ns).unwrap_or(commit_ns);
        let sent: Vec<bool> = self
            .threads
            .iter()
            .zip(&frame.eyes)
            .map(|(thread, eye)| {
                let mut input = input_image(eye);
                input.tear_probe = tear_probe;
                let job = Job {
                    input,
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
                thread.jobs.send(job).is_ok()
            })
            .collect();
        // Waits for every eye that took its job, even if the other did not,
        // so that no thread still reads an image when this returns.
        let mut all_done = true;
        for (thread, sent) in self.threads.iter().zip(sent) {
            all_done &= sent && thread.gpu_done.recv().is_ok();
        }
        if !all_done {
            bail!("an encoder thread has stopped");
        }
        Ok(())
    }
}

impl Drop for EyeEncoders {
    fn drop(&mut self) {
        for EyeThread { jobs, handle, .. } in self.threads.drain(..) {
            drop(jobs);
            if handle.join().is_err() {
                warn!("an encoder thread panicked");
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
        tear_probe: None,
    }
}

fn tear_probe_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty() && value != "0")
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
    /// The frames sent to `sent_to`, for answering recovery requests.
    recovery: Recovery,
    /// Whether no encoder could be created for `sent_to`, so this eye sends
    /// that headset nothing.
    skips_connection: bool,
    gpu_done: SyncSender<()>,
}

impl Worker {
    fn run(mut self, jobs: &Receiver<Job>) {
        for job in jobs {
            let Some(connection) = self.stream.connection() else {
                let _ = self.gpu_done.send(());
                continue;
            };
            let new_connection = !Weak::ptr_eq(&self.sent_to, &Arc::downgrade(&connection));
            if new_connection {
                self.recovery = Recovery::default();
                self.skips_connection = self
                    .follow_connection(&connection)
                    .inspect_err(|error| {
                        error!(
                            "{error:#}; the {:?} eye sends this headset nothing",
                            self.eye
                        );
                    })
                    .is_err();
            }
            self.sent_to = Arc::downgrade(&connection);
            // A 10-bit headset that gets no pictures reconnects for 8-bit.
            let Some((encoder, _)) = self.encoder.as_mut().filter(|_| !self.skips_connection)
            else {
                let _ = self.gpu_done.send(());
                continue;
            };
            let wanted = connection.take_wanted(self.eye);
            let answer = self
                .recovery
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
                Ok(frame) => self.send(
                    &connection,
                    &job,
                    &frame,
                    &Sent {
                        foveation: sent_warp,
                        alpha_blend,
                        encode_start_ns,
                        encode_end_ns,
                        bitrate_bps: config.bitrate,
                        frame_rate: config.frame_rate,
                    },
                ),
                Err(error) => warn!("cannot encode the {:?} eye: {error}", self.eye),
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

    fn send(
        &mut self,
        connection: &Connection,
        job: &Job,
        frame: &kestrel_encode::EncodedFrame,
        sent: &Sent,
    ) {
        let Sent {
            foveation,
            alpha_blend,
            encode_start_ns,
            encode_end_ns,
            bitrate_bps,
            frame_rate,
        } = *sent;
        let session = connection.session();
        let mut flags = FrameFlags::empty();
        flags.set(FrameFlags::KEYFRAME, frame.frame_type == FrameType::Idr);
        flags.set(FrameFlags::ALPHA_BLEND, alpha_blend);
        flags.set(FrameFlags::TEAR_PROBE, job.input.tear_probe.is_some());
        let metadata = FrameMetadata {
            display_time: session
                .clock_offset()
                .map_or(job.display_time_ns.cast_signed(), |clock| {
                    clock.to_xr_time(job.display_time_ns)
                }),
            view_pose: job.pose,
            fov: job.fov,
            flags,
            reference: frame
                .reference
                .and_then(|number| self.recovery.frame_index(number)),
            foveation,
        };
        let padded;
        let data = match connection.padded_frame_size(bitrate_bps, frame_rate) {
            Some(size) if frame.data.len() < size => {
                padded = padded_to(&frame.data, size);
                &padded
            }
            _ => &frame.data,
        };
        let keyframe = frame.frame_type == FrameType::Idr;
        let recovers = frame
            .reference
            .is_some_and(|reference| reference + 1 != frame.number);
        match session.send_frame(self.eye, &metadata, data) {
            Ok(frame_index) => {
                self.recovery.sent(frame_index, frame.number, keyframe);
                if recovers {
                    info!(
                        "{:?} eye frame {frame_index} recovers from frame {:?}",
                        self.eye, metadata.reference
                    );
                }
                connection.telemetry().record(&EyeFrame {
                    eye: self.eye,
                    frame_index,
                    commit_ns: job.commit_ns,
                    display_ns: job.display_time_ns,
                    keyframe,
                    recovers,
                    encode_start_ns,
                    encode_end_ns,
                    send_done_ns: monotonic_ns(),
                    gpu_encode: frame.timing.gpu_encode,
                    bytes: data.len(),
                    bitrate_bps,
                });
            }
            Err(error) => warn!("cannot send the {:?} eye: {error}", self.eye),
        }
    }
}

/// Sets the encoder to the connection's bitrate, unless it is within 1/32
/// of it, which saves a rate control command on most frames. The most
/// bitrate is always set, so a rate that grows back reaches it.
fn follow_bitrate(encoder: &mut Encoder, connection: &Connection) {
    let wanted = connection.session().video_bitrate();
    let current = encoder.config().bitrate;
    let most = connection.encoder_config().bitrate;
    if wanted != current && (wanted.abs_diff(current) > current / 32 || wanted == most) {
        encoder.set_bitrate(wanted);
    }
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

/// `frame` followed by a filler data NAL unit that brings it to `size`
/// bytes, or `frame` alone if the shortfall is too small for one. Decoders
/// skip filler data, as they skip RADV's own CBR filler.
fn padded_to(frame: &[u8], size: usize) -> Vec<u8> {
    // Start code, header and the RBSP trailing byte.
    const OVERHEAD: usize = 3 + FILLER_NAL_HEADER.len() + 1;
    let mut padded = frame.to_vec();
    if let Some(payload) = size.checked_sub(frame.len() + OVERHEAD) {
        padded.extend_from_slice(&[0, 0, 1]);
        padded.extend_from_slice(&FILLER_NAL_HEADER);
        padded.resize(padded.len() + payload, 0xff);
        padded.push(0x80);
    }
    padded
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn tear_probe_env_values() {
        assert!(!tear_probe_enabled(None));
        assert!(!tear_probe_enabled(Some("")));
        assert!(!tear_probe_enabled(Some("0")));
        assert!(tear_probe_enabled(Some("1")));
        assert!(tear_probe_enabled(Some("true")));
    }
}
