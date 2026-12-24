//! Control channel messages and their TCP framing.
//!
//! A frame is `length u32, type u16, body`, where `length` counts the type
//! and body. The body is a set of fields; unknown fields are skipped and
//! unknown message types are reported as [`Received::Unknown`], so a minor
//! version can add both.

use bitflags::bitflags;

use crate::codec::{
    FieldReader, FieldValue, FieldWriter, Put, Records, exact, exact_ref, put_record,
    validate_records,
};
use crate::datagram::StreamId;
use crate::error::{DecodeError, EncodeError};
use crate::frame::AlphaBand;
use crate::types::{Fov, ViewSize};

/// Largest value of the frame length field.
pub const MAX_FRAME_LEN: u32 = 65_536;

/// Largest inner message of a [`Sealed`] frame, so that the frame with the
/// 16-byte tag stays within [`MAX_FRAME_LEN`].
pub const MAX_INNER_LEN: usize = 65_514;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    /// The version this build implements.
    pub const CURRENT: Self = Self {
        major: crate::PROTOCOL_MAJOR,
        minor: crate::PROTOCOL_MINOR,
    };
}

impl FieldValue for ProtocolVersion {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        let bytes = exact_ref::<4>(value)?;
        Ok(Self {
            major: u16::from_le_bytes([bytes[0], bytes[1]]),
            minor: u16::from_le_bytes([bytes[2], bytes[3]]),
        })
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u16(self.major);
        out.put_u16(self.minor);
    }
}

bitflags! {
    /// Bit `n` is set when [`Codec`] value `n` is supported.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct CodecSet: u32 {
        const H264 = 1 << Codec::H264 as u32;
        const H265 = 1 << Codec::H265 as u32;
        const H265_10BIT = 1 << Codec::H265TenBit as u32;
        const AV1 = 1 << Codec::Av1 as u32;
        const AV1_10BIT = 1 << Codec::Av1TenBit as u32;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct FecSet: u32 {
        /// Systematic Reed-Solomon over GF(2^16) (Leopard-RS).
        const REED_SOLOMON_GF16 = 1 << 0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct TrackingSet: u32 {
        const CONTROLLER_POSE = 1 << 0;
        const CONTROLLER_INPUT = 1 << 1;
        const HAPTICS = 1 << 2;
        /// The client sends where the eyes look, from protocol minor
        /// version 7.
        const EYE_GAZE = 1 << 3;
        /// The client sends the joints of the hands holding the
        /// controllers, from protocol minor version 10.
        const HAND_JOINTS = 1 << 4;
    }

    /// Audio streams, from protocol minor version 1.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct AudioSet: u32 {
        /// The server streams what the PC plays for the headset on
        /// [`StreamId::AUDIO_OUTPUT`].
        const OUTPUT = 1 << 0;
        /// The client streams what the headset's microphone captures on
        /// [`StreamId::MICROPHONE`], from protocol minor version 3.
        const MICROPHONE = 1 << 1;
    }

    /// Environment blend modes besides opaque that a headset shows, from
    /// protocol minor version 8.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct BlendSet: u32 {
        /// The headset shows the room behind alpha-blended frames.
        const ALPHA_BLEND = 1 << 0;
    }
}

macro_rules! flags_field {
    ($($ty:ty),*) => {$(
        impl FieldValue for $ty {
            fn decode(value: &[u8]) -> Result<Self, DecodeError> {
                u32::decode(value).map(Self::from_bits_retain)
            }

            fn encode(&self, out: &mut Vec<u8>) {
                out.put_u32(self.bits());
            }
        }
    )*};
}

flags_field!(CodecSet, FecSet, TrackingSet, AudioSet, BlendSet);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    H264 = 0,
    H265 = 1,
    H265TenBit = 2,
    Av1 = 3,
    Av1TenBit = 4,
}

impl Codec {
    #[must_use]
    pub fn flag(self) -> CodecSet {
        CodecSet::from_bits_retain(1 << self as u32)
    }
}

impl FieldValue for Codec {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        match u8::decode(value)? {
            0 => Ok(Self::H264),
            1 => Ok(Self::H265),
            2 => Ok(Self::H265TenBit),
            3 => Ok(Self::Av1),
            4 => Ok(Self::Av1TenBit),
            other => Err(DecodeError::InvalidValue {
                what: "codec",
                value: other.into(),
            }),
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u8(*self as u8);
    }
}

/// What one side supports. Bits this version does not know are kept, so
/// they survive [`Capabilities::intersection`] and re-encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Capabilities {
    pub codecs: CodecSet,
    pub fec: FecSet,
    pub tracking: TrackingSet,
    pub audio: AudioSet,
}

impl Capabilities {
    const CODECS: u16 = 2;
    const FEC: u16 = 3;
    const TRACKING: u16 = 4;

    #[must_use]
    pub fn intersection(self, other: Self) -> Self {
        Self {
            codecs: self.codecs & other.codecs,
            fec: self.fec & other.fec,
            tracking: self.tracking & other.tracking,
            audio: self.audio & other.audio,
        }
    }

    /// Writes the sets, the audio set under `audio_tag` and only when it is
    /// not empty, so a peer without audio sends what minor version 0 sent.
    fn write(&self, fields: &mut FieldWriter<'_>, audio_tag: u16) -> Result<(), EncodeError> {
        fields.put(Self::CODECS, &self.codecs)?;
        fields.put(Self::FEC, &self.fec)?;
        fields.put(Self::TRACKING, &self.tracking)?;
        fields.put_opt(
            audio_tag,
            Some(&self.audio).filter(|audio| !audio.is_empty()),
        )
    }

    fn read(fields: &FieldReader<'_>, audio_tag: u16) -> Result<Self, DecodeError> {
        Ok(Self {
            codecs: fields.required(Self::CODECS)?,
            fec: fields.required(Self::FEC)?,
            tracking: fields.required(Self::TRACKING)?,
            audio: fields.optional(audio_tag)?.unwrap_or_else(AudioSet::empty),
        })
    }
}

/// Client to server, first message on every connection.
#[derive(Debug, Clone, PartialEq)]
pub struct Hello {
    pub version: ProtocolVersion,
    pub capabilities: Capabilities,
    /// Shown in the server's device list.
    pub device_name: Option<String>,
    /// The per-eye size to ask the server to stream.
    pub view_size: ViewSize,
    /// Supported display refresh rates in millihertz.
    pub refresh_rates_millihertz: Vec<u32>,
    /// The headset runtime's vendor id, `XrSystemProperties::vendorId`.
    /// Added in protocol 1.1.
    pub vendor_id: Option<u32>,
    /// The rate the headset's display refreshes at now, in millihertz.
    /// Added in protocol 1.5.
    pub display_refresh_millihertz: Option<u32>,
    /// The foveation to ask the server for: the share of the eye's width
    /// and height to encode, where one thousand turns it off. Without it
    /// the server chooses. Added in protocol 1.6.
    pub foveation: Option<Thousandths>,
    /// The codec to ask the server for, from the shared codec set. Without
    /// it the server chooses. A server whose codec set holds a 10-bit codec
    /// reads it, and older servers skip it, so it has no protocol version.
    pub codec: Option<Codec>,
    /// The blend modes the headset can show besides opaque. Added in
    /// protocol 1.8.
    pub blend: BlendSet,
    /// Each eye's field of view, left first, `XrView::fov` from
    /// `xrLocateViews`. Added in protocol 1.9.
    pub eye_fovs: Option<[Fov; 2]>,
    /// The distance between the eyes in micrometers. Added in protocol 1.9.
    pub ipd_micrometers: Option<u32>,
}

/// Server to client, accepting a [`Hello`] with the same major version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub version: ProtocolVersion,
    /// Intersection of both sides' capabilities.
    pub capabilities: Capabilities,
    pub server_name: Option<String>,
}

/// Why a connection is being closed. Values this version does not know can
/// still be shown to the user as numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CloseReason(pub u16);

impl CloseReason {
    /// Someone ended the session. The client does not come back on its own.
    pub const NORMAL: Self = Self(0);
    /// Major versions differ. [`Close::version`] carries the sender's.
    pub const VERSION_MISMATCH: Self = Self(1);
    /// The pairing code did not match, or the user cancelled.
    pub const PAIRING_FAILED: Self = Self(2);
    /// The server does not know the client's key. The client pairs again.
    pub const AUTH_FAILED: Self = Self(3);
    /// A message could not be decoded or arrived out of order.
    pub const PROTOCOL_ERROR: Self = Self(4);
    /// Another headset is streaming.
    pub const BUSY: Self = Self(5);
    /// The server is stopping. The client keeps trying to reconnect, since
    /// the server may start again.
    pub const STOPPED: Self = Self(6);
    /// No clock sync answer reached the server, so datagrams are blocked in
    /// at least one direction.
    pub const UDP_BLOCKED: Self = Self(7);
}

