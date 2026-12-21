//! Encodes a clip as the session does and scores the decoded stream against it.
//!
//! ffmpeg decodes each frame of `--source` to RGBA. The frame is uploaded, converted to NV12, or
//! P010 with `--ten-bit`, by the encoder's compute pass and encoded with Vulkan Video, as in
//! `kestrel-session`. The tool
//! writes the H.265 stream, or the AV1 one with `--av1`, and each frame's size and GPU times, decodes the stream with ffmpeg
//! and scores it with libvmaf against the source converted to YUV 4:2:0 as the conversion
//! shader does, so the scores measure compression alone. libvmaf runs the 4K model
//! (`vmaf_4k_v0.6.1`), the default model (`vmaf_v0.6.1`), PSNR, SSIM and the CAMBI banding
//! index on every frame, once on the whole frame and once on its central third in each
//! dimension.
//!
//! The reference has the stream's bit depth. `--ten-bit-reference` makes it 10-bit for an 8-bit
//! stream too, and ffmpeg converts the decoded 8-bit frames to 10 bits before scoring, so that
//! 8-bit and 10-bit streams of one clip are scored against the same reference.
//!
//! With `--foveation`, the encoder warps each frame into a smaller picture as the session does
//! for a headset with foveation, and the tool undoes the warp on the CPU after decoding, as the
//! headset does, so the scores compare the defoveated frames with the source at its full size.
//!
//! The source must be lossless, such as FFV1, and its frames even-sized. The ffmpeg must have
//! libvmaf, which the dev shell's does not; nixpkgs' `ffmpeg-full` does:
//!
//! ```sh
//! nix develop --command cargo build --release -p kestrel-encode --example quality
//! nix shell nixpkgs#ffmpeg-full --command target/release/examples/quality \
//!   --source clip.mkv --frame-rate 120 --bitrate 50 --out results/clip-50
//! ```
//!
//! `--out` receives `frames.csv` (frame type, bytes and GPU times per frame), `vmaf.csv` and
//! `vmaf-center.csv` (libvmaf's per-frame scores) and `summary.json`. `stream.h265` or `stream.obu` is removed after scoring
//! unless `--keep-stream` is given. `RUST_LOG=kestrel_encode=debug` logs the encoder's settings
//! and the ones the driver prefers for the quality level.

#[path = "../tests/support/mod.rs"]
mod support;

use std::{
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    sync::Arc,
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use ash::vk;
use clap::{Parser, ValueEnum};
use kestrel_encode::{
    BitDepth, Codec, Config, Device, Encoder, FrameType, InputImage, QpRamp, RateControl,
    RateControlMode,
};
use kestrel_foveation::{Axis, Foveation, encoded_len};
use serde_json::json;
use support::{Upload, raw_pix_fmt, to_bytes, yuv420_codes};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(about = "Encode a lossless clip as kestrel-session does and score it with libvmaf")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent command-line flag"
)]
struct Args {
    /// Lossless video to encode, decoded by ffmpeg.
    #[arg(long)]
    source: PathBuf,
    /// Frame rate the encoder plans for.
    #[arg(long)]
    frame_rate: u32,
    /// Bitrate in Mbit/s: the constant bitrate, or the average with --rate-control vbr.
    #[arg(long)]
    bitrate: f64,
    #[arg(long, value_enum, default_value_t = Mode::Cbr)]
    rate_control: Mode,
    /// The most bitrate as a multiple of the average with --rate-control vbr.
    #[arg(long, default_value_t = 2.0)]
    vbr_peak: f64,
    /// Rate control buffer in frame intervals.
    #[arg(long, default_value_t = 1)]
    rate_buffer: u32,
    #[arg(long, default_value_t = 0)]
    quality_level: u32,
    /// Encode at most this many frames.
    #[arg(long)]
    frames: Option<usize>,
    /// Directory for the results.
    #[arg(long)]
    out: PathBuf,
    /// Keep the stream after scoring.
    #[arg(long)]
    keep_stream: bool,
    /// The ffmpeg to run, built with libvmaf. ffprobe is taken from the same directory.
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: PathBuf,
    /// Encode each frame at this share of its width and height through the foveation warp.
    #[arg(long)]
    foveation: Option<f32>,
    /// Where the full-resolution band is centred with --foveation, as a share of the frame's
    /// width and height. A headset's gaze rarely puts it at 0.5.
    #[arg(long, default_value_t = 0.5)]
    center: f32,
    /// How far the full-resolution band reaches to each side of the center with --foveation,
    /// as a share of the frame's width and height.
    #[arg(long, default_value_t = 0.1)]
    fovea: f32,
    /// Encode AV1. ffmpeg decodes it with libdav1d.
    #[arg(long)]
    av1: bool,
    /// Encode H.265 Main 10 from P010 pictures.
    #[arg(long)]
    ten_bit: bool,
    /// Score an 8-bit stream against a 10-bit reference, as a 10-bit stream is.
    #[arg(long)]
    ten_bit_reference: bool,
    /// Raise the QP of blocks by up to this much with their distance from the frame's center:
    /// from the band's edge with --foveation, else from --fovea of the frame to each side.
    #[arg(long)]
    qp_ramp: Option<u8>,
    /// The distance, as a share of the picture, over which --qp-ramp reaches its most.
    #[arg(long, default_value_t = 0.25)]
    qp_ramp_length: f32,
}

