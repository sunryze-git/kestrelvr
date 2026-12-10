//! [`Device`] on a real `/dev/video*` node through raw ioctls.

use std::ffi::c_int;
use std::fs::{self, File};
use std::num::NonZeroUsize;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::time::Duration;

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};

use super::device::{
    CaptureFormat, Command, Dequeued, Device, DeviceError, DoneBuffer, Event, ExportedBuffer,
    Queue, ReadyFlags, Wait, fail,
};
use super::fourcc_name;

/// The node a decoder was opened on, as `VIDIOC_QUERYCAP` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Path of the video node.
    pub path: PathBuf,
    /// Kernel driver name, `iris_driver` on the Steam Frame.
    pub driver: String,
    /// Device name.
    pub card: String,
}

/// A V4L2 memory-to-memory decoder node opened non-blocking.
pub struct IoctlDevice {
    output_maps: Vec<Mapping>,
    file: File,
    info: DeviceInfo,
}

impl IoctlDevice {
    /// Opens `path`, or the first `/dev/video*` node that decodes `fourcc`.
    pub fn open(fourcc: u32, path: Option<&Path>) -> Result<Self, String> {
        let info = match path {
            Some(path) => match probe(path, fourcc) {
                Ok(Some(info)) => info,
                Ok(None) => {
                    return Err(format!(
                        "{} is not a multi-planar V4L2 decoder for {}",
                        path.display(),
                        fourcc_name(fourcc)
                    ));
                }
                Err(error) => return Err(format!("{}: {error}", path.display())),
            },
            None => video_nodes()?
                .iter()
                .find_map(|path| probe(path, fourcc).ok().flatten())
                .ok_or_else(|| {
                    format!(
                        "no V4L2 memory-to-memory decoder for {} in /dev/video*; \
                         kestrel-probe lists the video devices and their formats",
                        fourcc_name(fourcc)
                    )
                })?,
        };
        // A fresh file descriptor gets a fresh decoder context; the probe
        // above has already set a format on its own.
        let file = open_node(&info.path)
            .map_err(|error| format!("cannot open {}: {}", info.path.display(), error.desc()))?;
        Ok(Self {
            output_maps: Vec::new(),
            file,
            info,
        })
    }

    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn fd(&self) -> c_int {
        self.file.as_raw_fd()
    }

    fn get_format(&self, type_: u32) -> Result<sys::Format, DeviceError> {
        let mut format = sys::Format {
            type_,
            ..Default::default()
        };
        // SAFETY: `format` matches `struct v4l2_format`.
        retry(|| unsafe { sys::g_fmt(self.fd(), &raw mut format) })
            .map_err(fail("VIDIOC_G_FMT"))?;
        Ok(format)
    }

    fn set_control(&self, id: u32, value: i32) -> Result<(), DeviceError> {
        let mut control = sys::Control { id, value };
        // SAFETY: `control` matches `struct v4l2_control`.
        retry(|| unsafe { sys::s_ctrl(self.fd(), &raw mut control) })
            .map_err(fail("VIDIOC_S_CTRL"))?;
        Ok(())
    }

    fn request_buffers(&self, type_: u32, count: u32) -> Result<u32, DeviceError> {
        let mut request = sys::RequestBuffers {
            count,
            type_,
            memory: sys::MEMORY_MMAP,
            ..Default::default()
        };
        // SAFETY: `request` matches `struct v4l2_requestbuffers`.
        retry(|| unsafe { sys::reqbufs(self.fd(), &raw mut request) })
            .map_err(fail("VIDIOC_REQBUFS"))?;
        Ok(request.count)
    }

    /// `VIDIOC_QUERYBUF`: plane 0 of buffer `index`.
    fn query_buffer(&self, type_: u32, index: u32) -> Result<sys::Plane, DeviceError> {
        let mut planes = [sys::Plane::default(); sys::MAX_PLANES];
        let mut buffer = sys::Buffer::new(type_, index, &mut planes);
        // SAFETY: `buffer` matches `struct v4l2_buffer` and points to
        // `MAX_PLANES` planes, as its `length` says.
        retry(|| unsafe { sys::querybuf(self.fd(), &raw mut buffer) })
            .map_err(fail("VIDIOC_QUERYBUF"))?;
        if buffer.length != 1 {
            return Err(DeviceError {
                operation: "VIDIOC_QUERYBUF (expected one memory plane)",
                errno: Errno::EINVAL,
            });
        }
        Ok(planes[0])
    }

