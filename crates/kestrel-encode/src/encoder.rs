use std::{
    collections::VecDeque,
    ffi::c_void,
    mem::{self, MaybeUninit},
    ptr::{self, NonNull},
    slice,
    sync::Arc,
    time::{Duration, Instant},
};

use ash::vk::{self, TaggedStructure as _, native};
use kestrel_foveation::Foveation;
use tracing::{debug, info, warn};

use crate::{
    av1,
    caps::{self, BitDepth, Capabilities, Codec, CodecCapabilities, Profile, QuantizationMap},
    convert::{self, Converter},
    device::{Device, Queue},
    error::{Error, VkResultExt as _},
    h265::{self, BlockSizes},
    limits::{self, Limits},
    qp_ramp::QpRamp,
};

/// How long `encode` waits for the GPU before giving up on a frame.
const FRAME_TIMEOUT: Duration = Duration::from_secs(1);

/// The most reference picture slots an encoder uses: the picture being encoded and the
/// pictures a later one may reference.
const MAX_DPB_SLOTS: u32 = 16;

/// An H.265 P picture references a picture less than this far back in picture order count:
/// half the POC LSB range of the SPS, so that a decoder that skipped the pictures in between
/// still derives the order count.
const MAX_REFERENCE_DISTANCE: i32 = 1 << (h265::POC_LSB_BITS - 1);

/// Picture type of an encoded frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameType {
    /// Decodable on its own: an H.265 IDR picture, preceded by VPS, SPS and PPS, or an AV1 key
    /// frame, preceded by the sequence header.
    Idr,
    /// Predicted from one earlier frame.
    P,
}

/// Stream settings for one encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Picture width in pixels. Must be even, and for AV1 a multiple of the encoder's
    /// alignment, 8 on RADV, as AV1 cannot crop a picture.
    pub width: u32,
    /// Picture height in pixels. Must be even.
    pub height: u32,
    /// Frames per second, used by rate control.
    pub frame_rate: u32,
    /// The highest frame rate [`Encoder::set_frame_rate`] may set. The stream's level is the
    /// lowest that allows it, or the driver's highest if none does.
    pub max_frame_rate: u32,
    /// Bitrate in bits per second: the constant bitrate, or the average with
    /// [`RateControlMode::Vbr`]. Clamped to the driver's maximum. It is also the most
    /// [`Encoder::set_bitrate`] allows, as the stream's level is chosen for it.
    pub bitrate: u64,
    /// How rate control spends the bitrate.
    pub rate_control: RateControl,
    /// The driver's encode quality level, below its `maxQualityLevels`. Higher levels may
    /// spend more GPU time for a better picture at the same bitrate. On RADV with VCN 5, as on
    /// the RX 9070 XT, levels 0 to 3 select VCN's speed, balanced, quality and high quality
    /// presets.
    pub quality_level: u32,
    /// The coding format of the stream.
    pub codec: Codec,
    /// The bit depth of the stream: H.265 Main or Main 10, or AV1 Main at 8 or 10 bits.
    pub bit_depth: BitDepth,
    /// Rows below the picture that carry its alpha, or `None` for a picture of colour alone.
    pub alpha_band: Option<AlphaBand>,
    /// Take a [`QpRamp`] with each frame ([`InputImage::qp_ramp`]), on a device with
    /// [`Device::quantization_map`].
    pub qp_ramp: bool,
}

impl Config {
    /// Height of the encoded picture: the colour, and the alpha band where there is one.
    #[must_use]
    pub fn encoded_height(&self) -> u32 {
        self.alpha_band
            .map_or(self.height, |band| band.top + band.rows)
    }
}

/// Where the picture's alpha lies in the luma plane, as protocol.md section 5.3 lays it out.
/// The alpha image has a texel for each `scale` by `scale` block of the picture. It is cut
/// into `scale` strips of `rows` rows, which lie side by side from row `top`, each
/// `width / scale` texels wide. The band's chroma is neutral.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlphaBand {
    /// 2 or 4.
    pub scale: u32,
    /// The band's first row: even, and at least four rows below the colour. The two rows above
    /// it repeat its first row with neutral chroma, so that the chroma filter of a decoder's
    /// first band row does not reach the colour.
    pub top: u32,
    /// Rows of each strip, even.
    pub rows: u32,
}

/// Rate control settings. The default is constant bitrate with a virtual buffer of one frame
/// interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateControl {
    /// Constant or variable bitrate.
    pub mode: RateControlMode,
    /// Size of the virtual buffer in frame intervals, rounded up to whole milliseconds. A larger
    /// buffer lets single frames take more than their share of the bitrate.
    pub buffer_frames: u32,
}

impl Default for RateControl {
    fn default() -> Self {
        Self {
            mode: RateControlMode::Cbr,
            buffer_frames: 1,
        }
    }
}

/// The rate control mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RateControlMode {
    /// Constant bitrate at [`Config::bitrate`].
    #[default]
    Cbr,
    /// Variable bitrate: [`Config::bitrate`] on average, up to `peak_percent` percent of it,
    /// at least 100.
    Vbr {
        /// The most bitrate as a percentage of the average.
        peak_percent: u32,
    },
}

impl RateControlMode {
    /// The most bitrate for an average of `bitrate`. The stream's level is chosen for it.
    #[must_use]
    pub fn peak(self, bitrate: u64) -> u64 {
        match self {
            Self::Cbr => bitrate,
            Self::Vbr { peak_percent } => bitrate.saturating_mul(peak_percent.into()) / 100,
        }
    }

    fn flags(self) -> vk::VideoEncodeRateControlModeFlagsKHR {
        match self {
            Self::Cbr => vk::VideoEncodeRateControlModeFlagsKHR::CBR,
            Self::Vbr { .. } => vk::VideoEncodeRateControlModeFlagsKHR::VBR,
        }
    }
}

/// A timeline semaphore value to wait for before reading the input image.
#[derive(Clone, Copy, Debug)]
pub struct SemaphoreWait {
    /// A timeline semaphore.
    pub semaphore: vk::Semaphore,
    /// The value to wait for.
    pub value: u64,
}

/// An RGB eye image to encode, as the compositor produces it.
#[derive(Clone, Copy, Debug)]
pub struct InputImage {
    /// A 2D image with `SAMPLED` usage, owned by the compute queue's family.
    pub image: vk::Image,
    /// One of `R8G8B8A8_UNORM`, `R8G8B8A8_SRGB`, `B8G8R8A8_UNORM` or `B8G8R8A8_SRGB`.
    pub format: vk::Format,
    /// Size of the image: the configured picture size, or any size with `foveation`.
    pub extent: vk::Extent2D,
    /// Array layer holding this eye.
    pub array_layer: u32,
    /// The image's layout, `SHADER_READ_ONLY_OPTIMAL` or `GENERAL`. It is left unchanged.
    pub layout: vk::ImageLayout,
    /// Semaphore to wait for before reading. Without it, the work that wrote the image must
    /// have been submitted to the compute queue before [`Encoder::encode`].
    pub wait: Option<SemaphoreWait>,
    /// The warp that resamples the image to the picture size. [`Foveation::IDENTITY`] scales it
    /// uniformly.
    pub foveation: Option<Foveation>,
    /// Write the image's alpha into the alpha band. Without it the band is opaque.
    pub alpha: bool,
    /// The region to code more finely, in an encoder with [`Config::qp_ramp`]. The ramp's
    /// fractions are of the picture's colour, as the encoder is configured for it.
    pub qp_ramp: Option<QpRamp>,
}

/// One encoded frame.
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    /// For H.265, the Annex B byte stream of the frame. IDR frames start with VPS, SPS and PPS.
    /// Filler data NAL units are removed, so frames can be smaller than the bitrate allows.
    /// For AV1, the temporal unit: a temporal delimiter, the sequence header before a key
    /// frame, and the frame, as OBUs with size fields and without padding OBUs.
    pub data: Vec<u8>,
    /// Picture type.
    pub frame_type: FrameType,
    /// The frame's number, counting every frame this encoder returned from 0.
    pub number: u64,
    /// The number of the frame this P frame references, `None` for an IDR picture or key
    /// frame.
    pub reference: Option<u64>,
    /// Time spent on the frame.
    pub timing: Timing,
}

/// Time spent on one frame.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Wall time of [`Encoder::encode`], from the call to the bitstream being ready.
    pub total: Duration,
    /// GPU time of the colour conversion, if the queues support timestamps.
    pub gpu_convert: Option<Duration>,
    /// GPU time of the encode, if the queues support timestamps.
    pub gpu_encode: Option<Duration>,
}

/// An H.265 or AV1 encode session for one eye.
///
/// Each frame is an IDR picture or AV1 key frame, or a P frame that references one earlier
/// frame: the frame before it, or after [`request_recovery`](Self::request_recovery) an older
/// one the encoder still holds. Rate control follows [`Config::rate_control`].
pub struct Encoder {
    resources: Resources,
    converter: Converter,
    config: Config,
    coded: vk::Extent2D,
    /// Annex B VPS, SPS and PPS, or the AV1 sequence header OBU, sent before every IDR picture
    /// or key frame.
    parameter_sets: Vec<u8>,
    result_status: bool,
    timestamp_period: Option<f64>,
    references: References,
    idr_requested: bool,
    /// The frame the next P picture references instead of the last one.
    recover_from: Option<u64>,
    /// The rate control last set on the session, or `None` before the first frame.
    session_rate: Option<RateTarget>,
    /// The bitrate the stream's level was chosen for.
    max_bitrate: u64,
    /// The driver's most bitrate, which caps the peak of variable bitrate.
    driver_max_bitrate: u64,
}

#[derive(Clone, Copy, Debug)]
struct Reference {
    number: u64,
    slot: usize,
    frame_type: FrameType,
    poc: i32,
}

/// Reconstructed pictures a P picture may reference, and the numbering of frames.
#[derive(Debug)]
struct References {
    /// Oldest first. The newest is the last frame encoded.
    held: VecDeque<Reference>,
    /// DPB slots of the session; `held` uses at most all but one.
    slots: usize,
    /// Whether a reference must lie less than [`MAX_REFERENCE_DISTANCE`] back.
    limit_distance: bool,
    next_number: u64,
    /// Picture order count of the next P picture.
    next_poc: i32,
}

impl References {
    fn new(slots: u32, limit_distance: bool) -> Self {
        Self {
            held: VecDeque::with_capacity(slots as usize),
            slots: slots as usize,
            limit_distance,
            next_number: 0,
            next_poc: 0,
        }
    }

    /// The held picture of frame `number`, if the next P picture can reference it.
    fn get(&self, number: u64) -> Option<Reference> {
        self.held
            .iter()
            .find(|held| held.number == number)
            .filter(|held| {
                !self.limit_distance || self.next_poc - held.poc < MAX_REFERENCE_DISTANCE
            })
            .copied()
    }

    /// Picks the picture the next frame references, the newest or `wanted`, and the slot it
    /// is reconstructed into. Drops the held pictures after the reference, which a decoder
    /// recovering from it never had, or all of them for an IDR picture. Until
    /// [`push`](Self::push) the encoder holds nothing, as the DPB state is unknown if the
    /// frame fails.
    fn plan(&mut self, wanted: Option<u64>, idr: bool) -> (Option<Reference>, usize) {
        let reference = wanted
            .or_else(|| self.held.back().map(|newest| newest.number))
            .filter(|_| !idr && self.next_poc < i32::MAX)
            .and_then(|number| self.get(number));
        match reference {
            Some(reference) => self.held.retain(|frame| frame.number <= reference.number),
            None => self.held.clear(),
        }
        let slot = (0..self.slots)
            .find(|slot| self.held.iter().all(|frame| frame.slot != *slot))
            .expect("held pictures leave a slot free");
        (reference, slot)
    }

