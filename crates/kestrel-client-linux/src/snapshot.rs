//! Saves eye images for inspection.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use kestrel_client_core::EyeFrame;
use kestrel_proto::control::AlphaFormat;
use kestrel_transport::Eye;

use crate::window::convert::{CpuPlanes, Scale, to_rgb};

/// Writes the decoded `frame` as a binary PPM named after its eye into `dir`
/// and returns the path. A foveated frame is written at the eye's size,
/// through the inverse of its warp. A picture with an `alpha` band is
/// written without it.
pub fn save(dir: &Path, frame: &EyeFrame, alpha: Option<AlphaFormat>) -> io::Result<PathBuf> {
    let Some(planes) = CpuPlanes::of(&frame.decoded.storage) else {
        return Err(io::Error::other(
            "only frames in system memory can be saved",
        ));
    };
    let height = alpha.map_or(frame.decoded.height, |alpha| alpha.picture_height.into());
    let source = (frame.decoded.width as usize, height as usize);
    let foveation = frame.metadata.foveation;
    let (width, height) = Scale::eye_size(source, foveation.as_ref());
    let mut pixels = vec![0; width * height];
    to_rgb(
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

/// Writes the alpha image of `frame`'s alpha band as a binary PGM named
/// after its eye into `dir`, a texel for each block of the picture the band
/// covers, and returns the path.
pub fn save_alpha(dir: &Path, frame: &EyeFrame, alpha: AlphaFormat) -> io::Result<PathBuf> {
    let Some(planes) = CpuPlanes::of(&frame.decoded.storage) else {
        return Err(io::Error::other(
            "only frames in system memory can be saved",
        ));
    };
    let band = alpha
        .band(frame.decoded.width)
        .filter(|band| band.picture_height() <= frame.decoded.height)
        .ok_or_else(|| io::Error::other("the picture has no alpha band of this format"))?;
    let max = planes.max();
    let mut texels = Vec::with_capacity((band.strip_width * band.alpha_height) as usize);
    for y in 0..band.alpha_height {
        let (strip, row) = (y / band.rows, y % band.rows);
        for x in 0..band.strip_width {
            let code = i64::from(planes.luma(
                (strip * band.strip_width + x) as usize,
                (band.top + row) as usize,
            ));
            texels.push(u8::try_from(code * 255 / max).unwrap_or(u8::MAX));
        }
    }
    let path = dir.join(match frame.eye {
        Eye::Left => "left-alpha.pgm",
        Eye::Right => "right-alpha.pgm",
    });
    let mut file = BufWriter::new(File::create(&path)?);
    write!(
        file,
        "P5\n{} {}\n255\n",
        band.strip_width, band.alpha_height
    )?;
    file.write_all(&texels)?;
    file.flush()?;
    Ok(path)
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
