//! Decodes the bundled clips with the V4L2 hardware decoder and checks every
//! picture against a software decode of the same clip.

use std::num::NonZeroUsize;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use kestrel_decode::v4l2::{V4l2Decoder, V4l2Options};
use kestrel_decode::{
    AccessUnit, Codec, DRM_FORMAT_NV12, DRM_FORMAT_P010, DecodeError, DecodedFrame, Decoder,
    Dmabuf, DmabufPlane, FrameStorage,
};
use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};
use nix::unistd::{Whence, lseek};
use serde::Serialize;

use crate::report::Section;

const CLIP_WIDTH: u32 = 2160;
const CLIP_HEIGHT: u32 = 2160;
const CLIP_FRAMES: usize = 60;
const KEYFRAME_INTERVAL: usize = 30;

/// A bundled clip of the `testsrc` lavfi source at 2160x2160 and 90 Hz.
pub struct Clip {
    description: &'static str,
    codec: Codec,
    bytes: &'static [u8],
    /// FNV-1a hash of the visible bytes of each picture, as libavcodec
    /// decodes them.
    reference_hashes: [u64; CLIP_FRAMES],
    split: fn(&[u8]) -> Vec<&[u8]>,
}

pub const CLIPS: [Clip; 2] = [
    // Made with `ffmpeg -f lavfi -i testsrc=size=2160x2160:rate=90 -frames:v
    // 60 -pix_fmt yuv420p -c:v libx265 -preset medium -crf 32 -x265-params
    // bframes=0:keyint=30:min-keyint=30:scenecut=0:aud=1:repeat-headers=1
    // -f hevc`.
    Clip {
        description: "H.265 Main",
        codec: Codec::H265,
        bytes: include_bytes!("../assets/decode-test.h265"),
        reference_hashes: H265_HASHES,
        split: h265_access_units,
    },
    // Made with ffmpeg 9.0.2 on RADV (Navi 48): `ffmpeg -init_hw_device
    // vulkan=vk -filter_hw_device vk -f lavfi -i
    // testsrc=size=2160x2160:rate=90 -frames:v 60 -vf format=p010le,hwupload
    // -c:v av1_vulkan -bf 0 -g 30 -b:v 40M -f obu`. `-bf 0` leaves out
    // hidden frames, which a low-latency stream does not use.
    Clip {
        description: "AV1 Main 10-bit",
        codec: Codec::Av1TenBit,
        bytes: include_bytes!("../assets/decode-test-10bit.av1"),
        reference_hashes: AV1_TEN_BIT_HASHES,
        split: av1_temporal_units,
    },
];

const H265_HASHES: [u64; CLIP_FRAMES] = [
    0x4930_b89d_46ae_41d1,
    0x4930_b89d_46ae_41d1,
    0xa9dd_b111_0175_296e,
    0x533c_f989_b9cb_4ffa,
    0x7775_4f36_1447_4332,
    0xd095_de84_621d_f45f,
    0x845c_df67_fa5e_6d0c,
    0xfb0a_c1dc_281c_3997,
    0x7b82_752a_15f4_6ee2,
    0x4a7a_4ebe_15d3_b763,
    0x0828_a90d_1dbe_60e2,
    0x9941_d364_6026_a23f,
    0xcef7_5fb8_767c_8505,
    0x64a8_0108_f959_24f7,
    0x0d35_bfbf_5699_a320,
    0x26c1_fdba_f0b1_ffa8,
    0xa35b_132c_679b_2db7,
    0x85d5_cf6d_4090_63a4,
    0xa31d_53c6_8560_ffaf,
    0xfab9_3b11_b468_88bc,
    0xe444_ea46_9b3f_16bc,
    0x6e07_8839_a586_57b1,
    0x4e54_2c1a_fa52_42b6,
    0x66ca_8150_d841_b692,
    0x350d_babb_d083_2492,
    0xd202_5570_560d_9b96,
    0x718d_7d63_1965_f011,
    0x44b1_2377_e6b1_5edf,
    0x2259_d798_2b57_7a88,
    0x138e_5b17_ef37_c438,
    0xdb44_2052_3c05_4a8b,
    0x64d9_b090_8598_7ff4,
    0xaf7a_ce05_ee2d_0896,
    0xb04a_b0af_37e2_b983,
    0xe282_18ee_d690_9059,
    0x694a_7a8f_35d2_1f74,
    0x7743_07db_1d61_c82d,
    0xc0ef_fe28_92fa_59f2,
    0x4253_ef58_55db_fce9,
    0xa9b1_4f7f_8f1c_9c86,
    0x7088_9abd_b614_6114,
    0x48e9_bea6_e3d0_c53c,
    0xb30f_a5e2_9101_0fe8,
    0xdf7a_53c0_bf4f_9348,
    0xf025_c362_1ce8_22a1,
    0xafeb_b031_7edf_3a60,
    0xf183_fc66_34a8_3a30,
    0x4bd8_1488_af61_a05d,
    0x90ae_06e5_6500_e837,
    0xbd0f_c456_533c_2490,
    0x686f_acfd_74ef_0206,
    0x7195_38dc_afa0_0b9d,
    0x2db2_e8a7_c080_ae25,
    0x00f4_2f92_b0b4_eead,
    0xf5f7_92d0_4cf9_7989,
    0x1442_162f_b5fc_cc72,
    0xe5de_fe72_d7ad_0e20,
    0x483b_4017_42d2_ec6e,
    0xa1d6_8274_27c1_0aec,
    0xe4df_e865_bfad_d9ed,
];

