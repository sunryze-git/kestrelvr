//! Decodes streams made with the `ffmpeg` command line tool. The tests are
//! ignored by default because they need an `ffmpeg` binary with `libx264` and
//! `libx265`; the dev shell provides one. Run them with
//! `cargo nextest run -p kestrel-decode --features ffmpeg --run-ignored all`.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::process::Command;
use std::time::Duration;

use kestrel_decode::ffmpeg::FfmpegDecoder;
use kestrel_decode::{AccessUnit, Codec, DecodeError, DecodedFrame, Decoder, FrameStorage};

const GOP: usize = 30;

/// Encodes `frames` pictures of `testsrc` with no B-frames, an IDR every
/// [`GOP`] frames and an access unit delimiter before each access unit, with
/// `noise` added to make the pictures costly to decode, and
/// returns the access units.
fn encode(codec: Codec, width: u32, height: u32, frames: usize, noise: bool) -> Vec<Vec<u8>> {
    let (encoder, params_flag, params, format) = match codec {
        Codec::H264 => (
            "libx264",
            "-x264-params",
            format!("bframes=0:keyint={GOP}:min-keyint={GOP}:scenecut=0:aud=1:repeat-headers=1"),
            "h264",
        ),
        Codec::H265 => (
            "libx265",
            "-x265-params",
            format!(
                "bframes=0:keyint={GOP}:min-keyint={GOP}:scenecut=0:aud=1:repeat-headers=1:log-level=error"
            ),
            "hevc",
        ),
    };
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg(format!(
            "testsrc=size={width}x{height}:rate=90{}",
            if noise { ",noise=alls=40:allf=t" } else { "" }
        ))
        .args(["-frames:v", &frames.to_string(), "-pix_fmt", "yuv420p"])
        .args([
            "-c:v",
            encoder,
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
        ])
        .args([params_flag, &params, "-f", format, "-"])
        .output()
        .unwrap_or_else(|error| panic!("cannot run ffmpeg: {error}"));
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    split_access_units(codec, &output.stdout)
}