    /// Non-blocking `VIDIOC_DQBUF`. Returns the buffer and its plane 0.
    fn dequeue(&self, type_: u32) -> nix::Result<(sys::Buffer, sys::Plane)> {
        let mut planes = [sys::Plane::default(); sys::MAX_PLANES];
        let mut buffer = sys::Buffer::new(type_, 0, &mut planes);
        // SAFETY: as in `query_buffer`.
        retry(|| unsafe { sys::dqbuf(self.fd(), &raw mut buffer) })?;
        Ok((buffer, planes[0]))
    }

    fn stream(&self, queue: Queue, on: bool) -> Result<(), DeviceError> {
        let type_: c_int = match queue {
            Queue::Output => sys::BUF_TYPE_OUTPUT_MPLANE,
            Queue::Capture => sys::BUF_TYPE_CAPTURE_MPLANE,
        }
        .cast_signed();
        if on {
            // SAFETY: STREAMON reads one `int`.
            retry(|| unsafe { sys::streamon(self.fd(), &raw const type_) })
                .map_err(fail("VIDIOC_STREAMON"))?;
        } else {
            // SAFETY: STREAMOFF reads one `int`.
            retry(|| unsafe { sys::streamoff(self.fd(), &raw const type_) })
                .map_err(fail("VIDIOC_STREAMOFF"))?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for IoctlDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IoctlDevice")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl Device for IoctlDevice {
    fn subscribe_source_change(&mut self) -> Result<(), DeviceError> {
        let subscription = sys::EventSubscription {
            type_: sys::EVENT_SOURCE_CHANGE,
            ..Default::default()
        };
        // SAFETY: `subscription` matches `struct v4l2_event_subscription`.
        retry(|| unsafe { sys::subscribe_event(self.fd(), &raw const subscription) })
            .map_err(fail("VIDIOC_SUBSCRIBE_EVENT"))?;
        Ok(())
    }

    fn set_output_format(
        &mut self,
        fourcc: u32,
        width: u32,
        height: u32,
        buffer_size: u32,
    ) -> Result<u32, DeviceError> {
        let mut format = sys::Format {
            type_: sys::BUF_TYPE_OUTPUT_MPLANE,
            ..Default::default()
        };
        let pix = &mut format.fmt.pix_mp;
        pix.width = width;
        pix.height = height;
        pix.pixelformat = fourcc;
        pix.field = sys::FIELD_NONE;
        pix.num_planes = 1;
        pix.plane_fmt[0].sizeimage = buffer_size;
        // SAFETY: `format` matches `struct v4l2_format`.
        retry(|| unsafe { sys::s_fmt(self.fd(), &raw mut format) })
            .map_err(fail("VIDIOC_S_FMT"))?;
        Ok(format.fmt.pix_mp.pixelformat)
    }

    fn set_zero_display_delay(&mut self) -> Result<(), DeviceError> {
        self.set_control(sys::CID_DEC_DISPLAY_DELAY_ENABLE, 1)?;
        self.set_control(sys::CID_DEC_DISPLAY_DELAY, 0)
    }

    fn request_output_buffers(&mut self, count: u32) -> Result<usize, DeviceError> {
        let count = self.request_buffers(sys::BUF_TYPE_OUTPUT_MPLANE, count)?;
        self.output_maps.clear();
        for index in 0..count {
            let plane = self.query_buffer(sys::BUF_TYPE_OUTPUT_MPLANE, index)?;
            let length = NonZeroUsize::new(plane.length as usize).ok_or(DeviceError {
                operation: "VIDIOC_QUERYBUF (empty OUTPUT buffer)",
                errno: Errno::EINVAL,
            })?;
            // SAFETY: the union holds `mem_offset` for MMAP buffers.
            let offset = unsafe { plane.m.mem_offset };
            // SAFETY: maps a buffer the driver allocated at `offset`, with
            // the length it reported; `Mapping` unmaps it.
            let address = unsafe {
                mmap(
                    None,
                    length,
                    ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
                    MapFlags::MAP_SHARED,
                    self.file.as_fd(),
                    i64::from(offset),
                )
            }
            .map_err(fail("mmap of an OUTPUT buffer"))?;
            self.output_maps.push(Mapping {
                address,
                length: length.get(),
            });
        }
        Ok(self.output_maps.len())
    }

    fn output_buffer(&mut self, index: usize) -> &mut [u8] {
        let map = &self.output_maps[index];
        // SAFETY: the mapping is readable and writable for `length` bytes
        // until `self` drops it, and `&mut self` makes this the only view.
        unsafe { std::slice::from_raw_parts_mut(map.address.as_ptr().cast(), map.length) }
    }

    fn queue_output(
        &mut self,
        index: usize,
        bytes_used: usize,
        sequence: u64,
    ) -> Result<(), DeviceError> {
        let mut planes = [sys::Plane::default(); sys::MAX_PLANES];
        planes[0].bytesused = u32::try_from(bytes_used).map_err(|_| DeviceError {
            operation: "VIDIOC_QBUF (access unit over 4 GiB)",
            errno: Errno::EINVAL,
        })?;
        planes[0].length = u32::try_from(self.output_maps[index].length).unwrap_or(u32::MAX);
        let mut buffer = sys::Buffer::new(
            sys::BUF_TYPE_OUTPUT_MPLANE,
            u32::try_from(index).unwrap_or(u32::MAX),
            &mut planes,
        );
        buffer.flags = sys::BUF_FLAG_TIMESTAMP_COPY;
        buffer.timestamp = sys::Timeval::from_sequence(sequence);
        // SAFETY: as in `query_buffer`.
        retry(|| unsafe { sys::qbuf(self.fd(), &raw mut buffer) }).map_err(fail("VIDIOC_QBUF"))?;
        Ok(())
    }

    fn dequeue_output(&mut self) -> Result<Option<usize>, DeviceError> {
        match self.dequeue(sys::BUF_TYPE_OUTPUT_MPLANE) {
            Ok((buffer, _)) => Ok(Some(buffer.index as usize)),
            Err(Errno::EAGAIN) => Ok(None),
            Err(errno) => Err(DeviceError {
                operation: "VIDIOC_DQBUF on OUTPUT",
                errno,
            }),
        }
    }

    fn capture_format(&mut self) -> Result<CaptureFormat, DeviceError> {
        Ok(self
            .get_format(sys::BUF_TYPE_CAPTURE_MPLANE)?
            .capture_format())
    }

    fn capture_pixel_formats(&mut self) -> Result<Vec<u32>, DeviceError> {
        let mut formats = Vec::new();
        for index in 0.. {
            let mut desc = sys::FmtDesc {
                index,
                type_: sys::BUF_TYPE_CAPTURE_MPLANE,
                ..Default::default()
            };
            // SAFETY: `desc` matches `struct v4l2_fmtdesc`.
            match retry(|| unsafe { sys::enum_fmt(self.fd(), &raw mut desc) }) {
                Ok(_) => formats.push(desc.pixelformat),
                // EINVAL ends the list.
                Err(Errno::EINVAL) => break,
                Err(errno) => {
                    return Err(DeviceError {
                        operation: "VIDIOC_ENUM_FMT",
                        errno,
                    });
                }
            }
        }
        Ok(formats)
    }

    fn set_capture_pixel_format(&mut self, fourcc: u32) -> Result<CaptureFormat, DeviceError> {
        let mut format = self.get_format(sys::BUF_TYPE_CAPTURE_MPLANE)?;
        format.fmt.pix_mp.pixelformat = fourcc;
        // SAFETY: `format` matches `struct v4l2_format`.
        retry(|| unsafe { sys::s_fmt(self.fd(), &raw mut format) })
            .map_err(fail("VIDIOC_S_FMT"))?;
        Ok(format.capture_format())
    }

    fn visible_size(&mut self) -> Result<(u32, u32), DeviceError> {
        let mut selection = sys::Selection {
            type_: sys::BUF_TYPE_CAPTURE,
            target: sys::SEL_TGT_COMPOSE,
            ..Default::default()
        };
        // SAFETY: `selection` matches `struct v4l2_selection`.
        retry(|| unsafe { sys::g_selection(self.fd(), &raw mut selection) })
            .map_err(fail("VIDIOC_G_SELECTION"))?;
        Ok((selection.r.width, selection.r.height))
    }

    fn min_capture_buffers(&mut self) -> Result<u32, DeviceError> {
        let mut control = sys::Control {
            id: sys::CID_MIN_BUFFERS_FOR_CAPTURE,
            value: 0,
        };
        // SAFETY: `control` matches `struct v4l2_control`.
        retry(|| unsafe { sys::g_ctrl(self.fd(), &raw mut control) })
            .map_err(fail("VIDIOC_G_CTRL"))?;
        Ok(control.value.cast_unsigned())
    }

    fn lists_hevc_main_10(&mut self) -> Result<bool, DeviceError> {
        let mut menu = sys::QueryMenu {
            id: sys::CID_MPEG_VIDEO_HEVC_PROFILE,
            index: sys::MPEG_VIDEO_HEVC_PROFILE_MAIN_10,
            ..Default::default()
        };
        // SAFETY: `menu` matches `struct v4l2_querymenu`.
        match retry(|| unsafe { sys::querymenu(self.fd(), &raw mut menu) }) {
            Ok(_) => Ok(true),
            // EINVAL: no such control, or the item is not in its menu.
            Err(Errno::EINVAL) => Ok(false),
            Err(errno) => Err(DeviceError {
                operation: "VIDIOC_QUERYMENU",
                errno,
            }),
        }
    }

    fn request_capture_buffers(&mut self, count: u32) -> Result<Vec<ExportedBuffer>, DeviceError> {
        let count = self.request_buffers(sys::BUF_TYPE_CAPTURE_MPLANE, count)?;
        (0..count)
            .map(|index| {
                let plane = self.query_buffer(sys::BUF_TYPE_CAPTURE_MPLANE, index)?;
                let mut export = sys::ExportBuffer {
                    type_: sys::BUF_TYPE_CAPTURE_MPLANE,
                    index,
                    flags: nix::libc::O_CLOEXEC.cast_unsigned(),
                    ..Default::default()
                };
                // SAFETY: `export` matches `struct v4l2_exportbuffer`.
                retry(|| unsafe { sys::expbuf(self.fd(), &raw mut export) })
                    .map_err(fail("VIDIOC_EXPBUF"))?;
                Ok(ExportedBuffer {
                    // SAFETY: EXPBUF returned a new descriptor that nothing
                    // else owns.
                    fd: unsafe { OwnedFd::from_raw_fd(export.fd) },
                    length: plane.length as usize,
                })
            })
            .collect()
    }

    fn release_capture_buffers(&mut self) -> Result<(), DeviceError> {
        self.request_buffers(sys::BUF_TYPE_CAPTURE_MPLANE, 0)
            .map(drop)
    }

    fn queue_capture(&mut self, index: usize) -> Result<(), DeviceError> {
        let mut planes = [sys::Plane::default(); sys::MAX_PLANES];
        let mut buffer = sys::Buffer::new(
            sys::BUF_TYPE_CAPTURE_MPLANE,
            u32::try_from(index).unwrap_or(u32::MAX),
            &mut planes,
        );
        // SAFETY: as in `query_buffer`.
        retry(|| unsafe { sys::qbuf(self.fd(), &raw mut buffer) }).map_err(fail("VIDIOC_QBUF"))?;
        Ok(())
    }

    fn dequeue_capture(&mut self) -> Result<Dequeued, DeviceError> {
        match self.dequeue(sys::BUF_TYPE_CAPTURE_MPLANE) {
            Ok((buffer, plane)) => Ok(Dequeued::Buffer(DoneBuffer {
                index: buffer.index as usize,
                sequence: buffer.timestamp.to_sequence(),
                bytes_used: plane.bytesused as usize,
                error: buffer.flags & sys::BUF_FLAG_ERROR != 0,
                last: buffer.flags & sys::BUF_FLAG_LAST != 0,
            })),
            Err(Errno::EAGAIN) => Ok(Dequeued::Empty),
            Err(Errno::EPIPE) => Ok(Dequeued::Drained),
            Err(errno) => Err(DeviceError {
                operation: "VIDIOC_DQBUF on CAPTURE",
                errno,
            }),
        }
    }

    fn dequeue_event(&mut self) -> Result<Option<Event>, DeviceError> {
        let mut event = sys::Event::default();
        // SAFETY: `event` matches `struct v4l2_event`.
        match retry(|| unsafe { sys::dqevent(self.fd(), &raw mut event) }) {
            Ok(_) => Ok(Some(
                if event.type_ == sys::EVENT_SOURCE_CHANGE
                    && event.u.raw[0] & sys::EVENT_SRC_CH_RESOLUTION != 0
                {
                    Event::ResolutionChange
                } else {
                    Event::Other
                },
            )),
            // ENOENT: no event pending.
            Err(Errno::ENOENT | Errno::EAGAIN) => Ok(None),
            Err(errno) => Err(DeviceError {
                operation: "VIDIOC_DQEVENT",
                errno,
            }),
        }
    }

    fn stream_on(&mut self, queue: Queue) -> Result<(), DeviceError> {
        self.stream(queue, true)
    }

    fn stream_off(&mut self, queue: Queue) -> Result<(), DeviceError> {
        self.stream(queue, false)
    }

    fn command(&mut self, command: Command) -> Result<(), DeviceError> {
        let mut decoder_cmd = sys::DecoderCmd {
            cmd: match command {
                Command::Start => sys::DEC_CMD_START,
                Command::Stop => sys::DEC_CMD_STOP,
            },
            ..Default::default()
        };
        // SAFETY: `decoder_cmd` matches `struct v4l2_decoder_cmd`.
        retry(|| unsafe { sys::decoder_cmd(self.fd(), &raw mut decoder_cmd) })
            .map_err(fail("VIDIOC_DECODER_CMD"))?;
        Ok(())
    }

    fn wait(&mut self, timeout: Duration) -> Result<Wait, DeviceError> {
        let mut fds = [PollFd::new(
            self.file.as_fd(),
            PollFlags::POLLIN | PollFlags::POLLOUT | PollFlags::POLLPRI,
        )];
        let timeout = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX);
        match poll(&mut fds, timeout) {
            Ok(0) => Ok(Wait::TimedOut),
            Ok(_) => {
                let ready = PollFlags::POLLIN | PollFlags::POLLOUT | PollFlags::POLLPRI;
                if let Some(events) = fds[0].revents()
                    && events.intersects(ready)
                {
                    Ok(Wait::Ready(ReadyFlags {
                        event: events.contains(PollFlags::POLLPRI),
                        output: events.contains(PollFlags::POLLOUT),
                        capture: events.contains(PollFlags::POLLIN),
                    }))
                } else {
                    // POLLERR alone: neither queue has a buffer in flight.
                    Ok(Wait::Idle)
                }
            }
            Err(Errno::EINTR) => Ok(Wait::Ready(ReadyFlags::ALL)),
            Err(errno) => Err(DeviceError {
                operation: "poll",
                errno,
            }),
        }
    }
}

/// An mmapped OUTPUT buffer.
struct Mapping {
    address: NonNull<std::ffi::c_void>,
    length: usize,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `address` and `length` came from a successful `mmap` and
        // nothing refers to the mapping once the device drops it.
        if let Err(errno) = unsafe { munmap(self.address, self.length) } {
            tracing::warn!("cannot unmap a V4L2 OUTPUT buffer: {errno}");
        }
    }
}