const AV1_TEN_BIT_HASHES: [u64; CLIP_FRAMES] = [
    0x5b7c_24ef_aff6_e960,
    0x9cd4_77ed_d0e0_374f,
    0x5b87_1f13_5b71_aae8,
    0xd0f6_edc7_9676_d5e2,
    0x94a5_a2bf_3806_57c5,
    0x058d_a614_dcd4_aec6,
    0xcb14_e382_d453_172b,
    0xe910_1316_2846_30f2,
    0xbed7_05da_309d_1d3c,
    0xbdbd_2879_7a18_3913,
    0x4341_beba_3b06_71ac,
    0x3df0_3771_aee6_45b7,
    0x3906_d652_da9d_ea25,
    0x7bd5_3098_b756_6e8a,
    0x1d81_d790_f7f7_3696,
    0x5cfb_c4a4_521a_45aa,
    0x1a44_daf7_e9e8_1bc8,
    0x23a5_dad3_e84a_99a8,
    0x31ef_985a_33cf_84cb,
    0x5b10_e1e6_437a_2b62,
    0x5078_9b94_6a30_3b83,
    0x4400_9699_9802_3dcb,
    0xf9ea_4d1c_8be0_f319,
    0x42d9_4fa1_a733_f0ca,
    0x432d_9c0c_0b16_e00d,
    0xc2fa_d42c_0240_1c6c,
    0x45c7_d550_c0a8_1c75,
    0x599e_23a7_6b2a_07bd,
    0x348f_e9fa_5d97_6d73,
    0x846d_48c2_0f8c_344b,
    0x4d86_2441_8890_b8e9,
    0x878d_debb_dc6a_682c,
    0x5af7_c0f0_3e4d_6793,
    0xe6b5_114e_fd7b_b86b,
    0x4b85_3f53_8291_261a,
    0xe725_40a8_fc0f_3ae1,
    0x4309_5230_9728_d170,
    0xc6ed_1fd5_bd58_379e,
    0xead5_26a3_20b7_8846,
    0x4300_7749_deb1_dda8,
    0x60d1_9321_838a_9bbb,
    0xc2d2_938f_85ff_5154,
    0xaf31_74a3_e397_376a,
    0x57f2_0a44_dca9_0e14,
    0xe118_77b3_e462_c2ec,
    0x7e64_e822_94b9_048d,
    0x914e_9970_6d50_9312,
    0x1d6e_9a09_4f51_6c51,
    0x9a63_3dc9_9e68_a98a,
    0x60a3_9819_c243_973d,
    0xe68e_a83e_6a1f_1822,
    0x846a_5e41_898a_5d45,
    0x2c18_1c61_09e6_a13e,
    0xfddc_9c82_5da7_f066,
    0x7fb4_cd6b_b84e_ce6a,
    0x4f77_3cd7_3c56_fc5b,
    0x60a7_a28e_060d_c9c4,
    0xe6cd_016a_e496_5df1,
    0x9d14_0515_c7ac_f2a7,
    0xc31c_49a8_0850_854c,
];