    /// The order count of the frame being planned.
    fn poc(&self, reference: Option<Reference>) -> i32 {
        reference.map_or(0, |_| self.next_poc)
    }

    /// Holds the reconstructed picture of a frame that succeeded and returns its number.
    fn push(
        &mut self,
        mut held: VecDeque<Reference>,
        slot: usize,
        frame_type: FrameType,
        poc: i32,
    ) -> u64 {
        let number = self.next_number;
        held.push_back(Reference {
            number,
            slot,
            frame_type,
            poc,
        });
        if held.len() == self.slots {
            held.pop_front();
        }
        self.held = held;
        self.next_number += 1;
        self.next_poc = poc + 1;
        number
    }
}

impl std::fmt::Debug for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Encoder")
            .field("config", &self.config)
            .field("coded", &self.coded)
            .finish_non_exhaustive()
    }
}

impl Encoder {
    /// Creates an encode session on `device`, running on the queue `encode_queue` of
    /// [`Device::encode_queues`]. Encoders on different queues run in parallel.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if the device cannot encode the configured codec in 4:2:0
    /// at the configured bit depth, size, rate control and quality level, and
    /// [`Error::InvalidInput`] for an invalid `config` or an `encode_queue` the device does not
    /// have.
    pub fn new(device: Arc<Device>, encode_queue: usize, config: Config) -> Result<Self, Error> {
        check_config(&config)?;
        let queue = device
            .encode_queues()
            .get(encode_queue)
            .cloned()
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "encode queue {encode_queue} does not exist; the device has {}",
                    device.encode_queues().len()
                ))
            })?;
        if !device.encodes(queue.family_index, config.codec) {
            return Err(Error::Unsupported(format!(
                "encode queue {encode_queue} cannot encode {}{}",
                config.codec.name(),
                if config.codec == Codec::Av1 {
                    ", or the device was created without VK_KHR_video_encode_av1"
                } else {
                    ""
                }
            )));
        }
        let profile = Profile::new(config.codec, config.bit_depth);
        let caps = Capabilities::probe(&device, queue.family_index, &profile)?;
        caps.check()?;
        check_driver_support(&config, &caps.encode)?;
        caps::log_quality_level(&device, &profile, config.quality_level)?;

        let picture = vk::Extent2D {
            width: config.width,
            height: config.encoded_height(),
        };
        let driver_max_bitrate = caps.encode.max_bitrate;
        let mut config = config;
        if config.bitrate > driver_max_bitrate {
            warn!(
                requested = config.bitrate,
                max = driver_max_bitrate,
                "bitrate above the driver's maximum, clamping"
            );
            config.bitrate = driver_max_bitrate;
        }
        let peak_bitrate = config
            .rate_control
            .mode
            .peak(config.bitrate)
            .min(driver_max_bitrate);
        let (coded, level, sequence) = stream_syntax(&caps, picture, &config, peak_bitrate)?;

        let dpb_slots = caps.video.max_dpb_slots.min(MAX_DPB_SLOTS);
        let mut resources = Resources::new(device, queue, dpb_slots);
        resources.create(&profile, &caps, coded, &sequence, &config)?;
        let parameter_sets = resources.encoded_parameter_sets(config.codec)?;
        let device = &resources.device;
        let converter = Converter::new(
            device.device(),
            resources.luma_view,
            resources.chroma_view,
            config.bit_depth,
        )?;

        let timestamp_period = caps.timestamps.then(|| {
            // SAFETY: the physical device belongs to the instance.
            let properties = unsafe {
                device
                    .instance()
                    .get_physical_device_properties(device.physical_device())
            };
            f64::from(properties.limits.timestamp_period)
        });
        info!(
            width = config.width,
            height = config.height,
            coded_width = coded.width,
            coded_height = coded.height,
            frame_rate = config.frame_rate,
            bitrate = config.bitrate,
            peak_bitrate,
            rate_control = ?config.rate_control,
            quality_level = config.quality_level,
            level,
            bit_depth = ?config.bit_depth,
            "created {} encoder",
            config.codec.name()
        );
        Ok(Self {
            resources,
            converter,
            config,
            coded,
            parameter_sets,
            result_status: caps.result_status,
            timestamp_period,
            references: References::new(dpb_slots, config.codec == Codec::H265),
            idr_requested: true,
            recover_from: None,
            session_rate: None,
            max_bitrate: config.bitrate,
            driver_max_bitrate,
        })
    }

    /// The configuration in effect, after clamping the bitrate.
    #[must_use]
    pub fn config(&self) -> Config {
        self.config
    }

    /// Sets the bitrate from the next frame on, at most the bitrate the encoder was created
    /// with. Rate control keeps its state and mode, and the encoder its quality level, so the
    /// stream needs no IDR picture.
    pub fn set_bitrate(&mut self, bitrate: u64) {
        self.config.bitrate = bitrate.clamp(1, self.max_bitrate);
    }

    /// Sets the frame rate rate control plans for, from the next frame on, as
    /// [`set_bitrate`](Self::set_bitrate) does. The stream's level stays the one chosen for
    /// [`Config::max_frame_rate`].
    pub fn set_frame_rate(&mut self, frame_rate: u32) {
        self.config.frame_rate = frame_rate.max(1);
    }

    /// Makes the next frame an IDR picture or key frame.
    pub fn request_idr(&mut self) {
        self.idr_requested = true;
    }

    /// Makes the next frame a P frame that references frame `number` alone, or an IDR picture or
    /// key frame if the encoder no longer holds that frame. Frames encoded after `number` cannot
    /// be referenced afterwards, as a decoder recovering from `number` never had them.
    pub fn request_recovery(&mut self, number: u64) {
        self.recover_from = Some(number);
    }

    /// Whether the next frame can reference frame `number`.
    #[must_use]
    pub fn holds(&self, number: u64) -> bool {
        self.references.get(number).is_some()
    }

    /// Converts `input` to NV12 or P010 and encodes it, waiting for the result.
    ///
    /// The input image can be reused once this returns, except after [`Error::Timeout`]: the GPU
    /// may still read it until a later call succeeds or the encoder is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if `input` does not match the configuration,
    /// [`Error::Timeout`] if the GPU does not finish within a second, and
    /// [`Error::EncodeFailed`] or [`Error::Vulkan`] if the driver fails. After an error from
    /// the GPU work the next frame is an IDR picture or key frame.
    ///
    /// # Safety
    ///
    /// Vulkan cannot check the handles in `input`, so the caller must guarantee that:
    ///
    /// - `input.image` is a live 2D image of `input.format` and `input.extent`, created with
    ///   `SAMPLED` usage, with a layer `input.array_layer`, and in layout `input.layout`;
    /// - an image handle previously passed to this encoder is not destroyed and recreated with
    ///   the same raw handle while the encoder is alive, because input image views are cached
    ///   by `(image, format, extent, array_layer)`;
    /// - the compute queue's family owns the image, and the writes that produced its contents
    ///   have been submitted to the compute queue or are covered by `input.wait`;
    /// - `input.wait` names a live timeline semaphore of this device whose value will be
    ///   reached;
    /// - the image and semaphore stay alive and unmodified until this call returns.
    pub unsafe fn encode(&mut self, input: &InputImage) -> Result<EncodedFrame, Error> {
        let start = Instant::now();
        self.resources.wait_idle(FRAME_TIMEOUT)?;
        let srgb = self.check_input(input)?;

        let (reference, slot) = self.references.plan(self.recover_from, self.idr_requested);
        let held = mem::take(&mut self.references.held);
        let frame_type = reference.map_or(FrameType::Idr, |_| FrameType::P);
        let poc = self.references.poc(reference);

        let (bitstream_offset, bitstream_size) =
            self.encode_picture(input, srgb, frame_type, poc, slot, reference)?;

        let bitstream = self.resources.bitstream(bitstream_offset, bitstream_size)?;
        let mut data = Vec::with_capacity(bitstream.len() + self.parameter_sets.len() + 2);
        if self.config.codec == Codec::Av1 {
            data.extend_from_slice(&av1::TEMPORAL_DELIMITER);
        }
        if frame_type == FrameType::Idr {
            data.extend_from_slice(&self.parameter_sets);
        }
        match self.config.codec {
            Codec::H265 => h265::append_without_filler(bitstream, &mut data),
            Codec::Av1 => av1::append_without_padding(bitstream, &mut data),
        }
        let (gpu_convert, gpu_encode) = self.gpu_times()?;

        let number = self.references.push(held, slot, frame_type, poc);
        self.idr_requested = false;
        self.recover_from = None;
        Ok(EncodedFrame {
            data,
            frame_type,
            number,
            reference: reference.map(|reference| reference.number),
            timing: Timing {
                total: start.elapsed(),
                gpu_convert,
                gpu_encode,
            },
        })
    }

    fn check_input(&self, input: &InputImage) -> Result<bool, Error> {
        let srgb = convert::is_srgb(input.format).ok_or_else(|| {
            Error::InvalidInput(format!(
                "input format {:?} is not an 8-bit RGBA or BGRA format",
                input.format
            ))
        })?;
        match input.foveation {
            Some(foveation) if !foveation.is_valid() => {
                return Err(Error::InvalidInput(format!(
                    "the foveation warp {foveation:?} is outside its ranges"
                )));
            }
            Some(foveation)
                if !foveation.x.maps(input.extent.width, self.config.width)
                    || !foveation.y.maps(input.extent.height, self.config.height) =>
            {
                return Err(Error::InvalidInput(format!(
                    "the foveation warp {foveation:?} does not map the {}x{} input image to the \
                     {}x{} picture the encoder was configured for",
                    input.extent.width, input.extent.height, self.config.width, self.config.height
                )));
            }
            None if input.extent.width != self.config.width
                || input.extent.height != self.config.height =>
            {
                return Err(Error::InvalidInput(format!(
                    "input image is {}x{} but the encoder was configured for {}x{}",
                    input.extent.width, input.extent.height, self.config.width, self.config.height
                )));
            }
            _ => {}
        }
        match input.qp_ramp {
            Some(_) if !self.config.qp_ramp => {
                return Err(Error::InvalidInput(
                    "the frame has a QP ramp, which the encoder was not configured for".into(),
                ));
            }
            Some(ramp) if !ramp.is_valid() => {
                return Err(Error::InvalidInput(format!(
                    "the QP ramp {ramp:?} is outside its ranges"
                )));
            }
            _ => {}
        }
        if !matches!(
            input.layout,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL | vk::ImageLayout::GENERAL
        ) {
            return Err(Error::InvalidInput(format!(
                "input image layout {:?} is not SHADER_READ_ONLY_OPTIMAL or GENERAL",
                input.layout
            )));
        }
        Ok(srgb)
    }

    /// Records, submits and waits for one frame. Returns the bitstream's offset and size.
    fn encode_picture(
        &mut self,
        input: &InputImage,
        srgb: bool,
        frame_type: FrameType,
        poc: i32,
        slot: usize,
        reference: Option<Reference>,
    ) -> Result<(u64, u64), Error> {
        let (cache_slot, input_view, replaced) = self.resources.input_view(input)?;
        if replaced {
            self.converter.invalidate_slot(cache_slot);
        }

        self.record_convert(input, cache_slot, input_view, srgb)?;
        if let Some(map) = &mut self.resources.qp_offsets {
            map.write(input.qp_ramp, (self.config.width, self.config.height));
        }
        let mut picture = match self.config.codec {
            Codec::H265 => Picture::H265(h265::Picture::new(
                frame_type,
                poc,
                reference.map(|reference| (slot_index(reference.slot), reference.poc)),
            )),
            Codec::Av1 => Picture::Av1(av1::Picture::new(frame_type, self.coded)),
        };
        picture.link();
        self.record_encode(&picture, slot, reference)?;
        self.resources.submit(input.wait)?;
        // The control command that sets rate control runs once submitted, even if this frame
        // later fails.
        self.session_rate = Some(self.rate());
        self.resources.wait_idle(FRAME_TIMEOUT)?;
        self.feedback()
    }

    fn record_convert(
        &mut self,
        input: &InputImage,
        cache_slot: usize,
        input_view: vk::ImageView,
        srgb: bool,
    ) -> Result<(), Error> {
        let resources = &self.resources;
        let device = resources.device.device();
        let cmd = resources.compute_command_buffer;
        // SAFETY: the previous submission has completed, so the command buffer and every
        // object recorded into it are idle.
        unsafe {
            device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .call("vkBeginCommandBuffer")?;
            if resources.timestamp_pool != vk::QueryPool::null() {
                device.cmd_reset_query_pool(cmd, resources.timestamp_pool, 0, 2);
                device.cmd_write_timestamp2(
                    cmd,
                    vk::PipelineStageFlags2::TOP_OF_PIPE,
                    resources.timestamp_pool,
                    0,
                );
            }
            // The picture's previous frame has completed, so its old contents can be discarded
            // without a source stage. When no wait semaphore covers the input, make prior writes
            // on this queue to the input image layer visible to the compute shader.
            let mut image_barriers = [vk::ImageMemoryBarrier2::default(); 2];
            image_barriers[0] = vk::ImageMemoryBarrier2::default()
                .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(resources.picture.image)
                .subresource_range(color_range(0, 1));
            let barrier_count = if input.wait.is_some() {
                1
            } else {
                image_barriers[1] = resources.device.compute_input_read_barrier(
                    input.image,
                    input.layout,
                    input.array_layer,
                );
                2
            };
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default()
                    .image_memory_barriers(&image_barriers[..barrier_count]),
            );
            self.converter.record(
                device,
                cmd,
                cache_slot,
                &convert::Source {
                    view: input_view,
                    layout: input.layout,
                    extent: input.extent,
                    srgb,
                    foveation: input.foveation,
                },
                vk::Extent2D {
                    width: self.config.width,
                    height: self.config.height,
                },
                self.config.alpha_band.map(|band| (band, input.alpha)),
                self.coded,
            );
            if resources.timestamp_pool != vk::QueryPool::null() {
                device.cmd_write_timestamp2(
                    cmd,
                    vk::PipelineStageFlags2::COMPUTE_SHADER,
                    resources.timestamp_pool,
                    1,
                );
            }
            device.end_command_buffer(cmd).call("vkEndCommandBuffer")
        }
    }

    fn record_encode(
        &self,
        picture: &Picture,
        slot: usize,
        reference: Option<Reference>,
    ) -> Result<(), Error> {
        let resources = &self.resources;
        let setup_picture = self.picture_resource(resources.dpb_views[slot]);
        let reference_picture =
            reference.map(|reference| self.picture_resource(resources.dpb_views[reference.slot]));
        let (h265_picture, av1_picture) = match picture {
            Picture::H265(picture) => (Some(picture), None),
            Picture::Av1(picture) => (None, Some(picture)),
        };

        let mut setup_h265 = h265_picture.map(|picture| {
            vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(&picture.reference)
        });
        let mut setup_av1 = av1_picture.map(|picture| {
            vk::VideoEncodeAV1DpbSlotInfoKHR::default().std_reference_info(&picture.reference)
        });
        let setup_slot = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(slot_index(slot).into())
            .picture_resource(&setup_picture);
        let setup_slot = match (setup_h265.as_mut(), setup_av1.as_mut()) {
            (Some(h265), _) => setup_slot.push(h265),
            (_, Some(av1)) => setup_slot.push(av1),
            (None, None) => setup_slot,
        };

        let reference_h265_std = reference
            .filter(|_| h265_picture.is_some())
            .map(|reference| h265::reference_info(reference.frame_type, reference.poc));
        let reference_av1_std = reference
            .filter(|_| av1_picture.is_some())
            .map(|reference| av1::reference_info(reference.frame_type));
        let mut reference_h265 = reference_h265_std
            .as_ref()
            .map(|std| vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(std));
        let mut reference_av1 = reference_av1_std
            .as_ref()
            .map(|std| vk::VideoEncodeAV1DpbSlotInfoKHR::default().std_reference_info(std));
        let reference_slot =
            reference
                .zip(reference_picture.as_ref())
                .map(|(reference, reference_picture)| {
                    let slot = vk::VideoReferenceSlotInfoKHR::default()
                        .slot_index(slot_index(reference.slot).into())
                        .picture_resource(reference_picture);
                    match (reference_h265.as_mut(), reference_av1.as_mut()) {
                        (Some(h265), _) => slot.push(h265),
                        (_, Some(av1)) => slot.push(av1),
                        (None, None) => slot,
                    }
                });

        // Begin binds the setup picture without a slot, as it is about to be written, plus the
        // reference picture.
        let (bound_slots, bound_len) =
            bound_reference_slots(&setup_picture, reference, reference_picture.as_ref());

        let slice_segment = h265_picture.map(|picture| {
            vk::VideoEncodeH265NaluSliceSegmentInfoKHR::default()
                .std_slice_segment_header(&picture.slice_header)
        });
        let mut picture_h265 = h265_picture.map(|picture| {
            vk::VideoEncodeH265PictureInfoKHR::default()
                .nalu_slice_segment_entries(slice_segment.as_slice())
                .std_picture_info(&picture.info)
        });
        let mut picture_av1 = av1_picture.map(|picture| {
            vk::VideoEncodeAV1PictureInfoKHR::default()
                .prediction_mode(picture.prediction_mode())
                .rate_control_group(picture.rate_control_group())
                .std_picture_info(&picture.info)
                .reference_name_slot_indices(av1::reference_name_slots(
                    reference.map(|reference| slot_index(reference.slot)),
                ))
        });
        let encode_info = vk::VideoEncodeInfoKHR::default()
            .dst_buffer(resources.bitstream.buffer)
            .dst_buffer_offset(0)
            .dst_buffer_range(resources.bitstream.size)
            .src_picture_resource(self.picture_resource(resources.picture_view))
            .setup_reference_slot(&setup_slot)
            .reference_slots(reference_slot.as_slice());
        let encode_info = match (picture_h265.as_mut(), picture_av1.as_mut()) {
            (Some(h265), _) => encode_info.push(h265),
            (_, Some(av1)) => encode_info.push(av1),
            (None, None) => encode_info,
        };
        // A session created for QP offsets gets a map with every frame, of zeros without a
        // ramp.
        let mut map_info = resources.qp_offsets.as_ref().map(|map| {
            vk::VideoEncodeQuantizationMapInfoKHR::default()
                .quantization_map(map.view)
                .quantization_map_extent(map.extent)
        });
        let encode_info = match map_info.as_mut() {
            Some(map_info) => encode_info
                .flags(vk::VideoEncodeFlagsKHR::WITH_QUANTIZATION_DELTA_MAP)
                .push(map_info),
            None => encode_info,
        };

        self.record_coding(&bound_slots[..bound_len], &encode_info)
    }

    /// Records the encode command buffer around one encode command.
    fn record_coding(
        &self,
        bound_slots: &[vk::VideoReferenceSlotInfoKHR<'_>],
        encode_info: &vk::VideoEncodeInfoKHR<'_>,
    ) -> Result<(), Error> {
        let resources = &self.resources;
        let device = &resources.device;
        let cmd = resources.encode_command_buffer;
        // Begin restates the rate control in effect on the session; a control command sets a
        // new one.
        let current_layers = self.session_rate.map(|rate| [rate_control_layer(rate)]);
        let mut current_rate_control = self
            .session_rate
            .zip(current_layers.as_ref())
            .map(|(rate, layers)| rate_control(rate, layers));
        let mut current_rate_control_h265 = rate_control_h265();
        let mut current_rate_control_av1 = rate_control_av1();
        let vk_device = device.device();
        // SAFETY: the previous submission has completed, so the command buffer and every
        // object recorded into it are idle. Every structure the commands point to lives until
        // recording ends.
        unsafe {
            self.begin_encode_commands(cmd)?;
            let mut begin_info = vk::VideoBeginCodingInfoKHR::default()
                .video_session(resources.session)
                .video_session_parameters(resources.parameters)
                .reference_slots(bound_slots);
            if let Some(rate_control) = current_rate_control.as_mut() {
                begin_info = begin_info.push(rate_control);
                begin_info = match self.config.codec {
                    Codec::H265 => begin_info.push(&mut current_rate_control_h265),
                    Codec::Av1 => begin_info.push(&mut current_rate_control_av1),
                };
            }
            device.video_queue.cmd_begin_video_coding(cmd, &begin_info);
            self.record_control(cmd);
            vk_device.cmd_begin_query(
                cmd,
                resources.feedback_pool,
                0,
                vk::QueryControlFlags::empty(),
            );
            device.video_encode_queue.cmd_encode_video(cmd, encode_info);
            vk_device.cmd_end_query(cmd, resources.feedback_pool, 0);
            device
                .video_queue
                .cmd_end_video_coding(cmd, &vk::VideoEndCodingInfoKHR::default());

            self.end_encode_commands(cmd)
        }
    }

    /// Records the control command that resets the session on the first frame, or sets a new
    /// rate control after a change.
    ///
    /// # Safety
    ///
    /// The command buffer must be recording, inside a video coding scope.
    unsafe fn record_control(&self, cmd: vk::CommandBuffer) {
        let flags = if self.session_rate.is_none() {
            // A reset sets quality level 0. The session parameters were created for the
            // configured level, which must be the current one when encoding.
            vk::VideoCodingControlFlagsKHR::RESET
                | vk::VideoCodingControlFlagsKHR::ENCODE_RATE_CONTROL
                | vk::VideoCodingControlFlagsKHR::ENCODE_QUALITY_LEVEL
        } else if self.session_rate != Some(self.rate()) {
            vk::VideoCodingControlFlagsKHR::ENCODE_RATE_CONTROL
        } else {
            return;
        };
        let layers = [rate_control_layer(self.rate())];
        let mut rate_control = rate_control(self.rate(), &layers);
        let mut rate_control_h265 = rate_control_h265();
        let mut rate_control_av1 = rate_control_av1();
        let mut quality_level =
            vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(self.config.quality_level);
        let control = vk::VideoCodingControlInfoKHR::default()
            .flags(flags)
            .push(&mut rate_control);
        let mut control = match self.config.codec {
            Codec::H265 => control.push(&mut rate_control_h265),
            Codec::Av1 => control.push(&mut rate_control_av1),
        };
        if flags.contains(vk::VideoCodingControlFlagsKHR::ENCODE_QUALITY_LEVEL) {
            control = control.push(&mut quality_level);
        }
        // SAFETY: the caller guarantees the command buffer is recording a video coding scope,
        // and the structures live until the call returns.
        unsafe {
            self.resources
                .device
                .video_queue
                .cmd_control_video_coding(cmd, &control);
        }
    }

    fn picture_resource(&self, view: vk::ImageView) -> vk::VideoPictureResourceInfoKHR<'static> {
        vk::VideoPictureResourceInfoKHR::default()
            .coded_extent(self.coded)
            .image_view_binding(view)
    }

    /// The rate control the configuration asks for.
    fn rate(&self) -> RateTarget {
        let control = self.config.rate_control;
        RateTarget {
            bitrate: self.config.bitrate,
            peak_bitrate: control
                .mode
                .peak(self.config.bitrate)
                .min(self.driver_max_bitrate),
            frame_rate: self.config.frame_rate,
            control,
        }
    }

    /// Begins the encode command buffer: query resets, the start timestamp and the layout
    /// transitions of the input picture and, on the first frame, the DPB.
    ///
    /// # Safety
    ///
    /// The command buffer must be idle.
    unsafe fn begin_encode_commands(&self, cmd: vk::CommandBuffer) -> Result<(), Error> {
        let resources = &self.resources;
        let vk_device = resources.device.device();
        // SAFETY: the caller guarantees the command buffer is idle.
        unsafe {
            vk_device
                .begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .call("vkBeginCommandBuffer")?;
            vk_device.cmd_reset_query_pool(cmd, resources.feedback_pool, 0, 1);
            if resources.timestamp_pool != vk::QueryPool::null() {
                vk_device.cmd_reset_query_pool(cmd, resources.timestamp_pool, 2, 2);
                vk_device.cmd_write_timestamp2(
                    cmd,
                    vk::PipelineStageFlags2::TOP_OF_PIPE,
                    resources.timestamp_pool,
                    2,
                );
            }

            // The source stage matches the stage the submission waits for the conversion at.
            let mut image_barriers = [vk::ImageMemoryBarrier2::default(); 3];
            image_barriers[0] = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::VIDEO_ENCODE_SRC_KHR)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(resources.picture.image)
                .subresource_range(color_range(0, 1));
            let mut barrier_count = 1;
            if self.session_rate.is_none() {
                image_barriers[barrier_count] = vk::ImageMemoryBarrier2::default()
                    .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                    .dst_access_mask(
                        vk::AccessFlags2::VIDEO_ENCODE_READ_KHR
                            | vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR,
                    )
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::VIDEO_ENCODE_DPB_KHR)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(resources.dpb.image)
                    .subresource_range(color_range(0, resources.dpb_slots));
                barrier_count += 1;
                if let Some(map) = &resources.qp_offsets {
                    // The host wrote the map, and keeps writing it between frames.
                    image_barriers[barrier_count] = vk::ImageMemoryBarrier2::default()
                        .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                        .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR)
                        .old_layout(vk::ImageLayout::PREINITIALIZED)
                        .new_layout(vk::ImageLayout::VIDEO_ENCODE_QUANTIZATION_MAP_KHR)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(map.image.image)
                        .subresource_range(color_range(0, 1));
                    barrier_count += 1;
                }
            }
            vk_device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default()
                    .image_memory_barriers(&image_barriers[..barrier_count]),
            );
        }
        Ok(())
    }

    /// Makes the bitstream visible to the host, writes the end timestamp and ends the encode
    /// command buffer.
    ///
    /// # Safety
    ///
    /// The command buffer must be recording, outside a video coding scope.
    unsafe fn end_encode_commands(&self, cmd: vk::CommandBuffer) -> Result<(), Error> {
        let resources = &self.resources;
        let vk_device = resources.device.device();
        // SAFETY: the caller guarantees the command buffer is recording.
        unsafe {
            let host_barrier = vk::BufferMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
                .src_access_mask(vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR)
                .dst_stage_mask(vk::PipelineStageFlags2::HOST)
                .dst_access_mask(vk::AccessFlags2::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(resources.bitstream.buffer)
                .size(vk::WHOLE_SIZE);
            vk_device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default()
                    .buffer_memory_barriers(slice::from_ref(&host_barrier)),
            );
            if resources.timestamp_pool != vk::QueryPool::null() {
                vk_device.cmd_write_timestamp2(
                    cmd,
                    vk::PipelineStageFlags2::ALL_COMMANDS,
                    resources.timestamp_pool,
                    3,
                );
            }
            vk_device.end_command_buffer(cmd).call("vkEndCommandBuffer")
        }
    }

    /// Reads the bitstream offset and size of the last frame.
    fn feedback(&self) -> Result<(u64, u64), Error> {
        let device = self.resources.device.device();
        let pool = self.resources.feedback_pool;
        let (offset, size, status) = if self.result_status {
            let mut results = [[0_u32; 3]];
            // SAFETY: the query was written by the completed submission.
            unsafe {
                device.get_query_pool_results(
                    pool,
                    0,
                    &mut results,
                    vk::QueryResultFlags::WAIT | vk::QueryResultFlags::WITH_STATUS_KHR,
                )
            }
            .call("vkGetQueryPoolResults")?;
            let [offset, size, status] = results[0];
            (offset, size, Some(status.cast_signed()))
        } else {
            let mut results = [[0_u32; 2]];
            // SAFETY: as above.
            unsafe {
                device.get_query_pool_results(pool, 0, &mut results, vk::QueryResultFlags::WAIT)
            }
            .call("vkGetQueryPoolResults")?;
            let [offset, size] = results[0];
            (offset, size, None)
        };
        if let Some(status) = status.map(vk::QueryResultStatusKHR::from_raw)
            && status != vk::QueryResultStatusKHR::COMPLETE
        {
            return Err(Error::EncodeFailed(status));
        }
        Ok((offset.into(), size.into()))
    }

    fn gpu_times(&self) -> Result<(Option<Duration>, Option<Duration>), Error> {
        let Some(period) = self.timestamp_period else {
            return Ok((None, None));
        };
        let mut ticks = [0_u64; 4];
        // SAFETY: the timestamps were written by the completed submission.
        unsafe {
            self.resources.device.device().get_query_pool_results(
                self.resources.timestamp_pool,
                0,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
            )
        }
        .call("vkGetQueryPoolResults")?;
        let duration = |begin: u64, end: u64| {
            #[expect(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a frame's tick count is far below 2^52 and the result is positive"
            )]
            let nanos = (end.saturating_sub(begin) as f64 * period) as u64;
            Duration::from_nanos(nanos)
        };
        Ok((
            Some(duration(ticks[0], ticks[1])),
            Some(duration(ticks[2], ticks[3])),
        ))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if self.resources.wait_idle(FRAME_TIMEOUT).is_err() {
            warn!("GPU still busy with an encoder that is being dropped, leaking its objects");
            self.resources.leak = true;
            return;
        }
        // SAFETY: no submission is pending.
        unsafe { self.converter.destroy(self.resources.device.device()) };
    }
}