fn open_node(path: &Path) -> nix::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| Errno::from_raw(error.raw_os_error().unwrap_or(0)))
}

fn video_nodes() -> Result<Vec<PathBuf>, String> {
    let mut nodes: Vec<(u32, PathBuf)> = fs::read_dir("/dev")
        .map_err(|error| format!("cannot list /dev: {error}"))?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let number = path
                .file_name()?
                .to_str()?
                .strip_prefix("video")?
                .parse()
                .ok()?;
            Some((number, path))
        })
        .collect();
    nodes.sort();
    Ok(nodes.into_iter().map(|(_, path)| path).collect())
}

/// Returns the node's names if it is a streaming multi-planar M2M device
/// that takes `fourcc` on its OUTPUT queue.
fn probe(path: &Path, fourcc: u32) -> nix::Result<Option<DeviceInfo>> {
    let file = open_node(path)?;
    let fd = file.as_raw_fd();
    let mut caps = sys::Capability::default();
    // SAFETY: `caps` matches `struct v4l2_capability`.
    retry(|| unsafe { sys::querycap(fd, &raw mut caps) })?;
    let device_caps = if caps.capabilities & sys::CAP_DEVICE_CAPS == 0 {
        caps.capabilities
    } else {
        caps.device_caps
    };
    let wanted = sys::CAP_VIDEO_M2M_MPLANE | sys::CAP_STREAMING;
    if device_caps & wanted != wanted {
        return Ok(None);
    }
    for index in 0.. {
        let mut desc = sys::FmtDesc {
            index,
            type_: sys::BUF_TYPE_OUTPUT_MPLANE,
            ..Default::default()
        };
        // SAFETY: `desc` matches `struct v4l2_fmtdesc`.
        match retry(|| unsafe { sys::enum_fmt(fd, &raw mut desc) }) {
            Ok(_) if desc.pixelformat == fourcc => {
                return Ok(Some(DeviceInfo {
                    path: path.to_owned(),
                    driver: c_string(&caps.driver),
                    card: c_string(&caps.card),
                }));
            }
            Ok(_) => {}
            Err(Errno::EINVAL) => break,
            Err(errno) => return Err(errno),
        }
    }
    Ok(None)
}

