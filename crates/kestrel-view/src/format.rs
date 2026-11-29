//! The SPA params both ends send: the video formats they accept and the
//! buffers the publisher asks for.

use std::io::Cursor;

use pipewire as pw;
use pw::spa::param::ParamType;
use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pw::spa::param::video::{VideoFormat, VideoInfoRaw};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{ChoiceValue, Object, Pod, Property, Value, object, property};
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Rectangle, SpaTypes};

use crate::{Error, MIN_SIZE, Size};

/// The frame rate the publisher proposes as its maximum.
pub(crate) const DEFAULT_MAX_FRAMERATE: Fraction = Fraction { num: 60, denom: 1 };

/// The largest size a viewer accepts.
const VIEWER_MAX_SIZE: Size = Size {
    width: 8192,
    height: 8192,
};

/// What a stream negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Negotiated {
    pub(crate) size: Size,
    pub(crate) max_framerate: Fraction,
}

impl Negotiated {
    /// Reads a `Format` param.
    pub(crate) fn parse(format: &Pod) -> Result<Self, Error> {
        let mut info = VideoInfoRaw::new();
        info.parse(format)
            .map_err(|error| Error::PipeWire(format!("cannot read the video format: {error}")))?;
        if info.format() != VideoFormat::BGRx {
            return Err(Error::PipeWire(format!(
                "the peer chose the video format {:?}, not BGRx",
                info.format()
            )));
        }
        let size = info.size();
        let framerate = info.framerate();
        Ok(Self {
            size: Size {
                width: size.width,
                height: size.height,
            },
            max_framerate: if framerate.num == 0 {
                info.max_framerate()
            } else {
                framerate
            },
        })
    }
}

/// Fixed sizes for consumers that need a source's sizes listed, such as OBS's
/// camera source, which skips a format whose size is a range.
const LISTED_SIZES: [Size; 3] = [
    Size {
        width: 1280,
        height: 720,
    },
    crate::DEFAULT_SIZE,
    Size {
        width: 2560,
        height: 1440,
    },
];

/// Fixed frame rates offered with [`LISTED_SIZES`], the default first.
const LISTED_FRAMERATES: [Fraction; 2] = [DEFAULT_MAX_FRAMERATE, Fraction { num: 30, denom: 1 }];

/// The publisher's `EnumFormat`s, in order of preference. The first offers
/// `BGRx` up to `max_size`, with frames whenever one is ready (framerate 0/1)
/// up to a negotiated maximum frame rate. The others offer each of
/// [`LISTED_SIZES`] at each of [`LISTED_FRAMERATES`].
pub(crate) fn publisher_formats(max_size: Size) -> Result<Vec<Vec<u8>>, Error> {
    let mut formats = vec![variable_format(max_size)?];
    for size in LISTED_SIZES {
        formats.push(serialize(object!(
            SpaTypes::ObjectParamFormat,
            ParamType::EnumFormat,
            property!(FormatProperties::MediaType, Id, MediaType::Video),
            property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
            property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
            property!(FormatProperties::VideoSize, Rectangle, rectangle(size)),
            Property::new(
                FormatProperties::VideoFramerate.as_raw(),
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: LISTED_FRAMERATES[0],
                        alternatives: LISTED_FRAMERATES.to_vec(),
                    },
                ))),
            ),
        ))?);
    }
    Ok(formats)
}

fn variable_format(max_size: Size) -> Result<Vec<u8>, Error> {
    let default = crate::DEFAULT_SIZE.clamp(max_size);
    serialize(object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
        property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            rectangle(default),
            rectangle(MIN_SIZE),
            rectangle(max_size)
        ),
        property!(
            FormatProperties::VideoFramerate,
            Fraction,
            Fraction { num: 0, denom: 1 }
        ),
        property!(
            FormatProperties::VideoMaxFramerate,
            Choice,
            Range,
            Fraction,
            DEFAULT_MAX_FRAMERATE,
            Fraction { num: 1, denom: 1 },
            Fraction { num: 240, denom: 1 }
        ),
    ))
}

/// The viewer's `EnumFormat`: `BGRx` of any size and frame rate.
pub(crate) fn viewer_formats() -> Result<Vec<u8>, Error> {
    serialize(object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
        property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            rectangle(crate::DEFAULT_SIZE),
            Rectangle {
                width: 1,
                height: 1
            },
            rectangle(VIEWER_MAX_SIZE)
        ),
        property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 0, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    ))
}

/// The `Buffers` param for frames of `size`: one block of `stride * height`
/// bytes in shared memory or plain memory, 2 to 8 buffers.
pub(crate) fn buffers(size: Size) -> Result<Vec<u8>, Error> {
    let int = |value: usize| {
        i32::try_from(value)
            .map_err(|_| Error::PipeWire(format!("a frame of {size:?} is too large")))
    };
    let data_types = (1 << pw::spa::sys::SPA_DATA_MemFd) | (1 << pw::spa::sys::SPA_DATA_MemPtr);
    serialize(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(
                pw::spa::sys::SPA_PARAM_BUFFERS_buffers,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: 3,
                        min: 2,
                        max: 8,
                    },
                ))),
            ),
            Property::new(pw::spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
            Property::new(
                pw::spa::sys::SPA_PARAM_BUFFERS_size,
                Value::Int(int(size.bytes())?),
            ),
            Property::new(
                pw::spa::sys::SPA_PARAM_BUFFERS_stride,
                Value::Int(int(size.stride() as usize)?),
            ),
            Property::new(
                pw::spa::sys::SPA_PARAM_BUFFERS_dataType,
                Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: data_types,
                        flags: Vec::new(),
                    },
                ))),
            ),
        ],
    })
}

/// Bytes `Pod::from_bytes` reads back as a pod.
pub(crate) fn pod(bytes: &[u8]) -> Result<&Pod, Error> {
    Pod::from_bytes(bytes).ok_or_else(|| Error::PipeWire("cannot build a stream param".into()))
}

fn serialize(object: Object) -> Result<Vec<u8>, Error> {
    Ok(
        PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
            .map_err(|error| Error::PipeWire(format!("cannot build a stream param: {error:?}")))?
            .0
            .into_inner(),
    )
}

fn rectangle(size: Size) -> Rectangle {
    Rectangle {
        width: size.width,
        height: size.height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_params_serialize() {
        let max = Size {
            width: 2064,
            height: 2208,
        };
        let publisher = publisher_formats(max).unwrap_or_default();
        assert_eq!(publisher.len(), 1 + LISTED_SIZES.len());
        for bytes in publisher.into_iter().chain([
            viewer_formats().unwrap_or_default(),
            buffers(max).unwrap_or_default(),
        ]) {
            assert!(pod(&bytes).is_ok_and(Pod::is_object));
        }
    }
}
