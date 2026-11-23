//! Drawing into a `0x00RRGGBB` frame buffer: rectangles and text in the
//! `font8x8` bitmap font.

use font8x8::legacy::BASIC_LEGACY;

/// Glyphs are drawn at twice their 8-pixel size.
pub const GLYPH_SCALE: usize = 2;
pub const GLYPH_SIZE: usize = 8 * GLYPH_SCALE;

#[derive(Debug)]
pub struct Canvas<'a> {
    pub pixels: &'a mut [u32],
    pub width: usize,
    pub height: usize,
}

impl Canvas<'_> {
    pub fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, color: u32) {
        let x_end = (x + width).min(self.width);
        for row in y..(y + height).min(self.height) {
            if x < x_end {
                self.pixels[row * self.width + x..row * self.width + x_end].fill(color);
            }
        }
    }

    /// Copies `rows` of `width` pixels to `(x, y)`.
    pub fn blit(&mut self, x: usize, y: usize, width: usize, rows: &[u32]) {
        if width == 0 || x >= self.width {
            return;
        }
        let visible = width.min(self.width - x);
        for (row, source) in (y..self.height).zip(rows.chunks_exact(width)) {
            let start = row * self.width + x;
            self.pixels[start..start + visible].copy_from_slice(&source[..visible]);
        }
    }

    /// Draws `text` with its top left corner at `(x, y)` and returns the x
    /// after its last glyph. Characters outside Basic Latin are drawn as
    /// spaces.
    pub fn text(&mut self, x: usize, y: usize, text: &str, color: u32) -> usize {
        let mut pen = x;
        for character in text.chars() {
            if let Some(glyph) = BASIC_LEGACY.get(character as usize) {
                for (row, bits) in glyph.iter().enumerate() {
                    for column in (0..8).filter(|column| bits >> column & 1 == 1) {
                        self.fill(
                            pen + column * GLYPH_SCALE,
                            y + row * GLYPH_SCALE,
                            GLYPH_SCALE,
                            GLYPH_SCALE,
                            color,
                        );
                    }
                }
            }
            pen += GLYPH_SIZE;
        }
        pen
    }
}

pub fn text_width(text: &str) -> usize {
    text.chars().count() * GLYPH_SIZE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_glyphs_inside_their_cell_and_clips_at_the_edge() {
        let (width, height) = (40, 20);
        let mut pixels = vec![0; width * height];
        let mut canvas = Canvas {
            pixels: &mut pixels,
            width,
            height,
        };
        let end = canvas.text(30, 10, "H", 0xff);
        assert_eq!(end, 30 + GLYPH_SIZE);
        assert!(pixels.contains(&0xff));
        for (index, &pixel) in pixels.iter().enumerate() {
            if pixel != 0 {
                assert!(index % width >= 30 && index / width >= 10);
            }
        }
    }
}