#[derive(Debug, Serialize)]
pub struct DecodeReport {
    pub device: String,
    pub driver: String,
    pub card: String,
    pub clip: String,
    /// Pictures returned for the clip's access units, flush included.
    pub pictures: usize,
    pub access_units: usize,
    /// From the first `decode` call to the first picture, including CAPTURE
    /// setup.
    pub first_picture_ms: f64,
    /// Per picture, from receiving the access unit to the picture being
    /// ready.
    pub decode_ms: Timing,
    pub layout: Option<Layout>,
    pub pictures_match: Section<PictureCheck>,
    pub resume_after_flush: Section<ResumeCheck>,
    pub corrupt_input: Section<CorruptCheck>,
}

#[derive(Debug, Serialize)]
pub struct Timing {
    pub median: f64,
    pub p95: f64,
    pub max: f64,
}

#[derive(Debug, Serialize)]
pub struct Layout {
    pub fourcc: String,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    /// Offset and stride of each plane.
    pub planes: Vec<[u32; 2]>,
}

#[derive(Debug, Serialize)]
pub struct PictureCheck {
    pub matched: usize,
    /// Frame numbers whose pixels differ from the software decode.
    pub mismatched: Vec<u64>,
}

#[derive(Debug, Serialize)]
pub struct ResumeCheck {
    /// Pictures that came out of the drain itself.
    pub drained: usize,
    /// Input started at frame 10 after a flush; the first picture should be
    /// the next keyframe, frame 30.
    pub first_picture: Option<u64>,
    pub pictures: usize,
}

#[derive(Debug, Serialize)]
pub struct CorruptCheck {
    /// Frame 1 was cut to half its length.
    pub keyframe_requested_at: Option<u64>,
    /// Pictures returned after the cut frame and before the next keyframe.
    pub pictures_before_keyframe: usize,
    /// The first picture at or after the next keyframe.
    pub recovered_at: Option<u64>,
}

pub fn run(clip: &Clip) -> Result<DecodeReport> {
    let units = (clip.split)(clip.bytes);
    ensure!(
        units.len() == CLIP_FRAMES,
        "the bundled {} clip splits into {} access units, expected {CLIP_FRAMES}",
        clip.description,
        units.len(),
    );
    let options = V4l2Options {
        device: None,
        coded_width: CLIP_WIDTH,
        coded_height: CLIP_HEIGHT,
    };
    let mut decoder = V4l2Decoder::open(clip.codec, &options)?;
    let info = decoder.device().clone();

    let mut check = Ok(PictureCheck {
        matched: 0,
        mismatched: Vec::new(),
    });
    let mut times = Vec::new();
    let mut layout = None;
    let mut first_picture = None;
    let started = Instant::now();
    let mut frames = Vec::new();
    for (index, data) in units.iter().enumerate() {
        decoder.decode(&unit(index, data), &mut frames)?;
        if index + 1 == units.len() {
            decoder.flush(&mut frames)?;
        }
        for frame in frames.drain(..) {
            first_picture.get_or_insert_with(|| started.elapsed());
            times.push(frame.decode_time());
            if let FrameStorage::Dmabuf(dmabuf) = &frame.storage {
                layout.get_or_insert_with(|| Layout {
                    fourcc: String::from_utf8_lossy(&dmabuf.fourcc.to_le_bytes()).into_owned(),
                    modifier: dmabuf.modifier,
                    width: frame.width,
                    height: frame.height,
                    planes: dmabuf
                        .planes
                        .iter()
                        .map(|plane| [plane.offset, plane.stride])
                        .collect(),
                });
            }
            if let Ok(result) = &mut check {
                match picture_hash(&frame) {
                    Ok(hash)
                        if usize::try_from(frame.frame_id)
                            .ok()
                            .and_then(|id| clip.reference_hashes.get(id))
                            == Some(&hash) =>
                    {
                        result.matched += 1;
                    }
                    Ok(_) => result.mismatched.push(frame.frame_id),
                    Err(error) => check = Err(error),
                }
            }
            decoder.recycle(frame);
        }
    }

    drop(decoder);
    // Each check gets a fresh decoder: Iris fails AV1 inter frames after two
    // flushes in quick succession (docs/results/frame-av1.md), which the
    // checks would otherwise pass on to each other.
    let resume = V4l2Decoder::open(clip.codec, &options)
        .map_err(Into::into)
        .and_then(|mut decoder| resume_after_flush(&mut decoder, &units));
    let corrupt = V4l2Decoder::open(clip.codec, &options)
        .map_err(Into::into)
        .and_then(|mut decoder| corrupt_input(&mut decoder, &units));
    Ok(DecodeReport {
        device: info.path.display().to_string(),
        driver: info.driver,
        card: info.card,
        clip: format!(
            "{}, {CLIP_WIDTH}x{CLIP_HEIGHT}, {} frames, keyframe every {KEYFRAME_INTERVAL}",
            clip.description,
            units.len()
        ),
        pictures: times.len(),
        access_units: units.len(),
        first_picture_ms: first_picture.map_or(f64::NAN, millis),
        decode_ms: timing(&mut times),
        layout,
        pictures_match: check.into(),
        resume_after_flush: resume.into(),
        corrupt_input: corrupt.into(),
    })
}