/// What rate control is set up for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RateTarget {
    bitrate: u64,
    peak_bitrate: u64,
    frame_rate: u32,
    control: RateControl,
}

fn rate_control_layer(rate: RateTarget) -> vk::VideoEncodeRateControlLayerInfoKHR<'static> {
    vk::VideoEncodeRateControlLayerInfoKHR::default()
        .average_bitrate(rate.bitrate)
        .max_bitrate(rate.peak_bitrate)
        .frame_rate_numerator(rate.frame_rate)
        .frame_rate_denominator(1)
}

/// The configured mode with a virtual buffer of whole milliseconds, which starts full.
fn rate_control<'a>(
    rate: RateTarget,
    layers: &'a [vk::VideoEncodeRateControlLayerInfoKHR<'static>],
) -> vk::VideoEncodeRateControlInfoKHR<'a> {
    let buffer_ms = virtual_buffer_ms(rate.control.buffer_frames, rate.frame_rate);
    vk::VideoEncodeRateControlInfoKHR::default()
        .rate_control_mode(rate.control.mode.flags())
        .layers(layers)
        .virtual_buffer_size_in_ms(buffer_ms)
        .initial_virtual_buffer_size_in_ms(buffer_ms)
}

/// `frames` frame intervals at `frame_rate`, rounded up to whole milliseconds.
fn virtual_buffer_ms(frames: u32, frame_rate: u32) -> u32 {
    let ms = (u64::from(frames) * 1000).div_ceil(u64::from(frame_rate.max(1)));
    u32::try_from(ms).unwrap_or(u32::MAX)
}