impl FieldValue for CloseReason {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        u16::decode(value).map(Self)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u16(self.0);
    }
}

/// Either direction, last message before the sender closes the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Close {
    pub reason: CloseReason,
    pub version: Option<ProtocolVersion>,
    /// Human-readable detail for logs and the user.
    pub message: Option<String>,
}

/// Client to server: starts pairing with the code the headset shows. The
/// PAKE values are opaque here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairStart {
    /// PAKE suite identifier.
    pub suite: u8,
    pub share: Vec<u8>,
}

/// Server to client, once the user has entered the code on the PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairResponse {
    pub share: Vec<u8>,
    pub confirm: Vec<u8>,
}

/// Client to server: key confirmation and the client's sealed static key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairFinish {
    pub confirm: Vec<u8>,
    pub sealed_key: Vec<u8>,
}

/// Server to client: the server's sealed static key. Pairing is complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairComplete {
    pub sealed_key: Vec<u8>,
}

/// One Noise IK handshake message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthMessage {
    pub noise: Vec<u8>,
}

/// The payload of both Noise handshake messages: a field set with no fields
/// in this version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AuthPayload;

impl AuthPayload {
    /// Appends the payload, which is empty in this version.
    pub fn encode(&self, _out: &mut Vec<u8>) {}

    /// Reads a payload, skipping fields from newer minor versions.
    ///
    /// # Errors
    ///
    /// Fails if the payload is not a well-formed field set.
    pub fn decode(payload: &[u8]) -> Result<Self, DecodeError> {
        validate_records(payload).map(|()| Self)
    }
}

/// Either direction after `AuthResponse`: an encrypted inner message, as
/// [`ControlMessage::encode_inner`] writes it, followed by its tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    pub ciphertext: Vec<u8>,
}

/// Identifies a session for resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionToken(pub [u8; 16]);

impl FieldValue for SessionToken {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        exact(value).map(Self)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0);
    }
}

/// Client to server after authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionRequest {
    /// Client UDP port for media.
    pub udp_port: u16,
    /// Token of the session to resume, if any.
    pub resume: Option<SessionToken>,
}

/// Server to client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionAccept {
    pub token: SessionToken,
    /// The requested session was resumed rather than a new one started.
    pub resumed: bool,
    /// Server UDP port for media.
    pub udp_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitrateMode {
    Fixed = 0,
    Adaptive = 1,
}

impl FieldValue for BitrateMode {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        match u8::decode(value)? {
            0 => Ok(Self::Fixed),
            1 => Ok(Self::Adaptive),
            other => Err(DecodeError::InvalidValue {
                what: "bitrate mode",
                value: other.into(),
            }),
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u8(*self as u8);
    }
}

/// A share from 0 to 1 in thousandths, as [`Settings`] carries pacing and
/// parity. The wire allows any `u16`; a server holds requests to at most
/// [`Thousandths::ONE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Thousandths(pub u16);

impl Thousandths {
    pub const ONE: Self = Self(1000);

    /// The nearest share to `ratio`, which is held within 0 and 1.
    #[must_use]
    pub fn from_ratio(ratio: f32) -> Self {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let thousandths = (ratio.clamp(0.0, 1.0) * 1000.0).round() as u16;
        Self(thousandths)
    }

    #[must_use]
    pub fn ratio(self) -> f32 {
        f32::from(self.0) / 1000.0
    }
}

impl FieldValue for Thousandths {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        u16::decode(value).map(Self)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u16(self.0);
    }
}

/// A direction as angles from straight ahead in the head's view space, in
/// tenths of a degree: to the right about the head's up axis, then up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct GazeOffset {
    pub right: i16,
    pub up: i16,
}

impl GazeOffset {
    /// The angles to the right and up, in radians.
    #[must_use]
    pub fn radians(self) -> [f32; 2] {
        [self.right, self.up].map(|tenths| f32::from(tenths).to_radians() / 10.0)
    }
}

impl FieldValue for GazeOffset {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        let bytes = exact::<4>(value)?;
        Ok(Self {
            right: i16::from_le_bytes([bytes[0], bytes[1]]),
            up: i16::from_le_bytes([bytes[2], bytes[3]]),
        })
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.right.to_le_bytes());
        out.extend_from_slice(&self.up.to_le_bytes());
    }
}

/// The alpha band each picture carries (section 4.9): its scale and the
/// height of the picture above it. [`AlphaFormat::band`] gives the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AlphaFormat {
    pub scale: u8,
    pub picture_height: u16,
}

impl AlphaFormat {
    /// The band below a picture of `width` in this format, or `None` for a
    /// scale other than 2 or 4.
    #[must_use]
    pub fn band(self, width: u32) -> Option<AlphaBand> {
        AlphaBand::new(self.scale, width, self.picture_height.into())
    }
}

impl FieldValue for AlphaFormat {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        let [scale, low, high] = exact::<3>(value)?;
        Ok(Self {
            scale,
            picture_height: u16::from_le_bytes([low, high]),
        })
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u8(self.scale);
        out.extend_from_slice(&self.picture_height.to_le_bytes());
    }
}

/// Stream settings. Absent fields are unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Settings {
    pub codec: Option<Codec>,
    pub view_size: Option<ViewSize>,
    pub refresh_millihertz: Option<u32>,
    /// Fixed bitrate, or the upper bound in adaptive mode.
    pub bitrate_bps: Option<u64>,
    pub bitrate_mode: Option<BitrateMode>,
    /// Whether the client streams its microphone, from protocol minor
    /// version 3. Absent in a complete `Settings` means off.
    pub microphone: Option<bool>,
    /// Least bitrate in adaptive mode, from protocol minor version 4.
    pub min_bitrate_bps: Option<u64>,
    /// Share of the frame interval over which a frame of the bitrate's
    /// per-frame size is sent, from protocol minor version 4.
    pub pacing: Option<Thousandths>,
    /// Least parity shards per data shard, from protocol minor version 4.
    pub min_parity: Option<Thousandths>,
    /// Most parity shards per data shard, from protocol minor version 4.
    pub max_parity: Option<Thousandths>,
    /// The share of each eye's width and height encoded through the
    /// foveation warp, where one thousand means no foveation, from protocol
    /// minor version 6.
    pub foveation: Option<Thousandths>,
    /// How far the full-resolution band reaches to each side of its center,
    /// as a share of the eye's width and height, from protocol minor
    /// version 7.
    pub fovea: Option<Thousandths>,
    /// Where the band's center looks without eye tracking, from protocol
    /// minor version 7.
    pub fixed_gaze: Option<GazeOffset>,
    /// The alpha band each picture carries, from protocol minor version 8.
    /// Only the server sets it.
    pub alpha: Option<AlphaFormat>,
}

impl Settings {
    /// `self` with the fields `update` sets replaced.
    #[must_use]
    pub fn merged(self, update: Self) -> Self {
        Self {
            codec: update.codec.or(self.codec),
            view_size: update.view_size.or(self.view_size),
            refresh_millihertz: update.refresh_millihertz.or(self.refresh_millihertz),
            bitrate_bps: update.bitrate_bps.or(self.bitrate_bps),
            bitrate_mode: update.bitrate_mode.or(self.bitrate_mode),
            microphone: update.microphone.or(self.microphone),
            min_bitrate_bps: update.min_bitrate_bps.or(self.min_bitrate_bps),
            pacing: update.pacing.or(self.pacing),
            min_parity: update.min_parity.or(self.min_parity),
            max_parity: update.max_parity.or(self.max_parity),
            foveation: update.foveation.or(self.foveation),
            fovea: update.fovea.or(self.fovea),
            fixed_gaze: update.fixed_gaze.or(self.fixed_gaze),
            alpha: update.alpha.or(self.alpha),
        }
    }

    /// `self` without the fields protocol minor version `minor` lacks, for
    /// a peer of that version.
    #[must_use]
    pub fn for_minor(self, minor: u16) -> Self {
        let mut settings = self;
        if minor < 3 {
            settings.microphone = None;
        }
        if minor < 4 {
            settings.min_bitrate_bps = None;
            settings.pacing = None;
            settings.min_parity = None;
            settings.max_parity = None;
        }
        if minor < 6 {
            settings.foveation = None;
        }
        if minor < 7 {
            settings.fovea = None;
            settings.fixed_gaze = None;
        }
        if minor < 8 {
            settings.alpha = None;
        }
        settings
    }

