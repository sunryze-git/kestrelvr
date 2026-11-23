//! V4L2 memory-to-memory decoder discovery through raw ioctls on `/dev/video*`.

use std::{
    fs::{self, File},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use nix::errno::Errno;
use serde::Serialize;

use crate::report::Section;

#[derive(Debug, Serialize)]
pub struct V4l2Report {
    pub devices: Vec<DeviceEntry>,
}

#[derive(Debug, Serialize)]
pub struct DeviceEntry {
    pub path: PathBuf,
    pub device: Section<Device>,
}

#[derive(Debug, Serialize)]
pub struct Device {
    pub driver: String,
    pub card: String,
    pub bus_info: String,
    pub kind: DeviceKind,
    pub output_formats: Vec<OutputFormat>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceKind {
    M2mMultiplanar,
    M2m,
    Other,
}

#[derive(Debug, Serialize)]
pub struct OutputFormat {
    pub fourcc: String,
    pub description: String,
    pub compressed: bool,
    pub frame_sizes: Section<Vec<FrameSize>>,
    pub capture_formats: Section<Vec<PixelFormat>>,
}

#[derive(Debug, Serialize)]
pub struct PixelFormat {
    pub fourcc: String,
    pub description: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FrameSize {
    Discrete {
        width: u32,
        height: u32,
    },
    Range {
        min_width: u32,
        max_width: u32,
        step_width: u32,
        min_height: u32,
        max_height: u32,
        step_height: u32,
    },
}

pub fn probe() -> Result<V4l2Report> {
    let mut paths: Vec<PathBuf> = fs::read_dir("/dev")
        .context("cannot list /dev")?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("video"))
        })
        .collect();
    paths.sort_by_key(|path| device_number(path));
    let devices = paths
        .into_iter()
        .map(|path| DeviceEntry {
            device: device(&path).into(),
            path,
        })
        .collect();
    Ok(V4l2Report { devices })
}

/// Orders `/dev/video2` before `/dev/video10`; names without a number sort last.
fn device_number(path: &Path) -> (u32, PathBuf) {
    let number = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("video"))
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(u32::MAX);
    (number, path.to_owned())
}

fn device(path: &Path) -> Result<Device> {
    let file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let mut caps = sys::Capability::default();
    // SAFETY: `caps` matches `struct v4l2_capability`.
    unsafe { sys::querycap(file.as_raw_fd(), &raw mut caps) }.context("VIDIOC_QUERYCAP failed")?;

    let device_caps = if caps.capabilities & sys::CAP_DEVICE_CAPS == 0 {
        caps.capabilities
    } else {
        caps.device_caps
    };
    let kind = if device_caps & sys::CAP_VIDEO_M2M_MPLANE != 0 {
        DeviceKind::M2mMultiplanar
    } else if device_caps & sys::CAP_VIDEO_M2M != 0 {
        DeviceKind::M2m
    } else {
        DeviceKind::Other
    };
    let output_formats = match kind {
        DeviceKind::M2mMultiplanar => output_formats(
            &file,
            sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE,
            sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE,
        )?,
        DeviceKind::M2m => output_formats(
            &file,
            sys::BUF_TYPE_VIDEO_OUTPUT,
            sys::BUF_TYPE_VIDEO_CAPTURE,
        )?,
        DeviceKind::Other => Vec::new(),
    };

    Ok(Device {
        driver: c_string(&caps.driver),
        card: c_string(&caps.card),
        bus_info: c_string(&caps.bus_info),
        kind,
        output_formats,
    })
}

fn output_formats(file: &File, output_type: u32, capture_type: u32) -> Result<Vec<OutputFormat>> {
    let output = formats(file, output_type).context("VIDIOC_ENUM_FMT on OUTPUT failed")?;
    Ok(output
        .into_iter()
        .map(|format| OutputFormat {
            fourcc: fourcc(format.pixelformat),
            description: c_string(&format.description),
            compressed: format.flags & sys::FMT_FLAG_COMPRESSED != 0,
            frame_sizes: frame_sizes(file, format.pixelformat).into(),
            capture_formats: capture_formats(file, output_type, capture_type, format.pixelformat)
                .into(),
        })
        .collect())
}

