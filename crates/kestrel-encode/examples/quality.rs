//! Encodes a clip as the session does and scores the decoded stream against it.
//!
//! ffmpeg decodes each frame of `--source` to RGBA. The frame is uploaded, converted to NV12 by
//! the encoder's compute pass and encoded with Vulkan Video, as in `kestrel-session`. The tool
//! writes the H.265 stream and each frame's size and GPU times, decodes the stream with ffmpeg
//! and scores it with libvmaf against the source converted to YUV 4:2:0 as the conversion
//! shader does, so the scores measure compression alone. libvmaf runs the 4K model
//! (`vmaf_4k_v0.6.1`), the default model (`vmaf_v0.6.1`), PSNR and SSIM on every frame.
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
//! `--out` receives `frames.csv` (frame type, bytes and GPU times per frame), `vmaf.csv`
//! (libvmaf's per-frame scores) and `summary.json`. `stream.h265` is removed after scoring
//! unless `--keep-stream` is given. `RUST_LOG=kestrel_encode=debug` logs the encoder's settings
//! and the ones the driver prefers for the quality level.

#[path = "../tests/support/mod.rs"]
mod support;

use std::{
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    sync::Arc,
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use ash::vk;
use clap::{Parser, ValueEnum};
use kestrel_encode::{Config, Device, Encoder, FrameType, RateControl, RateControlMode};
use serde_json::json;
use support::Upload;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(about = "Encode a lossless clip as kestrel-session does and score it with libvmaf")]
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
    /// Keep stream.h265 after scoring.
    #[arg(long)]
    keep_stream: bool,
    /// The ffmpeg to run, built with libvmaf. ffprobe is taken from the same directory.
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: PathBuf,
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
        fs::remove_file(args.out.join("stream.h265"))?;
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
            width,
            height,
            frame_rate: args.frame_rate,
            max_frame_rate: args.frame_rate,
            bitrate,
            rate_control: RateControl {
                mode,
                buffer_frames: args.rate_buffer,
            },
            quality_level: args.quality_level,
        },
    )?;
    let mut upload = Upload::new(&device, width, height, vk::Format::R8G8B8A8_UNORM);
    let (mut decoder, mut source) = decode_source(args)?;
    let mut stream = BufWriter::new(File::create(args.out.join("stream.h265"))?);
    let mut records = Vec::new();
    while args.frames.is_none_or(|frames| records.len() < frames)
        && read_frame(&mut source, upload.pixels())?
    {
        upload.copy();
        // SAFETY: the upload image is live, in SHADER_READ_ONLY_OPTIMAL with the frame's
        // format and size, owned by the compute family, and written by a copy that has
        // completed.
        let frame = unsafe { encoder.encode(&upload.input()) }?;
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
/// which a thread streams to ffmpeg's stdin.
fn score(args: &Args, width: u32, height: u32, frames: usize) -> Result<()> {
    let rate = args.frame_rate;
    let log = args.out.join("vmaf.csv");
    // Frame-index timestamps in one time base make libvmaf pair frame n with frame n. setparams
    // gives both inputs the stream's range and matrix, so no conversion happens on the way.
    let filter = format!(
        "[0:v]settb=1/{rate},setpts=N,setparams=range=pc:colorspace=bt709[decoded];\
         [1:v]settb=1/{rate},setpts=N,setparams=range=pc:colorspace=bt709[reference];\
         [decoded][reference]libvmaf=\
         model=version=vmaf_4k_v0.6.1\\\\:name=vmaf_4k|version=vmaf_v0.6.1\\\\:name=vmaf:\
         feature=name=psnr|name=float_ssim:n_threads={}:log_fmt=csv:log_path={}",
        thread::available_parallelism().map_or(1, usize::from),
        log.display()
    );
    let size = format!("{width}x{height}");
    let mut scorer = Command::new(&args.ffmpeg)
        .args([
            "-v",
            "error",
            "-nostats",
            "-framerate",
            &rate.to_string(),
            "-i",
        ])
        .arg(args.out.join("stream.h265"))
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size])
        .args(["-framerate", &rate.to_string(), "-i", "pipe:0"])
        .args(["-lavfi", &filter, "-f", "null", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .context("cannot run ffmpeg")?;
    let mut reference = scorer.stdin.take().context("ffmpeg's stdin is piped")?;
    let (mut decoder, mut source) = decode_source(args)?;
    let (width, height) = (width as usize, height as usize);
    let mut rgba = vec![0; width * height * 4];
    for _ in 0..frames {
        ensure!(
            read_frame(&mut source, &mut rgba)?,
            "the source ended early"
        );
        reference.write_all(&support::yuv420(&rgba, width, height))?;
    }
    drop(reference);
    drop(source);
    // The decoder may still be writing frames that are not needed.
    let _ = decoder.kill();
    let _ = decoder.wait();
    ensure!(scorer.wait()?.success(), "ffmpeg libvmaf failed");
    Ok(())
}

/// Per-frame scores from libvmaf's CSV log.
struct Scores {
    vmaf_4k: Vec<f64>,
    vmaf: Vec<f64>,
    psnr_y: Vec<f64>,
    ssim: Vec<f64>,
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
    ];
    let mut scores: [Vec<f64>; 4] = Default::default();
    for line in lines.filter(|line| !line.is_empty()) {
        let fields: Vec<&str> = line.split(',').collect();
        for (values, &column) in scores.iter_mut().zip(&columns) {
            values.push(fields.get(column).context("short libvmaf line")?.parse()?);
        }
    }
    let [vmaf_4k, vmaf, psnr_y, ssim] = scores;
    Ok(Scores {
        vmaf_4k,
        vmaf,
        psnr_y,
        ssim,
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
        "achieved_mbps": total_bytes as f64 * 8.0 / seconds / 1e6,
        "vmaf_4k": stats(&scores.vmaf_4k),
        "vmaf": stats(&scores.vmaf),
        "psnr_y": stats(&scores.psnr_y),
        "ssim": stats(&scores.ssim),
        "gpu_encode_ms": stats(&gpu_encode),
        "gpu_convert_ms": stats(&gpu_convert),
        "p_frame_bytes": stats(&p_bytes),
        "idr_bytes": records[0].bytes,
        "p99_p_frame_send_ms": p99_bytes * 8.0 / bits_per_ms,
        "max_p_frame_send_ms": sorted_p.last().copied().unwrap_or(0.0) * 8.0 / bits_per_ms,
    }))
}