impl Args {
    fn codec(&self) -> Codec {
        if self.av1 { Codec::Av1 } else { Codec::H265 }
    }

    /// The stream's file, named so that ffmpeg picks its demuxer.
    fn stream(&self) -> PathBuf {
        self.out.join(if self.av1 {
            "stream.obu"
        } else {
            "stream.h265"
        })
    }

    /// ffmpeg's options for the decoder. Its own AV1 decoder needs a hardware decoder.
    fn decoder(&self) -> &'static [&'static str] {
        if self.av1 { &["-c:v", "libdav1d"] } else { &[] }
    }

    fn bit_depth(&self) -> BitDepth {
        if self.ten_bit {
            BitDepth::Ten
        } else {
            BitDepth::Eight
        }
    }

    /// The bit depth of the reference the stream is scored against.
    fn reference_depth(&self) -> BitDepth {
        if self.ten_bit || self.ten_bit_reference {
            BitDepth::Ten
        } else {
            BitDepth::Eight
        }
    }

    /// The QP ramp for frames encoded through `foveation`.
    fn qp_ramp(&self, foveation: Option<&Foveation>) -> Option<QpRamp> {
        let most = self.qp_ramp?;
        Some(foveation.map_or(
            QpRamp {
                center: [0.5; 2],
                reach: [self.fovea; 2],
                length: self.qp_ramp_length,
                most,
            },
            |foveation| QpRamp::around_band(foveation, self.qp_ramp_length, most),
        ))
    }

    /// The warp and the encoded picture size for a frame of `width` by `height`.
    fn foveation(&self, width: u32, height: u32) -> Option<(Foveation, u32, u32)> {
        let share = self.foveation?;
        let (picture_width, picture_height) =
            (encoded_len(width, share), encoded_len(height, share));
        Some((
            Foveation {
                x: Axis::aligned(width, picture_width, self.center, self.fovea),
                y: Axis::aligned(height, picture_height, self.center, self.fovea),
            },
            picture_width,
            picture_height,
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    Cbr,
    Vbr,
}

/// One encoded frame's record in frames.csv.
struct FrameRecord {
    frame_type: FrameType,
    bytes: usize,
    gpu_convert_ms: f64,
    gpu_encode_ms: f64,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();
    let args = Args::parse();
    ensure!(
        args.foveation.is_none() || args.reference_depth() == BitDepth::Eight,
        "--foveation scores 8-bit streams against an 8-bit reference only"
    );
    fs::create_dir_all(&args.out)
        .with_context(|| format!("cannot create {}", args.out.display()))?;
    let (width, height) = probe_size(&args)?;
    let records = encode(&args, width, height)?;
    write_frames_csv(&args.out.join("frames.csv"), &records)?;
    score(&args, width, height, records.len())?;
    let summary = summarize(&args, width, height, &records)?;
    fs::write(
        args.out.join("summary.json"),
        serde_json::to_string_pretty(&summary)? + "\n",
    )?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    if !args.keep_stream {
        fs::remove_file(args.stream())?;
    }
    Ok(())
}

fn ffprobe(args: &Args) -> PathBuf {
    args.ffmpeg.with_file_name("ffprobe")
}

fn probe_size(args: &Args) -> Result<(u32, u32)> {
    let output = Command::new(ffprobe(args))
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=width,height", "-of", "csv=p=0"])
        .arg(&args.source)
        .output()
        .context("cannot run ffprobe")?;
    ensure!(
        output.status.success(),
        "ffprobe cannot read {}: {}",
        args.source.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout)?;
    let (width, height) = text
        .trim()
        .split_once(',')
        .context("ffprobe reported no frame size")?;
    Ok((width.parse()?, height.parse()?))
}

/// Decodes the source to RGBA frames on stdout.
fn decode_source(args: &Args) -> Result<(Child, ChildStdout)> {
    let mut child = Command::new(&args.ffmpeg)
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(&args.source)
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .stdout(Stdio::piped())
        .spawn()
        .context("cannot run ffmpeg")?;
    let stdout = child.stdout.take().context("ffmpeg's stdout is piped")?;
    Ok((child, stdout))
}

/// Reads one frame into `frame`, or returns false at the end of the source.
fn read_frame(source: &mut impl Read, frame: &mut [u8]) -> Result<bool> {
    let mut filled = 0;
    while filled < frame.len() {
        match source.read(&mut frame[filled..])? {
            0 if filled == 0 => return Ok(false),
            0 => bail!("the source ended within a frame"),
            read => filled += read,
        }
    }
    Ok(true)
}

fn encode(args: &Args, width: u32, height: u32) -> Result<Vec<FrameRecord>> {
    let mode = match args.rate_control {
        Mode::Cbr => RateControlMode::Cbr,
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a peak multiple is small and positive"
        )]
        Mode::Vbr => RateControlMode::Vbr {
            peak_percent: (args.vbr_peak * 100.0).round() as u32,
        },
    };
    let device = Device::new()?;
    let foveation = args.foveation(width, height);
    let (picture_width, picture_height) =
        foveation.map_or((width, height), |(_, width, height)| (width, height));
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a bitrate in bit/s is far below 2^64"
    )]
    let bitrate = (args.bitrate * 1e6).round() as u64;
    let mut encoder = Encoder::new(
        Arc::clone(&device),
        0,
        Config {
            width: picture_width,
            height: picture_height,
            frame_rate: args.frame_rate,
            max_frame_rate: args.frame_rate,
            bitrate,
            rate_control: RateControl {
                mode,
                buffer_frames: args.rate_buffer,
            },
            quality_level: args.quality_level,
            codec: args.codec(),
            bit_depth: args.bit_depth(),
            alpha_band: None,
            qp_ramp: args.qp_ramp.is_some(),
        },
    )?;
    let qp_ramp = args.qp_ramp(foveation.as_ref().map(|(foveation, _, _)| foveation));
    let mut upload = Upload::new(&device, width, height, vk::Format::R8G8B8A8_UNORM);
    let (mut decoder, mut source) = decode_source(args)?;
    let mut stream = BufWriter::new(File::create(args.stream())?);
    let mut records = Vec::new();
    while args.frames.is_none_or(|frames| records.len() < frames)
        && read_frame(&mut source, upload.pixels())?
    {
        upload.copy();
        // SAFETY: the upload image is live, in SHADER_READ_ONLY_OPTIMAL with the frame's
        // format and size, owned by the compute family, and written by a copy that has
        // completed.
        let frame = unsafe {
            encoder.encode(&InputImage {
                foveation: foveation.map(|(foveation, _, _)| foveation),
                qp_ramp,
                ..upload.input()
            })
        }?;
        stream.write_all(&frame.data)?;
        let ms = |time: Option<std::time::Duration>| {
            time.map_or(f64::NAN, |time| time.as_secs_f64() * 1000.0)
        };
        records.push(FrameRecord {
            frame_type: frame.frame_type,
            bytes: frame.data.len(),
            gpu_convert_ms: ms(frame.timing.gpu_convert),
            gpu_encode_ms: ms(frame.timing.gpu_encode),
        });
    }
    stream.flush()?;
    drop(source);
    if args.frames.is_some() {
        // The decoder may still be writing frames that are not needed.
        let _ = decoder.kill();
    }
    let status = decoder.wait()?;
    ensure!(
        status.success() || args.frames.is_some(),
        "ffmpeg failed to decode the source"
    );
    ensure!(
        records.len() >= 2,
        "encoded {} frames; the summary needs at least one P frame after the IDR frame",
        records.len()
    );
    Ok(records)
}