/// M2M devices list the CAPTURE formats available for the format currently set on the OUTPUT
/// queue, so each OUTPUT format is set before enumerating.
fn capture_formats(
    file: &File,
    output_type: u32,
    capture_type: u32,
    output_format: u32,
) -> Result<Vec<PixelFormat>> {
    let fd = file.as_raw_fd();
    let mut format = sys::Format {
        type_: output_type,
        ..Default::default()
    };
    // SAFETY: `format` matches `struct v4l2_format`.
    unsafe { sys::g_fmt(fd, &raw mut format) }.context("VIDIOC_G_FMT on OUTPUT failed")?;
    format.set_pixelformat(output_format);
    // SAFETY: as above.
    unsafe { sys::s_fmt(fd, &raw mut format) }.context("VIDIOC_S_FMT on OUTPUT failed")?;
    let raw = formats(file, capture_type).context("VIDIOC_ENUM_FMT on CAPTURE failed")?;
    Ok(raw
        .iter()
        .map(|format| PixelFormat {
            fourcc: fourcc(format.pixelformat),
            description: c_string(&format.description),
        })
        .collect())
}

fn formats(file: &File, buffer_type: u32) -> Result<Vec<sys::FmtDesc>, Errno> {
    collect_until_einval(|index| {
        let mut desc = sys::FmtDesc {
            index,
            type_: buffer_type,
            ..Default::default()
        };
        // SAFETY: `desc` matches `struct v4l2_fmtdesc`.
        unsafe { sys::enum_fmt(file.as_raw_fd(), &raw mut desc) }.map(|_| desc)
    })
}

fn frame_sizes(file: &File, pixel_format: u32) -> Result<Vec<FrameSize>> {
    let raw = collect_until_einval(|index| {
        let mut size = sys::FrmSizeEnum {
            index,
            pixel_format,
            ..Default::default()
        };
        // SAFETY: `size` matches `struct v4l2_frmsizeenum`.
        unsafe { sys::enum_framesizes(file.as_raw_fd(), &raw mut size) }.map(|_| size)
    })
    .context("VIDIOC_ENUM_FRAMESIZES failed")?;
    Ok(frame_sizes_from(&raw))
}

/// Calls `query` with index 0, 1, ... until it fails with `EINVAL`, the V4L2 end-of-list signal.
fn collect_until_einval<T>(
    mut query: impl FnMut(u32) -> Result<T, Errno>,
) -> Result<Vec<T>, Errno> {
    let mut items = Vec::new();
    for index in 0.. {
        match query(index) {
            Ok(item) => items.push(item),
            Err(Errno::EINVAL) => break,
            Err(err) => return Err(err),
        }
    }
    Ok(items)
}

fn frame_sizes_from(entries: &[sys::FrmSizeEnum]) -> Vec<FrameSize> {
    let mut sizes = Vec::new();
    for entry in entries {
        if entry.type_ == sys::FRMSIZE_TYPE_DISCRETE {
            let [width, height, ..] = entry.size;
            sizes.push(FrameSize::Discrete { width, height });
        } else {
            let [
                min_width,
                max_width,
                step_width,
                min_height,
                max_height,
                step_height,
            ] = entry.size;
            sizes.push(FrameSize::Range {
                min_width,
                max_width,
                step_width,
                min_height,
                max_height,
                step_height,
            });
            // Continuous and stepwise ranges are only reported at index 0.
            break;
        }
    }
    sizes
}

