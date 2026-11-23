use thiserror::Error;

use crate::control::MAX_FRAME_LEN;

/// Why received bytes could not be decoded.
///
/// Every variant means the peer sent something this version cannot use. The
/// caller drops the datagram, or closes the control connection with
/// [`CloseReason::PROTOCOL_ERROR`](crate::control::CloseReason::PROTOCOL_ERROR).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error("input ended in the middle of a value")]
    Truncated,
    #[error("datagram has protocol version {0}, this build speaks {major}", major = crate::PROTOCOL_MAJOR)]
    UnsupportedVersion(u8),
    #[error("header length {len} is shorter than the {min} bytes stream {stream} requires")]
    HeaderTooShort { stream: u8, len: u8, min: u8 },
    #[error(
        "shard {shard_index} does not fit a block of {data_shards} data and {parity_shards} parity shards"
    )]
    InvalidShard {
        shard_index: u16,
        data_shards: u16,
        parity_shards: u16,
    },
    #[error("control frame length {0} is outside 2..={MAX_FRAME_LEN}")]
    FrameLength(u32),
    #[error("required field {0} is missing")]
    MissingField(u16),
    #[error("field {0} appears more than once")]
    DuplicateField(u16),
    #[error("value is {actual} bytes long, expected {expected}")]
    Length { expected: usize, actual: usize },
    #[error("{what} has the invalid value {value}")]
    InvalidValue { what: &'static str, value: u64 },
    #[error("text is not valid UTF-8")]
    InvalidUtf8,
}

/// Why a value could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EncodeError {
    #[error("value of {len} bytes does not fit a record, the limit is {max}", max = u16::MAX)]
    RecordTooLong { len: usize },
    #[error("control frame of {len} bytes exceeds the {MAX_FRAME_LEN} byte limit")]
    FrameTooLarge { len: usize },
    #[error("frame payload of {len} bytes exceeds the {max} byte limit", max = u32::MAX)]
    PayloadTooLarge { len: usize },
}
