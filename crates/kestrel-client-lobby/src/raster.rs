//! A CPU rasterizer for egui's meshes that blends as the panel's Vulkan
//! painter does, so each screen can be drawn to a PNG without a GPU.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use egui::epaint::{ImageDelta, Primitive};
use egui::{ClippedPrimitive, ImageData, TextureFilter, TextureId, TexturesDelta};

/// egui's textures as the painter holds them: gamma-encoded, premultiplied
/// RGBA.
#[derive(Default)]
pub struct Textures(HashMap<TextureId, Texture>);

struct Texture {
    size: [usize; 2],
    pixels: Vec<[f32; 4]>,
    linear: bool,
}

impl Textures {
    /// Applies `delta` and clears it.
    pub fn apply(&mut self, delta: &mut TexturesDelta) {
        for (id, delta) in &delta.set {
            for delta in delta {
                self.set(*id, delta);
            }
        }
        for id in &delta.free {
            self.0.remove(id);
        }
        delta.clear();
    }

    fn set(&mut self, id: TextureId, delta: &ImageDelta) {
        let ImageData::Color(image) = &delta.image;
        let pixels = image
            .pixels()
            .iter()
            .map(|pixel| pixel.to_array().map(|channel| f32::from(channel) / 255.0));
        match delta.pos {
            None => {
                self.0.insert(
                    id,
                    Texture {
                        size: image.resolution(),
                        pixels: pixels.collect(),
                        linear: delta.options.magnification == TextureFilter::Linear,
                    },
                );
            }
            Some([x, y]) => {
                let texture = self.0.get_mut(&id).expect("egui updates a texture it set");
                for (index, pixel) in pixels.enumerate() {
                    let (dx, dy) = (index % image.width(), index / image.width());
                    texture.pixels[(y + dy) * texture.size[0] + x + dx] = pixel;
                }
            }
        }
    }
}

impl Texture {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::many_single_char_names,
        reason = "texel coordinates are small; the names follow the maths"
    )]
    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        let [width, height] = self.size;
        let texel = |x: isize, y: isize| {
            let x = x.clamp(0, width as isize - 1) as usize;
            let y = y.clamp(0, height as isize - 1) as usize;
            self.pixels[y * width + x]
        };
        let (x, y) = (u * width as f32 - 0.5, v * height as f32 - 0.5);
        if !self.linear {
            return texel(x.round() as isize, y.round() as isize);
        }
        let (x0, y0) = (x.floor(), y.floor());
        let (fx, fy) = (x - x0, y - y0);
        let (x0, y0) = (x0 as isize, y0 as isize);
        let [a, b, c, d] = [
            texel(x0, y0),
            texel(x0 + 1, y0),
            texel(x0, y0 + 1),
            texel(x0 + 1, y0 + 1),
        ];
        std::array::from_fn(|channel| {
            let top = a[channel] + (b[channel] - a[channel]) * fx;
            let bottom = c[channel] + (d[channel] - c[channel]) * fx;
            top + (bottom - top) * fy
        })
    }
}

/// An image of linear colour premultiplied by alpha, as the panel's
/// swapchain holds it.
pub struct Canvas {
    pub width: usize,
    pub height: usize,
    pixels: Vec<[f32; 4]>,
}

