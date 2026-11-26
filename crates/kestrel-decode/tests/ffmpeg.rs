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
    encode_as(codec, width, height, frames, noise, "yuv420p")
}

fn encode_as(
    codec: Codec,
    width: u32,
    height: u32,
    frames: usize,
    noise: bool,
    pix_fmt: &str,
) -> Vec<Vec<u8>> {
    let (encoder, params_flag, params, format) = match codec {
        Codec::H264 => (
            "libx264",
            "-x264-params",
            format!("bframes=0:keyint={GOP}:min-keyint={GOP}:scenecut=0:aud=1:repeat-headers=1"),
            "h264",
        ),
        Codec::H265 | Codec::H265Main10 => (
            "libx265",
            "-x265-params",
            format!(
                "bframes=0:keyint={GOP}:min-keyint={GOP}:scenecut=0:aud=1:repeat-headers=1:log-level=error"
            ),
            "hevc",
        ),
        Codec::Av1 | Codec::Av1TenBit => unreachable!("the libavcodec backend does not decode AV1"),
    };
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg(format!(
            "testsrc=size={width}x{height}:rate=90{}",
            if noise { ",noise=alls=40:allf=t" } else { "" }
        ))
        .args(["-frames:v", &frames.to_string(), "-pix_fmt", pix_fmt])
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
        Codec::H265 | Codec::H265Main10 => (header >> 1) & 0x3f == 35,
        Codec::Av1 | Codec::Av1TenBit => unreachable!("the libavcodec backend does not decode AV1"),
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
        assert!(frame.decode_time() > Duration::ZERO);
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
        let frames = decode_one(&mut decoder, index, unit).unwrap();
        assert!(frames.is_empty(), "frame {index} decoded without an IDR");
    }
    let frames = decode_one(&mut decoder, GOP, &units[GOP]).unwrap();
    assert_eq!(frames.len(), 1);
    let frames = decode_one(&mut decoder, GOP + 1, &units[GOP + 1]).unwrap();
    assert_eq!(frames.len(), 1);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_discards_input_until_a_keyframe() {
    check_waits_for_keyframe(Codec::H265);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h264_discards_input_until_a_keyframe() {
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
        Err(error) => {
            assert!(error.needs_keyframe(), "{error}");
            if codec == Codec::H264 {
                // libavcodec conceals the damage and flags the picture.
                assert!(
                    error.to_string().contains("errors in the picture"),
                    "{error}"
                );
            }
        }
        Ok(frames) => panic!("garbage decoded to {} frames", frames.len()),
    }

    let frames = decode_one(&mut decoder, 2, &units[2]).unwrap();
    assert!(
        frames.is_empty(),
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

/// The access unit delimiter alone: a valid unit that carries no picture.
fn delimiter_only(unit: &[u8]) -> &[u8] {
    let second_start = unit[3..]
        .windows(3)
        .position(|window| window == [0, 0, 1])
        .map(|position| position + 3)
        .unwrap();
    let end = if unit[second_start - 1] == 0 {
        second_start - 1
    } else {
        second_start
    };
    &unit[..end]
}

fn check_missing_picture_asks_once(codec: Codec) {
    let units = encode(codec, 320, 240, GOP + 2, false);
    let mut decoder = FfmpegDecoder::new(codec).unwrap();
    decode_one(&mut decoder, 0, &units[0]).unwrap();

    let error = decode_one(&mut decoder, 1, delimiter_only(&units[1])).unwrap_err();
    assert!(
        matches!(&error, DecodeError::NeedKeyframe { frame_id: 1001, .. }),
        "{error}"
    );
    assert!(decode_one(&mut decoder, 2, &units[2]).unwrap().is_empty());
    assert_eq!(decode_one(&mut decoder, GOP, &units[GOP]).unwrap().len(), 1);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_access_unit_without_picture_asks_for_a_keyframe() {
    check_missing_picture_asks_once(Codec::H265);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h264_access_unit_without_picture_asks_for_a_keyframe() {
    check_missing_picture_asks_once(Codec::H264);
}

fn check_unsupported_format_is_a_backend_error(codec: Codec) {
    let units = encode_as(codec, 320, 240, 2, false, "yuv444p");
    let mut decoder = FfmpegDecoder::new(codec).unwrap();
    let error = decode_one(&mut decoder, 0, &units[0]).unwrap_err();
    assert!(
        matches!(&error, DecodeError::Backend(message) if message.contains("unsupported pixel format")),
        "{error}"
    );
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_rejects_4_4_4() {
    check_unsupported_format_is_a_backend_error(Codec::H265);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h264_rejects_4_4_4() {
    check_unsupported_format_is_a_backend_error(Codec::H264);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_main_10_comes_out_as_p010() {
    assert!(FfmpegDecoder::decodes_main_10());
    let (width, height) = (320, 240);
    let units = encode_as(Codec::H265Main10, width, height, 3, true, "yuv420p10le");
    let reference = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "hevc", "-i", "pipe:0"])
        .args([
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p10le",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write as _;
            child.stdin.take().unwrap().write_all(&units.concat())?;
            child.wait_with_output()
        })
        .unwrap();
    assert!(reference.status.success());
    let samples: Vec<u16> = reference
        .stdout
        .as_chunks::<2>()
        .0
        .iter()
        .map(|bytes| u16::from_le_bytes(*bytes))
        .collect();
    let (luma, chroma) = ((width * height) as usize, (width * height / 4) as usize);
    let (y, rest) = samples.split_at(luma);
    let (cb, cr) = rest.split_at(chroma);

    let mut decoder = FfmpegDecoder::new(Codec::H265Main10).unwrap();
    let frames = decode_one(&mut decoder, 0, &units[0]).unwrap();
    let FrameStorage::CpuP010(planes) = &frames[0].storage else {
        panic!("a Main 10 picture comes out as P010");
    };
    let p010 = |plane: &[u8], stride: usize, row: usize, index: usize| {
        let at = row * stride + index * 2;
        u16::from_le_bytes([plane[at], plane[at + 1]])
    };
    for row in 0..height as usize {
        for column in 0..width as usize {
            let sample = p010(&planes.y, planes.y_stride, row, column);
            assert_eq!(sample & 0x3f, 0, "the low 6 bits are zero");
            assert_eq!(sample >> 6, y[row * width as usize + column]);
        }
    }
    let chroma_width = width as usize / 2;
    for row in 0..height as usize / 2 {
        for column in 0..chroma_width {
            let at = row * chroma_width + column;
            assert_eq!(
                p010(&planes.uv, planes.uv_stride, row, 2 * column) >> 6,
                cb[at]
            );
            assert_eq!(
                p010(&planes.uv, planes.uv_stride, row, 2 * column + 1) >> 6,
                cr[at]
            );
        }
    }
}

fn check_flush_after_drop_waits_for_keyframe(codec: Codec) {
    let units = encode(codec, 320, 240, GOP + 2, false);
    let mut decoder = FfmpegDecoder::new(codec).unwrap();
    decode_one(&mut decoder, 0, &units[0]).unwrap();
    decode_one(&mut decoder, 1, delimiter_only(&units[1])).unwrap_err();

    let mut rest = Vec::new();
    decoder.flush(&mut rest).unwrap();
    assert!(rest.is_empty());
    assert!(decode_one(&mut decoder, 2, &units[2]).unwrap().is_empty());
    assert_eq!(decode_one(&mut decoder, GOP, &units[GOP]).unwrap().len(), 1);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_flush_after_a_drop_waits_for_a_keyframe() {
    check_flush_after_drop_waits_for_keyframe(Codec::H265);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h264_flush_after_a_drop_waits_for_a_keyframe() {
    check_flush_after_drop_waits_for_keyframe(Codec::H264);
}

fn check_lost_frame_recovers_at_next_keyframe(codec: Codec) {
    let units = encode(codec, 320, 240, GOP + 2, false);
    let mut decoder = FfmpegDecoder::new(codec).unwrap();
    decode_one(&mut decoder, 0, &units[0]).unwrap();
    decode_one(&mut decoder, 1, &units[1]).unwrap();
    // Unit 2 never arrives; the decoder cannot tell and must not panic.
    let _ = decode_one(&mut decoder, 3, &units[3]);
    let frames = decode_one(&mut decoder, GOP, &units[GOP]).unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].frame_id, 1000 + GOP as u64);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h265_recovers_at_the_keyframe_after_a_lost_frame() {
    check_lost_frame_recovers_at_next_keyframe(Codec::H265);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn h264_recovers_at_the_keyframe_after_a_lost_frame() {
    check_lost_frame_recovers_at_next_keyframe(Codec::H264);
}

#[test]
#[ignore = "needs the ffmpeg CLI with libx264 and libx265"]
fn recycled_planes_are_reused() {
    let units = encode(Codec::H264, 320, 240, 3, false);
    let mut decoder = FfmpegDecoder::new(Codec::H264).unwrap();
    let mut frames = decode_one(&mut decoder, 0, &units[0]).unwrap();
    let frame = frames.pop().unwrap();
    let FrameStorage::Cpu(planes) = &frame.storage else {
        panic!("expected CPU planes");
    };
    let address = planes.y.as_ptr();
    decoder.recycle(frame);

    let mut frames = decode_one(&mut decoder, 1, &units[1]).unwrap();
    let FrameStorage::Cpu(planes) = &frames.pop().unwrap().storage else {
        panic!("expected CPU planes");
    };
    assert_eq!(planes.y.as_ptr(), address);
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
            times.push(frames[0].decode_time());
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
