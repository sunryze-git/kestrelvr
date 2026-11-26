//! Saves eye images for inspection.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use kestrel_client::EyeFrame;
use kestrel_decode::FrameStorage;
use kestrel_transport::Eye;

use crate::window::convert::{Scale, nv12_to_rgb};

/// Writes the decoded `frame` as a binary PPM named after its eye into `dir`
/// and returns the path. A foveated frame is written at the eye's size,
/// through the inverse of its warp.
pub fn save(dir: &Path, frame: &EyeFrame) -> io::Result<PathBuf> {
    let FrameStorage::Cpu(planes) = &frame.decoded.storage else {
        return Err(io::Error::other(
            "only frames in system memory can be saved",
        ));
    };
    let source = (frame.decoded.width as usize, frame.decoded.height as usize);
    let foveation = frame.metadata.foveation;
    let (width, height) = Scale::eye_size(source, foveation.as_ref());
    let mut pixels = vec![0; width * height];
    nv12_to_rgb(
        planes,
        Scale {
            source,
            target: (width, height),
            foveation,
        },
        &mut pixels,
    );
    let rgb: Vec<u8> = pixels
        .iter()
        .flat_map(|pixel| {
            let [_, r, g, b] = pixel.to_be_bytes();
            [r, g, b]
        })
        .collect();
    let size = |len: usize| u32::try_from(len).map_err(io::Error::other);
    save_rgb(dir, frame.eye, size(width)?, size(height)?, &rgb)
}

/// Writes 8-bit RGB rows as a binary PPM named after `eye` into `dir` and
/// returns the path.
pub fn save_rgb(dir: &Path, eye: Eye, width: u32, height: u32, rgb: &[u8]) -> io::Result<PathBuf> {
    let path = dir.join(match eye {
        Eye::Left => "left.ppm",
        Eye::Right => "right.ppm",
    });
    let mut file = BufWriter::new(File::create(&path)?);
    write!(file, "P6\n{width} {height}\n255\n")?;
    file.write_all(rgb)?;
    file.flush()?;
    Ok(path)
}
