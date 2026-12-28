//! A simulated stateful decoder for testing the state machine.
//!
//! It follows the kernel's stateful decoder interface closely enough to catch
//! ordering mistakes: input waits until a keyframe raises the source change
//! event and the CAPTURE queue streams, each picture needs a queued CAPTURE
//! buffer, and a drain ends with a buffer marked last. Pictures are not
//! decoded; marker bytes in the input choose what happens to them.

use std::collections::VecDeque;
use std::fs::File;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use nix::errno::Errno;

use super::device::{
    CaptureFormat, Command, Dequeued, Device, DeviceError, DoneBuffer, Event, ExportedBuffer,
    PIX_FMT_AV1, PIX_FMT_NV12, Queue, ReadyFlags, Wait,
};
use crate::{Codec, contains_keyframe};

/// Input containing this byte decodes to a picture flagged as corrupt.
pub const CORRUPT: u8 = 0xee;
/// Input containing this byte produces no picture.
pub const NO_PICTURE: u8 = 0xdd;
/// Input containing this byte decodes to an empty picture flagged as
/// corrupt, with timestamp 0 instead of the input's, as Iris returns them.
pub const FAILED_WITHOUT_TIMESTAMP: u8 = 0xcc;
/// Input containing this byte decodes to such a picture followed by a good
/// one, as Iris may for the keyframe decoding restarts from.
pub const EXTRA_FAILED_PICTURE: u8 = 0xbb;

pub const OUTPUT_BUFFER_SIZE: usize = 1024;

#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag mirrors a separate driver state"
)]
pub struct FakeDevice {
    pub output_format: Option<u32>,
    pub accepts_display_delay: bool,
    pub display_delay_set: bool,
    pub output_buffers: Vec<Vec<u8>>,
    pub output_streaming: bool,
    /// Queued input: buffer index, sequence, bytes.
    pub input: VecDeque<(usize, u64, Vec<u8>)>,
    pub done_output: VecDeque<usize>,
    pub header_parsed: bool,
    /// The format `VIDIOC_G_FMT` reports on CAPTURE.
    pub format: CaptureFormat,
    pub offered: Vec<u32>,
    /// Offered formats `VIDIOC_S_FMT` on CAPTURE does not switch to.
    pub refused: Vec<u32>,
    /// The HEVC profile menu lists Main 10.
    pub lists_main_10: bool,
    pub visible: (u32, u32),
    pub min_buffers: u32,
    pub capture_length: usize,
    /// Allocated CAPTURE buffers, `None` before REQBUFS or after freeing.
    pub capture_count: Option<usize>,
    pub capture_requests: Vec<u32>,
    pub capture_streaming: bool,
    pub capture_queued: VecDeque<usize>,
    pub done_capture: VecDeque<DoneBuffer>,
    pub events: VecDeque<Event>,
    /// Pictures decoded but held back: sequence, corrupt.
    pub pictures: VecDeque<(u64, bool)>,
    /// Pictures held back before output, like a nonzero display delay.
    pub hold: usize,
    pub stopping: bool,
    pub last_dequeued: bool,
    /// Applied at the next keyframe: format and visible size.
    pub new_resolution: Option<(CaptureFormat, (u32, u32))>,
    /// Input waits for the CAPTURE queue to restart after a resolution
    /// change.
    pub awaiting_capture_restart: bool,
    pub commands: Vec<Command>,
    /// Waits with nothing ready; a real device would block until the
    /// deadline.
    pub idle_waits: usize,
    /// Exports every CAPTURE buffer as the same file, as a kernel that gives
    /// all dmabufs one inode does.
    pub shared_inode: bool,
    /// Returns the first picture empty, flagged and with timestamp 0, as
    /// Iris may for the first AV1 keyframe.
    pub fail_first_picture: bool,
}