/// No reference pattern flag: those require a regular GOP, and IDRs come on request.
fn rate_control_h265() -> vk::VideoEncodeH265RateControlInfoKHR<'static> {
    vk::VideoEncodeH265RateControlInfoKHR::default()
        .gop_frame_count(u32::MAX)
        .idr_period(u32::MAX)
        .sub_layer_count(1)
}

/// As for H.265: no reference pattern flag, and key frames come on request.
fn rate_control_av1() -> vk::VideoEncodeAV1RateControlInfoKHR<'static> {
    vk::VideoEncodeAV1RateControlInfoKHR::default()
        .gop_frame_count(u32::MAX)
        .key_frame_period(u32::MAX)
        .temporal_layer_count(1)
}

/// The coded size, level and sequence syntax of a stream of `picture`s.
fn stream_syntax(
    caps: &Capabilities,
    picture: vk::Extent2D,
    config: &Config,
    peak_bitrate: u64,
) -> Result<(vk::Extent2D, u32, Sequence), Error> {
    match caps.codec {
        CodecCapabilities::H265(h265_caps) => {
            let limits = Limits::from_capabilities(&caps.video, &caps.encode, &h265_caps);
            let coded = limits
                .coded(picture.width, picture.height)
                .ok_or_else(|| outside_range(&caps.video, picture))?;
            let level = stream_level(&limits, coded, config, peak_bitrate)?;
            let blocks = BlockSizes::from_capabilities(&h265_caps).ok_or_else(|| {
                Error::Unsupported("the driver lists no H.265 CTB or transform sizes".into())
            })?;
            let sequence = h265::Sequence::new(picture, coded, level, blocks, config.bit_depth);
            Ok((coded, level, Sequence::H265(sequence)))
        }
        CodecCapabilities::Av1(av1_caps) => {
            av1_frame(caps, &av1_caps, picture)?;
            let level = av1::level_up_to(
                picture,
                config.frame_rate,
                config.max_frame_rate,
                peak_bitrate,
                av1_caps.max_level,
            )
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "no AV1 level up to the driver's maximum ({}) allows {}x{} at {} Hz and \
                     {peak_bitrate} bit/s",
                    av1_caps.max_level, picture.width, picture.height, config.frame_rate
                ))
            })?;
            let sequence = av1::Sequence::new(picture, level, config.bit_depth);
            Ok((picture, level, Sequence::Av1(sequence)))
        }
    }
}

/// Sequence-level syntax of the stream.
enum Sequence {
    H265(h265::Sequence),
    Av1(av1::Sequence),
}

/// Per-frame syntax of one frame, kept on the stack for the duration of recording.
#[expect(
    clippy::large_enum_variant,
    reason = "stack-allocated once per frame to avoid per-frame heap allocation"
)]
enum Picture {
    H265(h265::Picture),
    Av1(av1::Picture),
}

impl Picture {
    /// Points the syntax structures at each other. Call after the value has reached its final
    /// place.
    fn link(&mut self) {
        match self {
            Self::H265(picture) => picture.link(),
            Self::Av1(picture) => picture.link(),
        }
    }
}

/// Checks that the AV1 encoder takes `frame` as it is. AV1 has no conformance window, so a
/// frame the encoder would pad cannot be cropped back.
fn av1_frame(
    caps: &Capabilities,
    av1: &vk::VideoEncodeAV1CapabilitiesKHR<'_>,
    frame: vk::Extent2D,
) -> Result<(), Error> {
    let alignment = limits::av1_alignment(&caps.video, &caps.encode, av1);
    if !frame.width.is_multiple_of(alignment.width)
        || !frame.height.is_multiple_of(alignment.height)
    {
        return Err(Error::Unsupported(format!(
            "the AV1 encoder pads pictures to a multiple of {}x{}, and AV1 cannot crop the \
             padding; {}x{} is not such a multiple",
            alignment.width, alignment.height, frame.width, frame.height
        )));
    }
    let (min, max) = (caps.video.min_coded_extent, caps.video.max_coded_extent);
    if frame.width < min.width
        || frame.height < min.height
        || frame.width > max.width
        || frame.height > max.height
    {
        return Err(outside_range(&caps.video, frame));
    }
    Ok(())
}

