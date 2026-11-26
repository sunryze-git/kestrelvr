//! Desktop decoder backed by libavcodec.
//!
//! Decodes in software and hands out NV12 planes in system memory, or P010
//! planes for a 10-bit stream. It is the development and CI backend; headsets
//! use their own hardware decoders.

use std::collections::VecDeque;
use std::time::Instant;

use ffmpeg::codec::profile::{HEVC, Profile};
use ffmpeg::codec::{Flags, Id, threading};
use ffmpeg::format::Pixel;
use ffmpeg::util::error::EAGAIN;
use ffmpeg::util::frame::video::Video as VideoFrame;
use ffmpeg::{Packet, codec};
use ffmpeg_next as ffmpeg;

use crate::{
    AccessUnit, Codec, DecodeError, DecodedFrame, Decoder, FrameStorage, Nv12Planes, P010Planes,
    contains_keyframe,
};

/// Most decoder threads. Slice threading helps little past this on one frame.
const MAX_THREADS: usize = 8;

/// Most recycled frame buffers kept for reuse.
const MAX_SPARE_PLANES: usize = 4;

/// Software H.264 and H.265 decoder configured for low latency.
///
/// Frame threading and output reordering are off, so each access unit yields
/// its picture before the next one is supplied.
pub struct FfmpegDecoder {
    codec: Codec,
    context: codec::decoder::Video,
    pending: VecDeque<Pending>,
    next_sequence: i64,
    awaiting_keyframe: bool,
    scratch: VideoFrame,
    spare_planes: Vec<Nv12Planes>,
    spare_p010_planes: Vec<P010Planes>,
}

/// Why [`FfmpegDecoder::drain`] stopped.
enum DrainError {
    /// The decoder lost its references or flagged the picture.
    BadPicture(String),
    Backend(DecodeError),
}

/// An access unit that went in and has not come out yet.
struct Pending {
    sequence: i64,
    frame_id: u64,
    timestamp_us: u64,
    started: Instant,
}

impl FfmpegDecoder {
    /// Opens a decoder for `codec`.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::Backend`] if libavcodec lacks the decoder, and
    /// for AV1, which this backend does not decode.
    pub fn new(codec: Codec) -> Result<Self, DecodeError> {
        let id = match codec {
            Codec::H264 => Id::H264,
            Codec::H265 | Codec::H265Main10 => Id::HEVC,
            Codec::Av1 | Codec::Av1TenBit => {
                return Err(DecodeError::Backend(
                    "the libavcodec backend does not decode AV1".to_owned(),
                ));
            }
        };
        let decoder = codec::decoder::find(id)
            .ok_or_else(|| DecodeError::Backend(format!("libavcodec has no {codec:?} decoder")))?;
        let mut context = codec::Context::new_with_codec(decoder);
        context.set_flags(Flags::LOW_DELAY);
        context.set_threading(threading::Config {
            kind: threading::Type::Slice,
            count: std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(MAX_THREADS),
        });
        let context = context
            .decoder()
            .open_as(decoder)
            .and_then(codec::decoder::Opened::video)
            .map_err(backend_error)?;
        Ok(Self {
            codec,
            context,
            pending: VecDeque::new(),
            next_sequence: 0,
            awaiting_keyframe: true,
            scratch: VideoFrame::empty(),
            spare_planes: Vec::new(),
            spare_p010_planes: Vec::new(),
        })
    }

    /// Whether libavcodec's H.265 decoder takes the Main 10 profile, which
    /// it returns as P010 planes.
    #[must_use]
    pub fn decodes_main_10() -> bool {
        codec::decoder::find(Id::HEVC)
            .and_then(|decoder| decoder.profiles())
            .is_some_and(|mut profiles| {
                profiles.any(|profile| profile == Profile::HEVC(HEVC::Main10))
            })
    }