/// Repeats a call interrupted by a signal.
fn retry<T>(mut call: impl FnMut() -> nix::Result<T>) -> nix::Result<T> {
    loop {
        match call() {
            Err(Errno::EINTR) => {}
            result => return result,
        }
    }
}

fn c_string(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Layouts and request codes from `linux/videodev2.h`, for 64-bit targets.
mod sys {
    use super::super::device::CaptureFormat;

    pub const CAP_VIDEO_M2M_MPLANE: u32 = 0x0000_4000;
    pub const CAP_STREAMING: u32 = 0x0400_0000;
    pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;

    pub const BUF_TYPE_CAPTURE: u32 = 1;
    pub const BUF_TYPE_CAPTURE_MPLANE: u32 = 9;
    pub const BUF_TYPE_OUTPUT_MPLANE: u32 = 10;
    pub const MEMORY_MMAP: u32 = 1;
    pub const FIELD_NONE: u32 = 1;
    pub const MAX_PLANES: usize = 8;

    pub const BUF_FLAG_ERROR: u32 = 0x0000_0040;
    pub const BUF_FLAG_TIMESTAMP_COPY: u32 = 0x0000_4000;
    pub const BUF_FLAG_LAST: u32 = 0x0010_0000;

    pub const EVENT_SOURCE_CHANGE: u32 = 5;
    pub const EVENT_SRC_CH_RESOLUTION: u32 = 1;
    pub const DEC_CMD_START: u32 = 0;
    pub const DEC_CMD_STOP: u32 = 1;
    pub const SEL_TGT_COMPOSE: u32 = 0x0100;

    pub const CID_MIN_BUFFERS_FOR_CAPTURE: u32 = 0x0098_0927;
    pub const CID_DEC_DISPLAY_DELAY: u32 = 0x0099_0b8d;
    pub const CID_DEC_DISPLAY_DELAY_ENABLE: u32 = 0x0099_0b8e;
    pub const CID_MPEG_VIDEO_HEVC_PROFILE: u32 = 0x0099_0b67;
    pub const MPEG_VIDEO_HEVC_PROFILE_MAIN_10: u32 = 2;

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct Capability {
        pub driver: [u8; 16],
        pub card: [u8; 32],
        pub bus_info: [u8; 32],
        pub version: u32,
        pub capabilities: u32,
        pub device_caps: u32,
        pub reserved: [u32; 3],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct FmtDesc {
        pub index: u32,
        pub type_: u32,
        pub flags: u32,
        pub description: [u8; 32],
        pub pixelformat: u32,
        pub mbus_code: u32,
        pub reserved: [u32; 3],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct Format {
        pub type_: u32,
        pub fmt: FormatData,
    }

    impl Format {
        pub fn capture_format(&self) -> CaptureFormat {
            let pix = self.fmt.pix_mp;
            let plane = pix.plane_fmt[0];
            CaptureFormat {
                fourcc: pix.pixelformat,
                width: pix.width,
                height: pix.height,
                num_planes: pix.num_planes,
                bytes_per_line: plane.bytesperline,
            }
        }
    }

    /// The `fmt` union of `v4l2_format`, used only as `pix_mp`. The union
    /// also holds `v4l2_window`, whose pointers give it 8-byte alignment.
    #[derive(Debug, Default)]
    #[repr(C, align(8))]
    pub struct FormatData {
        pub pix_mp: PixFormatMplane,
        pub reserved: [u8; 8],
    }

    #[derive(Clone, Copy, Debug, Default)]
    #[repr(C, packed)]
    pub struct PixFormatMplane {
        pub width: u32,
        pub height: u32,
        pub pixelformat: u32,
        pub field: u32,
        pub colorspace: u32,
        pub plane_fmt: [PlanePixFormat; MAX_PLANES],
        pub num_planes: u8,
        pub flags: u8,
        pub ycbcr_enc: u8,
        pub quantization: u8,
        pub xfer_func: u8,
        pub reserved: [u8; 7],
    }

    #[derive(Clone, Copy, Debug, Default)]
    #[repr(C, packed)]
    pub struct PlanePixFormat {
        pub sizeimage: u32,
        pub bytesperline: u32,
        pub reserved: [u16; 6],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct RequestBuffers {
        pub count: u32,
        pub type_: u32,
        pub memory: u32,
        pub capabilities: u32,
        pub flags: u8,
        pub reserved: [u8; 3],
    }

    /// `struct timeval` on 64-bit Linux.
    #[derive(Clone, Copy, Debug, Default)]
    #[repr(C)]
    pub struct Timeval {
        pub sec: i64,
        pub usec: i64,
    }

    impl Timeval {
        /// Carries a buffer sequence number through the driver, which copies
        /// OUTPUT timestamps to the CAPTURE buffers decoded from them.
        pub fn from_sequence(sequence: u64) -> Self {
            Self {
                sec: (sequence / 1_000_000).cast_signed(),
                usec: (sequence % 1_000_000).cast_signed(),
            }
        }

        pub fn to_sequence(self) -> u64 {
            self.sec.cast_unsigned() * 1_000_000 + self.usec.cast_unsigned()
        }
    }

    #[derive(Debug)]
    #[repr(C)]
    pub struct Buffer {
        pub index: u32,
        pub type_: u32,
        pub bytesused: u32,
        pub flags: u32,
        pub field: u32,
        pub timestamp: Timeval,
        pub timecode: [u32; 4],
        pub sequence: u32,
        pub memory: u32,
        pub planes: *mut Plane,
        pub length: u32,
        pub reserved2: u32,
        pub request_fd: i32,
    }

    impl Buffer {
        /// A multi-planar MMAP buffer description whose plane array is
        /// `planes`.
        pub fn new(type_: u32, index: u32, planes: &mut [Plane; MAX_PLANES]) -> Self {
            Self {
                index,
                type_,
                bytesused: 0,
                flags: 0,
                field: 0,
                timestamp: Timeval::default(),
                timecode: [0; 4],
                sequence: 0,
                memory: MEMORY_MMAP,
                planes: planes.as_mut_ptr(),
                #[expect(clippy::cast_possible_truncation, reason = "MAX_PLANES is 8")]
                length: MAX_PLANES as u32,
                reserved2: 0,
                request_fd: 0,
            }
        }
    }

    #[derive(Clone, Copy, Default)]
    #[repr(C)]
    pub struct Plane {
        pub bytesused: u32,
        pub length: u32,
        pub m: PlaneMemory,
        pub data_offset: u32,
        pub reserved: [u32; 11],
    }

    #[derive(Clone, Copy)]
    #[repr(C)]
    pub union PlaneMemory {
        pub mem_offset: u32,
        pub userptr: u64,
        pub fd: i32,
    }

    impl Default for PlaneMemory {
        fn default() -> Self {
            Self { userptr: 0 }
        }
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct ExportBuffer {
        pub type_: u32,
        pub index: u32,
        pub plane: u32,
        pub flags: u32,
        pub fd: i32,
        pub reserved: [u32; 11],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct EventSubscription {
        pub type_: u32,
        pub id: u32,
        pub flags: u32,
        pub reserved: [u32; 5],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct Event {
        pub type_: u32,
        pub u: EventData,
        pub pending: u32,
        pub sequence: u32,
        pub timestamp: [i64; 2],
        pub id: u32,
        pub reserved: [u32; 8],
    }

    /// The `u` union of `v4l2_event`; `src_change.changes` is its first
    /// `u32`. A member with an `__s64` gives it 8-byte alignment.
    #[derive(Debug, Default)]
    #[repr(C, align(8))]
    pub struct EventData {
        pub raw: [u32; 16],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct DecoderCmd {
        pub cmd: u32,
        pub flags: u32,
        pub raw: [u64; 8],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct Control {
        pub id: u32,
        pub value: i32,
    }

    /// `v4l2_querymenu`, packed, with the name and value union as the name.
    #[derive(Clone, Copy, Debug, Default)]
    #[repr(C, packed)]
    pub struct QueryMenu {
        pub id: u32,
        pub index: u32,
        pub name: [u8; 32],
        pub reserved: u32,
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct Selection {
        pub type_: u32,
        pub target: u32,
        pub flags: u32,
        pub r: Rect,
        pub reserved: [u32; 9],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub width: u32,
        pub height: u32,
    }

    // Sizes from `linux/videodev2.h` 7.3 on x86_64 and aarch64.
    const _: () = {
        assert!(size_of::<Capability>() == 104);
        assert!(size_of::<FmtDesc>() == 64);
        assert!(size_of::<Format>() == 208);
        assert!(size_of::<PixFormatMplane>() == 192);
        assert!(size_of::<RequestBuffers>() == 20);
        assert!(size_of::<Buffer>() == 88);
        assert!(std::mem::offset_of!(Buffer, timestamp) == 24);
        assert!(std::mem::offset_of!(Buffer, planes) == 64);
        assert!(size_of::<Plane>() == 64);
        assert!(std::mem::offset_of!(Plane, data_offset) == 16);
        assert!(size_of::<ExportBuffer>() == 64);
        assert!(size_of::<EventSubscription>() == 32);
        assert!(size_of::<Event>() == 136);
        assert!(std::mem::offset_of!(Event, u) == 8);
        assert!(std::mem::offset_of!(Event, pending) == 72);
        assert!(size_of::<DecoderCmd>() == 72);
        assert!(size_of::<Control>() == 8);
        assert!(size_of::<QueryMenu>() == 44);
        assert!(size_of::<Selection>() == 64);
    };

    nix::ioctl_read!(querycap, b'V', 0, Capability);
    nix::ioctl_readwrite!(enum_fmt, b'V', 2, FmtDesc);
    nix::ioctl_readwrite!(g_fmt, b'V', 4, Format);
    nix::ioctl_readwrite!(s_fmt, b'V', 5, Format);
    nix::ioctl_readwrite!(reqbufs, b'V', 8, RequestBuffers);
    nix::ioctl_readwrite!(querybuf, b'V', 9, Buffer);
    nix::ioctl_readwrite!(qbuf, b'V', 15, Buffer);
    nix::ioctl_readwrite!(expbuf, b'V', 16, ExportBuffer);
    nix::ioctl_readwrite!(dqbuf, b'V', 17, Buffer);
    nix::ioctl_write_ptr!(streamon, b'V', 18, std::ffi::c_int);
    nix::ioctl_write_ptr!(streamoff, b'V', 19, std::ffi::c_int);
    nix::ioctl_readwrite!(g_ctrl, b'V', 27, Control);
    nix::ioctl_readwrite!(s_ctrl, b'V', 28, Control);
    nix::ioctl_readwrite!(querymenu, b'V', 37, QueryMenu);
    nix::ioctl_read!(dqevent, b'V', 89, Event);
    nix::ioctl_write_ptr!(subscribe_event, b'V', 90, EventSubscription);
    nix::ioctl_readwrite!(g_selection, b'V', 94, Selection);
    nix::ioctl_readwrite!(decoder_cmd, b'V', 96, DecoderCmd);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Request codes as `linux/videodev2.h` 7.3 defines them on `x86_64`.
    #[test]
    fn request_codes_match_the_kernel() {
        use std::mem::size_of;
        let codes = [
            (
                nix::request_code_readwrite!(b'V', 8, size_of::<sys::RequestBuffers>()),
                0xc014_5608,
            ),
            (
                nix::request_code_readwrite!(b'V', 9, size_of::<sys::Buffer>()),
                0xc058_5609,
            ),
            (
                nix::request_code_readwrite!(b'V', 15, size_of::<sys::Buffer>()),
                0xc058_560f,
            ),
            (
                nix::request_code_readwrite!(b'V', 16, size_of::<sys::ExportBuffer>()),
                0xc040_5610,
            ),
            (
                nix::request_code_readwrite!(b'V', 17, size_of::<sys::Buffer>()),
                0xc058_5611,
            ),
            (
                nix::request_code_write!(b'V', 18, size_of::<c_int>()),
                0x4004_5612,
            ),
            (
                nix::request_code_readwrite!(b'V', 27, size_of::<sys::Control>()),
                0xc008_561b,
            ),
            (
                nix::request_code_readwrite!(b'V', 37, size_of::<sys::QueryMenu>()),
                0xc02c_5625,
            ),
            (
                nix::request_code_read!(b'V', 89, size_of::<sys::Event>()),
                0x8088_5659,
            ),
            (
                nix::request_code_write!(b'V', 90, size_of::<sys::EventSubscription>()),
                0x4020_565a,
            ),
            (
                nix::request_code_readwrite!(b'V', 94, size_of::<sys::Selection>()),
                0xc040_565e,
            ),
            (
                nix::request_code_readwrite!(b'V', 96, size_of::<sys::DecoderCmd>()),
                0xc048_5660,
            ),
            (
                nix::request_code_readwrite!(b'V', 5, size_of::<sys::Format>()),
                0xc0d0_5605,
            ),
        ];
        for (actual, expected) in codes {
            assert_eq!(actual, expected, "{expected:#x}");
        }
    }

    #[test]
    fn sequence_survives_the_timestamp() {
        for sequence in [1, 999_999, 1_000_000, 123_456_789_012] {
            assert_eq!(
                sys::Timeval::from_sequence(sequence).to_sequence(),
                sequence
            );
        }
    }
}