fn unit(index: usize, data: &[u8]) -> AccessUnit<'_> {
    AccessUnit {
        frame_id: index as u64,
        timestamp_us: 0,
        data,
    }
}

fn resume_after_flush(decoder: &mut V4l2Decoder, units: &[&[u8]]) -> Result<ResumeCheck> {
    let mut frames = Vec::new();
    decoder.decode(&unit(0, units[0]), &mut frames)?;
    decoder.decode(&unit(1, units[1]), &mut frames)?;
    let before = frames.len();
    decoder.flush(&mut frames)?;
    let drained = frames.len() - before;
    recycle_all(decoder, &mut frames);

    let mut first_picture = None;
    let mut pictures = 0;
    for (index, data) in units.iter().enumerate().skip(10) {
        decoder.decode(&unit(index, data), &mut frames)?;
        pictures += frames.len();
        first_picture = first_picture.or(frames.first().map(|frame| frame.frame_id));
        recycle_all(decoder, &mut frames);
    }
    decoder.flush(&mut frames)?;
    pictures += frames.len();
    recycle_all(decoder, &mut frames);
    Ok(ResumeCheck {
        drained,
        first_picture,
        pictures,
    })
}

fn corrupt_input(decoder: &mut V4l2Decoder, units: &[&[u8]]) -> Result<CorruptCheck> {
    let mut frames = Vec::new();
    let mut keyframe_requested_at = None;
    let mut pictures_before_keyframe = 0;
    let mut recovered_at = None;
    for (index, data) in units.iter().enumerate() {
        let data = if index == 1 {
            &data[..data.len() / 2]
        } else {
            data
        };
        match decoder.decode(&unit(index, data), &mut frames) {
            Ok(()) => {}
            Err(DecodeError::NeedKeyframe { frame_id, .. }) => {
                keyframe_requested_at.get_or_insert(frame_id);
            }
            Err(error) => return Err(error.into()),
        }
        for frame in frames.drain(..) {
            if frame.frame_id >= KEYFRAME_INTERVAL as u64 {
                recovered_at.get_or_insert(frame.frame_id);
            } else if frame.frame_id >= 1 {
                pictures_before_keyframe += 1;
            }
            decoder.recycle(frame);
        }
    }
    decoder.flush(&mut frames)?;
    recycle_all(decoder, &mut frames);
    Ok(CorruptCheck {
        keyframe_requested_at,
        pictures_before_keyframe,
        recovered_at,
    })
}

fn recycle_all(decoder: &mut V4l2Decoder, frames: &mut Vec<DecodedFrame>) {
    for frame in frames.drain(..) {
        decoder.recycle(frame);
    }
}

/// Splits an H.265 Annex B stream before each access unit delimiter (NAL
/// type 35).
fn h265_access_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<usize> = stream
        .windows(4)
        .enumerate()
        .filter(|(_, window)| window[..3] == [0, 0, 1] && (window[3] >> 1) & 0x3f == 35)
        .map(|(index, _)| {
            // Include the leading zero of a four-byte start code.
            if index > 0 && stream[index - 1] == 0 {
                index - 1
            } else {
                index
            }
        })
        .collect();
    starts.push(stream.len());
    starts
        .windows(2)
        .map(|pair| &stream[pair[0]..pair[1]])
        .collect()
}

/// Splits an AV1 stream of OBUs with size fields before each temporal
/// delimiter (OBU type 2).
fn av1_temporal_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut position = 0;
    while let Some(&header) = stream.get(position) {
        if (header >> 3) & 0x0f == 2 {
            starts.push(position);
        }
        let mut cursor = position + 1 + usize::from(header & 0b100 != 0);
        let mut size = 0usize;
        for shift in (0..56).step_by(7) {
            let Some(&byte) = stream.get(cursor) else {
                break;
            };
            cursor += 1;
            size |= usize::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                break;
            }
        }
        position = cursor + size;
    }
    starts.push(stream.len());
    starts
        .windows(2)
        .map(|pair| &stream[pair[0]..pair[1]])
        .collect()
}