fn write_frames_csv(path: &Path, records: &[FrameRecord]) -> Result<()> {
    let mut csv = BufWriter::new(File::create(path)?);
    writeln!(csv, "frame,type,bytes,gpu_convert_ms,gpu_encode_ms")?;
    for (index, record) in records.iter().enumerate() {
        let frame_type = match record.frame_type {
            FrameType::Idr => "idr",
            FrameType::P => "p",
        };
        writeln!(
            csv,
            "{index},{frame_type},{},{:.4},{:.4}",
            record.bytes, record.gpu_convert_ms, record.gpu_encode_ms
        )?;
    }
    csv.flush()?;
    Ok(())
}

/// Runs libvmaf on the stream against the reference conversion of the first `frames` frames,
/// which a thread streams to ffmpeg's stdin, on whole frames and on their central third. A
/// foveated stream is defoveated on the way.
fn score(args: &Args, width: u32, height: u32, frames: usize) -> Result<()> {
    let rate = args.frame_rate;
    let threads = thread::available_parallelism().map_or(1, usize::from) / 2;
    let libvmaf = |log: &str| {
        format!(
            "libvmaf=model=version=vmaf_4k_v0.6.1\\\\:name=vmaf_4k|version=vmaf_v0.6.1\\\\:name=vmaf:\
             feature=name=psnr|name=float_ssim|name=cambi:n_threads={}:log_fmt=csv:log_path={}",
            threads.max(1),
            args.out.join(log).display()
        )
    };
    let (center_width, center_height) = ((width / 3) & !1, (height / 3) & !1);
    let crop = format!(
        "crop={center_width}:{center_height}:{}:{}",
        ((width - center_width) / 2) & !1,
        ((height - center_height) / 2) & !1
    );
    // Frame-index timestamps in one time base make libvmaf pair frame n with frame n. setparams
    // gives both inputs the stream's range and matrix, so the only conversion on the way is an
    // 8-bit stream's to a 10-bit reference's depth.
    let depth = args.reference_depth();
    let pix_fmt = raw_pix_fmt(depth);
    let filter = format!(
        "[0:v]settb=1/{rate},setpts=N,setparams=range=pc:colorspace=bt709,format={pix_fmt},\
         split[decoded][d];\
         [1:v]settb=1/{rate},setpts=N,setparams=range=pc:colorspace=bt709,split[reference][r];\
         [d]{crop}[decoded_center];[r]{crop}[reference_center];\
         [decoded][reference]{}[whole];[decoded_center][reference_center]{}[center]",
        libvmaf("vmaf.csv"),
        libvmaf("vmaf-center.csv"),
    );
    let size = format!("{width}x{height}");
    let foveation = args.foveation(width, height);
    let fifo = args.out.join("defoveated.yuv");
    let mut scorer = Command::new(&args.ffmpeg);
    scorer.args(["-v", "error", "-nostats", "-framerate", &rate.to_string()]);
    if foveation.is_some() {
        let _ = fs::remove_file(&fifo);
        ensure!(
            Command::new("mkfifo").arg(&fifo).status()?.success(),
            "cannot create {}",
            fifo.display()
        );
        scorer.args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size, "-i"]);
        scorer.arg(&fifo);
    } else {
        scorer.args(args.decoder()).arg("-i").arg(args.stream());
    }
    let mut scorer = scorer
        .args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-s", &size])
        .args(["-framerate", &rate.to_string(), "-i", "pipe:0"])
        .args(["-filter_complex", &filter])
        .args([
            "-map", "[whole]", "-f", "null", "-", "-map", "[center]", "-f", "null", "-",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .context("cannot run ffmpeg")?;
    let defoveation = foveation
        .map(|(foveation, picture_width, picture_height)| {
            let picture = (picture_width as usize, picture_height as usize);
            let size = (width as usize, height as usize);
            let decoded = decode_stream(args, picture_width, picture_height)?;
            let fifo = fifo.clone();
            Ok::<_, anyhow::Error>(thread::spawn(move || {
                defoveate_stream(decoded, &fifo, &foveation, picture, size, frames)
            }))
        })
        .transpose()?;
    let mut reference = scorer.stdin.take().context("ffmpeg's stdin is piped")?;
    let (mut decoder, mut source) = decode_source(args)?;
    let (width, height) = (width as usize, height as usize);
    let mut rgba = vec![0; width * height * 4];
    for _ in 0..frames {
        ensure!(
            read_frame(&mut source, &mut rgba)?,
            "the source ended early"
        );
        reference.write_all(&to_bytes(&yuv420_codes(&rgba, width, height, depth), depth))?;
    }
    drop(reference);
    drop(source);
    // The decoder may still be writing frames that are not needed.
    let _ = decoder.kill();
    let _ = decoder.wait();
    ensure!(scorer.wait()?.success(), "ffmpeg libvmaf failed");
    if let Some(defoveation) = defoveation {
        defoveation
            .join()
            .map_err(|_| anyhow::anyhow!("the defoveation thread panicked"))??;
        fs::remove_file(&fifo)?;
    }
    Ok(())
}

/// Decodes the stream to planar YUV 4:2:0 frames of `width` by `height` on stdout.
fn decode_stream(args: &Args, width: u32, height: u32) -> Result<(Child, ChildStdout)> {
    let mut child = Command::new(&args.ffmpeg)
        .args(["-v", "error", "-nostdin"])
        .args(args.decoder())
        .arg("-i")
        .arg(args.stream())
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s"])
        .arg(format!("{width}x{height}"))
        .arg("-")
        .stdout(Stdio::piped())
        .spawn()
        .context("cannot run ffmpeg")?;
    let stdout = child.stdout.take().context("ffmpeg's stdout is piped")?;
    Ok((child, stdout))
}

/// Writes `frames` decoded pictures of `picture` size to `fifo` as frames of `size`, sampled
/// back through the inverse of `foveation` with Catmull-Rom filtering, as the headset's
/// renderer does.
fn defoveate_stream(
    (mut decoder, pictures): (Child, ChildStdout),
    fifo: &Path,
    foveation: &Foveation,
    picture: (usize, usize),
    size: (usize, usize),
    frames: usize,
) -> Result<()> {
    let mut pictures = BufReader::new(pictures);
    let mut out = BufWriter::new(File::create(fifo)?);
    let mut frame = vec![0; picture.0 * picture.1 * 3 / 2];
    let planes = [
        (picture, size),
        ((picture.0 / 2, picture.1 / 2), (size.0 / 2, size.1 / 2)),
        ((picture.0 / 2, picture.1 / 2), (size.0 / 2, size.1 / 2)),
    ];
    let taps: Vec<_> = planes
        .iter()
        .map(|&(from, to)| {
            (
                filter_taps(&foveation.x.encoded_positions(to.0, from.0), from.0),
                filter_taps(&foveation.y.encoded_positions(to.1, from.1), from.1),
            )
        })
        .collect();
    let mut rows = Vec::new();
    for _ in 0..frames {
        ensure!(
            read_frame(&mut pictures, &mut frame)?,
            "the stream decoded to fewer frames than were encoded"
        );
        let mut start = 0;
        for (&(from, _), (xs, ys)) in planes.iter().zip(&taps) {
            let plane = &frame[start..start + from.0 * from.1];
            start += from.0 * from.1;
            // The filter is separable: every row of the picture is filtered across first.
            rows.clear();
            for row in plane.chunks_exact(from.0) {
                rows.extend(xs.iter().map(|(texels, weights)| {
                    (0..4)
                        .map(|tap| weights[tap] * f32::from(row[texels[tap]]))
                        .sum::<f32>()
                }));
            }
            let width = xs.len();
            for (texels, weights) in ys {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped to 8 bits"
                )]
                let row: Vec<u8> = (0..width)
                    .map(|x| {
                        let value: f32 = (0..4)
                            .map(|tap| weights[tap] * rows[texels[tap] * width + x])
                            .sum();
                        value.round().clamp(0.0, 255.0) as u8
                    })
                    .collect();
                out.write_all(&row)?;
            }
        }
    }
    out.flush()?;
    drop(pictures);
    let _ = decoder.kill();
    let _ = decoder.wait();
    Ok(())
}

