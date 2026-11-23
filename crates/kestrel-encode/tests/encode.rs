//! Encodes synthetic moving content on the GPU, decodes the stream with ffmpeg and compares it
//! with a CPU reference conversion of the same content.
//!
//! These tests need a GPU with Vulkan Video H.265 encode and the ffmpeg CLI, so they are
//! ignored by default. Run them with
//! `cargo nextest run -p kestrel-encode --run-ignored only --no-capture --test-threads 1`.

use std::{
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
    slice,
    sync::Arc,
    time::Duration,
};

use ash::vk;
use kestrel_encode::{Config, Device, EncodedFrame, Encoder, FrameType, InputImage};

const FRAME_RATE: u32 = 90;
/// A per-eye bitrate for streaming. The test content needs far less, so the encoder runs
/// below it.
const STREAMING_BITRATE: u32 = 50_000_000;
/// Luma and chroma move this many pixels per frame, right and down.
const PAN: (usize, usize) = (4, 2);

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_quest2_eye() {
    run(Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_steam_frame_eye() {
    run(Case {
        width: 2160,
        height: 2160,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn encodes_srgb_bgra_input() {
    run(Case {
        width: 1832,
        height: 1920,
        format: vk::Format::B8G8R8A8_SRGB,
        frames: FRAME_RATE as usize / 3,
        ..Case::STREAMING
    });
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and ffmpeg; run with --run-ignored only"]
fn holds_a_constrained_bitrate() {
    run(Case {
        width: 1832,
        height: 1920,
        format: vk::Format::R8G8B8A8_UNORM,
        frames: 3 * FRAME_RATE as usize,
        bitrate: 2_000_000,
        min_bitrate_fraction: 0.9,
        min_mean_psnr_db: 30.0,
        min_frame_psnr_db: 25.0,
    });
}

#[derive(Clone, Copy)]
struct Case {
    width: u32,
    height: u32,
    format: vk::Format,
    frames: usize,
    bitrate: u32,
    /// The stream must use at least this fraction of the bitrate, for cases where rate
    /// control and not the content limits it.
    min_bitrate_fraction: f64,
    /// Mean PSNR over all frames and planes, and the lowest per-frame PSNR, that a correct
    /// conversion and encode reach on this content at this bitrate. A wrong matrix or range
    /// drops both well below.
    min_mean_psnr_db: f64,
    min_frame_psnr_db: f64,
}

impl Case {
    const STREAMING: Self = Self {
        width: 0,
        height: 0,
        format: vk::Format::UNDEFINED,
        frames: 0,
        bitrate: STREAMING_BITRATE,
        min_bitrate_fraction: 0.0,
        min_mean_psnr_db: 40.0,
        min_frame_psnr_db: 35.0,
    };

    fn size(self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    /// Bytes per frame at the target bitrate.
    fn frame_budget(self) -> f64 {
        f64::from(self.bitrate) / 8.0 / f64::from(FRAME_RATE)
    }
}

fn run(case: Case) {
    let device = Device::new().expect("a Vulkan device with H.265 encode");
    let mut encoder = Encoder::new(
        Arc::clone(&device),
        Config {
            width: case.width,
            height: case.height,
            frame_rate: FRAME_RATE,
            bitrate: case.bitrate.into(),
        },
    )
    .expect("the encoder supports this configuration");
    let canvas = Canvas::new(case);
    let mut upload = Upload::new(&device, case);

    let idr_frame = case.frames / 2;
    let mut frames = Vec::with_capacity(case.frames);
    for index in 0..case.frames {
        upload.frame(&canvas, index);
        if index == idr_frame {
            encoder.request_idr();
        }
        let frame = encoder
            .encode(&upload.input(case))
            .expect("encoding a frame succeeds");
        frames.push(frame);
    }
    drop(upload);

    for (index, frame) in frames.iter().enumerate() {
        let expected = if index == 0 || index == idr_frame {
            FrameType::Idr
        } else {
            FrameType::P
        };
        assert_eq!(frame.frame_type, expected, "frame {index}");
        check_nal_units(&frame.data, expected, index);
    }

    let path = std::env::temp_dir().join(format!(
        "kestrel-encode-{}x{}-{:?}-{}.h265",
        case.width,
        case.height,
        case.format,
        std::process::id()
    ));
    let stream: Vec<u8> = frames
        .iter()
        .flat_map(|frame| frame.data.iter().copied())
        .collect();
    std::fs::write(&path, &stream).expect("the stream can be written to a temporary file");

    check_decode(&path, case);
    let psnr = psnr(&path, &canvas, case);
    report(case, &frames, &psnr);
    std::fs::remove_file(&path).expect("the temporary stream can be removed");

    assert!(
        psnr.mean >= case.min_mean_psnr_db,
        "mean PSNR {:.2} dB is below {} dB",
        psnr.mean,
        case.min_mean_psnr_db
    );
    assert!(
        psnr.min_frame >= case.min_frame_psnr_db,
        "lowest frame PSNR {:.2} dB is below {} dB",
        psnr.min_frame,
        case.min_frame_psnr_db
    );
    let bitrate = achieved_bitrate(&frames);
    let target = f64::from(case.bitrate);
    assert!(
        (case.min_bitrate_fraction * target..=1.05 * target).contains(&bitrate),
        "achieved {bitrate:.0} bit/s for a target of {target} bit/s"
    );
    let largest_p = largest_p_frame(&frames);
    assert!(
        as_f64(largest_p) <= 2.0 * case.frame_budget(),
        "a P frame of {largest_p} B exceeds twice the per-frame budget"
    );
}

/// Checks Annex B framing and the first NAL unit type: VPS (32) on IDR frames, a slice
/// segment (below 32) on P frames.
fn check_nal_units(data: &[u8], frame_type: FrameType, index: usize) {
    let header = match data {
        [0, 0, 0, 1, header, ..] | [0, 0, 1, header, ..] => *header,
        _ => panic!("frame {index} does not start with an Annex B start code"),
    };
    let nal_type = (header >> 1) & 0x3f;
    match frame_type {
        FrameType::Idr => assert_eq!(nal_type, 32, "frame {index} starts with NAL {nal_type}"),
        FrameType::P => assert!(nal_type < 32, "frame {index} starts with NAL {nal_type}"),
    }
}

fn check_decode(path: &Path, case: Case) {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg runs; it is in the Nix dev shell");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && errors.trim().is_empty(),
        "ffmpeg failed to decode the stream: {errors}"
    );

    let output = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-select_streams", "v:0"])
        .args([
            "-show_entries",
            "stream=codec_name,profile,width,height,color_range,nb_read_frames",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe runs; it is in the Nix dev shell");
    assert!(output.status.success(), "ffprobe failed");
    let fields = String::from_utf8_lossy(&output.stdout);
    let field = |name: &str| {
        fields
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_else(|| panic!("ffprobe reported no {name}: {fields}"))
            .to_owned()
    };
    assert_eq!(field("codec_name"), "hevc");
    assert_eq!(field("profile"), "Main");
    assert_eq!(field("width"), case.width.to_string());
    assert_eq!(field("height"), case.height.to_string());
    assert_eq!(field("color_range"), "pc");
    assert_eq!(field("nb_read_frames"), case.frames.to_string());
}

struct Psnr {
    mean: f64,
    min_frame: f64,
    planes: String,
}

/// Runs ffmpeg's psnr filter between the decoded stream and the reference frames, which are
/// streamed to it on stdin.
fn psnr(path: &Path, canvas: &Canvas, case: Case) -> Psnr {
    let stats = path.with_extension("psnr");
    let size = format!("{}x{}", case.width, case.height);
    let rate = FRAME_RATE.to_string();
    // Both inputs get frame-index timestamps in one time base so psnr pairs frame n with frame
    // n; the raw H.265 demuxer otherwise uses a 1/1200000 time base that drifts against the
    // reference. setparams gives both the stream's range and matrix, so ffmpeg compares the
    // planes as they are instead of converting the reference through RGB.
    let filter = format!(
        "[0:v]settb=1/{FRAME_RATE},setpts=N,setparams=range=pc:colorspace=bt709[decoded];\
         [1:v]settb=1/{FRAME_RATE},setpts=N,setparams=range=pc:colorspace=bt709[reference];\
         [decoded][reference]psnr=stats_file={}",
        stats.display()
    );
    let mut child = Command::new("ffmpeg")
        .args(["-v", "info", "-nostats", "-framerate", &rate, "-i"])
        .arg(path)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size])
        .args(["-framerate", &rate, "-i", "pipe:0"])
        .args(["-lavfi", &filter, "-f", "null", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ffmpeg runs; it is in the Nix dev shell");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let output = std::thread::scope(|scope| {
        scope.spawn(move || {
            for index in 0..case.frames {
                stdin
                    .write_all(&canvas.reference_yuv(index))
                    .expect("ffmpeg reads the reference frames");
            }
        });
        child.wait_with_output().expect("ffmpeg finishes")
    });
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "ffmpeg psnr failed: {log}");

    let summary = log
        .lines()
        .find_map(|line| Some(&line[line.find("PSNR y:")?..]))
        .unwrap_or_else(|| panic!("no PSNR summary in ffmpeg output: {log}"))
        .to_owned();
    let value = |name: &str| -> f64 {
        summary
            .split_whitespace()
            .find_map(|field| field.strip_prefix(name)?.strip_prefix(':'))
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("no {name} in `{summary}`"))
    };
    let frame_count = std::fs::read_to_string(&stats)
        .expect("ffmpeg wrote the stats file")
        .lines()
        .count();
    std::fs::remove_file(&stats).expect("the stats file can be removed");
    assert_eq!(frame_count, case.frames, "psnr compared every frame");
    Psnr {
        mean: value("average"),
        min_frame: value("min"),
        planes: summary,
    }
}

fn achieved_bitrate(frames: &[EncodedFrame]) -> f64 {
    let bytes: usize = frames.iter().map(|frame| frame.data.len()).sum();
    as_f64(bytes) * 8.0 * f64::from(FRAME_RATE) / as_f64(frames.len())
}

fn largest_p_frame(frames: &[EncodedFrame]) -> usize {
    frames
        .iter()
        .filter(|frame| frame.frame_type == FrameType::P)
        .map(|frame| frame.data.len())
        .max()
        .unwrap_or(0)
}

fn as_f64(value: usize) -> f64 {
    f64::from(u32::try_from(value).expect("test counts fit in u32"))
}

fn report(case: Case, frames: &[EncodedFrame], psnr: &Psnr) {
    let stats = |pick: fn(&EncodedFrame) -> Option<Duration>| {
        let mut values: Vec<f64> = frames
            .iter()
            .filter_map(pick)
            .map(|duration| duration.as_secs_f64() * 1000.0)
            .collect();
        if values.is_empty() {
            return "unavailable".to_owned();
        }
        values.sort_by(f64::total_cmp);
        let mean = values.iter().sum::<f64>() / as_f64(values.len());
        let percentile = |percent: usize| values[(values.len() - 1) * percent / 100];
        format!(
            "mean {mean:.2} ms, p50 {:.2}, p99 {:.2}, max {:.2}",
            percentile(50),
            percentile(99),
            percentile(100)
        )
    };
    let idr_sizes: Vec<_> = frames
        .iter()
        .filter(|frame| frame.frame_type == FrameType::Idr)
        .map(|frame| frame.data.len())
        .collect();
    println!(
        "{}x{} {:?}, {} frames at {FRAME_RATE} Hz, target {} bit/s\n  \
         encode call:  {}\n  gpu convert:  {}\n  gpu encode:   {}\n  \
         achieved {:.0} bit/s; IDR sizes {idr_sizes:?} B; largest P {} B \
         (budget {:.0} B per frame)\n  {}",
        case.width,
        case.height,
        case.format,
        case.frames,
        case.bitrate,
        stats(|frame| Some(frame.timing.total)),
        stats(|frame| frame.timing.gpu_convert),
        stats(|frame| frame.timing.gpu_encode),
        achieved_bitrate(frames),
        largest_p_frame(frames),
        case.frame_budget(),
        psnr.planes,
    );
}

/// A large test image. Each frame is a window into it that moves by [`PAN`] per frame, so the
/// reference conversion is computed once for the whole canvas.
struct Canvas {
    width: usize,
    /// Pixels in the channel order of the input format.
    pixels: Vec<u8>,
    luma: Vec<u8>,
    /// Interleaved Cb and Cr at half resolution.
    chroma: Vec<[u8; 2]>,
    case: Case,
}

impl Canvas {
    fn new(case: Case) -> Self {
        let (case_width, case_height) = case.size();
        let width = case_width + PAN.0 * case.frames;
        let height = case_height + PAN.1 * case.frames;
        let mut rgba = vec![0; width * height * 4];
        for (y, row) in (0..).zip(rgba.chunks_exact_mut(width * 4)) {
            for (x, pixel) in (0..).zip(row.as_chunks_mut::<4>().0) {
                *pixel = pattern(x, y);
            }
        }

        let luma = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| to_u8(bt709(pixel).0))
            .collect();
        let mut chroma = Vec::with_capacity(width * height / 4);
        for y in (0..height).step_by(2) {
            for x in (0..width).step_by(2) {
                let (mut cb, mut cr) = (0.0, 0.0);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let offset = ((y + dy) * width + x + dx) * 4;
                    let (_, pb, pr) = bt709(&rgba[offset..offset + 4]);
                    cb += pb / 4.0;
                    cr += pr / 4.0;
                }
                chroma.push([to_u8(cb + 128.0 / 255.0), to_u8(cr + 128.0 / 255.0)]);
            }
        }
        if matches!(
            case.format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
        ) {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Self {
            width,
            pixels: rgba,
            luma,
            chroma,
            case,
        }
    }

    fn origin(index: usize) -> (usize, usize) {
        (PAN.0 * index, PAN.1 * index)
    }

    /// The frame's pixel rows, tightly packed.
    fn write_pixels(&self, index: usize, out: &mut [u8]) {
        let (x0, y0) = Self::origin(index);
        let row_bytes = self.case.size().0 * 4;
        for (row, out_row) in out.chunks_exact_mut(row_bytes).enumerate() {
            let start = ((y0 + row) * self.width + x0) * 4;
            out_row.copy_from_slice(&self.pixels[start..start + row_bytes]);
        }
    }

    /// The frame as planar YUV 4:2:0, BT.709 full range.
    fn reference_yuv(&self, index: usize) -> Vec<u8> {
        let (x0, y0) = Self::origin(index);
        let (width, height) = self.case.size();
        let mut yuv = Vec::with_capacity(width * height * 3 / 2);
        for row in 0..height {
            let start = (y0 + row) * self.width + x0;
            yuv.extend_from_slice(&self.luma[start..start + width]);
        }
        for component in 0..2 {
            for row in 0..height / 2 {
                let start = (y0 / 2 + row) * (self.width / 2) + x0 / 2;
                yuv.extend(
                    self.chroma[start..start + width / 2]
                        .iter()
                        .map(|sample| sample[component]),
                );
            }
        }
        yuv
    }
}

/// Smooth gradients, soft rings and a checkerboard with hard edges.
fn pattern(x: u32, y: u32) -> [u8; 4] {
    let (fx, fy) = (f64::from(x), f64::from(y));
    let rings = ((fx - 900.0).hypot(fy - 700.0) / 23.0).sin();
    let checker = (x / 48 + y / 48).is_multiple_of(2);
    let red = 0.5 + 0.35 * (fx / 211.0).sin() + 0.1 * rings;
    let green = 0.5 + 0.3 * (fy / 157.0 + fx / 401.0).cos();
    let blue = if checker { 0.8 } else { 0.25 } + 0.1 * rings;
    [to_u8(red), to_u8(green), to_u8(blue), 255]
}

/// BT.709 Y', Pb and Pr of an 8-bit RGB pixel, each component in 0..1 or -0.5..0.5.
fn bt709(pixel: &[u8]) -> (f64, f64, f64) {
    let [r, g, b] = [pixel[0], pixel[1], pixel[2]].map(|value| f64::from(value) / 255.0);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    (y, (b - y) / 1.8556, (r - y) / 1.5748)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=255 first"
)]
fn to_u8(value: f64) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// A sampled RGBA image on the device and the staging buffer that fills it.
struct Upload {
    device: Arc<Device>,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    staging: vk::Buffer,
    staging_memory: vk::DeviceMemory,
    mapping: *mut u8,
    pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    format: vk::Format,
    size: usize,
}

impl Upload {
    fn new(device: &Arc<Device>, case: Case) -> Self {
        let vk_device = device.device();
        let size = case.size().0 * case.size().1 * 4;
        let extent = vk::Extent3D {
            width: case.width,
            height: case.height,
            depth: 1,
        };
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(case.format)
            .extent(extent)
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST);
        let buffer_info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC);
        // SAFETY: valid create infos on a live device; the objects are destroyed in `drop`.
        unsafe {
            let image = vk_device
                .create_image(&image_info, None)
                .expect("create image");
            let requirements = vk_device.get_image_memory_requirements(image);
            let image_memory =
                allocate(device, requirements, vk::MemoryPropertyFlags::DEVICE_LOCAL);
            vk_device
                .bind_image_memory(image, image_memory, 0)
                .expect("bind image memory");

            let staging = vk_device
                .create_buffer(&buffer_info, None)
                .expect("create buffer");
            let requirements = vk_device.get_buffer_memory_requirements(staging);
            let staging_memory = allocate(
                device,
                requirements,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            );
            vk_device
                .bind_buffer_memory(staging, staging_memory, 0)
                .expect("bind buffer memory");
            let mapping = vk_device
                .map_memory(
                    staging_memory,
                    0,
                    vk::WHOLE_SIZE,
                    vk::MemoryMapFlags::empty(),
                )
                .expect("map staging memory")
                .cast::<u8>();

            let pool = vk_device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(device.compute_queue().family_index),
                    None,
                )
                .expect("create command pool");
            let command_buffer = vk_device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .expect("allocate command buffer")[0];
            let fence = vk_device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .expect("create fence");
            Self {
                device: Arc::clone(device),
                image,
                image_memory,
                staging,
                staging_memory,
                mapping,
                pool,
                command_buffer,
                fence,
                format: case.format,
                size,
            }
        }
    }

    /// Fills the image with frame `index` and waits for the copy.
    fn frame(&mut self, canvas: &Canvas, index: usize) {
        // SAFETY: the mapping covers `size` bytes and the previous copy has completed.
        let staging = unsafe { slice::from_raw_parts_mut(self.mapping, self.size) };
        canvas.write_pixels(index, staging);

        let device = self.device.device();
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let to_transfer = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(self.image)
            .subresource_range(range);
        let to_shader = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(self.image)
            .subresource_range(range);
        let (width, height) = (canvas.case.width, canvas.case.height);
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            });
        // SAFETY: the command buffer is idle; the objects are live.
        unsafe {
            device
                .begin_command_buffer(self.command_buffer, &vk::CommandBufferBeginInfo::default())
                .expect("begin command buffer");
            device.cmd_pipeline_barrier2(
                self.command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_transfer)),
            );
            device.cmd_copy_buffer_to_image(
                self.command_buffer,
                self.staging,
                self.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
            device.cmd_pipeline_barrier2(
                self.command_buffer,
                &vk::DependencyInfo::default().image_memory_barriers(slice::from_ref(&to_shader)),
            );
            device
                .end_command_buffer(self.command_buffer)
                .expect("end command buffer");
        }
        let commands = [vk::CommandBufferSubmitInfo::default().command_buffer(self.command_buffer)];
        let submit = vk::SubmitInfo2::default().command_buffer_infos(&commands);
        let queue = self.device.compute_queue();
        let mut result = Ok(());
        queue.lock.with_queue(&mut || {
            // SAFETY: the lock is held and the submission's objects are live.
            result =
                unsafe { device.queue_submit2(queue.handle, slice::from_ref(&submit), self.fence) };
        });
        result.expect("submit upload");
        // SAFETY: the fence belongs to this device.
        unsafe {
            device
                .wait_for_fences(&[self.fence], true, u64::MAX)
                .expect("wait for upload");
            device.reset_fences(&[self.fence]).expect("reset fence");
        }
    }

    fn input(&self, case: Case) -> InputImage {
        InputImage {
            image: self.image,
            format: self.format,
            extent: vk::Extent2D {
                width: case.width,
                height: case.height,
            },
            array_layer: 0,
            layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            wait: None,
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let device = self.device.device();
        // SAFETY: the last copy was waited for and the encoder has finished reading the image.
        unsafe {
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.pool, None);
            device.destroy_buffer(self.staging, None);
            device.free_memory(self.staging_memory, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.image_memory, None);
        }
    }
}

fn allocate(
    device: &Device,
    requirements: vk::MemoryRequirements,
    flags: vk::MemoryPropertyFlags,
) -> vk::DeviceMemory {
    // SAFETY: the physical device belongs to the instance.
    let properties = unsafe {
        device
            .instance()
            .get_physical_device_memory_properties(device.physical_device())
    };
    let memory_type = (0..properties.memory_type_count)
        .find(|&index| {
            requirements.memory_type_bits & (1 << index) != 0
                && properties.memory_types[index as usize]
                    .property_flags
                    .contains(flags)
        })
        .expect("a memory type with the requested flags");
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type);
    // SAFETY: `info` names a memory type of this device.
    unsafe { device.device().allocate_memory(&info, None) }.expect("allocate memory")
}