fn timing(times: &mut [Duration]) -> Timing {
    times.sort();
    let at = |fraction: f64| {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "an index into a short list"
        )]
        let index = ((times.len() as f64 - 1.0) * fraction).round() as usize;
        times.get(index).copied().map_or(f64::NAN, millis)
    };
    Timing {
        median: at(0.5),
        p95: at(0.95),
        max: at(1.0),
    }
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Hashes the visible NV12 or P010 bytes of a decoded picture, read through
/// a CPU mapping of its dmabuf.
fn picture_hash(frame: &DecodedFrame) -> Result<u64> {
    let FrameStorage::Dmabuf(dmabuf) = &frame.storage else {
        bail!("the decoder did not return a dmabuf");
    };
    let bytes_per_sample = match dmabuf.fourcc {
        DRM_FORMAT_NV12 => 1,
        DRM_FORMAT_P010 => 2,
        _ => bail!("only NV12 and P010 pictures are compared"),
    };
    if dmabuf.planes.len() != 2 {
        bail!("only two-plane pictures are compared");
    }
    let mapping = DmabufMapping::new(dmabuf)?;
    semi_planar_hash(
        mapping.bytes(),
        &dmabuf.planes,
        frame.width * bytes_per_sample,
        frame.height,
    )
}

/// Hashes the visible rows of an NV12 or P010 picture laid out as `planes`
/// describe, `row_bytes` wide.
fn semi_planar_hash(
    bytes: &[u8],
    planes: &[DmabufPlane],
    row_bytes: u32,
    height: u32,
) -> Result<u64> {
    let width = row_bytes as usize;
    let plane_rows = [
        (&planes[0], height as usize),
        (&planes[1], height.div_ceil(2) as usize),
    ];
    let mut hash = Fnv1a::new();
    let mut row = vec![0; width];
    for (plane, rows) in plane_rows {
        for index in 0..rows {
            let start = plane.offset as usize + index * plane.stride as usize;
            let source = bytes
                .get(start..start + width)
                .context("the dmabuf is smaller than its plane layout")?;
            // One copy out of uncached memory is faster than hashing in place.
            row.copy_from_slice(source);
            hash.write(&row);
        }
    }
    Ok(hash.finish())
}

/// A read-only CPU mapping of a dmabuf, bracketed by `DMA_BUF_IOCTL_SYNC`.
struct DmabufMapping<'a> {
    dmabuf: &'a Dmabuf,
    address: std::ptr::NonNull<std::ffi::c_void>,
    length: NonZeroUsize,
}

impl<'a> DmabufMapping<'a> {
    fn new(dmabuf: &'a Dmabuf) -> Result<Self> {
        let size =
            lseek(dmabuf.fd.as_fd(), 0, Whence::SeekEnd).context("cannot read the dmabuf size")?;
        let length = usize::try_from(size)
            .ok()
            .and_then(NonZeroUsize::new)
            .context("the dmabuf is empty")?;
        // SAFETY: maps the whole buffer read-only; `Drop` unmaps it.
        let address = unsafe {
            mmap(
                None,
                length,
                ProtFlags::PROT_READ,
                MapFlags::MAP_SHARED,
                dmabuf.fd.as_fd(),
                0,
            )
        }
        .context("cannot map the dmabuf for reading")?;
        let mapping = Self {
            dmabuf,
            address,
            length,
        };
        mapping.sync(sys::DMA_BUF_SYNC_START)?;
        Ok(mapping)
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is readable for `length` bytes while `self`
        // lives.
        unsafe { std::slice::from_raw_parts(self.address.as_ptr().cast(), self.length.get()) }
    }

    fn sync(&self, phase: u64) -> Result<()> {
        let sync = sys::DmaBufSync {
            flags: phase | sys::DMA_BUF_SYNC_READ,
        };
        // SAFETY: `sync` matches `struct dma_buf_sync`.
        unsafe {
            sys::dma_buf_sync(
                std::os::fd::AsRawFd::as_raw_fd(&self.dmabuf.fd),
                &raw const sync,
            )
        }
        .context("DMA_BUF_IOCTL_SYNC failed")?;
        Ok(())
    }
}

impl Drop for DmabufMapping<'_> {
    fn drop(&mut self) {
        let _ = self.sync(sys::DMA_BUF_SYNC_END);
        // SAFETY: unmaps the mapping made in `new`, which nothing borrows
        // once `self` is dropped.
        let _ = unsafe { munmap(self.address, self.length.get()) };
    }
}

