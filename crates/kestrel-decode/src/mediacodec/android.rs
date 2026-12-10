//! The decoder on the NDK's `AMediaCodec` and `AImageReader`.

use std::fmt;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

use ndk::hardware_buffer::HardwareBufferUsage;
use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;
use ndk::media_error::MediaError;

use super::Machine;
use super::device::{Acquired, Device, DeviceError, Input, Output, OutputBuffer, Picture, Queued};
use crate::{AccessUnit, Codec, DecodeError, DecodedFrame, Decoder, HardwareBuffer};

/// Images the renderer may hold at once: `kestrel-client` keeps up to four
/// per eye waiting for their display time, one on screen and one on its way
/// back, and its worker delivers a new frame before it recycles the one that
/// frame superseded. The last one is margin. While the renderer holds this
/// many, pictures wait in the reader.
const ACQUIRED_IMAGES: i32 = 8;

/// Smallest input buffer requested, as in the `v4l2` backend.
const MIN_INPUT_BUFFER_SIZE: u32 = 4 << 20;

/// Qualcomm's low-latency key. In the Quest 3 probe it made no measurable
/// difference to decode latency.
const QTI_LOW_LATENCY: &str = "vendor.qti-ext-dec-low-latency.enable";

/// `AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM`.
const BUFFER_FLAG_END_OF_STREAM: u32 = 4;

/// Options for [`MediaCodecDecoder::open`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaCodecOptions {
    /// Expected picture size. `MediaCodec` needs it to configure the decoder,
    /// and it sizes the input buffers. The decoder follows the size in the
    /// stream.
    pub width: u32,
    /// See [`width`](Self::width).
    pub height: u32,
}

impl Default for MediaCodecOptions {
    /// The Quest 3 runtime's recommended eye size, 1680x1760.
    fn default() -> Self {
        Self {
            width: 1680,
            height: 1760,
        }
    }
}

/// Hardware H.264 and H.265 decoder through the NDK's `AMediaCodec`.
///
/// The component is `c2.qti.<codec>.decoder.low_latency` where it exists,
/// otherwise the platform's choice for the MIME type. Each
/// [`Decoder::decode`] call waits up to 40 ms for the picture of its access
/// unit. A decoder that holds pictures back until more input arrives is
/// detected, and calls then return as soon as the held picture comes out.
/// Frames are [`FrameStorage::HardwareBuffer`]s. A frame's image goes back to
/// the image reader when the frame is recycled or dropped.
///
/// [`FrameStorage::HardwareBuffer`]: crate::FrameStorage::HardwareBuffer
pub struct MediaCodecDecoder {
    machine: Machine<NdkDevice>,
}

impl MediaCodecDecoder {
    /// Opens and starts a decoder for `codec`.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::Backend`] if no decoder takes `codec` or the
    /// decoder or image reader rejects the setup.
    pub fn open(codec: Codec, options: &MediaCodecOptions) -> Result<Self, DecodeError> {
        let device = NdkDevice::open(codec, options)?;
        tracing::info!(
            "MediaCodec {codec:?} decoder {} at {}x{}",
            device.component,
            options.width,
            options.height
        );
        Ok(Self {
            machine: Machine::new(device, codec),
        })
    }

    /// Whether the device has a decoder for `codec`'s MIME type. The NDK
    /// cannot ask a decoder which profiles it takes, so a 10-bit codec counts
    /// where its 8-bit codec does.
    #[must_use]
    pub fn has_decoder(codec: Codec) -> bool {
        create_decoder(codec).is_some()
    }

    /// The name of the `MediaCodec` component in use.
    #[must_use]
    pub fn component(&self) -> &str {
        &self.machine.device.component
    }
}

impl Decoder for MediaCodecDecoder {
    fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        self.machine.decode(unit, output)
    }

    fn flush(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        self.machine.flush(output)
    }

    fn poll(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        self.machine.poll(output)
    }
}

impl fmt::Debug for MediaCodecDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaCodecDecoder")
            .field("component", &self.component())
            .field("codec", &self.machine.codec)
            .finish_non_exhaustive()
    }
}

/// A started decoder rendering into its own image reader.
struct NdkDevice {
    codec: MediaCodec,
    /// Shared with every frame still holding one of its images, so the
    /// reader outlives them. Declared after `codec`, which renders into it.
    reader: Arc<SharedReader>,
    component: String,
}

struct SharedReader(ImageReader);

// SAFETY: `AImageReader` takes its own lock in every call, and `AImage_delete`
// takes the image's reader lock (`NdkImageReader.cpp` and `NdkImage.cpp` in
// AOSP's `frameworks/av/media/ndk`), so both may be used from any thread.
// The reader has no listener set, so no callback state is shared.
unsafe impl Send for SharedReader {}
// SAFETY: as for `Send`.
unsafe impl Sync for SharedReader {}