    /// Whether no field is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Client to server: the client cannot decode `stream` until the server
/// sends a keyframe or, from minor version 2, a frame that references
/// `reference`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryRequest {
    pub stream: StreamId,
    /// First frame the client could not decode.
    pub frame_index: Option<u32>,
    /// The last frame the client passed to its decoder, which the server
    /// may predict the next frame from. Absent asks for a keyframe.
    pub reference: Option<u32>,
}

/// Where an app in [`Apps`] comes from. Values this version does not know
/// read as [`AppSource::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppSource {
    /// A game in the PC's Steam library that supports VR.
    Steam,
    /// Any other app the PC can start.
    Other,
}

impl FieldValue for AppSource {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        Ok(match u8::decode(value)? {
            0 => Self::Steam,
            _ => Self::Other,
        })
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u8(match self {
            Self::Steam => 0,
            Self::Other => 1,
        });
    }
}

/// An app the PC can start for the headset.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct App {
    /// What [`StartApp`] names it by.
    pub id: String,
    pub name: String,
    pub source: AppSource,
    /// The PC started it and waits for it to connect.
    pub starting: bool,
}

/// Server to client, from minor version 12: the apps the PC can start and
/// whether one runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Apps {
    /// OpenXR apps connected to the PC's runtime.
    pub running: u16,
    pub apps: Vec<App>,
    /// Why the last start failed.
    pub error: Option<String>,
}

/// Client to server, from minor version 12: start an app from [`Apps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartApp {
    pub id: String,
}

/// Field layout of one message body.
trait Body: Sized {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError>;
    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError>;
}

impl Hello {
    const AUDIO: u16 = 9;

    /// `self` without the optional fields protocol minor version `minor`
    /// lacks, as a peer of that version sends it.
    #[must_use]
    pub fn for_minor(self, minor: u16) -> Self {
        let mut hello = self;
        if minor < 1 {
            hello.vendor_id = None;
        }
        if minor < 5 {
            hello.display_refresh_millihertz = None;
        }
        if minor < 9 {
            hello.eye_fovs = None;
            hello.ipd_micrometers = None;
        }
        hello
    }
}

impl Body for Hello {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.version)?;
        self.capabilities.write(fields, Self::AUDIO)?;
        fields.put_opt(5, self.device_name.as_ref())?;
        fields.put(6, &self.view_size)?;
        fields.put(7, &self.refresh_rates_millihertz)?;
        fields.put_opt(8, self.vendor_id.as_ref())?;
        fields.put_opt(10, self.display_refresh_millihertz.as_ref())?;
        fields.put_opt(11, self.foveation.as_ref())?;
        fields.put_opt(12, self.codec.as_ref())?;
        fields.put_opt(13, Some(&self.blend).filter(|blend| !blend.is_empty()))?;
        fields.put_opt(14, self.eye_fovs.as_ref())?;
        fields.put_opt(15, self.ipd_micrometers.as_ref())
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            version: fields.required(1)?,
            capabilities: Capabilities::read(fields, Self::AUDIO)?,
            device_name: fields.optional(5)?,
            view_size: fields.required(6)?,
            refresh_rates_millihertz: fields.required(7)?,
            vendor_id: fields.optional(8)?,
            display_refresh_millihertz: fields.optional(10)?,
            foveation: fields.optional(11)?,
            codec: fields.optional(12)?,
            blend: fields.optional(13)?.unwrap_or_else(BlendSet::empty),
            eye_fovs: fields.optional(14)?,
            ipd_micrometers: fields.optional(15)?,
        })
    }
}

impl Welcome {
    const AUDIO: u16 = 6;
}

impl Body for Welcome {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.version)?;
        self.capabilities.write(fields, Self::AUDIO)?;
        fields.put_opt(5, self.server_name.as_ref())
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            version: fields.required(1)?,
            capabilities: Capabilities::read(fields, Self::AUDIO)?,
            server_name: fields.optional(5)?,
        })
    }
}

impl Body for Close {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.reason)?;
        fields.put_opt(2, self.version.as_ref())?;
        fields.put_opt(3, self.message.as_ref())
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            reason: fields.required(1)?,
            version: fields.optional(2)?,
            message: fields.optional(3)?,
        })
    }
}

impl Body for PairStart {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.suite)?;
        fields.put(2, &self.share)
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            suite: fields.required(1)?,
            share: fields.required(2)?,
        })
    }
}

impl Body for PairResponse {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.share)?;
        fields.put(2, &self.confirm)
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            share: fields.required(1)?,
            confirm: fields.required(2)?,
        })
    }
}

impl Body for PairFinish {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.confirm)?;
        fields.put(2, &self.sealed_key)
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            confirm: fields.required(1)?,
            sealed_key: fields.required(2)?,
        })
    }
}

impl Body for PairComplete {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.sealed_key)
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            sealed_key: fields.required(1)?,
        })
    }
}

impl Body for AuthMessage {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.noise)
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            noise: fields.required(1)?,
        })
    }
}

impl Body for Sealed {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.ciphertext)
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            ciphertext: fields.required(1)?,
        })
    }
}

impl Body for SessionRequest {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.udp_port)?;
        fields.put_opt(2, self.resume.as_ref())
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            udp_port: fields.required(1)?,
            resume: fields.optional(2)?,
        })
    }
}

impl Body for SessionAccept {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.token)?;
        fields.put(2, &self.resumed)?;
        fields.put(3, &self.udp_port)
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            token: fields.required(1)?,
            resumed: fields.required(2)?,
            udp_port: fields.required(3)?,
        })
    }
}

impl Body for Settings {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put_opt(1, self.codec.as_ref())?;
        fields.put_opt(2, self.view_size.as_ref())?;
        fields.put_opt(3, self.refresh_millihertz.as_ref())?;
        fields.put_opt(4, self.bitrate_bps.as_ref())?;
        fields.put_opt(5, self.bitrate_mode.as_ref())?;
        fields.put_opt(6, self.microphone.as_ref())?;
        fields.put_opt(7, self.min_bitrate_bps.as_ref())?;
        fields.put_opt(8, self.pacing.as_ref())?;
        fields.put_opt(9, self.min_parity.as_ref())?;
        fields.put_opt(10, self.max_parity.as_ref())?;
        fields.put_opt(11, self.foveation.as_ref())?;
        fields.put_opt(12, self.fovea.as_ref())?;
        fields.put_opt(13, self.fixed_gaze.as_ref())?;
        fields.put_opt(14, self.alpha.as_ref())
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            codec: fields.optional(1)?,
            view_size: fields.optional(2)?,
            refresh_millihertz: fields.optional(3)?,
            bitrate_bps: fields.optional(4)?,
            bitrate_mode: fields.optional(5)?,
            microphone: fields.optional(6)?,
            min_bitrate_bps: fields.optional(7)?,
            pacing: fields.optional(8)?,
            min_parity: fields.optional(9)?,
            max_parity: fields.optional(10)?,
            foveation: fields.optional(11)?,
            fovea: fields.optional(12)?,
            fixed_gaze: fields.optional(13)?,
            alpha: fields.optional(14)?,
        })
    }
}

impl Body for RecoveryRequest {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.stream.0)?;
        fields.put_opt(2, self.frame_index.as_ref())?;
        fields.put_opt(3, self.reference.as_ref())
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            stream: StreamId(fields.required(1)?),
            frame_index: fields.optional(2)?,
            reference: fields.optional(3)?,
        })
    }
}

impl Apps {
    /// The record tag of each app in field 2.
    const APP: u16 = 1;
}

impl Body for App {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.id)?;
        fields.put(2, &self.name)?;
        fields.put(3, &self.source)?;
        fields.put_opt(4, self.starting.then_some(&true))
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            id: fields.required(1)?,
            name: fields.required(2)?,
            source: fields.required(3)?,
            starting: fields.optional(4)?.unwrap_or_default(),
        })
    }
}

impl Body for Apps {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        let mut list = Vec::new();
        for app in &self.apps {
            let mut body = Vec::new();
            app.write(&mut FieldWriter::new(&mut body))?;
            put_record(&mut list, Self::APP, |out| out.extend_from_slice(&body))?;
        }
        fields.put(1, &self.running)?;
        fields.put(2, &list)?;
        fields.put_opt(3, self.error.as_ref())
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        let list: Vec<u8> = fields.required(2)?;
        let apps = Records::new(&list)
            .filter_map(|record| match record {
                Ok((Self::APP, body)) => {
                    Some(FieldReader::new(body).and_then(|app| App::read(&app)))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            running: fields.required(1)?,
            apps,
            error: fields.optional(3)?,
        })
    }
}