/// For each of `positions` along a line of `len` texels, where texel `i` covers `i` to
/// `i + 1`: the four texels around it, clamped to the line, and their Catmull-Rom weights.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "positions lie within planes of a few thousand texels"
)]
fn filter_taps(positions: &[f32], len: usize) -> Vec<([usize; 4], [f32; 4])> {
    positions
        .iter()
        .map(|&position| {
            let position = position - 0.5;
            let before = position.floor();
            let t = position - before;
            let weights = [
                ((-0.5 * t + 1.0) * t - 0.5) * t,
                (1.5 * t - 2.5) * t * t + 1.0,
                ((-1.5 * t + 2.0) * t + 0.5) * t,
                (0.5 * t - 0.5) * t * t,
            ];
            let texels = [-1.0, 0.0, 1.0, 2.0]
                .map(|offset| (before + offset).clamp(0.0, (len - 1) as f32) as usize);
            (texels, weights)
        })
        .collect()
}

/// Per-frame scores from libvmaf's CSV log.
struct Scores {
    vmaf_4k: Vec<f64>,
    vmaf: Vec<f64>,
    psnr_y: Vec<f64>,
    ssim: Vec<f64>,
    cambi: Vec<f64>,
}

fn read_scores(path: &Path) -> Result<Scores> {
    let text = fs::read_to_string(path)?;
    let mut lines = text.lines();
    let header: Vec<&str> = lines
        .next()
        .context("libvmaf wrote no header")?
        .split(',')
        .collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|field| *field == name)
            .with_context(|| format!("libvmaf's log has no {name} column"))
    };
    let columns = [
        column("vmaf_4k")?,
        column("vmaf")?,
        column("psnr_y")?,
        column("float_ssim")?,
        column("cambi")?,
    ];
    let mut scores: [Vec<f64>; 5] = Default::default();
    for line in lines.filter(|line| !line.is_empty()) {
        let fields: Vec<&str> = line.split(',').collect();
        for (values, &column) in scores.iter_mut().zip(&columns) {
            values.push(fields.get(column).context("short libvmaf line")?.parse()?);
        }
    }
    let [vmaf_4k, vmaf, psnr_y, ssim, cambi] = scores;
    Ok(Scores {
        vmaf_4k,
        vmaf,
        psnr_y,
        ssim,
        cambi,
    })
}