impl Default for FakeDevice {
    fn default() -> Self {
        Self {
            output_format: None,
            accepts_display_delay: true,
            display_delay_set: false,
            output_buffers: Vec::new(),
            output_streaming: false,
            input: VecDeque::new(),
            done_output: VecDeque::new(),
            header_parsed: false,
            format: nv12(1832, 1920),
            offered: vec![PIX_FMT_NV12],
            refused: Vec::new(),
            lists_main_10: false,
            visible: (1832, 1920),
            min_buffers: 4,
            capture_length: 1920 * 1920 * 3 / 2,
            capture_count: None,
            capture_requests: Vec::new(),
            capture_streaming: false,
            capture_queued: VecDeque::new(),
            done_capture: VecDeque::new(),
            events: VecDeque::new(),
            pictures: VecDeque::new(),
            hold: 0,
            stopping: false,
            last_dequeued: false,
            new_resolution: None,
            awaiting_capture_restart: false,
            commands: Vec::new(),
            idle_waits: 0,
            shared_inode: false,
            fail_first_picture: false,
        }
    }
}

/// An NV12 format with the coded height rounded up to 32 lines and the
/// stride to 128 bytes, as the Iris driver lays it out.
pub fn nv12(width: u32, height: u32) -> CaptureFormat {
    CaptureFormat {
        fourcc: PIX_FMT_NV12,
        width,
        height: height.next_multiple_of(32),
        num_planes: 1,
        bytes_per_line: width.next_multiple_of(128),
    }
}

impl FakeDevice {
    /// Switches to `format` at the next keyframe, as a stream with a new
    /// resolution would.
    pub fn change_resolution_at_next_keyframe(
        &mut self,
        format: CaptureFormat,
        visible: (u32, u32),
    ) {
        self.new_resolution = Some((format, visible));
    }

    pub fn queued_capture(&self) -> usize {
        self.capture_queued.len()
    }

    /// Releases any held pictures into the CAPTURE queue, as a decoder
    /// finishing asynchronously would.
    pub fn release_held(&mut self) {
        self.hold = 0;
        self.pump();
    }

    fn is_keyframe(&self, data: &[u8]) -> bool {
        let codec = if self.output_format == Some(PIX_FMT_AV1) {
            Codec::Av1
        } else {
            Codec::H265
        };
        contains_keyframe(codec, data)
    }

    fn pump(&mut self) {
        if !self.output_streaming {
            return;
        }
        if !self.header_parsed {
            while let Some((index, _, data)) = self.input.front() {
                if self.is_keyframe(data) {
                    self.header_parsed = true;
                    self.events.push_back(Event::ResolutionChange);
                    break;
                }
                self.done_output.push_back(*index);
                self.input.pop_front();
            }
        }
        while self.capture_streaming && !self.awaiting_capture_restart {
            let Some((index, sequence, data)) = self.input.front() else {
                break;
            };
            if self.new_resolution.is_some() && self.is_keyframe(data) {
                self.begin_resolution_change();
                break;
            }
            let (index, sequence) = (*index, *sequence);
            let corrupt = data.contains(&CORRUPT);
            let no_picture = data.contains(&NO_PICTURE);
            let without_timestamp = data.contains(&FAILED_WITHOUT_TIMESTAMP);
            let extra_failed = data.contains(&EXTRA_FAILED_PICTURE);
            self.input.pop_front();
            self.done_output.push_back(index);
            if without_timestamp || extra_failed {
                self.pictures.push_back((0, true));
            }
            if !no_picture && !without_timestamp {
                self.pictures.push_back((sequence, corrupt));
            }
        }
        let release_all = self.stopping || self.awaiting_capture_restart;
        while (self.pictures.len() > self.hold || release_all && !self.pictures.is_empty())
            && !self.capture_queued.is_empty()
        {
            let (sequence, corrupt) = self.pictures.pop_front().expect("checked above");
            let index = self.capture_queued.pop_front().expect("checked above");
            let failed = std::mem::take(&mut self.fail_first_picture) || sequence == 0;
            self.done_capture.push_back(DoneBuffer {
                index,
                sequence: if failed { 0 } else { sequence },
                bytes_used: if failed { 0 } else { self.capture_length },
                error: corrupt || failed,
                last: false,
            });
        }
        let input_done = self.input.is_empty() || self.awaiting_capture_restart;
        if self.stopping && input_done && self.pictures.is_empty() {
            self.mark_last();
        }
    }