impl Body for StartApp {
    fn write(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        fields.put(1, &self.id)
    }

    fn read(fields: &FieldReader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            id: fields.required(1)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ControlMessage {
    Hello(Hello),
    Welcome(Welcome),
    Close(Close),
    PairStart(PairStart),
    PairResponse(PairResponse),
    PairFinish(PairFinish),
    PairComplete(PairComplete),
    /// Client to server, Noise IK message 1.
    AuthInit(AuthMessage),
    /// Server to client, Noise IK message 2.
    AuthResponse(AuthMessage),
    Sealed(Sealed),
    SessionRequest(SessionRequest),
    SessionAccept(SessionAccept),
    /// Server to client: settings now in effect.
    Settings(Settings),
    /// Client to server: settings the user asked for on the headset.
    SettingsRequest(Settings),
    /// Either direction, whenever the sender has sent nothing else for
    /// 500 ms.
    Heartbeat,
    RecoveryRequest(RecoveryRequest),
    /// Server to client, from minor version 12.
    Apps(Apps),
    /// Client to server, from minor version 12.
    StartApp(StartApp),
}

/// A frame taken off the control stream.
#[derive(Debug, Clone, PartialEq)]
pub enum Received {
    Message(ControlMessage),
    /// A message type from a newer minor version. The receiver ignores it.
    Unknown(u16),
}

impl ControlMessage {
    const HELLO: u16 = 0x0001;
    const WELCOME: u16 = 0x0002;
    const CLOSE: u16 = 0x0003;
    const PAIR_START: u16 = 0x0010;
    const PAIR_RESPONSE: u16 = 0x0011;
    const PAIR_FINISH: u16 = 0x0012;
    const PAIR_COMPLETE: u16 = 0x0013;
    const AUTH_INIT: u16 = 0x0020;
    const AUTH_RESPONSE: u16 = 0x0021;
    const SEALED: u16 = 0x0022;
    const SESSION_REQUEST: u16 = 0x0030;
    const SESSION_ACCEPT: u16 = 0x0031;
    const SETTINGS: u16 = 0x0040;
    const SETTINGS_REQUEST: u16 = 0x0041;
    const HEARTBEAT: u16 = 0x0050;
    const RECOVERY_REQUEST: u16 = 0x0060;
    const APPS: u16 = 0x0070;
    const START_APP: u16 = 0x0071;

    fn message_type(&self) -> u16 {
        match self {
            Self::Hello(_) => Self::HELLO,
            Self::Welcome(_) => Self::WELCOME,
            Self::Close(_) => Self::CLOSE,
            Self::PairStart(_) => Self::PAIR_START,
            Self::PairResponse(_) => Self::PAIR_RESPONSE,
            Self::PairFinish(_) => Self::PAIR_FINISH,
            Self::PairComplete(_) => Self::PAIR_COMPLETE,
            Self::AuthInit(_) => Self::AUTH_INIT,
            Self::AuthResponse(_) => Self::AUTH_RESPONSE,
            Self::Sealed(_) => Self::SEALED,
            Self::SessionRequest(_) => Self::SESSION_REQUEST,
            Self::SessionAccept(_) => Self::SESSION_ACCEPT,
            Self::Settings(_) => Self::SETTINGS,
            Self::SettingsRequest(_) => Self::SETTINGS_REQUEST,
            Self::Heartbeat => Self::HEARTBEAT,
            Self::RecoveryRequest(_) => Self::RECOVERY_REQUEST,
            Self::Apps(_) => Self::APPS,
            Self::StartApp(_) => Self::START_APP,
        }
    }

    fn write_body(&self, fields: &mut FieldWriter<'_>) -> Result<(), EncodeError> {
        match self {
            Self::Hello(body) => body.write(fields),
            Self::Welcome(body) => body.write(fields),
            Self::Close(body) => body.write(fields),
            Self::PairStart(body) => body.write(fields),
            Self::PairResponse(body) => body.write(fields),
            Self::PairFinish(body) => body.write(fields),
            Self::PairComplete(body) => body.write(fields),
            Self::AuthInit(body) | Self::AuthResponse(body) => body.write(fields),
            Self::Sealed(body) => body.write(fields),
            Self::SessionRequest(body) => body.write(fields),
            Self::SessionAccept(body) => body.write(fields),
            Self::Settings(body) | Self::SettingsRequest(body) => body.write(fields),
            Self::Heartbeat => Ok(()),
            Self::RecoveryRequest(body) => body.write(fields),
            Self::Apps(body) => body.write(fields),
            Self::StartApp(body) => body.write(fields),
        }
    }

    fn read_body(message_type: u16, body: &[u8]) -> Result<Received, DecodeError> {
        let fields = || FieldReader::<16>::new(body);
        let message = match message_type {
            Self::HELLO => Self::Hello(Hello::read(&fields()?)?),
            Self::WELCOME => Self::Welcome(Welcome::read(&fields()?)?),
            Self::CLOSE => Self::Close(Close::read(&fields()?)?),
            Self::PAIR_START => Self::PairStart(PairStart::read(&fields()?)?),
            Self::PAIR_RESPONSE => Self::PairResponse(PairResponse::read(&fields()?)?),
            Self::PAIR_FINISH => Self::PairFinish(PairFinish::read(&fields()?)?),
            Self::PAIR_COMPLETE => Self::PairComplete(PairComplete::read(&fields()?)?),
            Self::AUTH_INIT => Self::AuthInit(AuthMessage::read(&fields()?)?),
            Self::AUTH_RESPONSE => Self::AuthResponse(AuthMessage::read(&fields()?)?),
            Self::SEALED => Self::Sealed(Sealed::read(&fields()?)?),
            Self::SESSION_REQUEST => Self::SessionRequest(SessionRequest::read(&fields()?)?),
            Self::SESSION_ACCEPT => Self::SessionAccept(SessionAccept::read(&fields()?)?),
            Self::SETTINGS => Self::Settings(Settings::read(&fields()?)?),
            Self::SETTINGS_REQUEST => Self::SettingsRequest(Settings::read(&fields()?)?),
            Self::HEARTBEAT => {
                validate_records(body)?;
                Self::Heartbeat
            }
            Self::RECOVERY_REQUEST => Self::RecoveryRequest(RecoveryRequest::read(&fields()?)?),
            Self::APPS => Self::Apps(Apps::read(&fields()?)?),
            Self::START_APP => Self::StartApp(StartApp::read(&fields()?)?),
            other => return Ok(Received::Unknown(other)),
        };
        Ok(Received::Message(message))
    }

    /// Appends one length-prefixed frame.
    ///
    /// # Errors
    ///
    /// Fails if a field exceeds 65 535 bytes or the frame exceeds
    /// [`MAX_FRAME_LEN`]. Nothing is appended in that case.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let start = out.len();
        out.put_u32(0);
        out.put_u16(self.message_type());
        let written = self.write_body(&mut FieldWriter::new(out));
        let len = out.len() - start - 4;
        let frame_len = written.and_then(|()| {
            u32::try_from(len)
                .ok()
                .filter(|&len| len <= MAX_FRAME_LEN)
                .ok_or(EncodeError::FrameTooLarge { len })
        });
        match frame_len {
            Ok(frame_len) => {
                out[start..start + 4].copy_from_slice(&frame_len.to_le_bytes());
                Ok(())
            }
            Err(error) => {
                out.truncate(start);
                Err(error)
            }
        }
    }
}

impl ControlMessage {
    /// Appends the inner message of a [`Sealed`] frame: the message type
    /// and body without the length prefix.
    ///
    /// # Errors
    ///
    /// Fails if a field exceeds 65 535 bytes or the message exceeds
    /// [`MAX_INNER_LEN`]. Nothing is appended in that case.
    pub fn encode_inner(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let start = out.len();
        out.put_u16(self.message_type());
        let written = self.write_body(&mut FieldWriter::new(out)).and_then(|()| {
            let len = out.len() - start;
            if len > MAX_INNER_LEN {
                Err(EncodeError::FrameTooLarge { len })
            } else {
                Ok(())
            }
        });
        if written.is_err() {
            out.truncate(start);
        }
        written
    }