/// The driver's map of QP offsets, where `config` asks for a QP ramp.
fn wanted_quantization_map(
    config: &Config,
    caps: &Capabilities,
    profile: &Profile,
) -> Result<Option<QuantizationMap>, Error> {
    if !config.qp_ramp {
        return Ok(None);
    }
    caps.quantization_map.map(Some).ok_or_else(|| {
        Error::Unsupported(format!(
            "the encoder takes no QP offsets per block for {}",
            profile.name()
        ))
    })
}

fn outside_range(video: &vk::VideoCapabilitiesKHR<'_>, picture: vk::Extent2D) -> Error {
    let (min, max) = (video.min_coded_extent, video.max_coded_extent);
    Error::Unsupported(format!(
        "the encoder supports pictures from {}x{} to {}x{}; {}x{} is outside that range",
        min.width, min.height, max.width, max.height, picture.width, picture.height
    ))
}

fn check_config(config: &Config) -> Result<(), Error> {
    if config.width == 0
        || config.height == 0
        || !config.width.is_multiple_of(2)
        || !config.height.is_multiple_of(2)
    {
        return Err(Error::InvalidInput(format!(
            "picture size {}x{} must be nonzero and even for 4:2:0",
            config.width, config.height
        )));
    }
    if config.frame_rate == 0 || config.bitrate == 0 {
        return Err(Error::InvalidInput(
            "frame rate and bitrate must be nonzero".into(),
        ));
    }
    if let Some(band) = config.alpha_band
        && (!matches!(band.scale, 2 | 4)
            || band.top < config.height + 4
            || !band.top.is_multiple_of(2)
            || band.rows == 0
            || !band.rows.is_multiple_of(2))
    {
        return Err(Error::InvalidInput(format!(
            "the alpha band {band:?} does not fit below a {}x{} picture",
            config.width, config.height
        )));
    }
    if config.rate_control.buffer_frames == 0 {
        return Err(Error::InvalidInput(
            "the rate control buffer must hold at least one frame".into(),
        ));
    }
    if let RateControlMode::Vbr { peak_percent } = config.rate_control.mode
        && peak_percent < 100
    {
        return Err(Error::InvalidInput(format!(
            "the variable bitrate peak is {peak_percent}% of the average; it must be at least 100%"
        )));
    }
    Ok(())
}

/// The level for `coded` pictures at the configured frame rates and `peak_bitrate`.
fn stream_level(
    limits: &Limits,
    coded: vk::Extent2D,
    config: &Config,
    peak_bitrate: u64,
) -> Result<native::StdVideoH265LevelIdc, Error> {
    limits
        .level_up_to(
            coded,
            config.frame_rate,
            config.max_frame_rate,
            peak_bitrate,
        )
        .ok_or_else(|| {
            Error::Unsupported(format!(
                "no H.265 level up to the driver's maximum ({}) allows {}x{} at {} Hz and {} bit/s",
                limits.max_level_idc, coded.width, coded.height, config.frame_rate, peak_bitrate
            ))
        })
}

/// Checks the rate control mode and quality level against what the driver offers.
fn check_driver_support(
    config: &Config,
    encode: &vk::VideoEncodeCapabilitiesKHR<'_>,
) -> Result<(), Error> {
    let (max_quality_levels, rate_control_modes) =
        (encode.max_quality_levels, encode.rate_control_modes);
    if config.quality_level >= max_quality_levels {
        return Err(Error::Unsupported(format!(
            "the driver offers encode quality levels 0 to {}; {} is not one of them",
            max_quality_levels.saturating_sub(1),
            config.quality_level
        )));
    }
    let mode = config.rate_control.mode.flags();
    if !rate_control_modes.contains(mode) {
        return Err(Error::Unsupported(format!(
            "the driver has no {mode:?} rate control (modes: {rate_control_modes:?})"
        )));
    }
    Ok(())
}

fn bound_reference_slots<'a>(
    setup_picture: &'a vk::VideoPictureResourceInfoKHR<'static>,
    reference: Option<Reference>,
    reference_picture: Option<&'a vk::VideoPictureResourceInfoKHR<'static>>,
) -> ([vk::VideoReferenceSlotInfoKHR<'a>; 2], usize) {
    let mut slots = [
        vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(-1)
            .picture_resource(setup_picture),
        vk::VideoReferenceSlotInfoKHR::default(),
    ];
    let len = match (reference, reference_picture) {
        (Some(reference), Some(reference_picture)) => {
            slots[1] = vk::VideoReferenceSlotInfoKHR::default()
                .slot_index(slot_index(reference.slot).into())
                .picture_resource(reference_picture);
            2
        }
        _ => 1,
    };
    (slots, len)
}

fn slot_index(slot: usize) -> u8 {
    u8::try_from(slot).expect("there are at most 16 DPB slots")
}

fn color_range(base_layer: u32, layers: u32) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: base_layer,
        layer_count: layers,
    }
}

#[derive(Clone, Copy, Default)]
struct Image {
    image: vk::Image,
    memory: vk::DeviceMemory,
}

/// The image of per-block QP offsets, which the host writes before each frame.
struct QpOffsets {
    image: Image,
    view: vk::ImageView,
    /// The map's size in blocks.
    extent: vk::Extent2D,
    /// The size of a block in pixels.
    block: vk::Extent2D,
    /// The codec's offset steps per QP step of a ramp, and the largest offset below rate
    /// control's that the driver takes.
    steps_per_qp: i16,
    max_drop: i16,
    /// The image's memory, `row_pitch` bytes per row of blocks.
    mapping: NonNull<i16>,
    row_pitch: usize,
    /// The ramp the map holds, so that an unchanged one is not written again. Zeros
    /// without one.
    written: Option<QpRamp>,
}

impl QpOffsets {
    /// Fills the map with the offsets of `ramp` for a picture whose colour is `picture`
    /// pixels, or with zeros.
    fn write(&mut self, ramp: Option<QpRamp>, picture: (u32, u32)) {
        if self.written != ramp {
            self.fill(ramp, picture);
        }
    }

    fn fill(&mut self, ramp: Option<QpRamp>, picture: (u32, u32)) {
        let columns = self.extent.width as usize;
        for block_row in 0..self.extent.height {
            // SAFETY: the mapping covers `extent.height` rows of `row_pitch` bytes, each
            // aligned for and at least `columns` 16-bit texels wide, and no frame is in
            // flight while the encoder is borrowed mutably.
            let row = unsafe {
                slice::from_raw_parts_mut(
                    self.mapping
                        .byte_add(block_row as usize * self.row_pitch)
                        .as_ptr(),
                    columns,
                )
            };
            match ramp {
                Some(ramp) => ramp.write_row(
                    row,
                    block_row,
                    (self.block.width, self.block.height),
                    picture,
                    ramp.region_drop(self.steps_per_qp, self.max_drop),
                ),
                None => row.fill(0),
            }
        }
        self.written = ramp;
    }
}

struct Bitstream {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
    mapping: Option<NonNull<u8>>,
    coherent: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct InputViewKey {
    image: vk::Image,
    format: vk::Format,
    extent: vk::Extent2D,
    array_layer: u32,
}

#[derive(Clone, Copy)]
struct InputViewEntry {
    key: InputViewKey,
    view: vk::ImageView,
    last_used: u64,
}

/// Bounded LRU cache of input `VkImageView`s, sized to hold Monado swapchain images without
/// per-frame `vkCreateImageView`/`vkDestroyImageView` churn.
struct InputViewCache {
    entries: [Option<InputViewEntry>; convert::INPUT_CACHE_SLOTS],
    tick: u64,
}

impl InputViewCache {
    const fn new() -> Self {
        Self {
            entries: [None; convert::INPUT_CACHE_SLOTS],
            tick: 0,
        }
    }

