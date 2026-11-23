//! UDP datagram headers: the common header on every datagram and the shard
//! header on media streams.

use std::fmt;

use crate::PROTOCOL_MAJOR;
use crate::codec::{Put, Reader};
use crate::error::DecodeError;

/// Demultiplexes datagrams on the shared UDP socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamId(pub u8);

impl StreamId {
    /// [`ClockSync`](crate::clock::ClockSync) messages, both directions.
    pub const CLOCK_SYNC: Self = Self(0x00);
    /// [`InputRecord`](crate::input::InputRecord)s, both directions.
    pub const INPUT: Self = Self(0x01);
    /// [`FeedbackRecord`](crate::feedback::FeedbackRecord)s, client to server.
    pub const FEEDBACK: Self = Self(0x02);
    pub const VIDEO_LEFT: Self = Self(0x10);
    pub const VIDEO_RIGHT: Self = Self(0x11);

    /// Streams `0x10..=0x1f` carry media shards and use [`ShardHeader`].
    #[must_use]
    pub fn is_media(self) -> bool {
        self.0 & 0xf0 == 0x10
    }
}

impl fmt::Display for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#04x}", self.0)
    }
}

// The version byte carries the protocol major version.
const VERSION_BYTE: u8 = 0;
const _: () = assert!(VERSION_BYTE as u16 == PROTOCOL_MAJOR);

/// Header of a datagram on a non-media stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PacketHeader {
    pub stream: StreamId,
    /// Counts every datagram sent in one direction of a session, across all
    /// streams, from 0. Never repeats within a session.
    pub counter: u64,
}

impl PacketHeader {
    pub const LEN: u8 = 11;

    /// Appends the header. The body follows directly.
    pub fn encode(&self, out: &mut Vec<u8>) {
        write_common(out, Self::LEN, self.stream, self.counter);
    }
}

/// Header of a datagram on a media stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShardHeader {
    pub stream: StreamId,
    /// See [`PacketHeader::counter`].
    pub counter: u64,
    /// Wrapping frame number within the stream.
    pub frame_index: u32,
    /// FEC block within the frame.
    pub block_index: u8,
    /// Position within the block: data shards are `0..k`, parity shards
    /// `k..k+m`.
    pub shard_index: u16,
    /// Data shard count `k` of the block, at least 1.
    pub data_shards: u16,
    /// Parity shard count `m` of the block.
    pub parity_shards: u16,
    /// Sender's monotonic clock in microseconds, wrapping.
    pub send_time_us: u32,
}

impl ShardHeader {
    pub const LEN: u8 = 26;

    /// Appends the header. The shard payload follows directly.
    pub fn encode(&self, out: &mut Vec<u8>) {
        write_common(out, Self::LEN, self.stream, self.counter);
        out.put_u32(self.frame_index);
        out.put_u8(self.block_index);
        out.put_u16(self.shard_index);
        out.put_u16(self.data_shards);
        out.put_u16(self.parity_shards);
        out.put_u32(self.send_time_us);
    }
}

fn write_common(out: &mut Vec<u8>, header_len: u8, stream: StreamId, counter: u64) {
    out.put_u8(VERSION_BYTE);
    out.put_u8(header_len);
    out.put_u8(stream.0);
    out.put_u64(counter);
}

/// A decoded datagram. Payloads borrow from the received buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Datagram<'a> {
    Media {
        header: ShardHeader,
        payload: &'a [u8],
    },
    /// Clock sync, input, feedback, or a stream this version does not know,
    /// which the caller drops.
    Message {
        header: PacketHeader,
        payload: &'a [u8],
    },
}