    /// Reads the decrypted inner message of a [`Sealed`] frame.
    ///
    /// # Errors
    ///
    /// Fails if the message type is missing or a known message is
    /// malformed.
    pub fn decode_inner(inner: &[u8]) -> Result<Received, DecodeError> {
        let (message_type, body) = inner.split_first_chunk().ok_or(DecodeError::Truncated)?;
        Self::read_body(u16::from_le_bytes(*message_type), body)
    }
}

struct RawFrame<'a> {
    message_type: u16,
    body: &'a [u8],
    /// Bytes the frame occupies in the buffer, length prefix included.
    len: usize,
}

/// Splits one frame off the front of `buf`, or returns `None` if `buf` does
/// not hold a whole frame yet.
fn split_frame(buf: &[u8]) -> Result<Option<RawFrame<'_>>, DecodeError> {
    let Some((len, rest)) = buf.split_first_chunk() else {
        return Ok(None);
    };
    let len = u32::from_le_bytes(*len);
    if !(2..=MAX_FRAME_LEN).contains(&len) {
        return Err(DecodeError::FrameLength(len));
    }
    let len = usize::try_from(len).map_err(|_| DecodeError::FrameLength(len))?;
    let Some(frame) = rest.get(..len) else {
        return Ok(None);
    };
    let (message_type, body) = frame.split_first_chunk().ok_or(DecodeError::Truncated)?;
    Ok(Some(RawFrame {
        message_type: u16::from_le_bytes(*message_type),
        body,
        len: 4 + len,
    }))
}

/// Takes one frame off the front of `buf`, returning it and the number of
/// bytes it occupied, or `None` if `buf` does not hold a whole frame yet.
///
/// # Errors
///
/// Fails if the length prefix is out of range or a known message is
/// malformed. The connection cannot continue after either.
pub fn decode_frame(buf: &[u8]) -> Result<Option<(Received, usize)>, DecodeError> {
    let Some(frame) = split_frame(buf)? else {
        return Ok(None);
    };
    let received = ControlMessage::read_body(frame.message_type, frame.body)?;
    Ok(Some((received, frame.len)))
}

