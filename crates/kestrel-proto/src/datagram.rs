//! UDP datagram headers: the common header on every datagram, the shard
//! header on media streams and the audio header on audio streams. The header is sent in the clear and
//! authenticates the encrypted body that follows it, which ends in a
//! [`TAG_LEN`]-byte tag.

use std::fmt;

use crate::PROTOCOL_MAJOR;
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
    /// Opus packets of what the PC plays, server to client, from protocol
    /// minor version 1.
    pub const AUDIO_OUTPUT: Self = Self(0x20);
    /// Opus packets of what the headset's microphone captures, client to
    /// server, from protocol minor version 3.
    pub const MICROPHONE: Self = Self(0x21);

    /// Streams `0x10..=0x1f` carry media shards and use [`ShardHeader`].
    #[must_use]
    pub fn is_media(self) -> bool {
        self.0 & 0xf0 == 0x10
    }

    /// Streams `0x20..=0x2f` carry Opus packets and use [`AudioHeader`].
    #[must_use]
    pub fn is_audio(self) -> bool {
        self.0 & 0xf0 == 0x20
    }
}

impl fmt::Display for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#04x}", self.0)
    }
}

// The version byte carries the protocol major version.
const VERSION_BYTE: u8 = 1;
const _: () = assert!(VERSION_BYTE as u16 == PROTOCOL_MAJOR);

/// Length of the Poly1305 tag after every datagram body.
pub const TAG_LEN: usize = 16;

/// Header of a datagram on a non-media stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PacketHeader {
    pub stream: StreamId,
    /// Counts every datagram sent in one direction of a connection, across
    /// all streams, from 0. Never repeats within a connection.
    pub counter: u64,
}

impl PacketHeader {
    pub const LEN: u8 = 11;

    /// Encodes the header into a fixed byte array.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 11] {
        let mut buf = [0u8; 11];
        buf[0] = VERSION_BYTE;
        buf[1] = Self::LEN;
        buf[2] = self.stream.0;
        buf[3..11].copy_from_slice(&self.counter.to_le_bytes());
        buf
    }

    /// Appends the header. The body follows directly.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_bytes());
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

    /// Encodes the header into a fixed byte array.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 26] {
        let mut buf = [0u8; 26];
        buf[0] = VERSION_BYTE;
        buf[1] = Self::LEN;
        buf[2] = self.stream.0;
        buf[3..11].copy_from_slice(&self.counter.to_le_bytes());
        buf[11..15].copy_from_slice(&self.frame_index.to_le_bytes());
        buf[15] = self.block_index;
        buf[16..18].copy_from_slice(&self.shard_index.to_le_bytes());
        buf[18..20].copy_from_slice(&self.data_shards.to_le_bytes());
        buf[20..22].copy_from_slice(&self.parity_shards.to_le_bytes());
        buf[22..26].copy_from_slice(&self.send_time_us.to_le_bytes());
        buf
    }

    /// Appends the header. The shard payload follows directly.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_bytes());
    }
}

/// Header of a datagram on an audio stream. One Opus packet follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioHeader {
    pub stream: StreamId,
    /// See [`PacketHeader::counter`].
    pub counter: u64,
    /// One more than the previous packet's, wrapping.
    pub sequence: u32,
    /// Position of the packet's first sample in the stream, in 48 kHz
    /// sample periods, wrapping.
    pub timestamp: u32,
}

impl AudioHeader {
    pub const LEN: u8 = 19;

    /// Encodes the header into a fixed byte array.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 19] {
        let mut buf = [0u8; 19];
        buf[0] = VERSION_BYTE;
        buf[1] = Self::LEN;
        buf[2] = self.stream.0;
        buf[3..11].copy_from_slice(&self.counter.to_le_bytes());
        buf[11..15].copy_from_slice(&self.sequence.to_le_bytes());
        buf[15..19].copy_from_slice(&self.timestamp.to_le_bytes());
        buf
    }

    /// Appends the header. The Opus packet follows directly.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_bytes());
    }
}

/// The header of a received datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Header {
    Media(ShardHeader),
    Audio(AudioHeader),
    /// Clock sync, input, feedback, or a stream this version does not know,
    /// which the caller drops.
    Message(PacketHeader),
}

impl Header {
    #[must_use]
    pub fn stream(&self) -> StreamId {
        match self {
            Self::Media(header) => header.stream,
            Self::Audio(header) => header.stream,
            Self::Message(header) => header.stream,
        }
    }

    #[must_use]
    pub fn counter(&self) -> u64 {
        match self {
            Self::Media(header) => header.counter,
            Self::Audio(header) => header.counter,
            Self::Message(header) => header.counter,
        }
    }

