//! One encoder thread per eye. Each encodes its eye of a committed frame,
//! reports when the GPU is done with the swapchain image, and then sends the
//! bitstream.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail};
use ash::vk::{self, Handle as _};
use kestrel_encode::{BitDepth, Codec, Device, Encoder, FrameType, InputImage};
use kestrel_proto::feedback;
use kestrel_proto::frame::{Foveation, FrameFlags, FrameMetadata};
use kestrel_proto::{Fov, Pose};
use kestrel_transport::{Eye, ServerSession, monotonic_ns};
use tracing::{error, info, warn};

use crate::ffi;
use crate::recovery::{Answer, Recovery};
use crate::stream::Stream;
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
    /// Creates an encoder per eye on `device`, each on its own encode queue
    /// where the device has two, and starts their threads. A thread creates
    /// its encoder again for a headset that takes over in another codec.
    ///
    /// # Errors
    ///
    /// Fails if an encoder cannot be created for the stream's settings.
    pub fn start(device: &Arc<Device>, stream: &Arc<Stream>) -> Result<Self> {
        let encoder_config = stream.encoder_config(&stream.session());
        let queues = device.encode_queues().len();
        let mut threads = Vec::new();
        for eye in Eye::BOTH {
            let queue = eye as usize % queues;
            let encoder = Encoder::new(Arc::clone(device), queue, encoder_config)
                .with_context(|| format!("cannot create the {eye:?} eye encoder"))?;
            let (jobs, job_receiver) = mpsc::sync_channel(1);
            let (gpu_done_sender, gpu_done) = mpsc::sync_channel(1);
            let worker = Worker {
                eye,
                device: Arc::clone(device),
                queue,
                encoder,
                stream: Arc::clone(stream),
                sent_to: Weak::new(),
                recovery: Recovery::default(),
                skips_session: false,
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
        Ok(Self {
            stream: Arc::clone(stream),
            threads,
        })
    }

    /// Hands both eyes to their threads and waits until the GPU has read
    /// both images. Skips the frame while the headset is away.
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
        let sent: Vec<bool> = self
            .threads
            .iter()
            .zip(&frame.eyes)
            .map(|(thread, eye)| {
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

fn input_image(eye: &ffi::EyeImage) -> InputImage {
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
}

struct Worker {
    eye: Eye,
    device: Arc<Device>,
    /// The encoder's index in [`Device::encode_queues`].
    queue: usize,
    encoder: Encoder,
    stream: Arc<Stream>,
    /// The session of the last frame. A new session starts with a keyframe.
    sent_to: Weak<ServerSession>,
    /// The frames sent to `sent_to`, for answering recovery requests.
    recovery: Recovery,
    /// Whether the encoder could not take `sent_to`'s bit depth, so this eye
    /// sends that session nothing.
    skips_session: bool,
    gpu_done: SyncSender<()>,
}

impl Worker {
    fn run(mut self, jobs: &Receiver<Job>) {
        for job in jobs {
            let session = self.stream.session();
            let new_session = !Weak::ptr_eq(&self.sent_to, &Arc::downgrade(&session));
            if new_session {
                self.recovery = Recovery::default();
                self.skips_session = self
                    .follow_codec(&session)
                    .inspect_err(|error| {
                        error!(
                            "{error:#}; the {:?} eye sends this headset nothing",
                            self.eye
                        );
                    })
                    .is_err();
            }
            // A 10-bit headset that gets no pictures reconnects for 8-bit,
            // which the encoder kept.
            if self.skips_session {
                self.sent_to = Arc::downgrade(&session);
                let _ = self.gpu_done.send(());
                continue;
            }
            let wanted = self.stream.take_wanted(self.eye);
            let encoder = &self.encoder;
            let answer = self
                .recovery
                .answer(&wanted.requests, |number| encoder.holds(number));
            if wanted.keyframe || new_session {
                self.encoder.request_idr();
            } else {
                match answer {
                    Some(Answer::Keyframe) => self.encoder.request_idr(),
                    Some(Answer::Recover(number)) => self.encoder.request_recovery(number),
                    None => {}
                }
            }
            self.sent_to = Arc::downgrade(&session);
            self.follow_bitrate(&session);
            self.follow_frame_rate(&session);
            let (warp, sent_warp) =
                self.stream
                    .foveation(&session, self.eye, &job.fov, job.display_time_ns);
            let alpha_blend = job.alpha_blend && self.encoder.config().alpha_band.is_some();
            let input = InputImage {
                foveation: warp,
                alpha: alpha_blend,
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
            let result = unsafe { self.encoder.encode(&input) };
            let encode_end_ns = monotonic_ns();
            let _ = self.gpu_done.send(());
            match result {
                Ok(frame) => self.send(
                    &session,
                    &job,
                    &frame,
                    &Sent {
                        foveation: sent_warp,
                        alpha_blend,
                        encode_start_ns,
                        encode_end_ns,
                    },
                ),
                Err(error) => warn!("cannot encode the {:?} eye: {error}", self.eye),
            }
        }
    }

    /// Creates the encoder again if `session` streams another codec or bit
    /// depth than it encodes, or wants an alpha band where it has none or the
    /// other way round.
    fn follow_codec(&mut self, session: &ServerSession) -> Result<()> {
        let wanted = self.stream.encoder_config(session);
        let current = self.encoder.config();
        if (wanted.codec, wanted.bit_depth, wanted.alpha_band)
            == (current.codec, current.bit_depth, current.alpha_band)
        {
            return Ok(());
        }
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
            "{:?} eye encodes {bits}-bit {codec} {alpha} an alpha band for the new headset",
            self.eye
        );
        self.encoder = Encoder::new(Arc::clone(&self.device), self.queue, wanted)
            .with_context(|| format!("cannot create the {:?} eye encoder again", self.eye))?;
        Ok(())
    }

    /// Sets the encoder to the session's bitrate, unless it is within 1/32
    /// of it, which saves a rate control command on most frames. The most
    /// bitrate is always set, so a rate that grows back reaches it.
    fn follow_bitrate(&mut self, session: &ServerSession) {
        let wanted = session.video_bitrate();
        let current = self.encoder.config().bitrate;
        let most = self.stream.encoder_config(session).bitrate;
        if wanted != current && (wanted.abs_diff(current) > current / 32 || wanted == most) {
            self.encoder.set_bitrate(wanted);
        }
    }

    /// Sets the encoder's rate control to the session's refresh rate, which
    /// follows the headset's display.
    fn follow_frame_rate(&mut self, session: &ServerSession) {
        if let Some(refresh_millihertz) = session.settings().refresh_millihertz {
            let wanted = feedback::frame_rate(refresh_millihertz);
            if wanted != self.encoder.config().frame_rate {
                info!("{:?} eye encodes at {wanted} frames per second", self.eye);
                self.encoder.set_frame_rate(wanted);
            }
        }
    }

    fn send(
        &mut self,
        session: &ServerSession,
        job: &Job,
        frame: &kestrel_encode::EncodedFrame,
        sent: &Sent,
    ) {
        let Sent {
            foveation,
            alpha_blend,
            encode_start_ns,
            encode_end_ns,
        } = *sent;
        let mut flags = FrameFlags::empty();
        flags.set(FrameFlags::KEYFRAME, frame.frame_type == FrameType::Idr);
        flags.set(FrameFlags::ALPHA_BLEND, alpha_blend);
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
        let kestrel_encode::Config {
            bitrate: bitrate_bps,
            frame_rate,
            ..
        } = self.encoder.config();
        let data = match self.stream.padded_frame_size(bitrate_bps, frame_rate) {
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
                self.stream.telemetry().record(&EyeFrame {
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
}