/// Splits an Annex B stream before every access unit delimiter.
fn split_access_units(codec: Codec, stream: &[u8]) -> Vec<Vec<u8>> {
    let is_delimiter = |header: u8| match codec {
        Codec::H264 => header & 0x1f == 9,
        Codec::H265 => (header >> 1) & 0x3f == 35,
    };
    let mut starts: Vec<usize> = stream
        .windows(4)
        .enumerate()
        .filter(|(_, window)| window[..3] == [0, 0, 1] && is_delimiter(window[3]))
        .map(|(index, _)| {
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
        .map(|pair| stream[pair[0]..pair[1]].to_vec())
        .collect()
}

fn decode_one(
    decoder: &mut FfmpegDecoder,
    index: usize,
    data: &[u8],
) -> Result<Vec<DecodedFrame>, DecodeError> {
    let mut output = Vec::new();
    decoder.decode(
        &AccessUnit {
            frame_id: 1000 + index as u64,
            timestamp_us: 11_111 * index as u64,
            data,
        },
        &mut output,
    )?;
    Ok(output)
}

fn check_one_in_one_out(codec: Codec) {
    let (width, height) = (320, 240);
    let units = encode(codec, width, height, 40, false);
    assert_eq!(units.len(), 40);
    let mut decoder = FfmpegDecoder::new(codec).unwrap();
    for (index, unit) in units.iter().enumerate() {
        let frames = decode_one(&mut decoder, index, unit).unwrap();
        assert_eq!(
            frames.len(),
            1,
            "access unit {index} must yield its frame at once"
        );
        let frame = &frames[0];
        assert_eq!(frame.frame_id, 1000 + index as u64);
        assert_eq!(frame.timestamp_us, 11_111 * index as u64);
        assert_eq!((frame.width, frame.height), (width, height));
        assert!(frame.decode_time > Duration::ZERO);
        let FrameStorage::Cpu(planes) = &frame.storage else {
            panic!("expected CPU planes");
        };
        assert_eq!(planes.y.len(), planes.y_stride * height as usize);
        assert_eq!(planes.uv.len(), planes.uv_stride * height as usize / 2);
        assert!(planes.y.iter().any(|&luma| luma != 0), "picture is black");
    }
    let mut rest = Vec::new();
    decoder.flush(&mut rest).unwrap();
    assert!(rest.is_empty(), "decoder held back {} frames", rest.len());
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_emits_each_frame_without_waiting() {
    check_one_in_one_out(Codec::H265);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h264_emits_each_frame_without_waiting() {
    check_one_in_one_out(Codec::H264);
}

fn check_waits_for_keyframe(codec: Codec) {
    let units = encode(codec, 320, 240, GOP + 5, false);
    let mut decoder = FfmpegDecoder::new(codec).unwrap();
    for (index, unit) in units.iter().enumerate().skip(1).take(3) {
        let error = decode_one(&mut decoder, index, unit).unwrap_err();
        assert!(error.needs_keyframe(), "{error}");
    }
    let frames = decode_one(&mut decoder, GOP, &units[GOP]).unwrap();
    assert_eq!(frames.len(), 1);
    let frames = decode_one(&mut decoder, GOP + 1, &units[GOP + 1]).unwrap();
    assert_eq!(frames.len(), 1);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_without_keyframe_asks_for_one() {
    check_waits_for_keyframe(Codec::H265);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h264_without_keyframe_asks_for_one() {
    check_waits_for_keyframe(Codec::H264);
}

fn check_corruption_recovers(codec: Codec) {
    let units = encode(codec, 320, 240, GOP + 5, false);
    let mut decoder = FfmpegDecoder::new(codec).unwrap();
    decode_one(&mut decoder, 0, &units[0]).unwrap();

    let mut garbage = units[1].clone();
    let header_end = 12;
    for (offset, byte) in garbage.iter_mut().enumerate().skip(header_end) {
        *byte = offset.to_le_bytes()[0].wrapping_mul(151) ^ 0xa5;
    }
    match decode_one(&mut decoder, 1, &garbage) {
        Err(error) => assert!(error.needs_keyframe(), "{error}"),
        Ok(frames) => panic!("garbage decoded to {} frames", frames.len()),
    }

    let error = decode_one(&mut decoder, 2, &units[2]).unwrap_err();
    assert!(
        error.needs_keyframe(),
        "decoder must wait for an IDR after an error"
    );
    let frames = decode_one(&mut decoder, GOP, &units[GOP]).unwrap();
    assert_eq!(frames.len(), 1);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_corruption_asks_for_a_keyframe() {
    check_corruption_recovers(Codec::H265);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h264_corruption_asks_for_a_keyframe() {
    check_corruption_recovers(Codec::H264);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn empty_access_unit_does_not_panic() {
    let units = encode(Codec::H265, 320, 240, 2, false);
    let mut decoder = FfmpegDecoder::new(Codec::H265).unwrap();
    decode_one(&mut decoder, 0, &units[0]).unwrap();
    let error = decode_one(&mut decoder, 1, &[]).unwrap_err();
    assert!(error.needs_keyframe(), "{error}");
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265; run with --no-capture to see timings"]
fn per_frame_decode_time_at_headset_resolution() {
    for codec in [Codec::H265, Codec::H264] {
        let units = encode(codec, 1832, 1920, 60, true);
        let mut decoder = FfmpegDecoder::new(codec).unwrap();
        let mut times: Vec<Duration> = Vec::new();
        for (index, unit) in units.iter().enumerate() {
            let frames = decode_one(&mut decoder, index, unit).unwrap();
            assert_eq!(frames.len(), 1);
            times.push(frames[0].decode_time);
        }
        times.sort();
        let ms = |time: Duration| time.as_secs_f64() * 1e3;
        println!(
            "{codec:?} 1832x1920, {} kB per frame: min {:.2} ms, median {:.2} ms, p95 {:.2} ms, max {:.2} ms",
            units.iter().map(Vec::len).sum::<usize>() / units.len() / 1000,
            ms(times[0]),
            ms(times[times.len() / 2]),
            ms(times[times.len() * 95 / 100]),
            ms(times[times.len() - 1]),
        );
    }
}