impl Canvas {
    #[must_use]
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            pixels: vec![[0.0; 4]; width * height],
        }
    }

    /// Draws `primitives`, laid out in points, over a cleared canvas at
    /// `pixels_per_point`, as the painter does.
    pub fn draw(
        &mut self,
        textures: &Textures,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
    ) {
        self.pixels.fill([0.0; 4]);
        for primitive in primitives {
            let Primitive::Mesh(mesh) = &primitive.primitive else {
                continue;
            };
            let texture = &textures.0[&mesh.texture_id];
            let clip = primitive.clip_rect * pixels_per_point;
            for triangle in mesh.indices.as_chunks::<3>().0 {
                let [a, b, c] = triangle.map(|index| {
                    let mut vertex = mesh.vertices[index as usize];
                    vertex.pos = (vertex.pos.to_vec2() * pixels_per_point).to_pos2();
                    vertex
                });
                self.triangle(texture, clip, [a, b, c]);
            }
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        clippy::many_single_char_names,
        reason = "pixel coordinates are small; the names follow the maths"
    )]
    fn triangle(
        &mut self,
        texture: &Texture,
        clip: egui::Rect,
        [a, b, c]: [egui::epaint::Vertex; 3],
    ) {
        let area = edge(a.pos, b.pos, c.pos);
        if area.abs() < f32::EPSILON {
            return;
        }
        let clamp_x = |value: f32| value.clamp(0.0, self.width as f32);
        let clamp_y = |value: f32| value.clamp(0.0, self.height as f32);
        let left = clamp_x(a.pos.x.min(b.pos.x).min(c.pos.x).max(clip.min.x).floor()) as usize;
        let right = clamp_x(a.pos.x.max(b.pos.x).max(c.pos.x).min(clip.max.x).ceil()) as usize;
        let top = clamp_y(a.pos.y.min(b.pos.y).min(c.pos.y).max(clip.min.y).floor()) as usize;
        let bottom = clamp_y(a.pos.y.max(b.pos.y).max(c.pos.y).min(clip.max.y).ceil()) as usize;
        let color = |vertex: egui::epaint::Vertex| {
            vertex
                .color
                .to_array()
                .map(|channel| f32::from(channel) / 255.0)
        };
        let colors = [color(a), color(b), color(c)];
        for y in top..bottom {
            for x in left..right {
                let point = egui::pos2(x as f32 + 0.5, y as f32 + 0.5);
                if !clip.contains(point) {
                    continue;
                }
                let weights = [
                    edge(b.pos, c.pos, point) / area,
                    edge(c.pos, a.pos, point) / area,
                    edge(a.pos, b.pos, point) / area,
                ];
                if weights.iter().any(|weight| *weight < -1e-6) {
                    continue;
                }
                let u = weights[0] * a.uv.x + weights[1] * b.uv.x + weights[2] * c.uv.x;
                let v = weights[0] * a.uv.y + weights[1] * b.uv.y + weights[2] * c.uv.y;
                let texel = texture.sample(u, v);
                let gamma: [f32; 4] = std::array::from_fn(|channel| {
                    (weights[0] * colors[0][channel]
                        + weights[1] * colors[1][channel]
                        + weights[2] * colors[2][channel])
                        * texel[channel]
                });
                let alpha = gamma[3];
                let source = if alpha > 0.0 {
                    [
                        srgb_to_linear(gamma[0] / alpha) * alpha,
                        srgb_to_linear(gamma[1] / alpha) * alpha,
                        srgb_to_linear(gamma[2] / alpha) * alpha,
                        alpha,
                    ]
                } else {
                    [0.0; 4]
                };
                let target = &mut self.pixels[y * self.width + x];
                let keep = 1.0 - source[3];
                target[3] = source[3] * (1.0 - target[3]) + target[3];
                for channel in 0..3 {
                    target[channel] = source[channel] + keep * target[channel];
                }
            }
        }
    }

    /// The pixel at `x`, `y` as 8-bit sRGB with straight alpha.
    #[must_use]
    pub fn srgba(&self, x: usize, y: usize) -> [u8; 4] {
        let [red, green, blue, alpha] = self.pixels[y * self.width + x];
        let encode = |linear: f32| {
            let straight = if alpha > 0.0 {
                (linear / alpha).min(1.0)
            } else {
                0.0
            };
            to_byte(linear_to_srgb(straight))
        };
        [encode(red), encode(green), encode(blue), to_byte(alpha)]
    }

    /// Writes the canvas as an RGBA PNG with straight alpha.
    pub fn save_png(&self, path: &Path) {
        let data: Vec<u8> = (0..self.height)
            .flat_map(|y| (0..self.width).map(move |x| (x, y)))
            .flat_map(|(x, y)| self.srgba(x, y))
            .collect();
        save_png(
            path,
            u32::try_from(self.width).expect("small"),
            u32::try_from(self.height).expect("small"),
            &data,
        );
    }
}

/// Writes 8-bit sRGB RGBA with straight alpha as a PNG.
pub fn save_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    let file = File::create(path).expect("the PNG can be created");
    let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    let mut writer = encoder.write_header().expect("the PNG header is written");
    writer.write_image_data(rgba).expect("the PNG is written");
}

fn edge(a: egui::Pos2, b: egui::Pos2, point: egui::Pos2) -> f32 {
    (b.x - a.x) * (point.y - a.y) - (b.y - a.y) * (point.x - a.x)
}

fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> f32 {
    if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is rounded and clamped to 0..=255 first"
)]
fn to_byte(value: f32) -> u8 {
    (value * 255.0).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use super::super::fonts::Fonts;
    use super::super::scenes;
    use super::*;

    /// Where the screen renders go: `KESTREL_LOBBY_SHOTS`, else a
    /// temporary directory that is removed afterwards.
    fn shots() -> (PathBuf, Option<tempfile::TempDir>) {
        if let Some(dir) = std::env::var_os("KESTREL_LOBBY_SHOTS") {
            let dir = PathBuf::from(dir);
            std::fs::create_dir_all(&dir).expect("the shots directory can be created");
            (dir, None)
        } else {
            let temp = tempfile::tempdir().expect("a temporary directory");
            (temp.path().to_owned(), Some(temp))
        }
    }

    #[test]
    fn every_screen_renders_to_a_png() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let (dir, _temp) = shots();
        let started = Instant::now();
        let mut names = Vec::new();
        for mut scene in scenes::all(config.path(), started) {
            let mut frames = scenes::frames(&mut scene, &fonts, started);
            let mut textures = Textures::default();
            for frame in &mut frames {
                textures.apply(&mut frame.textures);
            }
            let last = frames.last().expect("the scene drew");
            let [width, height] = super::super::ui::LobbyUi::size_px();
            let mut canvas = Canvas::new(width as usize, height as usize);
            canvas.draw(&textures, &last.primitives, last.pixels_per_point);
            canvas.save_png(&dir.join(format!("{}.png", scene.name)));

            // The panel's fill shows where nothing else is drawn, at points
            // (200, 450) on the menu and (20, 700) elsewhere, and the
            // rounded corners are clear. The menu's shadow shows through
            // its fill.
            let (x, y, fill) = if scene.name.starts_with("5-in-stream")
                || scene.name.starts_with("5b-in-stream")
            {
                (250, 562, [36, 39, 43, 246])
            } else {
                (25, 875, [36, 39, 43, 242])
            };
            assert_eq!(canvas.srgba(x, y), fill, "{}", scene.name);
            assert_eq!(canvas.srgba(2, 2)[3], 0, "{}", scene.name);
            names.push(scene.name);
        }
        assert_eq!(names.len(), 31);
    }
}
