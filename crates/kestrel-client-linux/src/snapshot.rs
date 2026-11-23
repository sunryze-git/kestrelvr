//! Saves decoded eye images for inspection.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use kestrel_client::EyeFrame;
use kestrel_decode::FrameStorage;
use kestrel_transport::Eye;

use crate::window::convert::{Scale, nv12_to_rgb};

/// Writes `frame` as a binary PPM named after its eye into `dir` and returns
/// the path.
pub fn save(dir: &Path, frame: &EyeFrame) -> io::Result<PathBuf> {
    let FrameStorage::Cpu(planes) = &frame.decoded.storage else {
        return Err(io::Error::other(
            "only frames in system memory can be saved",
        ));
    };
    let width = frame.decoded.width as usize;
    let height = frame.decoded.height as usize;
    let mut pixels = vec![0; width * height];
    let size = (width, height);
    nv12_to_rgb(
        planes,
        Scale {
            source: size,
            target: size,
        },
        &mut pixels,
    );
    let path = dir.join(match frame.eye {
        Eye::Left => "left.ppm",
        Eye::Right => "right.ppm",
    });
    let mut file = BufWriter::new(File::create(&path)?);
    write!(file, "P6\n{width} {height}\n255\n")?;
    for pixel in pixels {
        file.write_all(&pixel.to_be_bytes()[1..])?;
    }
    file.flush()?;
    Ok(path)
}