impl<'a> Datagram<'a> {
    /// Parses the header and skips any extension bytes up to its declared
    /// length.
    ///
    /// # Errors
    ///
    /// Fails on a different protocol major version, a header shorter than
    /// its stream requires, a datagram shorter than its header, or shard
    /// fields that describe an impossible block.
    pub fn decode(buf: &'a [u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(buf);
        let version = reader.u8()?;
        if version != VERSION_BYTE {
            return Err(DecodeError::UnsupportedVersion(version));
        }
        let header_len = reader.u8()?;
        let stream = StreamId(reader.u8()?);
        let min = if stream.is_media() {
            ShardHeader::LEN
        } else {
            PacketHeader::LEN
        };
        if header_len < min {
            return Err(DecodeError::HeaderTooShort {
                stream: stream.0,
                len: header_len,
                min,
            });
        }
        let payload = buf
            .get(usize::from(header_len)..)
            .ok_or(DecodeError::Truncated)?;
        let counter = reader.u64()?;
        if !stream.is_media() {
            return Ok(Self::Message {
                header: PacketHeader { stream, counter },
                payload,
            });
        }
        let header = ShardHeader {
            stream,
            counter,
            frame_index: reader.u32()?,
            block_index: reader.u8()?,
            shard_index: reader.u16()?,
            data_shards: reader.u16()?,
            parity_shards: reader.u16()?,
            send_time_us: reader.u32()?,
        };
        let block_len = u32::from(header.data_shards) + u32::from(header.parity_shards);
        if header.data_shards == 0 || u32::from(header.shard_index) >= block_len {
            return Err(DecodeError::InvalidShard {
                shard_index: header.shard_index,
                data_shards: header.data_shards,
                parity_shards: header.parity_shards,
            });
        }
        Ok(Self::Media { header, payload })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn shard_header() -> impl Strategy<Value = ShardHeader> {
        (
            0x10u8..=0x1f,
            any::<u64>(),
            any::<u32>(),
            any::<u8>(),
            1u16..=u16::MAX,
            any::<u16>(),
            any::<u32>(),
            any::<u32>(),
        )
            .prop_map(
                |(stream, counter, frame_index, block_index, k, m, pick, send_time_us)| {
                    let block_len = u32::from(k) + u32::from(m);
                    ShardHeader {
                        stream: StreamId(stream),
                        counter,
                        frame_index,
                        block_index,
                        shard_index: u16::try_from(pick % block_len.min(65_536))
                            .expect("below 65536"),
                        data_shards: k,
                        parity_shards: m,
                        send_time_us,
                    }
                },
            )
    }

    fn packet_header() -> impl Strategy<Value = PacketHeader> {
        (
            any::<u8>().prop_filter("non-media", |s| !StreamId(*s).is_media()),
            any::<u64>(),
        )
            .prop_map(|(stream, counter)| PacketHeader {
                stream: StreamId(stream),
                counter,
            })
    }

    #[test]
    fn shard_header_layout() {
        let header = ShardHeader {
            stream: StreamId::VIDEO_RIGHT,
            counter: 0x0807_0605_0403_0201,
            frame_index: 0x0c0b_0a09,
            block_index: 0x0d,
            shard_index: 0x0f0e,
            data_shards: 0x1110,
            parity_shards: 0x1312,
            send_time_us: 0x1716_1514,
        };
        let mut out = Vec::new();
        header.encode(&mut out);
        assert_eq!(
            out,
            [
                0, 26, 0x11, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 0x10, 0x11, 0x12,
                0x13, 0x14, 0x15, 0x16, 0x17
            ]
        );
    }

    #[test]
    fn packet_header_layout() {
        let mut out = Vec::new();
        PacketHeader {
            stream: StreamId::FEEDBACK,
            counter: 1,
        }
        .encode(&mut out);
        assert_eq!(out, [0, 11, 2, 1, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn rejects_other_major_version() {
        let mut out = Vec::new();
        PacketHeader {
            stream: StreamId::INPUT,
            counter: 0,
        }
        .encode(&mut out);
        out[0] = 1;
        assert_eq!(
            Datagram::decode(&out),
            Err(DecodeError::UnsupportedVersion(1))
        );
    }

    #[test]
    fn rejects_short_media_header() {
        let mut out = Vec::new();
        PacketHeader {
            stream: StreamId::VIDEO_LEFT,
            counter: 0,
        }
        .encode(&mut out);
        assert_eq!(
            Datagram::decode(&out),
            Err(DecodeError::HeaderTooShort {
                stream: 0x10,
                len: 11,
                min: 26
            })
        );
    }

    #[test]
    fn rejects_shard_outside_block() {
        let header = ShardHeader {
            stream: StreamId::VIDEO_LEFT,
            counter: 0,
            frame_index: 0,
            block_index: 0,
            shard_index: 5,
            data_shards: 4,
            parity_shards: 1,
            send_time_us: 0,
        };
        let mut out = Vec::new();
        header.encode(&mut out);
        assert!(matches!(
            Datagram::decode(&out),
            Err(DecodeError::InvalidShard { .. })
        ));
    }

    proptest! {
        #[test]
        fn shard_round_trip(
            header in shard_header(),
            payload in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let mut out = Vec::new();
            header.encode(&mut out);
            out.extend_from_slice(&payload);
            prop_assert_eq!(
                Datagram::decode(&out),
                Ok(Datagram::Media { header, payload: &payload })
            );
        }

        #[test]
        fn packet_round_trip(
            header in packet_header(),
            payload in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let mut out = Vec::new();
            header.encode(&mut out);
            out.extend_from_slice(&payload);
            prop_assert_eq!(
                Datagram::decode(&out),
                Ok(Datagram::Message { header, payload: &payload })
            );
        }

        #[test]
        fn extension_bytes_are_skipped(
            header in shard_header(),
            extension in proptest::collection::vec(any::<u8>(), 0..200),
            payload in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let mut out = Vec::new();
            header.encode(&mut out);
            out[1] += u8::try_from(extension.len()).unwrap();
            out.extend_from_slice(&extension);
            out.extend_from_slice(&payload);
            prop_assert_eq!(
                Datagram::decode(&out),
                Ok(Datagram::Media { header, payload: &payload })
            );
        }

        #[test]
        fn truncated_header_is_rejected(header in shard_header(), cut in 0usize..26) {
            let mut out = Vec::new();
            header.encode(&mut out);
            prop_assert_eq!(Datagram::decode(&out[..cut]), Err(DecodeError::Truncated));
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            let _ = Datagram::decode(&bytes);
        }
    }
}
