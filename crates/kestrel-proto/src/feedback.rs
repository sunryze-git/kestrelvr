//! Client to server feedback on
//! [`StreamId::FEEDBACK`](crate::datagram::StreamId::FEEDBACK), sent at least
//! once per frame. Uses the same record rules as [`input`](crate::input).

use std::num::NonZeroI64;
use std::ops::RangeInclusive;

use crate::codec::{Put, Reader, decode_known, put_record};
use crate::datagram::StreamId;
use crate::error::{DecodeError, EncodeError};

/// Which server to client datagrams arrived, by packet counter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LossReport {
    /// Highest counter received so far.
    pub highest_counter: u64,
    /// Bit `j` of byte `i`, least significant first, is set if counter
    /// `highest_counter - 1 - (8 * i + j)` was received.
    pub bitmap: Vec<u8>,
}

impl LossReport {
    /// Whether `counter` was received, or `None` if the report does not
    /// cover it.
    #[must_use]
    pub fn is_received(&self, counter: u64) -> Option<bool> {
        if counter == self.highest_counter {
            return Some(true);
        }
        let offset = self.highest_counter.checked_sub(counter)?.checked_sub(1)?;
        let byte = self.bitmap.get(usize::try_from(offset / 8).ok()?)?;
        Some(byte & (1 << (offset % 8)) != 0)
    }
}

/// Client receive time of one datagram, for delay-gradient estimation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReceiveSample {
    pub counter: u64,
    /// Client monotonic clock in microseconds, wrapping.
    pub time_us: u32,
}

impl ReceiveSample {
    const LEN: usize = 12;
}

/// When one frame passed each client stage, as headset `XrTime`. `None`
/// means the frame did not reach the stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameTimes {
    pub stream: StreamId,
    pub frame_index: u32,
    pub first_shard_received: Option<NonZeroI64>,
    /// Every block decoded, after FEC recovery.
    pub reassembled: Option<NonZeroI64>,
    pub decode_start: Option<NonZeroI64>,
    pub decode_end: Option<NonZeroI64>,
    /// Rendered into the swapchain image.
    pub composited: Option<NonZeroI64>,
    /// Display time of the submitted frame.
    pub displayed: Option<NonZeroI64>,
}

impl FrameTimes {
    fn stages(&self) -> [Option<NonZeroI64>; 6] {
        [
            self.first_shard_received,
            self.reassembled,
            self.decode_start,
            self.decode_end,
            self.composited,
            self.displayed,
        ]
    }
}

/// One frame of the client's render loop, after `XrFrameState`. Times are
/// headset `XrTime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayTiming {
    pub predicted_display_time: i64,
    pub predicted_display_period_ns: i64,
    /// When the client took the newest decoded frame of each eye for this
    /// display time. Frames decoded later miss it.
    pub latch_time: i64,
}

/// Display periods a [`DisplayTiming`] record may hold: 1 ms to 100 ms
/// (protocol.md section 7).
pub const DISPLAY_PERIOD_RANGE_NS: RangeInclusive<i64> = 1_000_000..=100_000_000;

/// The refresh rate of a display period, in millihertz, or `None` for a
/// period outside [`DISPLAY_PERIOD_RANGE_NS`].
#[must_use]
pub fn refresh_millihertz(period_ns: i64) -> Option<u32> {
    if !DISPLAY_PERIOD_RANGE_NS.contains(&period_ns) {
        return None;
    }
    let millihertz = (1_000_000_000_000 + period_ns / 2) / period_ns;
    u32::try_from(millihertz).ok()
}

/// Whole frames per second at `refresh_millihertz`, for an encoder.
#[must_use]
pub fn frame_rate(refresh_millihertz: u32) -> u32 {
    (refresh_millihertz.saturating_add(500) / 1000).max(1)
}

/// Whether two refresh rates in millihertz are the same display rate:
/// within half a hertz. No headset offers two display modes this close.
#[must_use]
pub fn same_refresh_rate(a: u32, b: u32) -> bool {
    a.abs_diff(b) < 500
}

/// When the headset plays one sample of
/// [`StreamId::AUDIO_OUTPUT`], from protocol minor version 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioPlayback {
    /// The sample's position in the stream, as in
    /// [`AudioHeader::timestamp`](crate::datagram::AudioHeader::timestamp).
    pub timestamp: u32,
    /// When the headset's audio output plays it, as `XrTime`.
    pub played: i64,
}