    fn begin_resolution_change(&mut self) {
        let (format, visible) = self.new_resolution.take().expect("checked by the caller");
        self.format = format;
        self.visible = visible;
        self.capture_length = (format.bytes_per_line * format.height * 3 / 2) as usize;
        self.events.push_back(Event::ResolutionChange);
        self.awaiting_capture_restart = true;
        self.stopping = true;
    }

    fn mark_last(&mut self) {
        if let Some(index) = self.capture_queued.pop_front() {
            // Iris copies the incoming AV1 keyframe's timestamp onto the
            // empty LAST buffer that ends the previous resolution.
            let sequence = if self.output_format == Some(PIX_FMT_AV1) {
                self.input.front().map_or(0, |input| input.1)
            } else {
                0
            };
            self.done_capture.push_back(DoneBuffer {
                index,
                sequence,
                bytes_used: 0,
                error: false,
                last: true,
            });
            self.stopping = false;
        }
    }
}

fn error(operation: &'static str) -> DeviceError {
    DeviceError {
        operation,
        errno: Errno::EINVAL,
    }
}

impl Device for FakeDevice {
    fn subscribe_source_change(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }

    fn set_output_format(
        &mut self,
        fourcc: u32,
        _width: u32,
        _height: u32,
        _buffer_size: u32,
    ) -> Result<u32, DeviceError> {
        self.output_format = Some(fourcc);
        Ok(fourcc)
    }

    fn set_zero_display_delay(&mut self) -> Result<(), DeviceError> {
        if !self.accepts_display_delay {
            return Err(error("VIDIOC_S_CTRL"));
        }
        self.display_delay_set = true;
        Ok(())
    }

    fn request_output_buffers(&mut self, count: u32) -> Result<usize, DeviceError> {
        self.output_buffers = vec![vec![0; OUTPUT_BUFFER_SIZE]; count as usize];
        Ok(self.output_buffers.len())
    }

    fn output_buffer(&mut self, index: usize) -> &mut [u8] {
        &mut self.output_buffers[index]
    }

    fn queue_output(
        &mut self,
        index: usize,
        bytes_used: usize,
        sequence: u64,
    ) -> Result<(), DeviceError> {
        assert!(self.output_streaming, "OUTPUT queued while stopped");
        assert!(
            !self.input.iter().any(|(queued, ..)| *queued == index)
                && !self.done_output.contains(&index),
            "OUTPUT buffer {index} queued twice"
        );
        let data = self.output_buffers[index][..bytes_used].to_vec();
        self.input.push_back((index, sequence, data));
        self.pump();
        Ok(())
    }

    fn dequeue_output(&mut self) -> Result<Option<usize>, DeviceError> {
        Ok(self.done_output.pop_front())
    }

    fn capture_format(&mut self) -> Result<CaptureFormat, DeviceError> {
        Ok(self.format)
    }

    fn capture_pixel_formats(&mut self) -> Result<Vec<u32>, DeviceError> {
        Ok(self.offered.clone())
    }

    fn set_capture_pixel_format(&mut self, fourcc: u32) -> Result<CaptureFormat, DeviceError> {
        if self.offered.contains(&fourcc) && !self.refused.contains(&fourcc) {
            self.format.fourcc = fourcc;
        }
        Ok(self.format)
    }

    fn visible_size(&mut self) -> Result<(u32, u32), DeviceError> {
        Ok(self.visible)
    }

