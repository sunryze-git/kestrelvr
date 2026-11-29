//! `kestrel view snapshot`: saves one frame of the session's
//! `kestrelvr.view` PipeWire node as a PNG. It reads the node directly, so
//! it does not need `kestrel-server`.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::time::Duration;

use kestrel_view::{Frame, NODE_NAME, Viewer, ViewerEvent};
use tokio::sync::mpsc;

use crate::Failure;

/// How long to wait for the first frame.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn snapshot(path: &Path) -> Result<(), Failure> {
    let frame = first_frame().await?;
    write_png(path, &frame)?;
    println!(
        "Saved a {}x{} frame to {}.",
        frame.size.width,
        frame.size.height,
        path.display()
    );
    Ok(())
}

async fn first_frame() -> Result<Frame, Failure> {
    let (sender, mut receiver) = mpsc::channel(1);
    let _viewer = Viewer::start(move |event| {
        let result = match event {
            ViewerEvent::Frame(frame) => Ok(frame),
            ViewerEvent::Failed(message) => Err(message),
            ViewerEvent::Unlinked => return,
        };
        let _ = sender.try_send(result);
    })
    .map_err(|error| Failure::Failed(format!("Cannot read the VR View: {error}")))?;
    match tokio::time::timeout(FIRST_FRAME_TIMEOUT, receiver.recv()).await {
        Ok(Some(Ok(frame))) => Ok(frame),
        Ok(Some(Err(message))) => Err(Failure::Failed(format!(
            "The VR View's PipeWire stream failed: {message}"
        ))),
        Ok(None) => Err(Failure::Failed(
            "The VR View's PipeWire thread stopped before a frame came.".into(),
        )),
        Err(_) => Err(Failure::Failed(format!(
            "No frame came from {NODE_NAME} in {} s. A VR app must be running in \
             KestrelVR's session; check with kestrel status.",
            FIRST_FRAME_TIMEOUT.as_secs()
        ))),
    }
}

fn write_png(path: &Path, frame: &Frame) -> Result<(), Failure> {
    let cannot_write = |error: &dyn std::fmt::Display| {
        Failure::Failed(format!("Cannot write {}: {error}", path.display()))
    };
    let file = File::create(path).map_err(|error| cannot_write(&error))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), frame.size.width, frame.size.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    let mut writer = encoder
        .write_header()
        .map_err(|error| cannot_write(&error))?;
    writer
        .write_image_data(&rgb(frame))
        .map_err(|error| cannot_write(&error))?;
    writer.finish().map_err(|error| cannot_write(&error))
}

/// The frame's `BGRx` pixels as packed 8-bit RGB rows.
fn rgb(frame: &Frame) -> Vec<u8> {
    let data = frame.data.get(..frame.size.bytes()).unwrap_or_default();
    let pixels = data.as_chunks::<4>().0;
    pixels
        .iter()
        .flat_map(|&[blue, green, red, _]| [red, green, blue])
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use kestrel_view::Size;

    use super::*;

    #[test]
    fn rgb_reorders_bgrx_and_drops_x() {
        let frame = Frame {
            size: Size {
                width: 2,
                height: 1,
            },
            data: vec![1, 2, 3, 255, 4, 5, 6, 255],
        };
        assert_eq!(rgb(&frame), [3, 2, 1, 6, 5, 4]);
    }

    #[test]
    fn png_holds_the_frame() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("view.png");
        let size = Size {
            width: 5,
            height: 3,
        };
        let data = (0..size.bytes())
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect();
        let frame = Frame { size, data };
        write_png(&path, &frame).unwrap();
        let decoder = png::Decoder::new(BufReader::new(File::open(&path).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height), (5, 3));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        assert_eq!(&pixels[..info.buffer_size()], rgb(&frame));
    }

    #[tokio::test]
    #[ignore = "needs PipeWire and a KestrelVR session with a VR app running"]
    async fn snapshot_saves_the_session_frame() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("view.png");
        snapshot(&path).await.unwrap();
        assert!(path.metadata().unwrap().len() > 0);
    }
}