/// The value at `percent` of the sorted values, by nearest rank.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "indices of a few thousand frames"
)]
fn percentile(sorted: &[f64], percent: f64) -> f64 {
    let index = ((sorted.len() - 1) as f64 * percent / 100.0).round() as usize;
    sorted[index]
}

#[expect(
    clippy::cast_precision_loss,
    reason = "counts of a few thousand frames"
)]
fn stats(values: &[f64]) -> serde_json::Value {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
    json!({
        "mean": mean,
        "min": sorted[0],
        "p1": percentile(&sorted, 1.0),
        "p50": percentile(&sorted, 50.0),
        "p99": percentile(&sorted, 99.0),
        "max": sorted[sorted.len() - 1],
    })
}

#[expect(clippy::cast_precision_loss, reason = "byte counts of single frames")]
fn summarize(
    args: &Args,
    width: u32,
    height: u32,
    records: &[FrameRecord],
) -> Result<serde_json::Value> {
    let scores = read_scores(&args.out.join("vmaf.csv"))?;
    let center = read_scores(&args.out.join("vmaf-center.csv"))?;
    ensure!(
        scores.vmaf.len() == records.len(),
        "libvmaf scored {} frames of {}",
        scores.vmaf.len(),
        records.len()
    );
    let p_bytes: Vec<f64> = records
        .iter()
        .filter(|record| record.frame_type == FrameType::P)
        .map(|record| record.bytes as f64)
        .collect();
    let total_bytes: usize = records.iter().map(|record| record.bytes).sum();
    let seconds = records.len() as f64 / f64::from(args.frame_rate);
    let bits_per_ms = args.bitrate * 1000.0;
    let mut sorted_p = p_bytes.clone();
    sorted_p.sort_by(f64::total_cmp);
    let p99_bytes = percentile(&sorted_p, 99.0);
    let gpu_encode: Vec<f64> = records.iter().map(|record| record.gpu_encode_ms).collect();
    let gpu_convert: Vec<f64> = records.iter().map(|record| record.gpu_convert_ms).collect();
    Ok(json!({
        "source": args.source,
        "width": width,
        "height": height,
        "frame_rate": args.frame_rate,
        "frames": records.len(),
        "bitrate_mbps": args.bitrate,
        "rate_control": match args.rate_control { Mode::Cbr => "cbr", Mode::Vbr => "vbr" },
        "vbr_peak": (args.rate_control == Mode::Vbr).then_some(args.vbr_peak),
        "rate_buffer_frames": args.rate_buffer,
        "quality_level": args.quality_level,
        "bit_depth": if args.ten_bit { 10 } else { 8 },
        "reference_bit_depth": if args.reference_depth() == BitDepth::Ten { 10 } else { 8 },
        "achieved_mbps": total_bytes as f64 * 8.0 / seconds / 1e6,
        "foveation": args.foveation,
        "fovea": args.foveation.map(|_| args.fovea),
        "picture_width": args.foveation(width, height).map_or(width, |(_, width, _)| width),
        "picture_height": args.foveation(width, height).map_or(height, |(_, _, height)| height),
        "vmaf_4k": stats(&scores.vmaf_4k),
        "vmaf": stats(&scores.vmaf),
        "psnr_y": stats(&scores.psnr_y),
        "ssim": stats(&scores.ssim),
        "cambi": stats(&scores.cambi),
        "center_vmaf_4k": stats(&center.vmaf_4k),
        "center_vmaf": stats(&center.vmaf),
        "center_psnr_y": stats(&center.psnr_y),
        "center_ssim": stats(&center.ssim),
        "center_cambi": stats(&center.cambi),
        "gpu_encode_ms": stats(&gpu_encode),
        "gpu_convert_ms": stats(&gpu_convert),
        "p_frame_bytes": stats(&p_bytes),
        "idr_bytes": records[0].bytes,
        "p99_p_frame_send_ms": p99_bytes * 8.0 / bits_per_ms,
        "max_p_frame_send_ms": sorted_p.last().copied().unwrap_or(0.0) * 8.0 / bits_per_ms,
    }))
}