    fn min_capture_buffers(&mut self) -> Result<u32, DeviceError> {
        Ok(self.min_buffers)
    }

    fn lists_hevc_main_10(&mut self) -> Result<bool, DeviceError> {
        Ok(self.lists_main_10)
    }

    fn request_capture_buffers(&mut self, count: u32) -> Result<Vec<ExportedBuffer>, DeviceError> {
        assert!(!self.capture_streaming, "REQBUFS while CAPTURE streams");
        assert!(
            self.capture_count.is_none(),
            "CAPTURE buffers allocated twice without freeing"
        );
        self.capture_requests.push(count);
        self.capture_count = Some(count as usize);
        (0..count)
            .map(|_| {
                // Sockets have an inode each.
                let fd = if self.shared_inode {
                    File::open("/dev/null").expect("/dev/null opens").into()
                } else {
                    UnixStream::pair().expect("a socket pair").0.into()
                };
                Ok(ExportedBuffer {
                    fd,
                    length: self.capture_length,
                })
            })
            .collect()
    }

    fn release_capture_buffers(&mut self) -> Result<(), DeviceError> {
        assert!(!self.capture_streaming, "REQBUFS 0 while CAPTURE streams");
        self.capture_count = None;
        Ok(())
    }

    fn queue_capture(&mut self, index: usize) -> Result<(), DeviceError> {
        let count = self.capture_count.expect("CAPTURE queued before REQBUFS");
        assert!(index < count, "CAPTURE buffer {index} of {count}");
        assert!(
            !self.capture_queued.contains(&index)
                && !self.done_capture.iter().any(|done| done.index == index),
            "CAPTURE buffer {index} queued twice"
        );
        self.capture_queued.push_back(index);
        self.pump();
        Ok(())
    }

    fn dequeue_capture(&mut self) -> Result<Dequeued, DeviceError> {
        assert!(self.capture_streaming, "CAPTURE dequeued while stopped");
        match self.done_capture.pop_front() {
            Some(done) => {
                self.last_dequeued |= done.last;
                Ok(Dequeued::Buffer(done))
            }
            None if self.last_dequeued => Ok(Dequeued::Drained),
            None => Ok(Dequeued::Empty),
        }
    }

    fn dequeue_event(&mut self) -> Result<Option<Event>, DeviceError> {
        Ok(self.events.pop_front())
    }

    fn stream_on(&mut self, queue: Queue) -> Result<(), DeviceError> {
        match queue {
            Queue::Output => self.output_streaming = true,
            Queue::Capture => {
                assert!(self.capture_count.is_some(), "STREAMON without buffers");
                self.capture_streaming = true;
                self.awaiting_capture_restart = false;
                self.last_dequeued = false;
            }
        }
        self.pump();
        Ok(())
    }

    fn stream_off(&mut self, queue: Queue) -> Result<(), DeviceError> {
        match queue {
            Queue::Output => {
                self.output_streaming = false;
                self.input.clear();
                self.done_output.clear();
            }
            Queue::Capture => {
                self.capture_streaming = false;
                self.capture_queued.clear();
                self.done_capture.clear();
            }
        }
        Ok(())
    }

    fn command(&mut self, command: Command) -> Result<(), DeviceError> {
        self.commands.push(command);
        match command {
            Command::Stop => self.stopping = true,
            Command::Start => self.last_dequeued = false,
        }
        self.pump();
        Ok(())
    }

    fn wait(&mut self, _timeout: Duration) -> Result<Wait, DeviceError> {
        let flags = ReadyFlags {
            event: !self.events.is_empty(),
            output: !self.done_output.is_empty(),
            capture: !self.done_capture.is_empty(),
        };
        if !flags.event && !flags.output && !flags.capture {
            self.idle_waits += 1;
            Ok(Wait::Idle)
        } else {
            Ok(Wait::Ready(flags))
        }
    }
}