/// Reads only the protocol version from a `Hello` or `Welcome` frame at the
/// front of `buf`. Those frames keep field 1 across major versions, so this
/// works when [`decode_frame`] fails on a peer's other fields. Returns
/// `None` if `buf` does not hold a whole frame yet or the frame is another
/// message type.
///
/// # Errors
///
/// Fails if the length prefix is out of range or field 1 is missing or
/// malformed.
pub fn peek_version(buf: &[u8]) -> Result<Option<ProtocolVersion>, DecodeError> {
    match split_frame(buf)? {
        Some(frame)
            if matches!(
                frame.message_type,
                ControlMessage::HELLO | ControlMessage::WELCOME
            ) =>
        {
            FieldReader::<2>::new(frame.body)?.required(1).map(Some)
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::codec::put_record;
    use crate::types::strategy::{fov, view_size};

    fn version() -> impl Strategy<Value = ProtocolVersion> {
        (any::<u16>(), any::<u16>()).prop_map(|(major, minor)| ProtocolVersion { major, minor })
    }

    fn capabilities() -> impl Strategy<Value = Capabilities> {
        (any::<u32>(), any::<u32>(), any::<u32>(), any::<u32>()).prop_map(
            |(codecs, fec, tracking, audio)| Capabilities {
                codecs: CodecSet::from_bits_retain(codecs),
                fec: FecSet::from_bits_retain(fec),
                tracking: TrackingSet::from_bits_retain(tracking),
                audio: AudioSet::from_bits_retain(audio),
            },
        )
    }

    fn bytes() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(any::<u8>(), 0..48)
    }

    fn text() -> impl Strategy<Value = String> {
        "\\PC{0,24}"
    }

    fn codec() -> impl Strategy<Value = Codec> {
        prop_oneof![
            Just(Codec::H264),
            Just(Codec::H265),
            Just(Codec::H265TenBit),
            Just(Codec::Av1),
            Just(Codec::Av1TenBit),
        ]
    }

    fn thousandths() -> impl Strategy<Value = Option<Thousandths>> {
        any::<Option<u16>>().prop_map(|value| value.map(Thousandths))
    }

    fn settings() -> impl Strategy<Value = Settings> {
        (
            (
                proptest::option::of(codec()),
                proptest::option::of(view_size()),
                any::<Option<u32>>(),
                any::<Option<u64>>(),
                proptest::option::of(prop_oneof![
                    Just(BitrateMode::Fixed),
                    Just(BitrateMode::Adaptive)
                ]),
                any::<Option<bool>>(),
            ),
            (
                any::<Option<u64>>(),
                thousandths(),
                thousandths(),
                thousandths(),
                thousandths(),
            ),
            (
                thousandths(),
                proptest::option::of(gaze_offset()),
                proptest::option::of((any::<u8>(), any::<u16>()).prop_map(
                    |(scale, picture_height)| AlphaFormat {
                        scale,
                        picture_height,
                    },
                )),
            ),
        )
            .prop_map(
                |(
                    (codec, view_size, refresh_millihertz, bitrate_bps, bitrate_mode, microphone),
                    (min_bitrate_bps, pacing, min_parity, max_parity, foveation),
                    (fovea, fixed_gaze, alpha),
                )| Settings {
                    codec,
                    view_size,
                    refresh_millihertz,
                    bitrate_bps,
                    bitrate_mode,
                    microphone,
                    min_bitrate_bps,
                    pacing,
                    min_parity,
                    max_parity,
                    foveation,
                    fovea,
                    fixed_gaze,
                    alpha,
                },
            )
    }

    fn gaze_offset() -> impl Strategy<Value = GazeOffset> {
        (any::<i16>(), any::<i16>()).prop_map(|(right, up)| GazeOffset { right, up })
    }

    fn token() -> impl Strategy<Value = SessionToken> {
        any::<[u8; 16]>().prop_map(SessionToken)
    }

    #[expect(clippy::too_many_lines, reason = "one strategy per message type")]
    fn message() -> impl Strategy<Value = ControlMessage> {
        prop_oneof![
            (
                version(),
                capabilities(),
                proptest::option::of(text()),
                view_size(),
                proptest::collection::vec(any::<u32>(), 0..8),
                any::<Option<u32>>(),
                any::<Option<u32>>(),
                thousandths(),
                any::<u32>(),
                proptest::option::of([fov(), fov()]),
                any::<Option<u32>>(),
            )
                .prop_map(
                    |(
                        version,
                        capabilities,
                        device_name,
                        view_size,
                        refresh,
                        vendor_id,
                        display,
                        foveation,
                        blend,
                        eye_fovs,
                        ipd_micrometers,
                    )| {
                        ControlMessage::Hello(Hello {
                            version,
                            capabilities,
                            device_name,
                            view_size,
                            refresh_rates_millihertz: refresh,
                            vendor_id,
                            display_refresh_millihertz: display,
                            foveation,
                            codec: None,
                            blend: BlendSet::from_bits_retain(blend),
                            eye_fovs,
                            ipd_micrometers,
                        })
                    }
                ),
            (version(), capabilities(), proptest::option::of(text())).prop_map(
                |(version, capabilities, server_name)| ControlMessage::Welcome(Welcome {
                    version,
                    capabilities,
                    server_name,
                })
            ),
            (
                any::<u16>(),
                proptest::option::of(version()),
                proptest::option::of(text())
            )
                .prop_map(|(reason, version, message)| ControlMessage::Close(Close {
                    reason: CloseReason(reason),
                    version,
                    message,
                })),
            (any::<u8>(), bytes())
                .prop_map(|(suite, share)| ControlMessage::PairStart(PairStart { suite, share })),
            (bytes(), bytes()).prop_map(|(share, confirm)| ControlMessage::PairResponse(
                PairResponse { share, confirm }
            )),
            (bytes(), bytes()).prop_map(|(confirm, sealed_key)| ControlMessage::PairFinish(
                PairFinish {
                    confirm,
                    sealed_key
                }
            )),
            bytes()
                .prop_map(|sealed_key| ControlMessage::PairComplete(PairComplete { sealed_key })),
            bytes().prop_map(|noise| ControlMessage::AuthInit(AuthMessage { noise })),
            bytes().prop_map(|noise| ControlMessage::AuthResponse(AuthMessage { noise })),
            bytes().prop_map(|ciphertext| ControlMessage::Sealed(Sealed { ciphertext })),
            (any::<u16>(), proptest::option::of(token())).prop_map(|(udp_port, resume)| {
                ControlMessage::SessionRequest(SessionRequest { udp_port, resume })
            }),
            (token(), any::<bool>(), any::<u16>()).prop_map(|(token, resumed, udp_port)| {
                ControlMessage::SessionAccept(SessionAccept {
                    token,
                    resumed,
                    udp_port,
                })
            }),
            settings().prop_map(ControlMessage::Settings),
            settings().prop_map(ControlMessage::SettingsRequest),
            Just(ControlMessage::Heartbeat),
            (any::<u8>(), any::<Option<u32>>(), any::<Option<u32>>()).prop_map(
                |(stream, frame_index, reference)| {
                    ControlMessage::RecoveryRequest(RecoveryRequest {
                        stream: StreamId(stream),
                        frame_index,
                        reference,
                    })
                }
            ),
            apps().prop_map(ControlMessage::Apps),
            text().prop_map(|id| ControlMessage::StartApp(StartApp { id })),
        ]
    }

    fn apps() -> impl Strategy<Value = Apps> {
        (
            any::<u16>(),
            proptest::collection::vec(app(), 0..6),
            proptest::option::of(text()),
        )
            .prop_map(|(running, apps, error)| Apps {
                running,
                apps,
                error,
            })
    }

    fn app() -> impl Strategy<Value = App> {
        (
            text(),
            text(),
            prop_oneof![Just(AppSource::Steam), Just(AppSource::Other)],
            any::<bool>(),
        )
            .prop_map(|(id, name, source, starting)| App {
                id,
                name,
                source,
                starting,
            })
    }

    #[test]
    fn apps_layout() {
        let apps = ControlMessage::Apps(Apps {
            running: 0,
            apps: vec![App {
                id: "wayvr".into(),
                name: "WayVR".into(),
                source: AppSource::Other,
                starting: true,
            }],
            error: None,
        });
        #[rustfmt::skip]
        let expected = [
            44, 0, 0, 0, 0x70, 0,
            1, 0, 2, 0, 0, 0,
            2, 0, 32, 0,
            1, 0, 28, 0,
            1, 0, 5, 0, b'w', b'a', b'y', b'v', b'r',
            2, 0, 5, 0, b'W', b'a', b'y', b'V', b'R',
            3, 0, 1, 0, 1,
            4, 0, 1, 0, 1,
        ];
        assert_eq!(encode(&apps), expected);
    }

    #[test]
    fn an_unknown_app_source_reads_as_other_and_unknown_list_records_are_skipped() {
        let mut app = Vec::new();
        let mut fields = FieldWriter::new(&mut app);
        fields.put(1, &"x".to_owned()).unwrap();
        fields.put(2, &"X".to_owned()).unwrap();
        fields.put(3, &7u8).unwrap();
        let mut list = Vec::new();
        put_record(&mut list, 9, |out| out.push(0)).unwrap();
        put_record(&mut list, Apps::APP, |out| out.extend_from_slice(&app)).unwrap();
        let mut body = Vec::new();
        let mut fields = FieldWriter::new(&mut body);
        fields.put(1, &1u16).unwrap();
        fields.put(2, &list).unwrap();
        let apps = Apps::read(&FieldReader::new(&body).unwrap()).unwrap();
        assert_eq!(apps.running, 1);
        assert_eq!(
            apps.apps,
            [App {
                id: "x".into(),
                name: "X".into(),
                source: AppSource::Other,
                starting: false,
            }]
        );
    }

    fn encode(message: &ControlMessage) -> Vec<u8> {
        let mut out = Vec::new();
        message.encode(&mut out).unwrap();
        out
    }

    #[test]
    fn hello_layout() {
        let hello = ControlMessage::Hello(Hello {
            version: ProtocolVersion { major: 0, minor: 3 },
            capabilities: Capabilities {
                codecs: CodecSet::H264 | CodecSet::H265,
                fec: FecSet::empty(),
                tracking: TrackingSet::HAPTICS,
                audio: AudioSet::empty(),
            },
            device_name: None,
            view_size: ViewSize {
                width: 2160,
                height: 2160,
            },
            refresh_rates_millihertz: vec![90_000],
            vendor_id: Some(0x28de),
            display_refresh_millihertz: None,
            foveation: None,
            codec: None,
            blend: BlendSet::empty(),
            eye_fovs: None,
            ipd_micrometers: None,
        });
        #[rustfmt::skip]
        let expected = [
            58, 0, 0, 0, 1, 0,
            1, 0, 4, 0, 0, 0, 3, 0,
            2, 0, 4, 0, 3, 0, 0, 0,
            3, 0, 4, 0, 0, 0, 0, 0,
            4, 0, 4, 0, 4, 0, 0, 0,
            6, 0, 4, 0, 0x70, 0x08, 0x70, 0x08,
            7, 0, 4, 0, 0x90, 0x5f, 0x01, 0x00,
            8, 0, 4, 0, 0xde, 0x28, 0x00, 0x00,
        ];
        assert_eq!(encode(&hello), expected);
    }

    #[test]
    fn recovery_request_layout() {
        let request = ControlMessage::RecoveryRequest(RecoveryRequest {
            stream: StreamId(0x11),
            frame_index: Some(9),
            reference: Some(7),
        });
        #[rustfmt::skip]
        let expected = [
            23, 0, 0, 0, 0x60, 0,
            1, 0, 1, 0, 0x11,
            2, 0, 4, 0, 9, 0, 0, 0,
            3, 0, 4, 0, 7, 0, 0, 0,
        ];
        assert_eq!(encode(&request), expected);
    }

    #[test]
    fn settings_request_layout() {
        let request = ControlMessage::SettingsRequest(Settings {
            min_bitrate_bps: Some(20_000_000),
            pacing: Some(Thousandths(250)),
            min_parity: Some(Thousandths(50)),
            max_parity: Some(Thousandths(300)),
            ..Settings::default()
        });
        #[rustfmt::skip]
        let expected = [
            32, 0, 0, 0, 0x41, 0,
            7, 0, 8, 0, 0x00, 0x2d, 0x31, 0x01, 0, 0, 0, 0,
            8, 0, 2, 0, 250, 0,
            9, 0, 2, 0, 50, 0,
            10, 0, 2, 0, 0x2c, 0x01,
        ];
        assert_eq!(encode(&request), expected);
    }

    #[test]
    fn a_minor_3_peer_gets_no_minor_4_settings() {
        let settings = Settings {
            bitrate_bps: Some(50_000_000),
            microphone: Some(true),
            min_bitrate_bps: Some(10_000_000),
            pacing: Some(Thousandths(250)),
            min_parity: Some(Thousandths(100)),
            max_parity: Some(Thousandths(100)),
            ..Settings::default()
        };
        assert_eq!(
            settings.for_minor(3),
            Settings {
                bitrate_bps: Some(50_000_000),
                microphone: Some(true),
                ..Settings::default()
            }
        );
        assert_eq!(
            settings.for_minor(2),
            Settings {
                bitrate_bps: Some(50_000_000),
                ..Settings::default()
            }
        );
        assert_eq!(settings.for_minor(4), settings);
    }

    #[test]
    fn foveation_is_field_11_and_a_minor_5_peer_gets_none() {
        let settings = Settings {
            bitrate_bps: Some(60_000_000),
            foveation: Some(Thousandths(650)),
            ..Settings::default()
        };
        let frame = encode(&ControlMessage::Settings(settings));
        assert_eq!(frame[frame.len() - 6..], [11, 0, 2, 0, 0x8a, 0x02]);
        assert_eq!(
            settings.for_minor(5),
            Settings {
                foveation: None,
                ..settings
            }
        );
        assert_eq!(settings.for_minor(6), settings);
    }

    #[test]
    fn the_fovea_and_fixed_gaze_are_fields_12_and_13_and_a_minor_6_peer_gets_neither() {
        let settings = Settings {
            foveation: Some(Thousandths(800)),
            fovea: Some(Thousandths(180)),
            fixed_gaze: Some(GazeOffset {
                right: -25,
                up: -80,
            }),
            ..Settings::default()
        };
        let frame = encode(&ControlMessage::Settings(settings));
        #[rustfmt::skip]
        let expected = [
            12, 0, 2, 0, 0xb4, 0x00,
            13, 0, 4, 0, 0xe7, 0xff, 0xb0, 0xff,
        ];
        assert_eq!(frame[frame.len() - expected.len()..], expected);
        assert_eq!(
            settings.for_minor(6),
            Settings {
                foveation: Some(Thousandths(800)),
                ..Settings::default()
            }
        );
        assert_eq!(settings.for_minor(7), settings);
        let [right, up] = GazeOffset {
            right: -25,
            up: -80,
        }
        .radians();
        assert!((right - (-2.5f32).to_radians()).abs() < 1e-6);
        assert!((up - (-8.0f32).to_radians()).abs() < 1e-6);
    }

    #[test]
    fn the_alpha_format_is_field_14_and_a_minor_7_peer_does_not_get_it() {
        let settings = Settings {
            alpha: Some(AlphaFormat {
                scale: 2,
                picture_height: 1766,
            }),
            ..Settings::default()
        };
        let frame = encode(&ControlMessage::Settings(settings));
        assert_eq!(frame[frame.len() - 7..], [14, 0, 3, 0, 2, 0xe6, 0x06]);
        assert_eq!(settings.for_minor(7), Settings::default());
        assert_eq!(settings.for_minor(8), settings);
    }

    #[test]
    fn the_blend_set_is_field_13_of_hello_and_left_out_when_empty() {
        let hello = Hello {
            version: ProtocolVersion::CURRENT,
            capabilities: Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::empty(),
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            device_name: None,
            view_size: ViewSize {
                width: 2,
                height: 2,
            },
            refresh_rates_millihertz: Vec::new(),
            vendor_id: None,
            display_refresh_millihertz: None,
            foveation: None,
            codec: None,
            blend: BlendSet::ALPHA_BLEND,
            eye_fovs: None,
            ipd_micrometers: None,
        };
        let frame = encode(&ControlMessage::Hello(hello.clone()));
        assert_eq!(frame[frame.len() - 8..], [13, 0, 4, 0, 1, 0, 0, 0]);
        assert_eq!(
            decode_frame(&frame),
            Ok(Some((
                Received::Message(ControlMessage::Hello(hello.clone())),
                frame.len()
            )))
        );
        let without = Hello {
            blend: BlendSet::empty(),
            ..hello
        };
        let frame = encode(&ControlMessage::Hello(without));
        assert!(!frame.windows(4).any(|header| header == [13, 0, 4, 0]));
    }

    #[test]
    fn thousandths_convert_to_ratios() {
        assert_eq!(Thousandths::from_ratio(0.25), Thousandths(250));
        assert_eq!(Thousandths::from_ratio(0.1234), Thousandths(123));
        assert_eq!(Thousandths::from_ratio(1.5), Thousandths::ONE);
        assert_eq!(Thousandths::from_ratio(-0.5), Thousandths(0));
        assert!((Thousandths(100).ratio() - 0.1).abs() < f32::EPSILON);
    }

    #[test]
    fn the_asked_codec_is_field_12_of_hello_and_optional() {
        let hello = Hello {
            version: ProtocolVersion::CURRENT,
            capabilities: Capabilities {
                codecs: CodecSet::H265 | CodecSet::H265_10BIT,
                fec: FecSet::empty(),
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            device_name: None,
            view_size: ViewSize {
                width: 2,
                height: 2,
            },
            refresh_rates_millihertz: Vec::new(),
            vendor_id: None,
            display_refresh_millihertz: None,
            foveation: None,
            codec: Some(Codec::H265TenBit),
            blend: BlendSet::empty(),
            eye_fovs: None,
            ipd_micrometers: None,
        };
        let frame = encode(&ControlMessage::Hello(hello.clone()));
        assert_eq!(frame[frame.len() - 5..], [12, 0, 1, 0, 2]);
        assert_eq!(
            decode_frame(&frame),
            Ok(Some((
                Received::Message(ControlMessage::Hello(hello.clone())),
                frame.len()
            )))
        );
        let without = Hello {
            codec: None,
            ..hello
        };
        let frame = encode(&ControlMessage::Hello(without));
        assert!(!frame.windows(4).any(|header| header == [12, 0, 1, 0]));
    }

    #[test]
    fn display_refresh_rate_is_field_10_of_hello_and_optional() {
        let older = Hello {
            version: ProtocolVersion { major: 1, minor: 4 },
            capabilities: Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::empty(),
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            device_name: None,
            view_size: ViewSize {
                width: 2,
                height: 2,
            },
            refresh_rates_millihertz: vec![72_000, 90_000],
            vendor_id: None,
            display_refresh_millihertz: None,
            foveation: None,
            codec: None,
            blend: BlendSet::empty(),
            eye_fovs: None,
            ipd_micrometers: None,
        };
        let frame = encode(&ControlMessage::Hello(older.clone()));
        assert!(!frame.windows(4).any(|header| header == [10, 0, 4, 0]));
        assert_eq!(
            decode_frame(&frame),
            Ok(Some((
                Received::Message(ControlMessage::Hello(older.clone())),
                frame.len()
            )))
        );

        let newer = Hello {
            version: ProtocolVersion::CURRENT,
            display_refresh_millihertz: Some(120_000),
            ..older
        };
        let frame = encode(&ControlMessage::Hello(newer.clone()));
        assert!(
            frame
                .windows(8)
                .any(|record| record == [10, 0, 4, 0, 0xc0, 0xd4, 0x01, 0x00])
        );
        assert_eq!(
            decode_frame(&frame),
            Ok(Some((
                Received::Message(ControlMessage::Hello(newer)),
                frame.len()
            )))
        );
    }

    fn eye_views_hello() -> Hello {
        Hello {
            version: ProtocolVersion::CURRENT,
            capabilities: Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::empty(),
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            device_name: None,
            view_size: ViewSize {
                width: 2,
                height: 2,
            },
            refresh_rates_millihertz: Vec::new(),
            vendor_id: Some(0x2833),
            display_refresh_millihertz: Some(90_000),
            foveation: None,
            codec: None,
            blend: BlendSet::empty(),
            eye_fovs: Some([
                Fov {
                    angle_left: -1.0,
                    angle_right: 0.75,
                    angle_up: 1.0,
                    angle_down: -1.25,
                },
                Fov {
                    angle_left: -0.75,
                    angle_right: 1.0,
                    angle_up: 1.0,
                    angle_down: -1.25,
                },
            ]),
            ipd_micrometers: Some(63_500),
        }
    }

    #[test]
    fn eye_fields_of_view_and_ipd_are_fields_14_and_15_of_hello() {
        let hello = eye_views_hello();
        let frame = encode(&ControlMessage::Hello(hello.clone()));
        #[rustfmt::skip]
        let fovs = [
            14, 0, 32, 0,
            0, 0, 0x80, 0xbf, 0, 0, 0x40, 0x3f, 0, 0, 0x80, 0x3f, 0, 0, 0xa0, 0xbf,
            0, 0, 0x40, 0xbf, 0, 0, 0x80, 0x3f, 0, 0, 0x80, 0x3f, 0, 0, 0xa0, 0xbf,
        ];
        assert!(frame.windows(fovs.len()).any(|record| record == fovs));
        assert!(
            frame
                .windows(8)
                .any(|record| record == [15, 0, 4, 0, 0x0c, 0xf8, 0, 0])
        );
        assert_eq!(
            decode_frame(&frame),
            Ok(Some((
                Received::Message(ControlMessage::Hello(hello)),
                frame.len()
            )))
        );
    }

    #[test]
    fn a_minor_8_peer_sends_no_eye_views() {
        let hello = eye_views_hello();
        assert_eq!(hello.clone().for_minor(9), hello);
        assert_eq!(
            hello.clone().for_minor(8),
            Hello {
                eye_fovs: None,
                ipd_micrometers: None,
                ..hello.clone()
            }
        );
        assert_eq!(
            hello.clone().for_minor(4),
            Hello {
                display_refresh_millihertz: None,
                eye_fovs: None,
                ipd_micrometers: None,
                ..hello.clone()
            }
        );
        assert_eq!(hello.clone().for_minor(0).vendor_id, None);
    }

    #[test]
    fn audio_set_is_field_9_of_hello_and_6_of_welcome() {
        let capabilities = Capabilities {
            codecs: CodecSet::H265,
            fec: FecSet::empty(),
            tracking: TrackingSet::empty(),
            audio: AudioSet::OUTPUT,
        };
        let hello = encode(&ControlMessage::Hello(Hello {
            version: ProtocolVersion::CURRENT,
            capabilities,
            device_name: None,
            view_size: ViewSize {
                width: 2,
                height: 2,
            },
            refresh_rates_millihertz: Vec::new(),
            vendor_id: None,
            display_refresh_millihertz: None,
            foveation: None,
            codec: None,
            blend: BlendSet::empty(),
            eye_fovs: None,
            ipd_micrometers: None,
        }));
        let welcome = encode(&ControlMessage::Welcome(Welcome {
            version: ProtocolVersion::CURRENT,
            capabilities,
            server_name: None,
        }));
        let has_record = |frame: &[u8], tag: u8| {
            frame
                .windows(8)
                .any(|record| record == [tag, 0, 4, 0, 1, 0, 0, 0])
        };
        assert!(has_record(&hello, 9));
        assert!(has_record(&welcome, 6));
    }

    #[test]
    fn close_from_any_major_is_readable() {
        let close = ControlMessage::Close(Close {
            reason: CloseReason::VERSION_MISMATCH,
            version: Some(ProtocolVersion { major: 9, minor: 1 }),
            message: Some("update the headset app".into()),
        });
        let mut frame = encode(&close);
        put_record(&mut frame, 900, |out| out.extend_from_slice(b"newer field")).unwrap();
        let len = u32::try_from(frame.len() - 4).unwrap();
        frame[..4].copy_from_slice(&len.to_le_bytes());
        assert_eq!(
            decode_frame(&frame),
            Ok(Some((Received::Message(close), frame.len())))
        );
    }

    #[test]
    fn hello_and_welcome_version_is_readable_without_other_fields() {
        let other_major = ProtocolVersion { major: 7, minor: 3 };
        for message_type in [ControlMessage::HELLO, ControlMessage::WELCOME] {
            let mut frame = vec![0; 4];
            frame.put_u16(message_type);
            put_record(&mut frame, 1, |out| FieldValue::encode(&other_major, out)).unwrap();
            put_record(&mut frame, 2, |out| out.extend_from_slice(b"reshaped")).unwrap();
            let len = u32::try_from(frame.len() - 4).unwrap();
            frame[..4].copy_from_slice(&len.to_le_bytes());
            assert!(decode_frame(&frame).is_err());
            assert_eq!(peek_version(&frame), Ok(Some(other_major)));
        }
    }

    #[test]
    fn peek_version_ignores_other_messages_and_partial_frames() {
        let heartbeat = encode(&ControlMessage::Heartbeat);
        assert_eq!(peek_version(&heartbeat), Ok(None));
        assert_eq!(peek_version(&heartbeat[..3]), Ok(None));
    }

    #[test]
    fn missing_required_field_is_rejected() {
        let session_accept_without_fields = [2, 0, 0, 0, 0x31, 0];
        assert_eq!(
            decode_frame(&session_accept_without_fields),
            Err(DecodeError::MissingField(1))
        );
    }

    #[test]
    fn oversized_frame_is_rejected() {
        let mut out = vec![7];
        let message = ControlMessage::PairFinish(PairFinish {
            confirm: vec![0; 40_000],
            sealed_key: vec![0; 40_000],
        });
        assert!(matches!(
            message.encode(&mut out),
            Err(EncodeError::FrameTooLarge { len: 80_010 })
        ));
        assert_eq!(out, [7]);
        assert_eq!(
            decode_frame(&[1, 0, 1, 0]),
            Err(DecodeError::FrameLength(65_537))
        );
        assert_eq!(
            decode_frame(&[1, 0, 0, 0, 0]),
            Err(DecodeError::FrameLength(1))
        );
    }

    #[test]
    fn largest_inner_message_fits_a_sealed_frame() {
        let largest = ControlMessage::Close(Close {
            reason: CloseReason::NORMAL,
            version: None,
            message: Some("x".repeat(MAX_INNER_LEN - 2 - 10)),
        });
        let mut inner = Vec::new();
        largest.encode_inner(&mut inner).unwrap();
        assert_eq!(inner.len(), MAX_INNER_LEN);
        let sealed = ControlMessage::Sealed(Sealed {
            ciphertext: vec![0; MAX_INNER_LEN + 16],
        });
        assert_eq!(
            sealed.encode(&mut Vec::new()),
            Ok(()),
            "a sealed frame holds the largest inner message and its tag"
        );
        let too_large = ControlMessage::Close(Close {
            reason: CloseReason::NORMAL,
            version: None,
            message: Some("x".repeat(MAX_INNER_LEN - 2 - 9)),
        });
        let mut out = vec![7];
        assert!(too_large.encode_inner(&mut out).is_err());
        assert_eq!(out, [7]);
    }

    #[test]
    fn auth_payload_skips_unknown_fields() {
        let mut payload = Vec::new();
        AuthPayload.encode(&mut payload);
        assert_eq!(payload, []);
        put_record(&mut payload, 9, |out| out.extend_from_slice(b"later")).unwrap();
        assert_eq!(AuthPayload::decode(&payload), Ok(AuthPayload));
        assert_eq!(AuthPayload::decode(&[1, 0, 9]), Err(DecodeError::Truncated));
    }

    #[test]
    fn codec_flags_match_codec_values() {
        assert_eq!(Codec::H265TenBit.flag(), CodecSet::H265_10BIT);
        assert_eq!(Codec::Av1TenBit.flag(), CodecSet::AV1_10BIT);
    }

    proptest! {
        #[test]
        fn round_trip(message in message(), tail in bytes()) {
            let mut stream = encode(&message);
            let frame_len = stream.len();
            stream.extend_from_slice(&tail);
            prop_assert_eq!(
                decode_frame(&stream),
                Ok(Some((Received::Message(message), frame_len)))
            );
        }

        #[test]
        fn inner_round_trip(message in message()) {
            let mut inner = Vec::new();
            message.encode_inner(&mut inner).unwrap();
            let mut frame = encode(&message);
            frame.drain(..4);
            prop_assert_eq!(&inner, &frame);
            prop_assert_eq!(
                ControlMessage::decode_inner(&inner),
                Ok(Received::Message(message))
            );
        }

        #[test]
        fn partial_frame_waits_for_more(message in message(), cut in 0usize..512) {
            let frame = encode(&message);
            prop_assert_eq!(decode_frame(&frame[..cut.min(frame.len() - 1)]), Ok(None));
        }

        #[test]
        fn unknown_fields_are_skipped(
            message in message(),
            tag in 100u16..,
            value in bytes(),
        ) {
            let mut frame = encode(&message);
            put_record(&mut frame, tag, |out| out.extend_from_slice(&value)).unwrap();
            let len = u32::try_from(frame.len() - 4).unwrap();
            frame[..4].copy_from_slice(&len.to_le_bytes());
            prop_assert_eq!(
                decode_frame(&frame),
                Ok(Some((Received::Message(message), frame.len())))
            );
        }

        #[test]
        fn merged_settings_take_the_fields_the_update_sets(
            current in settings(),
            update in settings(),
        ) {
            let merged = current.merged(update);
            prop_assert_eq!(merged.merged(update), merged);
            prop_assert_eq!(current.merged(Settings::default()), current);
            prop_assert_eq!(Settings::default().merged(update), update);
            prop_assert_eq!(merged.pacing, update.pacing.or(current.pacing));
            prop_assert_eq!(merged.max_parity, update.max_parity.or(current.max_parity));
        }

        #[test]
        fn settings_for_an_older_minor_lose_only_newer_fields(settings in settings()) {
            let older = settings.for_minor(3);
            prop_assert_eq!(older.merged(Settings {
                min_bitrate_bps: settings.min_bitrate_bps,
                pacing: settings.pacing,
                min_parity: settings.min_parity,
                max_parity: settings.max_parity,
                foveation: settings.foveation,
                fovea: settings.fovea,
                fixed_gaze: settings.fixed_gaze,
                alpha: settings.alpha,
                ..Settings::default()
            }), settings);
            prop_assert_eq!(older.for_minor(3), older);
        }

        #[test]
        fn thousandths_of_a_ratio_round_trip(thousandths in 0u16..=1000) {
            prop_assert_eq!(
                Thousandths::from_ratio(Thousandths(thousandths).ratio()),
                Thousandths(thousandths)
            );
        }

        #[test]
        fn unknown_message_type_is_reported(message_type in 0x1000u16.., body in bytes()) {
            let mut frame = Vec::new();
            frame.put_u32(u32::try_from(body.len() + 2).unwrap());
            frame.put_u16(message_type);
            frame.extend_from_slice(&body);
            prop_assert_eq!(
                decode_frame(&frame),
                Ok(Some((Received::Unknown(message_type), frame.len())))
            );
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..96)) {
            let _ = decode_frame(&bytes);
        }

        #[test]
        fn garbage_body_never_panics(
            message_type in prop_oneof![1u16..=3, 0x10u16..=0x13, 0x20u16..=0x22, 0x30u16..=0x31, 0x40u16..=0x41, Just(0x50u16), Just(0x60u16)],
            body in proptest::collection::vec(any::<u8>(), 0..96),
        ) {
            let mut frame = Vec::new();
            frame.put_u32(u32::try_from(body.len() + 2).unwrap());
            frame.put_u16(message_type);
            frame.extend_from_slice(&body);
            let _ = decode_frame(&frame);
        }
    }
}
