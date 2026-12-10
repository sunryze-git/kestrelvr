//! Framing on SlimeVR's Unix sockets: a little-endian `u32` length, which
//! counts its own 4 bytes, then the payload.

use std::io::{self, Read, Write};

/// Server 21 resets a connection that sends it a frame longer than this,
/// length included (`UnixSocketConnection.read` and `UnixSocketBridge`).
pub const SERVER21_SEND_LIMIT: usize = 1024;

/// The rewrite drops a connection that sends it a frame whose payload, the
/// length less its own 4 bytes, is over 256 KiB (`desktop/ipc/ipc.kt`).
pub const REWRITE_SEND_LIMIT: usize = 256 * 1024 + 4;

/// The longest frame read from a server. Server 21's data feed frames are a
/// few kilobytes with every tracker and bone. The rewrite sends no frame
/// over [`REWRITE_SEND_LIMIT`].
pub const RECEIVE_LIMIT: usize = 1 << 20;

const HEADER: usize = 4;

/// Stack buffer size for small frames so per-tick tracker updates avoid heap
/// allocation in [`write_frame`].
const STACK_FRAME_LIMIT: usize = 512;

/// Writes `payload` as one frame, refusing a frame longer than `limit`.
///
/// # Errors
///
/// Fails if the frame is over `limit`, or if writing fails.
pub fn write_frame(writer: &mut impl Write, payload: &[u8], limit: usize) -> io::Result<()> {
    let len = HEADER + payload.len();
    if len > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a {len}-byte frame is over the {limit}-byte limit"),
        ));
    }
    let header = u32::try_from(len).map_err(io::Error::other)?.to_le_bytes();
    if len <= STACK_FRAME_LIMIT {
        let mut frame = [0u8; STACK_FRAME_LIMIT];
        frame[..HEADER].copy_from_slice(&header);
        frame[HEADER..len].copy_from_slice(payload);
        return writer.write_all(&frame[..len]);
    }
    let mut frame = Vec::with_capacity(len);
    frame.extend_from_slice(&header);
    frame.extend_from_slice(payload);
    writer.write_all(&frame)
}

/// Reads frames from a stream. A read that times out or would block returns
/// its error and keeps the partial frame, so the next call carries on.
#[derive(Debug)]
pub struct FrameReader<R> {
    reader: R,
    limit: usize,
    buf: Vec<u8>,
    /// The length of the frame returned last, removed from `buf` on the next
    /// call.
    consumed: usize,
}

impl<R: Read> FrameReader<R> {
    pub fn new(reader: R, limit: usize) -> Self {
        Self {
            reader,
            limit,
            buf: Vec::new(),
            consumed: 0,
        }
    }

    pub fn get_ref(&self) -> &R {
        &self.reader
    }

    /// The next frame's payload, or `None` once the stream ends between
    /// frames.
    ///
    /// # Errors
    ///
    /// Fails if a frame's length is under 4 or over the limit, if the stream
    /// ends inside a frame, or if reading fails.
    pub fn read_frame(&mut self) -> io::Result<Option<&[u8]>> {
        self.buf.drain(..self.consumed);
        self.consumed = 0;
        loop {
            if let Some(len) = self.complete_frame()? {
                self.consumed = len;
                return Ok(Some(&self.buf[HEADER..len]));
            }
            let mut chunk = [0; 4096];
            let read = match self.reader.read(&mut chunk) {
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if read == 0 {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
    }

    /// The length of the frame at the start of the buffer, once all of it has
    /// arrived.
    fn complete_frame(&self) -> io::Result<Option<usize>> {
        let Some(header) = self.buf.first_chunk::<HEADER>() else {
            return Ok(None);
        };
        let len = usize::try_from(u32::from_le_bytes(*header)).map_err(io::Error::other)?;
        if len < HEADER || len > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("frame length {len} is outside 4 to {} bytes", self.limit),
            ));
        }
        Ok((self.buf.len() >= len).then_some(len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hands out its data a few bytes per read.
    struct Trickle<'a> {
        data: &'a [u8],
        step: usize,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = self.step.min(self.data.len()).min(buf.len());
            buf[..len].copy_from_slice(&self.data[..len]);
            self.data = &self.data[len..];
            Ok(len)
        }
    }

    fn frames(payloads: &[&[u8]]) -> Vec<u8> {
        let mut data = Vec::new();
        for payload in payloads {
            write_frame(&mut data, payload, RECEIVE_LIMIT).expect("under the limit");
        }
        data
    }

    #[test]
    fn writes_length_including_header() {
        let mut data = Vec::new();
        write_frame(&mut data, b"abc", 16).expect("under the limit");
        assert_eq!(data, [7, 0, 0, 0, b'a', b'b', b'c']);
    }

    #[test]
    fn refuses_to_write_over_limit() {
        let mut data = Vec::new();
        let error =
            write_frame(&mut data, &[0; 1021], SERVER21_SEND_LIMIT).expect_err("over the limit");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(data, Vec::<u8>::new());
        write_frame(&mut data, &[0; 1020], SERVER21_SEND_LIMIT).expect("exactly the limit");
    }

    #[test]
    fn reads_frames_split_across_reads() -> io::Result<()> {
        let data = frames(&[b"first", b"", b"third frame"]);
        for step in [1, 3, 4, 7, data.len()] {
            let mut reader = FrameReader::new(Trickle { data: &data, step }, 64);
            assert_eq!(reader.read_frame()?, Some(&b"first"[..]));
            assert_eq!(reader.read_frame()?, Some(&b""[..]));
            assert_eq!(reader.read_frame()?, Some(&b"third frame"[..]));
            assert_eq!(reader.read_frame()?, None);
        }
        Ok(())
    }

    #[test]
    fn rejects_length_under_header() {
        let mut reader = FrameReader::new(&[3, 0, 0, 0][..], 64);
        let error = reader.read_frame().expect_err("length 3");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_length_over_limit() {
        let data = frames(&[&[0; 61]]);
        let mut reader = FrameReader::new(&data[..], 64);
        let error = reader.read_frame().expect_err("length 65");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn reports_stream_ending_inside_frame() {
        let data = frames(&[b"cut short"]);
        let mut reader = FrameReader::new(&data[..6], 64);
        let error = reader.read_frame().expect_err("truncated");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn keeps_partial_frame_across_timeouts() -> io::Result<()> {
        struct TimesOut<'a> {
            parts: Vec<&'a [u8]>,
        }
        impl Read for TimesOut<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.parts.pop() {
                    Some([]) => Err(io::ErrorKind::WouldBlock.into()),
                    Some(part) => {
                        buf[..part.len()].copy_from_slice(part);
                        Ok(part.len())
                    }
                    None => Ok(0),
                }
            }
        }
        let data = frames(&[b"payload"]);
        let mut reader = FrameReader::new(
            TimesOut {
                parts: vec![&data[5..], &[], &data[..5]],
            },
            64,
        );
        let error = reader.read_frame().expect_err("would block");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(reader.read_frame()?, Some(&b"payload"[..]));
        Ok(())
    }
}
