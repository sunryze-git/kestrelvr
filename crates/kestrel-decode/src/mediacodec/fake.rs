//! A simulated `MediaCodec` decoder and image reader for testing the state
//! machine.
//!
//! Input waits for a free input buffer, and a buffer is freed when the codec
//! takes its input. After start and after a flush the codec drops input until
//! a keyframe, as a real decoder without reference pictures would. Rendered
//! pictures reach the reader with the buffer's presentation time in
//! nanoseconds, and the reader hands out at most `max_images` at once.
//! Pictures are not decoded; marker bytes in the input choose what happens to
//! them.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::device::{Acquired, Device, DeviceError, Input, Output, OutputBuffer, Picture, Queued};
use crate::{Codec, HardwareBuffer, contains_keyframe};

/// Input containing this byte produces no output buffer.
pub const NO_PICTURE: u8 = 0xdd;
/// Input containing this byte produces an output buffer without a picture.
pub const EMPTY_PICTURE: u8 = 0xee;
/// Input containing this byte produces a picture that never reaches the
/// reader.
pub const LOST_PICTURE: u8 = 0xcc;

pub const INPUT_BUFFER_SIZE: usize = 1024;
pub const INPUT_BUFFERS: usize = 4;

#[derive(Debug)]
pub struct FakeDevice {
    pub free_inputs: usize,
    /// Queued input the codec has not taken: presentation time and bytes,
    /// or `None` for the end of the stream.
    pub input: VecDeque<Option<(u64, Vec<u8>)>>,
    /// Presentation times of every queued access unit, in order.
    pub queued_pts: Vec<u64>,
    /// Access units given back empty because they did not fit.
    pub too_large: usize,
    pub awaiting_keyframe: bool,
    pub format_reported: bool,
    /// Decoded and not yet dequeued.
    pub outputs: VecDeque<FakeOutput>,
    /// Pictures held back before output, like a decoder that reorders.
    pub hold: usize,
    /// Rendered pictures the reader has not handed out: timestamps in
    /// nanoseconds.
    pub reader: VecDeque<i64>,
    pub max_images: usize,
    /// Images handed out and not yet dropped.
    pub acquired: Arc<AtomicUsize>,
    pub size: (u32, u32),
    pub flushes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FakeOutput {
    pub buffer: OutputBuffer,
    pub lost: bool,
}

impl Default for FakeDevice {
    fn default() -> Self {
        Self {
            free_inputs: INPUT_BUFFERS,
            input: VecDeque::new(),
            queued_pts: Vec::new(),
            too_large: 0,
            awaiting_keyframe: true,
            format_reported: false,
            outputs: VecDeque::new(),
            hold: 0,
            reader: VecDeque::new(),
            max_images: 8,
            acquired: Arc::new(AtomicUsize::new(0)),
            size: (1680, 1760),
            flushes: 0,
        }
    }
}

impl FakeDevice {
    pub fn acquired(&self) -> usize {
        self.acquired.load(Ordering::SeqCst)
    }

    /// Takes all queued input, as the codec would between calls.
    fn pump(&mut self) {
        while let Some(input) = self.input.pop_front() {
            self.free_inputs += 1;
            let Some((pts_us, data)) = input else {
                self.outputs.push_back(FakeOutput {
                    buffer: OutputBuffer {
                        pts_us: 0,
                        size: 0,
                        end_of_stream: true,
                    },
                    lost: false,
                });
                continue;
            };
            if self.awaiting_keyframe {
                if !contains_keyframe(Codec::H265, &data) {
                    continue;
                }
                self.awaiting_keyframe = false;
            }
            if data.contains(&NO_PICTURE) {
                continue;
            }
            let size = if data.contains(&EMPTY_PICTURE) {
                0
            } else {
                4096
            };
            self.outputs.push_back(FakeOutput {
                buffer: OutputBuffer {
                    pts_us,
                    size,
                    end_of_stream: false,
                },
                lost: data.contains(&LOST_PICTURE),
            });
        }
    }

    /// Outputs ready to dequeue: all of them once the end of the stream is
    /// among them, otherwise all but the last `hold`.
    fn ready(&self) -> usize {
        let draining = self
            .outputs
            .iter()
            .any(|output| output.buffer.end_of_stream);
        if draining {
            self.outputs.len()
        } else {
            self.outputs.len().saturating_sub(self.hold)
        }
    }
}

impl Device for FakeDevice {
    fn queue_input(&mut self, input: Input<'_>) -> Result<Queued, DeviceError> {
        if self.free_inputs == 0 {
            return Ok(Queued::NoBuffer);
        }
        match input {
            Input::AccessUnit { data, .. } if data.len() > INPUT_BUFFER_SIZE => {
                self.too_large += 1;
                return Ok(Queued::TooLarge {
                    capacity: INPUT_BUFFER_SIZE,
                });
            }
            Input::AccessUnit { data, pts_us } => {
                self.queued_pts.push(pts_us);
                self.input.push_back(Some((pts_us, data.to_vec())));
            }
            Input::EndOfStream => self.input.push_back(None),
        }
        self.free_inputs -= 1;
        Ok(Queued::Accepted)
    }

    fn take_output(
        &mut self,
        timeout: Duration,
        render: &mut dyn FnMut(&OutputBuffer) -> bool,
    ) -> Result<Output, DeviceError> {
        self.pump();
        if self.ready() == 0 {
            // A real codec blocks; the state machine's deadlines need time
            // to pass.
            std::thread::sleep(timeout);
            return Ok(Output::Empty);
        }
        if !self.format_reported {
            self.format_reported = true;
            return Ok(Output::FormatChanged(format!(
                "width: {}, height: {}",
                self.size.0, self.size.1
            )));
        }
        let Some(output) = self.outputs.pop_front() else {
            return Ok(Output::Empty);
        };
        if render(&output.buffer) && !output.lost {
            let timestamp_ns = i64::try_from(output.buffer.pts_us * 1000).unwrap_or(i64::MAX);
            self.reader.push_back(timestamp_ns);
        }
        Ok(Output::Released)
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.flushes += 1;
        self.free_inputs = INPUT_BUFFERS;
        self.input.clear();
        self.outputs.clear();
        self.awaiting_keyframe = true;
        Ok(())
    }

    fn acquire_picture(&mut self) -> Result<Acquired, DeviceError> {
        if self.reader.is_empty() {
            return Ok(Acquired::Empty);
        }
        if self.acquired() >= self.max_images {
            return Ok(Acquired::Full);
        }
        let Some(timestamp_ns) = self.reader.pop_front() else {
            return Ok(Acquired::Empty);
        };
        self.acquired.fetch_add(1, Ordering::SeqCst);
        Ok(Acquired::Picture(Picture {
            timestamp_ns,
            width: self.size.0,
            height: self.size.1,
            buffer: HardwareBuffer::without_buffer(Box::new(ImageGuard(Arc::clone(
                &self.acquired,
            )))),
        }))
    }
}

/// Gives an image back to the fake reader when dropped.
struct ImageGuard(Arc<AtomicUsize>);

impl Drop for ImageGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