/// An acquired image, given back to the reader when dropped. Fields drop in
/// order, so the image goes back before the reader can be deleted.
struct HeldImage {
    _image: Image,
    _reader: Arc<SharedReader>,
}

// SAFETY: deleting an image locks its reader, so the renderer may drop a
// frame on any thread (see `SharedReader`).
unsafe impl Send for HeldImage {}

fn fail(operation: &'static str) -> impl FnOnce(MediaError) -> DeviceError {
    move |error| DeviceError {
        operation,
        reason: error.to_string(),
    }
}

/// The MIME type of `codec` and the Qualcomm low-latency decoder for it.
/// The 10-bit codecs use the same decoders, which take the bit depth from the
/// stream.
fn decoder_names(codec: Codec) -> (&'static str, &'static str) {
    match codec {
        Codec::H264 => ("video/avc", "c2.qti.avc.decoder"),
        Codec::H265 | Codec::H265Main10 => ("video/hevc", "c2.qti.hevc.decoder"),
        Codec::Av1 | Codec::Av1TenBit => ("video/av01", "c2.qti.av1.decoder"),
    }
}

/// A decoder for `codec`: the low-latency one where the device has it, else
/// the platform's choice for its MIME type.
fn create_decoder(codec: Codec) -> Option<MediaCodec> {
    let (mime, low_latency_component) = decoder_names(codec);
    MediaCodec::from_codec_name(low_latency_component)
        .or_else(|| MediaCodec::from_decoder_type(mime))
}

impl NdkDevice {
    fn open(codec: Codec, options: &MediaCodecOptions) -> Result<Self, DecodeError> {
        let (mime, _) = decoder_names(codec);
        let size_error = || {
            DecodeError::Backend(format!(
                "a {}x{} picture is too large for MediaCodec",
                options.width, options.height
            ))
        };
        let width = i32::try_from(options.width).map_err(|_| size_error())?;
        let height = i32::try_from(options.height).map_err(|_| size_error())?;
        let input_size = options
            .width
            .saturating_mul(options.height)
            .max(MIN_INPUT_BUFFER_SIZE);

        let reader = ImageReader::new_with_usage(
            width,
            height,
            ImageFormat::PRIVATE,
            HardwareBufferUsage::GPU_SAMPLED_IMAGE
                | HardwareBufferUsage::CPU_READ_NEVER
                | HardwareBufferUsage::CPU_WRITE_NEVER,
            ACQUIRED_IMAGES,
        )
        .map_err(fail("AImageReader_newWithUsage"))?;
        let window = reader.window().map_err(fail("AImageReader_getWindow"))?;

        let media_codec = create_decoder(codec).ok_or_else(|| {
            DecodeError::Backend(format!("this device has no MediaCodec decoder for {mime}"))
        })?;
        let component = media_codec.name().map_err(fail("AMediaCodec_getName"))?;

        let mut format = MediaFormat::new();
        format.set_str("mime", mime);
        format.set_i32("width", width);
        format.set_i32("height", height);
        format.set_i32(
            "max-input-size",
            i32::try_from(input_size).unwrap_or(i32::MAX),
        );
        format.set_i32(QTI_LOW_LATENCY, 1);
        media_codec
            .configure(&format, Some(&window), MediaCodecDirection::Decoder)
            .map_err(|error| {
                DecodeError::Backend(format!(
                    "cannot configure {component} with {format}: {error}"
                ))
            })?;
        media_codec
            .start()
            .map_err(|error| DecodeError::Backend(format!("cannot start {component}: {error}")))?;
        Ok(Self {
            codec: media_codec,
            reader: Arc::new(SharedReader(reader)),
            component,
        })
    }
}

impl Device for NdkDevice {
    fn queue_input(&mut self, input: Input<'_>) -> Result<Queued, DeviceError> {
        let mut buffer = match self
            .codec
            .dequeue_input_buffer(Duration::ZERO)
            .map_err(fail("AMediaCodec_dequeueInputBuffer"))?
        {
            DequeuedInputBufferResult::Buffer(buffer) => buffer,
            DequeuedInputBufferResult::TryAgainLater => return Ok(Queued::NoBuffer),
        };
        let (size, pts_us, flags, queued) = match input {
            Input::AccessUnit { data, pts_us } => {
                let memory = buffer.buffer_mut();
                if data.len() > memory.len() {
                    // The buffer cannot stay dequeued across calls, so it
                    // goes back empty, with a time no access unit carries.
                    (
                        0,
                        0,
                        0,
                        Queued::TooLarge {
                            capacity: memory.len(),
                        },
                    )
                } else {
                    for (slot, byte) in memory.iter_mut().zip(data) {
                        slot.write(*byte);
                    }
                    (data.len(), pts_us, 0, Queued::Accepted)
                }
            }
            Input::EndOfStream => (0, 0, BUFFER_FLAG_END_OF_STREAM, Queued::Accepted),
        };
        self.codec
            .queue_input_buffer(buffer, 0, size, pts_us, flags)
            .map_err(fail("AMediaCodec_queueInputBuffer"))?;
        Ok(queued)
    }