    /// Looks up `key` in the cache, updating its recency tick on hit. On miss, returns the
    /// index of the free slot or least recently used slot to overwrite.
    fn lookup_or_evict_slot(&mut self, key: InputViewKey) -> Result<(usize, vk::ImageView), usize> {
        self.tick += 1;
        let tick = self.tick;
        for (slot, entry) in self.entries.iter_mut().enumerate() {
            if let Some(entry) = entry
                && entry.key == key
            {
                entry.last_used = tick;
                return Ok((slot, entry.view));
            }
        }
        let slot = self
            .entries
            .iter()
            .position(Option::is_none)
            .unwrap_or_else(|| {
                self.entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, entry)| entry.map_or(0, |e| e.last_used))
                    .map_or(0, |(idx, _)| idx)
            });
        Err(slot)
    }

    fn insert(
        &mut self,
        slot: usize,
        key: InputViewKey,
        view: vk::ImageView,
    ) -> Option<vk::ImageView> {
        self.entries[slot]
            .replace(InputViewEntry {
                key,
                view,
                last_used: self.tick,
            })
            .map(|evicted| evicted.view)
    }

    /// Returns `(slot, view, replaced)` for `key`, creating a new view and evicting the least
    /// recently used slot if full.
    ///
    /// # Safety
    ///
    /// No submitted command buffer may reference any cached view, and `key.image` must be a
    /// live 2D image of `key.format` with layer `key.array_layer`.
    unsafe fn get_or_create(
        &mut self,
        device: &ash::Device,
        key: InputViewKey,
    ) -> Result<(usize, vk::ImageView, bool), Error> {
        let slot = match self.lookup_or_evict_slot(key) {
            Ok((slot, view)) => return Ok((slot, view, false)),
            Err(slot) => slot,
        };

        let view_info = vk::ImageViewCreateInfo::default()
            .image(key.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(key.format)
            .subresource_range(color_range(key.array_layer, 1));
        // SAFETY: the caller guarantees `key.image` is a live 2D image matching `key.format` and
        // `key.array_layer`.
        let view =
            unsafe { device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;
        if let Some(evicted) = self.insert(slot, key, view) {
            // SAFETY: the caller guarantees no submitted command buffer uses cached views.
            unsafe { device.destroy_image_view(evicted, None) };
        }
        Ok((slot, view, true))
    }

    /// Destroys all cached views.
    ///
    /// # Safety
    ///
    /// No submitted command buffer may reference any cached view.
    unsafe fn destroy(&mut self, device: &ash::Device) {
        for entry in &mut self.entries {
            if let Some(entry) = entry.take() {
                // SAFETY: the caller guarantees cached views are idle.
                unsafe { device.destroy_image_view(entry.view, None) };
            }
        }
    }
}

/// Vulkan objects of an encoder. Handles start null and are filled in as they are created, so
/// a partly created set can be dropped.
struct Resources {
    device: Arc<Device>,
    /// The queue that runs the encode.
    encode_queue: Queue,
    session: vk::VideoSessionKHR,
    session_memory: Vec<vk::DeviceMemory>,
    parameters: vk::VideoSessionParametersKHR,
    picture: Image,
    picture_view: vk::ImageView,
    luma_view: vk::ImageView,
    chroma_view: vk::ImageView,
    dpb: Image,
    dpb_slots: u32,
    dpb_views: Vec<vk::ImageView>,
    /// Present when the session takes QP offsets.
    qp_offsets: Option<QpOffsets>,
    bitstream: Bitstream,
    feedback_pool: vk::QueryPool,
    /// Null when the queues cannot write timestamps.
    timestamp_pool: vk::QueryPool,
    compute_pool: vk::CommandPool,
    compute_command_buffer: vk::CommandBuffer,
    encode_pool: vk::CommandPool,
    encode_command_buffer: vk::CommandBuffer,
    /// Timeline: the conversion signals odd values, the encode the even value after it.
    progress: vk::Semaphore,
    submitted: u64,
    /// Cached 2D views of recent input images, destroyed on LRU eviction or drop.
    input_views: InputViewCache,
    /// Set when the GPU may still use the objects, which are then leaked instead of destroyed.
    leak: bool,
}

// SAFETY: the bitstream mapping is plain host memory, only accessed through `&mut Encoder`.
unsafe impl Send for Resources {}

impl Resources {
    fn new(device: Arc<Device>, encode_queue: Queue, dpb_slots: u32) -> Self {
        Self {
            device,
            encode_queue,
            session: vk::VideoSessionKHR::null(),
            session_memory: Vec::new(),
            parameters: vk::VideoSessionParametersKHR::null(),
            picture: Image::default(),
            picture_view: vk::ImageView::null(),
            luma_view: vk::ImageView::null(),
            chroma_view: vk::ImageView::null(),
            dpb: Image::default(),
            dpb_slots,
            dpb_views: Vec::new(),
            qp_offsets: None,
            bitstream: Bitstream {
                buffer: vk::Buffer::null(),
                memory: vk::DeviceMemory::null(),
                size: 0,
                mapping: None,
                coherent: true,
            },
            feedback_pool: vk::QueryPool::null(),
            timestamp_pool: vk::QueryPool::null(),
            compute_pool: vk::CommandPool::null(),
            compute_command_buffer: vk::CommandBuffer::null(),
            encode_pool: vk::CommandPool::null(),
            encode_command_buffer: vk::CommandBuffer::null(),
            progress: vk::Semaphore::null(),
            submitted: 0,
            input_views: InputViewCache::new(),
            leak: false,
        }
    }

    fn create(
        &mut self,
        profile: &Profile,
        caps: &Capabilities,
        coded: vk::Extent2D,
        sequence: &Sequence,
        config: &Config,
    ) -> Result<(), Error> {
        let quantization_map = wanted_quantization_map(config, caps, profile)?;
        self.create_session(profile, caps, coded, quantization_map.is_some())?;
        self.create_parameters(sequence, config.quality_level, quantization_map)?;
        self.create_images(profile, caps, coded)?;
        if let Some(map) = quantization_map {
            self.create_qp_offsets(profile, map, coded)?;
        }
        self.create_bitstream(profile, caps, coded)?;
        self.create_queries(profile, caps)?;
        self.create_commands()
    }

    fn create_session(
        &mut self,
        profile: &Profile,
        caps: &Capabilities,
        coded: vk::Extent2D,
        quantization_maps: bool,
    ) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let flags = if quantization_maps {
            vk::VideoSessionCreateFlagsKHR::ALLOW_ENCODE_QUANTIZATION_DELTA_MAP
        } else {
            vk::VideoSessionCreateFlagsKHR::empty()
        };
        let session_info = vk::VideoSessionCreateInfoKHR::default()
            .flags(flags)
            .queue_family_index(self.encode_queue.family_index)
            .video_profile(profile.info())
            .picture_format(profile.depth().picture_format())
            .max_coded_extent(coded)
            .reference_picture_format(caps.dpb_format.format)
            .max_dpb_slots(self.dpb_slots)
            .max_active_reference_pictures(1)
            .std_header_version(&caps.video.std_header_version);
        // SAFETY: `session_info` and what it points to are valid.
        self.session = unsafe { device.video_queue.create_video_session(&session_info, None) }
            .call("vkCreateVideoSessionKHR")?;

        // SAFETY: the session is valid.
        let count = unsafe {
            device
                .video_queue
                .get_video_session_memory_requirements_len(self.session)
        }
        .call("vkGetVideoSessionMemoryRequirementsKHR")?;
        let mut requirements = vec![vk::VideoSessionMemoryRequirementsKHR::default(); count];
        // SAFETY: as above, with `count` output elements.
        unsafe {
            device
                .video_queue
                .get_video_session_memory_requirements(self.session, &mut requirements)
        }
        .call("vkGetVideoSessionMemoryRequirementsKHR")?;
        let mut binds = Vec::with_capacity(count);
        for requirement in &requirements {
            let memory = self.allocate(
                requirement.memory_requirements,
                vk::MemoryPropertyFlags::empty(),
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            self.session_memory.push(memory);
            binds.push(
                vk::BindVideoSessionMemoryInfoKHR::default()
                    .memory_bind_index(requirement.memory_bind_index)
                    .memory(memory)
                    .memory_size(requirement.memory_requirements.size),
            );
        }
        // SAFETY: each allocation fits its requirement and is bound once.
        unsafe {
            device
                .video_queue
                .bind_video_session_memory(self.session, &binds)
        }
        .call("vkBindVideoSessionMemoryKHR")
    }

    fn create_parameters(
        &mut self,
        sequence: &Sequence,
        quality_level: u32,
        quantization_map: Option<QuantizationMap>,
    ) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let mut quality_info =
            vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(quality_level);
        let info = vk::VideoSessionParametersCreateInfoKHR::default()
            .video_session(self.session)
            .push(&mut quality_info);
        let mut map_info = quantization_map.map(|map| {
            vk::VideoEncodeQuantizationMapSessionParametersCreateInfoKHR::default()
                .quantization_map_texel_size(map.texel_size)
        });
        let info = match map_info.as_mut() {
            Some(map_info) => info
                .flags(vk::VideoSessionParametersCreateFlagsKHR::QUANTIZATION_MAP_COMPATIBLE)
                .push(map_info),
            None => info,
        };
        let create = |info: &vk::VideoSessionParametersCreateInfoKHR<'_>| {
            // SAFETY: `info`, the syntax structures and the sequence they point into are valid.
            unsafe {
                device
                    .video_queue
                    .create_video_session_parameters(info, None)
            }
            .call("vkCreateVideoSessionParametersKHR")
        };
        self.parameters = match sequence {
            Sequence::H265(sequence) => {
                let vps = sequence.vps();
                let sps = sequence.sps();
                let pps = h265::pps();
                let add_info = vk::VideoEncodeH265SessionParametersAddInfoKHR::default()
                    .std_vp_ss(slice::from_ref(&vps))
                    .std_sp_ss(slice::from_ref(&sps))
                    .std_pp_ss(slice::from_ref(&pps));
                let mut h265_info = vk::VideoEncodeH265SessionParametersCreateInfoKHR::default()
                    .max_std_vps_count(1)
                    .max_std_sps_count(1)
                    .max_std_pps_count(1)
                    .parameters_add_info(&add_info);
                create(&info.push(&mut h265_info))?
            }
            Sequence::Av1(sequence) => {
                let header = sequence.header();
                let mut av1_info = vk::VideoEncodeAV1SessionParametersCreateInfoKHR::default()
                    .std_sequence_header(&header)
                    .std_operating_points(slice::from_ref(sequence.operating_point()));
                create(&info.push(&mut av1_info))?
            }
        };
        Ok(())
    }

    /// The driver's encoding of the session's parameters: Annex B VPS, SPS and PPS for H.265, or
    /// the sequence header OBU for AV1.
    fn encoded_parameter_sets(&self, codec: Codec) -> Result<Vec<u8>, Error> {
        let mut h265_info = vk::VideoEncodeH265SessionParametersGetInfoKHR::default()
            .write_std_vps(true)
            .write_std_sps(true)
            .write_std_pps(true);
        let info = vk::VideoEncodeSessionParametersGetInfoKHR::default()
            .video_session_parameters(self.parameters);
        let info = match codec {
            Codec::H265 => info.push(&mut h265_info),
            Codec::Av1 => info,
        };
        let encode_queue = &self.device.video_encode_queue;
        // SAFETY: `info` names valid session parameters.
        let size = unsafe { encode_queue.get_encoded_video_session_parameters_len(&info, None) }
            .call("vkGetEncodedVideoSessionParametersKHR")?;
        let mut h265_feedback = vk::VideoEncodeH265SessionParametersFeedbackInfoKHR::default();
        let feedback = vk::VideoEncodeSessionParametersFeedbackInfoKHR::default();
        let mut feedback = match codec {
            Codec::H265 => feedback.push(&mut h265_feedback),
            Codec::Av1 => feedback,
        };
        let mut data = vec![0_u8; size];
        // SAFETY: `u8` and `MaybeUninit<u8>` have the same layout, and the driver only writes
        // bytes.
        let out = unsafe { &mut *(ptr::from_mut(data.as_mut_slice()) as *mut [MaybeUninit<u8>]) };
        // SAFETY: as above, with `size` bytes of output.
        unsafe {
            encode_queue.get_encoded_video_session_parameters(&info, Some(&mut feedback), out)
        }
        .call("vkGetEncodedVideoSessionParametersKHR")?;
        if feedback.has_overrides == vk::TRUE {
            match codec {
                Codec::H265 => debug!(
                    vps = h265_feedback.has_std_vps_overrides,
                    sps = h265_feedback.has_std_sps_overrides,
                    pps = h265_feedback.has_std_pps_overrides,
                    "driver overrode parameter set fields"
                ),
                Codec::Av1 => debug!("driver overrode sequence header fields"),
            }
        }
        Ok(data)
    }

    fn create_images(
        &mut self,
        profile: &Profile,
        caps: &Capabilities,
        coded: vk::Extent2D,
    ) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let extent = vk::Extent3D {
            width: coded.width,
            height: coded.height,
            depth: 1,
        };
        let families = [
            device.compute_queue().family_index,
            self.encode_queue.family_index,
        ];
        let picture_format = profile.depth().picture_format();
        let [luma_format, chroma_format] = profile.depth().plane_formats();
        let plane_formats = [picture_format, luma_format, chroma_format];
        let mut format_list = vk::ImageFormatListCreateInfo::default().view_formats(&plane_formats);
        let mut profiles = profile.list();
        let mut picture_info = vk::ImageCreateInfo::default()
            .flags(caps::input_image_flags())
            .image_type(vk::ImageType::TYPE_2D)
            .format(picture_format)
            .extent(extent)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(caps::input_image_usage())
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push(&mut format_list)
            .push(&mut profiles);
        picture_info = if families[0] == families[1] {
            picture_info.sharing_mode(vk::SharingMode::EXCLUSIVE)
        } else {
            picture_info
                .sharing_mode(vk::SharingMode::CONCURRENT)
                .queue_family_indices(&families)
        };
        self.picture = self.create_image(&picture_info)?;
        self.luma_view = self.create_view(
            self.picture.image,
            luma_format,
            vk::ImageAspectFlags::PLANE_0,
            0,
            vk::ImageUsageFlags::STORAGE,
        )?;
        self.chroma_view = self.create_view(
            self.picture.image,
            chroma_format,
            vk::ImageAspectFlags::PLANE_1,
            0,
            vk::ImageUsageFlags::STORAGE,
        )?;
        self.picture_view = self.create_view(
            self.picture.image,
            picture_format,
            vk::ImageAspectFlags::COLOR,
            0,
            vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR,
        )?;

        let mut profiles = profile.list();
        let dpb_info = vk::ImageCreateInfo::default()
            .flags(caps.dpb_format.image_create_flags)
            .image_type(caps.dpb_format.image_type)
            .format(caps.dpb_format.format)
            .extent(extent)
            .mip_levels(1)
            .array_layers(self.dpb_slots)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(caps.dpb_format.image_tiling)
            .usage(vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push(&mut profiles);
        self.dpb = self.create_image(&dpb_info)?;
        for layer in 0..self.dpb_slots {
            let view = self.create_view(
                self.dpb.image,
                caps.dpb_format.format,
                vk::ImageAspectFlags::COLOR,
                layer,
                vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
            )?;
            self.dpb_views.push(view);
        }
        Ok(())
    }

    /// Creates the map of QP offsets for pictures coded at `coded` size, in memory the host
    /// writes, filled with zeros.
    fn create_qp_offsets(
        &mut self,
        profile: &Profile,
        map: QuantizationMap,
        coded: vk::Extent2D,
    ) -> Result<(), Error> {
        let extent = vk::Extent2D {
            width: coded.width.div_ceil(map.texel_size.width),
            height: coded.height.div_ceil(map.texel_size.height),
        };
        let mut profiles = profile.list();
        let info = vk::ImageCreateInfo::default()
            .image_type(map.format.image_type)
            .format(map.format.format)
            .extent(extent.into())
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(map.format.image_tiling)
            .usage(vk::ImageUsageFlags::VIDEO_ENCODE_QUANTIZATION_DELTA_MAP_KHR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::PREINITIALIZED)
            .push(&mut profiles);
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let image = self.create_image_in(&info, host, vk::MemoryPropertyFlags::empty())?;
        // Stored at once, so that a failure below still destroys the image.
        let offsets = self.qp_offsets.insert(QpOffsets {
            image,
            view: vk::ImageView::null(),
            extent,
            block: map.texel_size,
            steps_per_qp: match profile.codec() {
                Codec::H265 => 1,
                Codec::Av1 => av1::Q_INDEX_PER_QP,
            },
            max_drop: map.max_drop,
            mapping: NonNull::dangling(),
            row_pitch: 0,
            written: None,
        });
        let device = self.device.device();
        // SAFETY: the image is linear, with one colour aspect, mip level and layer.
        let layout = unsafe {
            device.get_image_subresource_layout(
                image.image,
                vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::COLOR),
            )
        };
        // SAFETY: the memory is host visible and not mapped.
        let memory = unsafe {
            device.map_memory(image.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
        }
        .call("vkMapMemory")?;
        let (Ok(offset), Ok(row_pitch)) = (
            usize::try_from(layout.offset),
            usize::try_from(layout.row_pitch),
        ) else {
            return Err(Error::Unsupported(
                "the QP offset map lies beyond the address space".into(),
            ));
        };
        // SAFETY: the subresource starts `offset` bytes into the mapped allocation.
        let texels = unsafe { memory.byte_add(offset) }.cast::<i16>();
        if !texels.is_aligned() || row_pitch % align_of::<i16>() != 0 {
            return Err(Error::Unsupported(
                "the QP offset map's rows are not aligned for 16-bit texels".into(),
            ));
        }
        offsets.mapping = NonNull::new(texels).ok_or(Error::Unsupported(
            "the driver mapped the QP offset map at a null address".into(),
        ))?;
        offsets.row_pitch = row_pitch;
        offsets.fill(None, (coded.width, coded.height));
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image.image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(map.format.format)
            .subresource_range(color_range(0, 1));
        // SAFETY: `view_info` describes the whole image in its own format.
        let view =
            unsafe { device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;
        if let Some(offsets) = &mut self.qp_offsets {
            offsets.view = view;
        }
        Ok(())
    }

    fn create_image(&self, info: &vk::ImageCreateInfo<'_>) -> Result<Image, Error> {
        self.create_image_in(
            info,
            vk::MemoryPropertyFlags::empty(),
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
    }

    /// Creates an image in memory with the `required` properties, and the `preferred` ones
    /// where a memory type has them.
    fn create_image_in(
        &self,
        info: &vk::ImageCreateInfo<'_>,
        required: vk::MemoryPropertyFlags,
        preferred: vk::MemoryPropertyFlags,
    ) -> Result<Image, Error> {
        let device = self.device.device();
        // SAFETY: `info` and what it points to are valid.
        let image = unsafe { device.create_image(info, None) }.call("vkCreateImage")?;
        // SAFETY: `image` is valid.
        let requirements = unsafe { device.get_image_memory_requirements(image) };
        let memory = self
            .allocate(requirements, required, preferred)
            .and_then(|memory| {
                // SAFETY: `memory` fits `requirements` and the image has no memory bound.
                unsafe { device.bind_image_memory(image, memory, 0) }
                    .call("vkBindImageMemory")
                    .map(|()| memory)
                    .inspect_err(|_| {
                        // SAFETY: nothing uses the allocation.
                        unsafe { device.free_memory(memory, None) };
                    })
            });
        match memory {
            Ok(memory) => Ok(Image { image, memory }),
            Err(error) => {
                // SAFETY: nothing uses the image.
                unsafe { device.destroy_image(image, None) };
                Err(error)
            }
        }
    }

    fn create_view(
        &self,
        image: vk::Image,
        format: vk::Format,
        aspect: vk::ImageAspectFlags,
        layer: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<vk::ImageView, Error> {
        // The picture's usage combines storage and encode, which no single view format allows.
        let mut usage_info = vk::ImageViewUsageCreateInfo::default().usage(usage);
        let info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: aspect,
                ..color_range(layer, 1)
            })
            .push(&mut usage_info);
        // SAFETY: `info` describes a view compatible with `image`.
        unsafe { self.device.device().create_image_view(&info, None) }.call("vkCreateImageView")
    }

    fn create_bitstream(
        &mut self,
        profile: &Profile,
        caps: &Capabilities,
        coded: vk::Extent2D,
    ) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        // An uncompressed 8-bit picture; a CBR frame is far smaller, at either bit depth.
        let size = (u64::from(coded.width) * u64::from(coded.height) * 3 / 2)
            .next_multiple_of(caps.video.min_bitstream_buffer_size_alignment);
        let mut profiles = profile.list();
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::VIDEO_ENCODE_DST_KHR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push(&mut profiles);
        // SAFETY: `info` and what it points to are valid.
        self.bitstream.buffer =
            unsafe { device.device().create_buffer(&info, None) }.call("vkCreateBuffer")?;
        self.bitstream.size = size;
        // SAFETY: the buffer is valid.
        let requirements = unsafe {
            device
                .device()
                .get_buffer_memory_requirements(self.bitstream.buffer)
        };
        // Prefer host-cached memory over uncached write-combined memory because the CPU scans
        // and copies the entire encoded bitstream (100-500 KB) every frame.
        let visible = vk::MemoryPropertyFlags::HOST_VISIBLE;
        let cached = visible | vk::MemoryPropertyFlags::HOST_CACHED;
        let coherent = vk::MemoryPropertyFlags::HOST_COHERENT;
        let memory_type = device
            .memory_type(requirements.memory_type_bits, cached, coherent)
            .or_else(|| device.memory_type(requirements.memory_type_bits, visible, coherent))
            .ok_or_else(|| {
                Error::Unsupported("no host-visible memory type for the encoder's bitstream".into())
            })?;
        let flags = device.memory_type_flags(memory_type);
        self.bitstream.coherent = flags.contains(coherent);
        debug!(
            memory_type,
            cached = flags.contains(vk::MemoryPropertyFlags::HOST_CACHED),
            coherent = self.bitstream.coherent,
            "allocated bitstream buffer"
        );
        let allocate_info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        // SAFETY: `allocate_info` names a memory type of this device.
        self.bitstream.memory = unsafe { device.device().allocate_memory(&allocate_info, None) }
            .call("vkAllocateMemory")?;
        // SAFETY: the memory fits the buffer and is host visible.
        unsafe {
            device
                .device()
                .bind_buffer_memory(self.bitstream.buffer, self.bitstream.memory, 0)
                .call("vkBindBufferMemory")?;
            let mapping = device
                .device()
                .map_memory(
                    self.bitstream.memory,
                    0,
                    vk::WHOLE_SIZE,
                    vk::MemoryMapFlags::empty(),
                )
                .call("vkMapMemory")?;
            self.bitstream.mapping = NonNull::new(mapping.cast::<u8>());
        }
        Ok(())
    }

    fn create_queries(&mut self, profile: &Profile, caps: &Capabilities) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let mut feedback_info = vk::QueryPoolVideoEncodeFeedbackCreateInfoKHR::default()
            .encode_feedback_flags(
                vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BUFFER_OFFSET
                    | vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BYTES_WRITTEN,
            );
        // The profile carries its own chain, which `push` would have to modify.
        feedback_info.p_next = ptr::from_ref(profile.info()).cast::<c_void>();
        let mut info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::VIDEO_ENCODE_FEEDBACK_KHR)
            .query_count(1);
        info.p_next = ptr::from_ref(&feedback_info).cast::<c_void>();
        // SAFETY: `info` and its chain are valid.
        self.feedback_pool =
            unsafe { device.device().create_query_pool(&info, None) }.call("vkCreateQueryPool")?;

        if caps.timestamps {
            let info = vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(4);
            // SAFETY: `info` is valid.
            self.timestamp_pool = unsafe { device.device().create_query_pool(&info, None) }
                .call("vkCreateQueryPool")?;
        }
        Ok(())
    }

    fn create_commands(&mut self) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let vk_device = device.device();
        let create = |family_index| -> Result<(vk::CommandPool, vk::CommandBuffer), Error> {
            let info = vk::CommandPoolCreateInfo::default()
                .flags(
                    vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER
                        | vk::CommandPoolCreateFlags::TRANSIENT,
                )
                .queue_family_index(family_index);
            // SAFETY: `info` is valid.
            let pool = unsafe { vk_device.create_command_pool(&info, None) }
                .call("vkCreateCommandPool")?;
            let allocate_info = vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            // SAFETY: `pool` is valid.
            match unsafe { vk_device.allocate_command_buffers(&allocate_info) } {
                Ok(buffers) => Ok((pool, buffers[0])),
                Err(result) => {
                    // SAFETY: nothing uses the pool.
                    unsafe { vk_device.destroy_command_pool(pool, None) };
                    Err(Error::Vulkan {
                        call: "vkAllocateCommandBuffers",
                        result,
                    })
                }
            }
        };
        (self.compute_pool, self.compute_command_buffer) =
            create(device.compute_queue().family_index)?;
        (self.encode_pool, self.encode_command_buffer) = create(self.encode_queue.family_index)?;

        let mut timeline = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(0);
        let info = vk::SemaphoreCreateInfo::default().push(&mut timeline);
        // SAFETY: `info` is valid.
        self.progress =
            unsafe { vk_device.create_semaphore(&info, None) }.call("vkCreateSemaphore")?;
        Ok(())
    }

    fn allocate(
        &self,
        requirements: vk::MemoryRequirements,
        required: vk::MemoryPropertyFlags,
        preferred: vk::MemoryPropertyFlags,
    ) -> Result<vk::DeviceMemory, Error> {
        let memory_type = self
            .device
            .memory_type(requirements.memory_type_bits, required, preferred)
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "no memory type with {required:?} for the encoder's resources"
                ))
            })?;
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        // SAFETY: `info` names a memory type of this device.
        unsafe { self.device.device().allocate_memory(&info, None) }.call("vkAllocateMemory")
    }

    /// Submits the recorded conversion and encode.
    fn submit(&mut self, wait: Option<SemaphoreWait>) -> Result<(), Error> {
        let device = Arc::clone(&self.device);
        let convert_done = self.submitted + 1;
        let encode_done = self.submitted + 2;

        let wait_info = wait.map(|wait| {
            vk::SemaphoreSubmitInfo::default()
                .semaphore(wait.semaphore)
                .value(wait.value)
                .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
        });
        let convert_signal = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.progress)
            .value(convert_done)
            .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)];
        let convert_commands =
            [vk::CommandBufferSubmitInfo::default().command_buffer(self.compute_command_buffer)];
        let convert = vk::SubmitInfo2::default()
            .wait_semaphore_infos(wait_info.as_slice())
            .command_buffer_infos(&convert_commands)
            .signal_semaphore_infos(&convert_signal);
        device
            .compute_queue()
            .submit(device.device(), &convert, vk::Fence::null())?;
        self.submitted = convert_done;

        let encode_wait = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.progress)
            .value(convert_done)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let encode_signal = [vk::SemaphoreSubmitInfo::default()
            .semaphore(self.progress)
            .value(encode_done)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)];
        let encode_commands =
            [vk::CommandBufferSubmitInfo::default().command_buffer(self.encode_command_buffer)];
        let encode = vk::SubmitInfo2::default()
            .wait_semaphore_infos(&encode_wait)
            .command_buffer_infos(&encode_commands)
            .signal_semaphore_infos(&encode_signal);
        self.encode_queue
            .submit(device.device(), &encode, vk::Fence::null())?;
        self.submitted = encode_done;
        Ok(())
    }

    /// Looks up or creates a cached `VkImageView` for `input`.
    fn input_view(&mut self, input: &InputImage) -> Result<(usize, vk::ImageView, bool), Error> {
        let key = InputViewKey {
            image: input.image,
            format: input.format,
            extent: input.extent,
            array_layer: input.array_layer,
        };
        // SAFETY: `wait_idle` completed before recording this frame, and the caller of `encode`
        // guarantees `input.image` is a live 2D image matching `input.format` and
        // `input.array_layer`.
        unsafe { self.input_views.get_or_create(self.device.device(), key) }
    }

    /// Waits for everything submitted so far.
    fn wait_idle(&mut self, timeout: Duration) -> Result<(), Error> {
        if self.progress != vk::Semaphore::null() && self.submitted > 0 {
            let semaphores = [self.progress];
            let values = [self.submitted];
            let info = vk::SemaphoreWaitInfo::default()
                .semaphores(&semaphores)
                .values(&values);
            let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
            // SAFETY: the semaphore is a valid timeline semaphore.
            match unsafe { self.device.device().wait_semaphores(&info, timeout_ns) } {
                Ok(()) => {}
                Err(vk::Result::TIMEOUT) => return Err(Error::Timeout(timeout)),
                Err(result) => {
                    return Err(Error::Vulkan {
                        call: "vkWaitSemaphores",
                        result,
                    });
                }
            }
        }
        Ok(())
    }

    /// The encoded bytes of the last frame.
    fn bitstream(&self, offset: u64, size: u64) -> Result<&[u8], Error> {
        let mapping = self.bitstream.mapping.ok_or(Error::Vulkan {
            call: "vkMapMemory",
            result: vk::Result::ERROR_MEMORY_MAP_FAILED,
        })?;
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= self.bitstream.size);
        let (Some(_), Ok(offset), Ok(size)) = (end, usize::try_from(offset), usize::try_from(size))
        else {
            return Err(Error::EncodeFailed(
                vk::QueryResultStatusKHR::INSUFFICIENTSTREAM_BUFFER_RANGE,
            ));
        };
        if !self.bitstream.coherent {
            let range = vk::MappedMemoryRange::default()
                .memory(self.bitstream.memory)
                .offset(0)
                .size(vk::WHOLE_SIZE);
            // SAFETY: the bitstream memory is mapped from offset 0, and the encode that wrote it
            // has completed.
            unsafe {
                self.device
                    .device()
                    .invalidate_mapped_memory_ranges(slice::from_ref(&range))
            }
            .call("vkInvalidateMappedMemoryRanges")?;
        }
        // SAFETY: the range lies within the mapped buffer, and the completed frame's writes
        // were made visible to the host.
        Ok(unsafe { slice::from_raw_parts(mapping.as_ptr().add(offset), size) })
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        if self.leak {
            return;
        }
        let device = Arc::clone(&self.device);
        let vk_device = device.device();
        // SAFETY: the owning encoder waited for its submissions, or none were made. Null
        // handles are ignored.
        unsafe {
            self.input_views.destroy(vk_device);
            vk_device.destroy_semaphore(self.progress, None);
            vk_device.destroy_command_pool(self.encode_pool, None);
            vk_device.destroy_command_pool(self.compute_pool, None);
            vk_device.destroy_query_pool(self.timestamp_pool, None);
            vk_device.destroy_query_pool(self.feedback_pool, None);
            vk_device.destroy_buffer(self.bitstream.buffer, None);
            vk_device.free_memory(self.bitstream.memory, None);
            for view in &self.dpb_views {
                vk_device.destroy_image_view(*view, None);
            }
            for view in [self.picture_view, self.luma_view, self.chroma_view] {
                vk_device.destroy_image_view(view, None);
            }
            if let Some(map) = &self.qp_offsets {
                vk_device.destroy_image_view(map.view, None);
            }
            let map = self.qp_offsets.as_ref().map(|map| &map.image);
            for image in [&self.dpb, &self.picture].into_iter().chain(map) {
                vk_device.destroy_image(image.image, None);
                vk_device.free_memory(image.memory, None);
            }
            device
                .video_queue
                .destroy_video_session_parameters(self.parameters, None);
            device.video_queue.destroy_video_session(self.session, None);
            for memory in &self.session_memory {
                vk_device.free_memory(*memory, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: Config = Config {
        width: 2160,
        height: 2160,
        frame_rate: 90,
        max_frame_rate: 90,
        bitrate: 50_000_000,
        rate_control: RateControl {
            mode: RateControlMode::Cbr,
            buffer_frames: 1,
        },
        quality_level: 0,
        codec: Codec::H265,
        bit_depth: BitDepth::Eight,
        alpha_band: None,
        qp_ramp: false,
    };

    const MAX_QUALITY_LEVELS: u32 = 4;

    /// What RADV offers on an RX 9070 XT (Mesa 26.3.1).
    fn radv() -> vk::VideoEncodeCapabilitiesKHR<'static> {
        vk::VideoEncodeCapabilitiesKHR::default()
            .max_quality_levels(MAX_QUALITY_LEVELS)
            .rate_control_modes(
                vk::VideoEncodeRateControlModeFlagsKHR::DISABLED
                    | vk::VideoEncodeRateControlModeFlagsKHR::CBR
                    | vk::VideoEncodeRateControlModeFlagsKHR::VBR,
            )
    }

    fn with_rate_control(mode: RateControlMode, buffer_frames: u32) -> Config {
        Config {
            rate_control: RateControl {
                mode,
                buffer_frames,
            },
            ..CONFIG
        }
    }

    #[test]
    fn encoder_moves_between_threads() {
        fn assert_send<T: Send>() {}
        assert_send::<Encoder>();
    }

    #[test]
    fn the_default_rate_control_is_cbr_over_one_frame() {
        assert_eq!(RateControl::default(), CONFIG.rate_control);
        assert_eq!(virtual_buffer_ms(1, 90), 12);
        assert_eq!(virtual_buffer_ms(1, 120), 9);
    }

    #[test]
    fn the_buffer_holds_whole_milliseconds_of_frames() {
        assert_eq!(virtual_buffer_ms(2, 120), 17);
        assert_eq!(virtual_buffer_ms(4, 90), 45);
        assert_eq!(virtual_buffer_ms(u32::MAX, 1), u32::MAX);
    }

    #[test]
    fn the_peak_is_a_share_of_the_average() {
        assert_eq!(RateControlMode::Cbr.peak(50_000_000), 50_000_000);
        let vbr = |peak_percent| RateControlMode::Vbr { peak_percent };
        assert_eq!(vbr(150).peak(50_000_000), 75_000_000);
        assert_eq!(vbr(200).peak(50_000_000), 100_000_000);
        assert_eq!(vbr(200).peak(u64::MAX), u64::MAX / 100);
    }

    #[test]
    fn accepts_cbr_and_vbr_with_larger_buffers() {
        check_config(&CONFIG).unwrap();
        for buffer_frames in [1, 2, 4] {
            for mode in [
                RateControlMode::Cbr,
                RateControlMode::Vbr { peak_percent: 100 },
                RateControlMode::Vbr { peak_percent: 200 },
            ] {
                let config = with_rate_control(mode, buffer_frames);
                check_config(&config).unwrap();
                check_driver_support(&config, &radv()).unwrap();
            }
        }
    }

    #[test]
    fn rejects_an_empty_buffer() {
        let config = with_rate_control(RateControlMode::Cbr, 0);
        assert!(matches!(check_config(&config), Err(Error::InvalidInput(_))));
    }

    #[test]
    fn rejects_a_peak_below_the_average() {
        let config = with_rate_control(RateControlMode::Vbr { peak_percent: 99 }, 2);
        assert!(matches!(check_config(&config), Err(Error::InvalidInput(_))));
    }

    #[test]
    fn takes_only_the_drivers_quality_levels() {
        for quality_level in 0..MAX_QUALITY_LEVELS {
            let config = Config {
                quality_level,
                ..CONFIG
            };
            check_driver_support(&config, &radv()).unwrap();
        }
        let config = Config {
            quality_level: MAX_QUALITY_LEVELS,
            ..CONFIG
        };
        assert!(matches!(
            check_driver_support(&config, &radv()),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn takes_only_the_drivers_rate_control_modes() {
        let vbr = with_rate_control(RateControlMode::Vbr { peak_percent: 150 }, 2);
        let cbr_only = radv().rate_control_modes(vk::VideoEncodeRateControlModeFlagsKHR::CBR);
        assert!(matches!(
            check_driver_support(&vbr, &cbr_only),
            Err(Error::Unsupported(_))
        ));
        check_driver_support(&CONFIG, &cbr_only).unwrap();
    }

    #[test]
    fn input_view_cache_hits_and_evicts_lru() {
        use ash::vk::Handle as _;

        let key = |id: u64, layer: u32| InputViewKey {
            image: vk::Image::from_raw(id),
            format: vk::Format::R8G8B8A8_UNORM,
            extent: vk::Extent2D {
                width: 2160,
                height: 2160,
            },
            array_layer: layer,
        };

        let mut cache = InputViewCache::new();
        for i in 0..convert::INPUT_CACHE_SLOTS {
            let id = i as u64 + 1;
            let slot = cache.lookup_or_evict_slot(key(id, 0)).unwrap_err();
            assert_eq!(slot, i);
            assert!(
                cache
                    .insert(slot, key(id, 0), vk::ImageView::from_raw(100 + id))
                    .is_none()
            );
        }

        // Touch slot 0 so slot 1 becomes the least recently used entry.
        assert_eq!(
            cache.lookup_or_evict_slot(key(1, 0)),
            Ok((0, vk::ImageView::from_raw(101)))
        );

        // Same image with a different array layer misses and evicts slot 1.
        let evicted_slot = cache.lookup_or_evict_slot(key(1, 1)).unwrap_err();
        assert_eq!(evicted_slot, 1);
        let evicted_view = cache.insert(evicted_slot, key(1, 1), vk::ImageView::from_raw(999));
        assert_eq!(evicted_view, Some(vk::ImageView::from_raw(102)));

        // Slot 0 and the newly inserted key hit; the evicted key misses and evicts slot 2.
        assert_eq!(
            cache.lookup_or_evict_slot(key(1, 0)),
            Ok((0, vk::ImageView::from_raw(101)))
        );
        assert_eq!(
            cache.lookup_or_evict_slot(key(1, 1)),
            Ok((1, vk::ImageView::from_raw(999)))
        );
        assert_eq!(cache.lookup_or_evict_slot(key(2, 0)), Err(2));
    }
}