/// When the headset captured one sample of [`StreamId::MICROPHONE`], from
/// protocol minor version 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioCapture {
    /// A position in the stream, as in
    /// [`AudioHeader::timestamp`](crate::datagram::AudioHeader::timestamp).
    pub timestamp: u32,
    /// When the headset's microphone captured the sample a decoder outputs
    /// at `timestamp`, as `XrTime`: the sample the client encoded at
    /// `timestamp` less its encoder's lookahead.
    pub captured: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackRecord {
    Loss(LossReport),
    ReceiveTimes(Vec<ReceiveSample>),
    FrameTimes(FrameTimes),
    DisplayTiming(DisplayTiming),
    AudioPlayback(AudioPlayback),
    AudioCapture(AudioCapture),
}

impl FeedbackRecord {
    const LOSS: u16 = 1;
    const RECEIVE_TIMES: u16 = 2;
    const FRAME_TIMES: u16 = 3;
    const DISPLAY_TIMING: u16 = 4;
    const AUDIO_PLAYBACK: u16 = 5;
    const AUDIO_CAPTURE: u16 = 6;

    /// Appends the record.
    ///
    /// # Errors
    ///
    /// Fails if the record value exceeds 65 535 bytes: a bitmap over 65 527
    /// bytes or more than 5461 receive samples.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        match self {
            Self::Loss(loss) => put_record(out, Self::LOSS, |out| {
                out.put_u64(loss.highest_counter);
                out.extend_from_slice(&loss.bitmap);
            }),
            Self::ReceiveTimes(samples) => put_record(out, Self::RECEIVE_TIMES, |out| {
                for sample in samples {
                    out.put_u64(sample.counter);
                    out.put_u32(sample.time_us);
                }
            }),
            Self::FrameTimes(times) => put_record(out, Self::FRAME_TIMES, |out| {
                out.put_u8(times.stream.0);
                out.put_u32(times.frame_index);
                for stage in times.stages() {
                    out.put_i64(stage.map_or(0, NonZeroI64::get));
                }
            }),
            Self::DisplayTiming(timing) => put_record(out, Self::DISPLAY_TIMING, |out| {
                out.put_i64(timing.predicted_display_time);
                out.put_i64(timing.predicted_display_period_ns);
                out.put_i64(timing.latch_time);
            }),
            Self::AudioPlayback(playback) => put_record(out, Self::AUDIO_PLAYBACK, |out| {
                out.put_u32(playback.timestamp);
                out.put_i64(playback.played);
            }),
            Self::AudioCapture(capture) => put_record(out, Self::AUDIO_CAPTURE, |out| {
                out.put_u32(capture.timestamp);
                out.put_i64(capture.captured);
            }),
        }
    }

    fn decode(tag: u16, value: &[u8]) -> Option<Result<Self, DecodeError>> {
        Self::read(tag, &mut Reader::new(value)).transpose()
    }

    fn read(tag: u16, reader: &mut Reader<'_>) -> Result<Option<Self>, DecodeError> {
        Ok(Some(match tag {
            Self::LOSS => Self::Loss(LossReport {
                highest_counter: reader.u64()?,
                bitmap: reader.rest().to_vec(),
            }),
            Self::RECEIVE_TIMES => {
                let (entries, rest) = reader.rest().as_chunks::<{ ReceiveSample::LEN }>();
                if !rest.is_empty() {
                    return Err(DecodeError::Length {
                        expected: entries.len() * ReceiveSample::LEN,
                        actual: reader.rest().len(),
                    });
                }
                Self::ReceiveTimes(
                    entries
                        .iter()
                        .map(|entry| {
                            let mut entry = Reader::new(entry);
                            Ok(ReceiveSample {
                                counter: entry.u64()?,
                                time_us: entry.u32()?,
                            })
                        })
                        .collect::<Result<_, DecodeError>>()?,
                )
            }
            Self::FRAME_TIMES => {
                let stream = StreamId(reader.u8()?);
                let frame_index = reader.u32()?;
                let mut stage = || reader.i64().map(NonZeroI64::new);
                Self::FrameTimes(FrameTimes {
                    stream,
                    frame_index,
                    first_shard_received: stage()?,
                    reassembled: stage()?,
                    decode_start: stage()?,
                    decode_end: stage()?,
                    composited: stage()?,
                    displayed: stage()?,
                })
            }
            Self::DISPLAY_TIMING => Self::DisplayTiming(DisplayTiming {
                predicted_display_time: reader.i64()?,
                predicted_display_period_ns: reader.i64()?,
                latch_time: reader.i64()?,
            }),
            Self::AUDIO_PLAYBACK => Self::AudioPlayback(AudioPlayback {
                timestamp: reader.u32()?,
                played: reader.i64()?,
            }),
            Self::AUDIO_CAPTURE => Self::AudioCapture(AudioCapture {
                timestamp: reader.u32()?,
                captured: reader.i64()?,
            }),
            _ => return Ok(None),
        }))
    }
}