fn fourcc(code: u32) -> String {
    code.to_le_bytes()
        .iter()
        .map(|&byte| {
            if byte.is_ascii_graphic() || byte == b' ' {
                char::from(byte)
            } else {
                '?'
            }
        })
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn c_string(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Layouts and request codes from `linux/videodev2.h`.
mod sys {
    pub const CAP_VIDEO_M2M_MPLANE: u32 = 0x0000_4000;
    pub const CAP_VIDEO_M2M: u32 = 0x0000_8000;
    pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;

    pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
    pub const BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
    pub const BUF_TYPE_VIDEO_CAPTURE_MPLANE: u32 = 9;
    pub const BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;

    pub const FMT_FLAG_COMPRESSED: u32 = 0x0001;
    pub const FRMSIZE_TYPE_DISCRETE: u32 = 1;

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

    /// `size` holds the union of `v4l2_frmsize_discrete` (2 fields) and
    /// `v4l2_frmsize_stepwise` (6 fields).
    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct FrmSizeEnum {
        pub index: u32,
        pub pixel_format: u32,
        pub type_: u32,
        pub size: [u32; 6],
        pub reserved: [u32; 2],
    }

    #[derive(Debug, Default)]
    #[repr(C)]
    pub struct Format {
        pub type_: u32,
        pub fmt: FormatUnion,
    }

    /// The kernel union also contains `v4l2_window`, whose pointers give it 8-byte alignment.
    #[derive(Debug)]
    #[repr(C, align(8))]
    pub struct FormatUnion {
        pub raw: [u8; 200],
    }

    impl Default for FormatUnion {
        fn default() -> Self {
            Self { raw: [0; 200] }
        }
    }

    impl Format {
        /// `pixelformat` follows `width` and `height` in both `v4l2_pix_format` and
        /// `v4l2_pix_format_mplane`.
        pub fn set_pixelformat(&mut self, code: u32) {
            self.fmt.raw[8..12].copy_from_slice(&code.to_ne_bytes());
        }
    }

    nix::ioctl_read!(querycap, b'V', 0, Capability);
    nix::ioctl_readwrite!(enum_fmt, b'V', 2, FmtDesc);
    nix::ioctl_readwrite!(g_fmt, b'V', 4, Format);
    nix::ioctl_readwrite!(s_fmt, b'V', 5, Format);
    nix::ioctl_readwrite!(enum_framesizes, b'V', 74, FrmSizeEnum);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_the_kernel_abi() {
        assert_eq!(size_of::<sys::Capability>(), 104);
        assert_eq!(size_of::<sys::FmtDesc>(), 64);
        assert_eq!(size_of::<sys::FrmSizeEnum>(), 44);
        assert_eq!(size_of::<sys::Format>(), 208);
    }

    #[test]
    fn fourcc_reads_little_endian_and_trims_padding() {
        assert_eq!(fourcc(u32::from_le_bytes(*b"HEVC")), "HEVC");
        assert_eq!(fourcc(u32::from_le_bytes(*b"Y10 ")), "Y10");
        assert_eq!(fourcc(u32::from_le_bytes([b'N', b'V', 0, 0x80])), "NV??");
    }

    #[test]
    fn c_string_stops_at_nul() {
        assert_eq!(c_string(b"iris\0\0junk"), "iris");
        assert_eq!(c_string(b"full"), "full");
    }

    #[test]
    fn device_paths_sort_by_number() {
        let mut paths: Vec<PathBuf> = ["/dev/video10", "/dev/video2", "/dev/video0"]
            .map(PathBuf::from)
            .into();
        paths.sort_by_key(|path| device_number(path));
        assert_eq!(
            paths,
            ["/dev/video0", "/dev/video2", "/dev/video10"].map(PathBuf::from)
        );
    }

    #[test]
    fn enumeration_stops_at_einval() {
        let items = collect_until_einval(|index| {
            if index < 3 {
                Ok(index)
            } else {
                Err(Errno::EINVAL)
            }
        });
        assert_eq!(items, Ok(vec![0, 1, 2]));
    }

    #[test]
    fn enumeration_propagates_other_errors() {
        let items = collect_until_einval(|index| {
            if index < 1 {
                Ok(index)
            } else {
                Err(Errno::ENOTTY)
            }
        });
        assert_eq!(items, Err(Errno::ENOTTY));
    }

    #[test]
    fn frame_sizes_list_discrete_entries() {
        let entry = |width, height| sys::FrmSizeEnum {
            type_: sys::FRMSIZE_TYPE_DISCRETE,
            size: [width, height, 0, 0, 0, 0],
            ..Default::default()
        };
        assert_eq!(
            frame_sizes_from(&[entry(640, 480), entry(1920, 1080)]),
            [
                FrameSize::Discrete {
                    width: 640,
                    height: 480
                },
                FrameSize::Discrete {
                    width: 1920,
                    height: 1080
                },
            ]
        );
    }

    #[test]
    fn frame_sizes_stop_after_a_range() {
        let range = sys::FrmSizeEnum {
            type_: 3,
            size: [16, 4096, 16, 16, 2304, 16],
            ..Default::default()
        };
        let sizes = frame_sizes_from(&[range, sys::FrmSizeEnum::default()]);
        assert_eq!(
            sizes,
            [FrameSize::Range {
                min_width: 16,
                max_width: 4096,
                step_width: 16,
                min_height: 16,
                max_height: 2304,
                step_height: 16,
            }]
        );
    }
}
