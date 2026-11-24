//! The sending side: captured samples to Opus packets.

use opus::{Application, Bitrate, Channels};

use crate::{CHANNELS, Error, PACKET_SAMPLES, SAMPLE_RATE, frames_to_ns};

/// Bitrate of the stereo stream.
const BITRATE: i32 = 128_000;

/// Largest Opus packet for one frame (RFC 6716 section 3.2.1).
const MAX_PACKET: usize = 1275;

/// One encoded packet, ready for
/// `ServerSession::send_audio`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet<'a> {
    /// One more than the previous packet's, wrapping.
    pub sequence: u32,
    /// Stream position of the first sample, in 48 kHz sample periods.
    pub timestamp: u32,
    /// When the first sample was captured, on the clock the caller passed
    /// to [`Packetizer::push`].
    pub captured_ns: u64,
    pub opus: &'a [u8],
}

/// Cuts interleaved stereo samples into 10 ms frames and encodes each with
/// Opus in its CELT-only low-delay mode.
#[derive(Debug)]
pub struct Packetizer {
    encoder: opus::Encoder,
    /// Samples of the frame being filled.
    pending: Vec<f32>,
    pending_timestamp: u32,
    pending_captured_ns: u64,
    /// Stream position of the next sample.
    position: u32,
    sequence: u32,
    encoded: Vec<u8>,
    lookahead: u32,
}

impl Packetizer {
    /// # Errors
    ///
    /// Fails if libopus cannot create the encoder.
    pub fn new() -> Result<Self, Error> {
        let mut encoder = opus::Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::LowDelay)?;
        encoder.set_bitrate(Bitrate::Bits(BITRATE))?;
        let lookahead = u32::try_from(encoder.get_lookahead()?).unwrap_or(0);
        Ok(Self {
            encoder,
            pending: Vec::with_capacity(PACKET_SAMPLES),
            pending_timestamp: 0,
            pending_captured_ns: 0,
            position: 0,
            sequence: 0,
            encoded: vec![0; MAX_PACKET],
            lookahead,
        })
    }

    /// The encoder's lookahead in sample periods: the decoded sample at
    /// timestamp `t` is the one pushed at `t - lookahead`.
    #[must_use]
    pub fn lookahead(&self) -> u32 {
        self.lookahead
    }

    /// Takes interleaved stereo samples, the first captured at
    /// `captured_ns`, and calls `send` with each packet they complete.
    ///
    /// # Errors
    ///
    /// Fails if libopus cannot encode a frame. The frame is lost and the
    /// next packet's timestamp shows the gap.
    pub fn push(
        &mut self,
        mut samples: &[f32],
        captured_ns: u64,
        mut send: impl FnMut(Packet<'_>),
    ) -> Result<(), Error> {
        debug_assert!(samples.len().is_multiple_of(CHANNELS));
        let mut captured_ns = captured_ns;
        while !samples.is_empty() {
            if self.pending.is_empty() {
                self.pending_timestamp = self.position;
                self.pending_captured_ns = captured_ns;
            }
            let take = (PACKET_SAMPLES - self.pending.len()).min(samples.len());
            let (taken, rest) = samples.split_at(take);
            self.pending.extend_from_slice(taken);
            samples = rest;
            let frames = take / CHANNELS;
            self.position = self.position.wrapping_add(frame_count(frames));
            captured_ns += frames_to_ns(frames as u64);
            if self.pending.len() < PACKET_SAMPLES {
                continue;
            }
            let encoded = self.encoder.encode_float(&self.pending, &mut self.encoded);
            self.pending.clear();
            let len = encoded?;
            send(Packet {
                sequence: self.sequence,
                timestamp: self.pending_timestamp,
                captured_ns: self.pending_captured_ns,
                opus: &self.encoded[..len],
            });
            self.sequence = self.sequence.wrapping_add(1);
        }
        Ok(())
    }

    /// Drops `frames` samples per channel instead of sending them, with the
    /// unfinished frame, so the next packet's timestamp skips over them.
    pub fn skip(&mut self, frames: usize) {
        self.pending.clear();
        self.position = self.position.wrapping_add(frame_count(frames));
    }
}

/// `frames` as a stream position step. Positions wrap, so only the low 32
/// bits count.
fn frame_count(frames: usize) -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    let wrapped = frames as u32;
    wrapped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PACKET_FRAMES;

    fn tone(frames: usize, start: usize) -> Vec<f32> {
        (start..start + frames)
            .flat_map(|n| {
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let value = (std::f64::consts::TAU * 440.0 * n as f64 / f64::from(SAMPLE_RATE))
                    .sin() as f32;
                [0.5 * value, 0.25 * value]
            })
            .collect()
    }

    #[test]
    fn packets_hold_10_ms_and_count_up() {
        let mut packetizer = Packetizer::new().unwrap();
        let mut packets = Vec::new();
        // PipeWire hands over quanta that do not divide 480.
        for (n, start) in (0..4800).step_by(256).enumerate() {
            let captured = 1_000_000_000 + n as u64 * frames_to_ns(256);
            packetizer
                .push(&tone(256, start), captured, |packet| {
                    let mut decoder = opus::Decoder::new(SAMPLE_RATE, Channels::Stereo).unwrap();
                    let mut pcm = [0.0; PACKET_SAMPLES];
                    let frames = decoder.decode_float(packet.opus, &mut pcm, false).unwrap();
                    assert_eq!(frames, PACKET_FRAMES);
                    packets.push((packet.sequence, packet.timestamp, packet.captured_ns));
                })
                .unwrap();
        }
        assert_eq!(packets.len(), 10);
        // 2.5 ms in the CELT-only mode.
        assert_eq!(packetizer.lookahead(), 120);
        for (n, &(sequence, timestamp, captured_ns)) in packets.iter().enumerate() {
            assert_eq!(sequence, u32::try_from(n).unwrap());
            assert_eq!(timestamp, sequence * 480);
            let expected = 1_000_000_000 + frames_to_ns(u64::from(timestamp));
            // Each quantum's start time is rounded down to whole nanoseconds.
            assert!(
                captured_ns.abs_diff(expected) < 1000,
                "{captured_ns} {expected}"
            );
        }
    }

    #[test]
    fn skipped_samples_leave_a_timestamp_gap() {
        let mut packetizer = Packetizer::new().unwrap();
        let mut packets = Vec::new();
        packetizer
            .push(&tone(600, 0), 0, |packet| {
                packets.push((packet.sequence, packet.timestamp));
            })
            .unwrap();
        // The 120 frames after the first packet go with the skip.
        packetizer.skip(1000);
        packetizer
            .push(&tone(480, 1600), 0, |packet| {
                packets.push((packet.sequence, packet.timestamp));
            })
            .unwrap();
        assert_eq!(packets, [(0, 0), (1, 1600)]);
    }
}