    fn drain(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DrainError> {
        loop {
            match self.context.receive_frame(&mut self.scratch) {
                Ok(()) => {}
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => return Ok(()),
                Err(ffmpeg::Error::Eof) => return Ok(()),
                Err(error) => return Err(DrainError::BadPicture(error.to_string())),
            }
            if self.scratch.is_corrupt() || self.scratch.has_decode_errors() {
                return Err(DrainError::BadPicture(
                    "decoder reported errors in the picture".to_owned(),
                ));
            }
            let sequence = self.scratch.pts().unwrap_or(-1);
            while self
                .pending
                .front()
                .is_some_and(|front| front.sequence < sequence)
            {
                self.pending.pop_front();
            }
            let Some(pending) = self
                .pending
                .pop_front_if(|front| front.sequence == sequence)
            else {
                return Err(DrainError::Backend(DecodeError::Backend(format!(
                    "libavcodec returned a frame with unknown sequence {sequence}"
                ))));
            };
            let storage = if is_ten_bit(self.scratch.format()) {
                let mut planes = self.spare_p010_planes.pop().unwrap_or_default();
                fill_p010(&self.scratch, &mut planes).map_err(DrainError::Backend)?;
                FrameStorage::CpuP010(planes)
            } else {
                let mut planes = self.spare_planes.pop().unwrap_or_default();
                fill_nv12(&self.scratch, &mut planes).map_err(DrainError::Backend)?;
                FrameStorage::Cpu(planes)
            };
            output.push(DecodedFrame {
                frame_id: pending.frame_id,
                timestamp_us: pending.timestamp_us,
                width: self.scratch.width(),
                height: self.scratch.height(),
                decode_start: pending.started,
                decode_end: Instant::now(),
                storage,
            });
        }
    }

    /// Drops decoder state and waits for the next keyframe.
    fn recover(&mut self, frame_id: u64, reason: &str) -> DecodeError {
        self.context.flush();
        self.pending.clear();
        self.awaiting_keyframe = true;
        DecodeError::NeedKeyframe {
            frame_id,
            reason: reason.to_owned(),
        }
    }
}

impl Decoder for FfmpegDecoder {
    fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let started = Instant::now();
        if self.awaiting_keyframe {
            if !contains_keyframe(self.codec, unit.data) {
                return Ok(());
            }
            self.awaiting_keyframe = false;
        }
        if unit.data.is_empty() {
            return Err(self.recover(unit.frame_id, "empty access unit"));
        }

        let sequence = self.next_sequence;
        self.next_sequence += 1;
        let mut packet = Packet::copy(unit.data);
        packet.set_pts(Some(sequence));
        self.pending.push_back(Pending {
            sequence,
            frame_id: unit.frame_id,
            timestamp_us: unit.timestamp_us,
            started,
        });

        match self.context.send_packet(&packet) {
            Ok(()) => match self.drain(output) {
                Ok(()) if self.pending.is_empty() => Ok(()),
                Ok(()) => Err(self.recover(unit.frame_id, "access unit produced no picture")),
                Err(DrainError::BadPicture(reason)) => Err(self.recover(unit.frame_id, &reason)),
                Err(DrainError::Backend(error)) => Err(error),
            },
            Err(ffmpeg::Error::InvalidData) => {
                Err(self.recover(unit.frame_id, "invalid bitstream"))
            }
            Err(error) => Err(backend_error(error)),
        }
    }

    fn flush(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        let result = match self.context.send_eof() {
            Ok(()) => self.drain(output).map_err(|error| match error {
                DrainError::BadPicture(reason) => DecodeError::Backend(reason),
                DrainError::Backend(error) => error,
            }),
            Err(error) => Err(backend_error(error)),
        };
        self.context.flush();
        self.pending.clear();
        self.awaiting_keyframe = true;
        result
    }

    fn recycle(&mut self, frame: DecodedFrame) {
        match frame.storage {
            FrameStorage::Cpu(planes) if self.spare_planes.len() < MAX_SPARE_PLANES => {
                self.spare_planes.push(planes);
            }
            FrameStorage::CpuP010(planes) if self.spare_p010_planes.len() < MAX_SPARE_PLANES => {
                self.spare_p010_planes.push(planes);
            }
            _ => {}
        }
    }
}

impl std::fmt::Debug for FfmpegDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegDecoder")
            .field("codec", &self.codec)
            .field("awaiting_keyframe", &self.awaiting_keyframe)
            .finish_non_exhaustive()
    }
}

fn backend_error(error: ffmpeg::Error) -> DecodeError {
    DecodeError::Backend(error.to_string())
}