    fn take_output(
        &mut self,
        timeout: Duration,
        render: &mut dyn FnMut(&OutputBuffer) -> bool,
    ) -> Result<Output, DeviceError> {
        let mut timeout = timeout;
        loop {
            let dequeued = self
                .codec
                .dequeue_output_buffer(timeout)
                .map_err(fail("AMediaCodec_dequeueOutputBuffer"))?;
            match dequeued {
                DequeuedOutputBufferInfoResult::Buffer(buffer) => {
                    let info = *buffer.info();
                    let output = OutputBuffer {
                        pts_us: u64::try_from(info.presentation_time_us()).unwrap_or(0),
                        size: usize::try_from(info.size()).unwrap_or(0),
                        end_of_stream: info.flags() & BUFFER_FLAG_END_OF_STREAM != 0,
                    };
                    let render = render(&output);
                    self.codec
                        .release_output_buffer(buffer, render)
                        .map_err(fail("AMediaCodec_releaseOutputBuffer"))?;
                    return Ok(Output::Released);
                }
                DequeuedOutputBufferInfoResult::OutputFormatChanged => {
                    return Ok(Output::FormatChanged(
                        self.codec.output_format().to_string(),
                    ));
                }
                // Deprecated since API 21; output buffers are fetched by
                // index on each dequeue.
                DequeuedOutputBufferInfoResult::OutputBuffersChanged => {
                    timeout = Duration::ZERO;
                }
                DequeuedOutputBufferInfoResult::TryAgainLater => return Ok(Output::Empty),
            }
        }
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.codec.flush().map_err(fail("AMediaCodec_flush"))
    }

    fn acquire_picture(&mut self) -> Result<Acquired, DeviceError> {
        let image = match self
            .reader
            .0
            .acquire_next_image()
            .map_err(fail("AImageReader_acquireNextImage"))?
        {
            AcquireResult::Image(image) => image,
            AcquireResult::NoBufferAvailable => return Ok(Acquired::Empty),
            AcquireResult::MaxImagesAcquired => return Ok(Acquired::Full),
        };
        let timestamp_ns = image.timestamp().map_err(fail("AImage_getTimestamp"))?;
        let crop = image.crop_rect().map_err(fail("AImage_getCropRect"))?;
        // The renderer scales picture coordinates from the buffer's top left
        // and has no offset for a crop that starts elsewhere.
        if crop.left != 0 || crop.top != 0 {
            return Err(DeviceError {
                operation: "AImage_getCropRect",
                reason: format!(
                    "the crop rectangle starts at ({}, {}), not at the buffer's top left",
                    crop.left, crop.top
                ),
            });
        }
        let (Ok(width), Ok(height)) = (
            u32::try_from(crop.right - crop.left),
            u32::try_from(crop.bottom - crop.top),
        ) else {
            return Err(DeviceError {
                operation: "AImage_getCropRect",
                reason: format!(
                    "the crop rectangle ({}, {}) to ({}, {}) is inverted",
                    crop.left, crop.top, crop.right, crop.bottom
                ),
            });
        };
        let raw = image
            .hardware_buffer()
            .map_err(fail("AImage_getHardwareBuffer"))?
            .as_ptr();
        let Some(raw) = NonNull::new(raw.cast()) else {
            return Err(DeviceError {
                operation: "AImage_getHardwareBuffer",
                reason: "no buffer".to_owned(),
            });
        };
        let held = HeldImage {
            _image: image,
            _reader: Arc::clone(&self.reader),
        };
        // SAFETY: `raw` is the buffer of `held._image`, valid until the image
        // is deleted. The guard deletes it when dropped, and keeps the reader
        // that owns the buffer alive until then. `AHardwareBuffer` is usable
        // from any thread.
        let buffer = unsafe { HardwareBuffer::new(raw, Box::new(held)) };
        Ok(Acquired::Picture(Picture {
            timestamp_ns,
            width,
            height,
            buffer,
        }))
    }
}