/// 64-bit FNV-1a.
struct Fnv1a(u64);

impl Fnv1a {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// From `linux/dma-buf.h`.
mod sys {
    pub const DMA_BUF_SYNC_READ: u64 = 1;
    pub const DMA_BUF_SYNC_START: u64 = 0;
    pub const DMA_BUF_SYNC_END: u64 = 1 << 2;

    #[repr(C)]
    pub struct DmaBufSync {
        pub flags: u64,
    }

    nix::ioctl_write_ptr!(dma_buf_sync, b'b', 0, DmaBufSync);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

    use std::process::Command;

    use kestrel_decode::contains_keyframe;

    use super::*;

    #[test]
    fn clips_split_into_access_units_with_keyframes_every_30() {
        for clip in &CLIPS {
            let units = (clip.split)(clip.bytes);
            assert_eq!(units.len(), CLIP_FRAMES, "{}", clip.description);
            for (index, unit) in units.iter().enumerate() {
                assert_eq!(
                    contains_keyframe(clip.codec, unit),
                    index % KEYFRAME_INTERVAL == 0,
                    "{} access unit {index}",
                    clip.description
                );
            }
            assert_eq!(units.concat(), clip.bytes);
        }
    }

    #[test]
    fn fnv1a_matches_the_published_vectors() {
        let hash = |bytes: &[u8]| {
            let mut hash = Fnv1a::new();
            hash.write(bytes);
            hash.finish()
        };
        assert_eq!(hash(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(hash(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(hash(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn strided_planes_hash_like_packed_ones() {
        let (width, height) = (6u32, 3u32);
        let packed: Vec<u8> = (0..(6 * 3 + 6 * 2)).collect();
        let packed_planes = [
            DmabufPlane {
                offset: 0,
                stride: 6,
            },
            DmabufPlane {
                offset: 18,
                stride: 6,
            },
        ];
        // Stride 8 and luma padded to 4 rows, as a hardware decoder lays it out.
        let mut strided = vec![0xff; 8 * 4 + 8 * 2];
        for (row, chunk) in packed[..18].chunks(6).enumerate() {
            strided[row * 8..][..6].copy_from_slice(chunk);
        }
        for (row, chunk) in packed[18..].chunks(6).enumerate() {
            strided[32 + row * 8..][..6].copy_from_slice(chunk);
        }
        let strided_planes = [
            DmabufPlane {
                offset: 0,
                stride: 8,
            },
            DmabufPlane {
                offset: 32,
                stride: 8,
            },
        ];
        let mut whole = Fnv1a::new();
        whole.write(&packed);
        let expected = whole.finish();
        assert_eq!(
            semi_planar_hash(&packed, &packed_planes, width, height).unwrap(),
            expected
        );
        assert_eq!(
            semi_planar_hash(&strided, &strided_planes, width, height).unwrap(),
            expected
        );
        assert!(semi_planar_hash(&strided[..40], &strided_planes, width, height).is_err());
    }

    #[test]
    #[ignore = "needs the ffmpeg CLI from the dev shell"]
    fn reference_hashes_match_a_software_decode() {
        for clip in &CLIPS {
            let (input, decoder, pixel_format, bytes_per_sample) = if clip.codec.is_av1() {
                ("obu", "libdav1d", "p010le", 2)
            } else {
                ("hevc", "hevc", "nv12", 1)
            };
            let mut ffmpeg = Command::new("ffmpeg")
                .args(["-v", "error", "-f", input, "-c:v", decoder, "-i", "-"])
                .args(["-f", "rawvideo", "-pix_fmt", pixel_format, "-"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = ffmpeg.stdin.take().unwrap();
            let bytes = clip.bytes;
            let writer = std::thread::spawn(move || {
                std::io::Write::write_all(&mut stdin, bytes).unwrap();
            });
            let output = ffmpeg.wait_with_output().unwrap();
            writer.join().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let frame_size = (CLIP_WIDTH * CLIP_HEIGHT * 3 / 2) as usize * bytes_per_sample;
            let hashes: Vec<u64> = output
                .stdout
                .chunks_exact(frame_size)
                .map(|frame| {
                    let mut hash = Fnv1a::new();
                    hash.write(frame);
                    hash.finish()
                })
                .collect();
            assert_eq!(
                hashes, clip.reference_hashes,
                "{}: {hashes:#018x?}",
                clip.description
            );
        }
    }
}