/// Copies a decoded 8-bit 4:2:0 frame into `planes`, reusing their buffers.
fn fill_nv12(frame: &VideoFrame, planes: &mut Nv12Planes) -> Result<(), DecodeError> {
    let height = frame.height() as usize;
    let chroma_height = height.div_ceil(2);
    planes.y_stride = frame.stride(0);
    planes.y.clear();
    planes
        .y
        .extend_from_slice(&frame.data(0)[..planes.y_stride * height]);
    match frame.format() {
        Pixel::NV12 => {
            planes.uv_stride = frame.stride(1);
            planes.uv.clear();
            planes
                .uv
                .extend_from_slice(&frame.data(1)[..planes.uv_stride * chroma_height]);
            Ok(())
        }
        Pixel::YUV420P | Pixel::YUVJ420P => {
            let chroma_width = frame.plane_width(1) as usize;
            planes.uv_stride = chroma_width * 2;
            planes.uv.clear();
            planes.uv.resize(planes.uv_stride * chroma_height, 0);
            for (row, uv_row) in planes.uv.chunks_exact_mut(planes.uv_stride).enumerate() {
                let cb = &frame.data(1)[row * frame.stride(1)..][..chroma_width];
                let cr = &frame.data(2)[row * frame.stride(2)..][..chroma_width];
                for ((pair, &cb), &cr) in uv_row.as_chunks_mut::<2>().0.iter_mut().zip(cb).zip(cr) {
                    pair.copy_from_slice(&[cb, cr]);
                }
            }
            Ok(())
        }
        other => Err(unsupported(other)),
    }
}

fn is_ten_bit(format: Pixel) -> bool {
    matches!(format, Pixel::YUV420P10LE | Pixel::P010LE)
}

fn unsupported(format: Pixel) -> DecodeError {
    DecodeError::Backend(format!(
        "unsupported pixel format {format:?}; only 8-bit and 10-bit 4:2:0 are handled"
    ))
}

/// Copies a decoded 10-bit 4:2:0 frame into `planes` as P010, reusing their
/// buffers: planar samples move to the top 10 bits and chroma is
/// interleaved.
fn fill_p010(frame: &VideoFrame, planes: &mut P010Planes) -> Result<(), DecodeError> {
    let (width, height) = (frame.width() as usize, frame.height() as usize);
    let chroma_height = height.div_ceil(2);
    match frame.format() {
        Pixel::P010LE => {
            planes.y_stride = frame.stride(0);
            planes.uv_stride = frame.stride(1);
            planes.y.clear();
            planes
                .y
                .extend_from_slice(&frame.data(0)[..planes.y_stride * height]);
            planes.uv.clear();
            planes
                .uv
                .extend_from_slice(&frame.data(1)[..planes.uv_stride * chroma_height]);
            Ok(())
        }
        Pixel::YUV420P10LE => {
            let to_p010 = |sample: &[u8; 2]| (u16::from_le_bytes(*sample) << 6).to_le_bytes();
            planes.y_stride = width * 2;
            planes.y.clear();
            planes.y.resize(planes.y_stride * height, 0);
            for (row, y_row) in planes.y.chunks_exact_mut(planes.y_stride).enumerate() {
                let source = &frame.data(0)[row * frame.stride(0)..][..width * 2];
                for (out, sample) in y_row
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(source.as_chunks::<2>().0)
                {
                    *out = to_p010(sample);
                }
            }
            let chroma_width = frame.plane_width(1) as usize;
            planes.uv_stride = chroma_width * 4;
            planes.uv.clear();
            planes.uv.resize(planes.uv_stride * chroma_height, 0);
            for (row, uv_row) in planes.uv.chunks_exact_mut(planes.uv_stride).enumerate() {
                let cb = &frame.data(1)[row * frame.stride(1)..][..chroma_width * 2];
                let cr = &frame.data(2)[row * frame.stride(2)..][..chroma_width * 2];
                for ((pair, cb), cr) in uv_row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(cb.as_chunks::<2>().0)
                    .zip(cr.as_chunks::<2>().0)
                {
                    let [cb, cr] = [to_p010(cb), to_p010(cr)];
                    *pair = [cb[0], cb[1], cr[0], cr[1]];
                }
            }
            Ok(())
        }
        other => Err(unsupported(other)),
    }
}