/// Decodes the records of a feedback datagram body, skipping unknown tags.
/// Iteration stops after the first error.
pub fn decode(body: &[u8]) -> impl Iterator<Item = Result<FeedbackRecord, DecodeError>> + '_ {
    decode_known(body, FeedbackRecord::decode)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn display_periods_give_their_refresh_rate() {
        assert_eq!(refresh_millihertz(11_111_111), Some(90_000));
        assert_eq!(refresh_millihertz(8_333_333), Some(120_000));
        assert_eq!(refresh_millihertz(6_944_444), Some(144_000));
        assert_eq!(refresh_millihertz(13_888_889), Some(72_000));
        assert_eq!(refresh_millihertz(1_000_000), Some(1_000_000));
        assert_eq!(refresh_millihertz(100_000_000), Some(10_000));
        assert_eq!(refresh_millihertz(999_999), None);
        assert_eq!(refresh_millihertz(100_000_001), None);
        assert_eq!(refresh_millihertz(0), None);
    }

    #[test]
    fn frame_rates_round_to_whole_frames() {
        assert_eq!(frame_rate(90_000), 90);
        assert_eq!(frame_rate(90_001), 90);
        assert_eq!(frame_rate(119_997), 120);
        assert_eq!(frame_rate(72_499), 72);
        assert_eq!(frame_rate(0), 1);
    }

    #[test]
    fn rates_within_half_a_hertz_are_the_same() {
        assert!(same_refresh_rate(120_000, 120_000));
        assert!(same_refresh_rate(120_000, 119_501));
        assert!(same_refresh_rate(119_997, 120_001));
        assert!(!same_refresh_rate(90_000, 90_500));
        assert!(!same_refresh_rate(72_000, 90_000));
    }

    fn record() -> impl Strategy<Value = FeedbackRecord> {
        let stage = any::<Option<NonZeroI64>>;
        prop_oneof![
            (any::<u64>(), proptest::collection::vec(any::<u8>(), 0..64)).prop_map(
                |(highest_counter, bitmap)| FeedbackRecord::Loss(LossReport {
                    highest_counter,
                    bitmap
                })
            ),
            proptest::collection::vec(
                (any::<u64>(), any::<u32>())
                    .prop_map(|(counter, time_us)| ReceiveSample { counter, time_us }),
                0..16,
            )
            .prop_map(FeedbackRecord::ReceiveTimes),
            (
                any::<u8>(),
                any::<u32>(),
                [stage(), stage(), stage(), stage(), stage(), stage()]
            )
                .prop_map(|(stream, frame_index, [a, b, c, d, e, f])| {
                    FeedbackRecord::FrameTimes(FrameTimes {
                        stream: StreamId(stream),
                        frame_index,
                        first_shard_received: a,
                        reassembled: b,
                        decode_start: c,
                        decode_end: d,
                        composited: e,
                        displayed: f,
                    })
                }),
            (any::<i64>(), any::<i64>(), any::<i64>()).prop_map(
                |(predicted_display_time, predicted_display_period_ns, latch_time)| {
                    FeedbackRecord::DisplayTiming(DisplayTiming {
                        predicted_display_time,
                        predicted_display_period_ns,
                        latch_time,
                    })
                }
            ),
            (any::<u32>(), any::<i64>()).prop_map(|(timestamp, played)| {
                FeedbackRecord::AudioPlayback(AudioPlayback { timestamp, played })
            }),
            (any::<u32>(), any::<i64>()).prop_map(|(timestamp, captured)| {
                FeedbackRecord::AudioCapture(AudioCapture {
                    timestamp,
                    captured,
                })
            }),
        ]
    }

    fn encode_all(records: &[FeedbackRecord]) -> Vec<u8> {
        let mut out = Vec::new();
        for record in records {
            record.encode(&mut out).unwrap();
        }
        out
    }

    #[test]
    fn loss_bitmap_positions() {
        let report = LossReport {
            highest_counter: 100,
            bitmap: vec![0b0000_0101, 0b1000_0000],
        };
        assert_eq!(report.is_received(101), None);
        assert_eq!(report.is_received(100), Some(true));
        assert_eq!(report.is_received(99), Some(true));
        assert_eq!(report.is_received(98), Some(false));
        assert_eq!(report.is_received(97), Some(true));
        assert_eq!(report.is_received(84), Some(true));
        assert_eq!(report.is_received(83), None);
    }

    #[test]
    fn frame_times_layout() {
        let out = encode_all(&[FeedbackRecord::FrameTimes(FrameTimes {
            stream: StreamId::VIDEO_LEFT,
            frame_index: 7,
            first_shard_received: NonZeroI64::new(1),
            reassembled: None,
            decode_start: None,
            decode_end: None,
            composited: None,
            displayed: NonZeroI64::new(-1),
        })]);
        assert_eq!(out.len(), 4 + 53);
        assert_eq!(out[..10], [3, 0, 53, 0, 0x10, 7, 0, 0, 0, 1]);
        assert_eq!(out[49..], [0xff; 8]);
    }

    #[test]
    fn display_timing_layout() {
        let mut out = encode_all(&[FeedbackRecord::DisplayTiming(DisplayTiming {
            predicted_display_time: 0x0102,
            predicted_display_period_ns: 11_111_111,
            latch_time: -1,
        })]);
        assert_eq!(out.len(), 4 + 24);
        assert_eq!(out[..6], [4, 0, 24, 0, 0x02, 0x01]);
        assert_eq!(out[12..16], 11_111_111_u32.to_le_bytes());
        assert_eq!(out[20..], [0xff; 8]);

        // Fields a later minor version appends are skipped.
        out[2] = 32;
        out.extend_from_slice(&[0xaa; 8]);
        assert_eq!(
            decode(&out).collect::<Vec<_>>(),
            [Ok(FeedbackRecord::DisplayTiming(DisplayTiming {
                predicted_display_time: 0x0102,
                predicted_display_period_ns: 11_111_111,
                latch_time: -1,
            }))]
        );
    }

    #[test]
    fn audio_playback_layout() {
        let out = encode_all(&[FeedbackRecord::AudioPlayback(AudioPlayback {
            timestamp: 0x0403_0201,
            played: -1,
        })]);
        assert_eq!(out[..8], [5, 0, 12, 0, 1, 2, 3, 4]);
        assert_eq!(out[8..], [0xff; 8]);
    }

    #[test]
    fn audio_capture_layout() {
        let out = encode_all(&[FeedbackRecord::AudioCapture(AudioCapture {
            timestamp: 0x0403_0201,
            captured: 0x0102,
        })]);
        assert_eq!(out[..8], [6, 0, 12, 0, 1, 2, 3, 4]);
        assert_eq!(out[8..], [2, 1, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn partial_receive_sample_is_rejected() {
        let mut out = Vec::new();
        put_record(&mut out, FeedbackRecord::RECEIVE_TIMES, |out| {
            out.extend_from_slice(&[0; 13]);
        })
        .unwrap();
        assert_eq!(
            decode(&out).collect::<Vec<_>>(),
            [Err(DecodeError::Length {
                expected: 12,
                actual: 13
            })]
        );
    }

    proptest! {
        #[test]
        fn round_trip(records in proptest::collection::vec(record(), 0..6)) {
            let out = encode_all(&records);
            prop_assert_eq!(decode(&out).collect::<Result<Vec<_>, _>>(), Ok(records));
        }

        #[test]
        fn unknown_tags_are_skipped(
            records in proptest::collection::vec(record(), 1..4),
            tag in 6u16..,
            value in proptest::collection::vec(any::<u8>(), 0..32),
        ) {
            let mut out = Vec::new();
            for record in &records {
                put_record(&mut out, tag, |out| out.extend_from_slice(&value)).unwrap();
                record.encode(&mut out).unwrap();
            }
            prop_assert_eq!(decode(&out).collect::<Result<Vec<_>, _>>(), Ok(records));
        }

        #[test]
        fn truncated_record_ends_in_error(record in record(), cut in 1usize..256) {
            let out = encode_all(&[record]);
            let results: Vec<_> = decode(&out[..cut.min(out.len() - 1)]).collect();
            prop_assert_eq!(results.len(), 1);
            prop_assert!(results[0].is_err());
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..128)) {
            for result in decode(&bytes) {
                let _ = result;
            }
        }
    }
}