    /// Parses the header of `datagram`, skipping any extension bytes up to
    /// its declared length `H`, and returns it with `H`. The encrypted body
    /// follows at `H` and ends in the tag.
    ///
    /// # Errors
    ///
    /// Fails on a different protocol major version, a header shorter than
    /// its stream requires, a datagram shorter than its header and tag, or
    /// shard fields that describe an impossible block.
    pub fn decode(datagram: &[u8]) -> Result<(Self, usize), DecodeError> {
        let Some(&[version, header_len_byte, stream_byte]) = datagram.first_chunk::<3>() else {
            return match datagram.first() {
                Some(&version) if version != VERSION_BYTE => {
                    Err(DecodeError::UnsupportedVersion(version))
                }
                _ => Err(DecodeError::Truncated),
            };
        };
        if version != VERSION_BYTE {
            return Err(DecodeError::UnsupportedVersion(version));
        }
        let stream = StreamId(stream_byte);
        let header_len = usize::from(header_len_byte);
        if stream.is_media() {
            if header_len_byte < ShardHeader::LEN {
                return Err(DecodeError::HeaderTooShort {
                    stream: stream.0,
                    len: header_len_byte,
                    min: ShardHeader::LEN,
                });
            }
            if datagram.len() < header_len + TAG_LEN {
                return Err(DecodeError::Truncated);
            }
            let hdr = datagram.first_chunk::<26>().ok_or(DecodeError::Truncated)?;
            let shard_index = u16::from_le_bytes([hdr[16], hdr[17]]);
            let data_shards = u16::from_le_bytes([hdr[18], hdr[19]]);
            let parity_shards = u16::from_le_bytes([hdr[20], hdr[21]]);
            let block_len = u32::from(data_shards) + u32::from(parity_shards);
            if data_shards == 0 || u32::from(shard_index) >= block_len {
                return Err(DecodeError::InvalidShard {
                    shard_index,
                    data_shards,
                    parity_shards,
                });
            }
            let header = ShardHeader {
                stream,
                counter: u64::from_le_bytes([
                    hdr[3], hdr[4], hdr[5], hdr[6], hdr[7], hdr[8], hdr[9], hdr[10],
                ]),
                frame_index: u32::from_le_bytes([hdr[11], hdr[12], hdr[13], hdr[14]]),
                block_index: hdr[15],
                shard_index,
                data_shards,
                parity_shards,
                send_time_us: u32::from_le_bytes([hdr[22], hdr[23], hdr[24], hdr[25]]),
            };
            return Ok((Self::Media(header), header_len));
        }
        if stream.is_audio() {
            if header_len_byte < AudioHeader::LEN {
                return Err(DecodeError::HeaderTooShort {
                    stream: stream.0,
                    len: header_len_byte,
                    min: AudioHeader::LEN,
                });
            }
            if datagram.len() < header_len + TAG_LEN {
                return Err(DecodeError::Truncated);
            }
            let hdr = datagram.first_chunk::<19>().ok_or(DecodeError::Truncated)?;
            let header = AudioHeader {
                stream,
                counter: u64::from_le_bytes([
                    hdr[3], hdr[4], hdr[5], hdr[6], hdr[7], hdr[8], hdr[9], hdr[10],
                ]),
                sequence: u32::from_le_bytes([hdr[11], hdr[12], hdr[13], hdr[14]]),
                timestamp: u32::from_le_bytes([hdr[15], hdr[16], hdr[17], hdr[18]]),
            };
            return Ok((Self::Audio(header), header_len));
        }
        if header_len_byte < PacketHeader::LEN {
            return Err(DecodeError::HeaderTooShort {
                stream: stream.0,
                len: header_len_byte,
                min: PacketHeader::LEN,
            });
        }
        if datagram.len() < header_len + TAG_LEN {
            return Err(DecodeError::Truncated);
        }
        let hdr = datagram.first_chunk::<11>().ok_or(DecodeError::Truncated)?;
        let counter = u64::from_le_bytes([
            hdr[3], hdr[4], hdr[5], hdr[6], hdr[7], hdr[8], hdr[9], hdr[10],
        ]);
        Ok((Self::Message(PacketHeader { stream, counter }), header_len))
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

    fn audio_header() -> impl Strategy<Value = AudioHeader> {
        (0x20u8..=0x2f, any::<u64>(), any::<u32>(), any::<u32>()).prop_map(
            |(stream, counter, sequence, timestamp)| AudioHeader {
                stream: StreamId(stream),
                counter,
                sequence,
                timestamp,
            },
        )
    }

    fn packet_header() -> impl Strategy<Value = PacketHeader> {
        (
            any::<u8>().prop_filter("message stream", |s| {
                !StreamId(*s).is_media() && !StreamId(*s).is_audio()
            }),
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
                1, 26, 0x11, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 0x10, 0x11, 0x12,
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
        assert_eq!(out, [1, 11, 2, 1, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn audio_header_layout() {
        let mut out = Vec::new();
        AudioHeader {
            stream: StreamId::AUDIO_OUTPUT,
            counter: 1,
            sequence: 0x0403_0201,
            timestamp: 0x0807_0605,
        }
        .encode(&mut out);
        assert_eq!(
            out,
            [1, 19, 0x20, 1, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]
        );
    }

    #[test]
    fn rejects_short_audio_header() {
        let mut out = Vec::new();
        PacketHeader {
            stream: StreamId::AUDIO_OUTPUT,
            counter: 0,
        }
        .encode(&mut out);
        out.extend_from_slice(&[0; TAG_LEN + 8]);
        assert_eq!(
            Header::decode(&out),
            Err(DecodeError::HeaderTooShort {
                stream: 0x20,
                len: 11,
                min: 19
            })
        );
    }

    #[test]
    fn rejects_other_major_version() {
        let mut out = Vec::new();
        PacketHeader {
            stream: StreamId::INPUT,
            counter: 0,
        }
        .encode(&mut out);
        out.extend_from_slice(&[0; TAG_LEN]);
        out[0] = 2;
        assert_eq!(
            Header::decode(&out),
            Err(DecodeError::UnsupportedVersion(2))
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
        out.extend_from_slice(&[0; TAG_LEN]);
        assert_eq!(
            Header::decode(&out),
            Err(DecodeError::HeaderTooShort {
                stream: 0x10,
                len: 11,
                min: 26
            })
        );
    }

    #[test]
    fn to_bytes_matches_encode_and_short_inputs_keep_error_precedence() {
        let shard = ShardHeader {
            stream: StreamId::VIDEO_LEFT,
            counter: 99,
            frame_index: 5,
            block_index: 1,
            shard_index: 2,
            data_shards: 4,
            parity_shards: 1,
            send_time_us: 1000,
        };
        let mut out = Vec::new();
        shard.encode(&mut out);
        assert_eq!(out, shard.to_bytes());

        let audio = AudioHeader {
            stream: StreamId::AUDIO_OUTPUT,
            counter: 7,
            sequence: 3,
            timestamp: 960,
        };
        out.clear();
        audio.encode(&mut out);
        assert_eq!(out, audio.to_bytes());

        let packet = PacketHeader {
            stream: StreamId::INPUT,
            counter: 11,
        };
        out.clear();
        packet.encode(&mut out);
        assert_eq!(out, packet.to_bytes());

        assert_eq!(Header::decode(&[]), Err(DecodeError::Truncated));
        assert_eq!(
            Header::decode(&[2]),
            Err(DecodeError::UnsupportedVersion(2))
        );
        assert_eq!(Header::decode(&[1]), Err(DecodeError::Truncated));
        assert_eq!(Header::decode(&[1, 26]), Err(DecodeError::Truncated));
        assert_eq!(
            Header::decode(&[1, 10, 0x01]),
            Err(DecodeError::HeaderTooShort {
                stream: 0x01,
                len: 10,
                min: 11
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
        out.extend_from_slice(&[0; TAG_LEN]);
        assert!(matches!(
            Header::decode(&out),
            Err(DecodeError::InvalidShard { .. })
        ));
    }

    proptest! {
        #[test]
        fn shard_round_trip(
            header in shard_header(),
            body in proptest::collection::vec(any::<u8>(), TAG_LEN..80),
        ) {
            let mut out = Vec::new();
            header.encode(&mut out);
            out.extend_from_slice(&body);
            prop_assert_eq!(
                Header::decode(&out),
                Ok((Header::Media(header), usize::from(ShardHeader::LEN)))
            );
        }

        #[test]
        fn audio_round_trip(
            header in audio_header(),
            extension in proptest::collection::vec(any::<u8>(), 0..40),
            body in proptest::collection::vec(any::<u8>(), TAG_LEN..80),
        ) {
            let mut out = Vec::new();
            header.encode(&mut out);
            out[1] += u8::try_from(extension.len()).unwrap();
            out.extend_from_slice(&extension);
            out.extend_from_slice(&body);
            prop_assert_eq!(
                Header::decode(&out),
                Ok((Header::Audio(header), usize::from(AudioHeader::LEN) + extension.len()))
            );
        }

        #[test]
        fn packet_round_trip(
            header in packet_header(),
            body in proptest::collection::vec(any::<u8>(), TAG_LEN..80),
        ) {
            let mut out = Vec::new();
            header.encode(&mut out);
            out.extend_from_slice(&body);
            prop_assert_eq!(
                Header::decode(&out),
                Ok((Header::Message(header), usize::from(PacketHeader::LEN)))
            );
        }

        #[test]
        fn extension_bytes_are_skipped(
            header in shard_header(),
            extension in proptest::collection::vec(any::<u8>(), 0..200),
            body in proptest::collection::vec(any::<u8>(), TAG_LEN..80),
        ) {
            let mut out = Vec::new();
            header.encode(&mut out);
            out[1] += u8::try_from(extension.len()).unwrap();
            out.extend_from_slice(&extension);
            out.extend_from_slice(&body);
            prop_assert_eq!(
                Header::decode(&out),
                Ok((Header::Media(header), usize::from(ShardHeader::LEN) + extension.len()))
            );
        }

        #[test]
        fn datagram_shorter_than_header_and_tag_is_rejected(
            header in shard_header(),
            cut in 0usize..26 + TAG_LEN,
        ) {
            let mut out = Vec::new();
            header.encode(&mut out);
            out.extend_from_slice(&[0; TAG_LEN]);
            prop_assert_eq!(Header::decode(&out[..cut]), Err(DecodeError::Truncated));
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            let _ = Header::decode(&bytes);
        }
    }
}
