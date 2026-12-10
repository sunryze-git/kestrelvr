//! QP offsets that favour a region of the picture over the blocks around it.

use kestrel_foveation::Foveation;

/// Codes a region of the picture more finely than the blocks around it, so that rate control
/// spends more of a frame's bits on the region. The region is a rectangle, as the
/// full-resolution band of a foveation warp is. Its blocks get a QP `most` below rate
/// control's, and the offset shrinks to 0 with a block's distance from the region. A frame
/// that needs less than the bitrate then loses nothing outside the region. In AV1 a QP step
/// counts as a number of quantizer index steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QpRamp {
    /// The region's center, as fractions of the picture's width and height.
    pub center: [f32; 2],
    /// How far the region reaches to each side of its center, as fractions of the picture's
    /// width and height.
    pub reach: [f32; 2],
    /// The distance past the region, as a fraction of the picture, over which the offset
    /// shrinks to 0. Above 0.
    pub length: f32,
    /// How far below rate control's QP the region is coded, in H.265 QP steps. Held to what
    /// the driver takes.
    pub most: u8,
}

impl QpRamp {
    /// A ramp around the full-resolution band of `foveation`, where the band lies in the
    /// picture.
    #[must_use]
    pub fn around_band(foveation: &Foveation, length: f32, most: u8) -> Self {
        let axes = [foveation.x, foveation.y];
        let source = axes.map(|axis| axis.center);
        let center = foveation.encoded_of(source);
        let edges = [-1.0, 1.0].map(|side| {
            foveation.encoded_of([0, 1].map(|axis| source[axis] + side * axes[axis].fovea))
        });
        let reach = [0, 1].map(|axis| {
            let before = center[axis] - edges[0][axis];
            let after = edges[1][axis] - center[axis];
            before.max(after).clamp(0.0, 1.0)
        });
        Self {
            center: center.map(|position| position.clamp(0.0, 1.0)),
            reach,
            length,
            most,
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        let fractions = self.center.iter().chain(&self.reach);
        fractions
            .into_iter()
            .all(|value| (0.0..=1.0).contains(value))
            && self.length.is_finite()
            && self.length > 0.0
    }

    /// The region's offset below rate control's, in the codec's steps: `steps_per_qp` for
    /// each QP step, held to the `largest` the driver takes.
    pub(crate) fn region_drop(&self, steps_per_qp: i16, largest: i16) -> i16 {
        (i16::from(self.most) * steps_per_qp).min(largest)
    }

    /// Writes the offset of each block into `row`, the map's row `block_row`, where the
    /// region's is `-most`. Blocks are `block` pixels wide and high and the picture's colour
    /// is `picture` pixels. Blocks below the colour, where an alpha band lies, are coded as
    /// finely as the region.
    #[expect(
        clippy::cast_precision_loss,
        reason = "picture sizes are far below f32's integer precision"
    )]
    pub(crate) fn write_row(
        &self,
        row: &mut [i16],
        block_row: u32,
        block: (u32, u32),
        picture: (u32, u32),
        most: i16,
    ) {
        let y = (block_row as f32 + 0.5) * block.1 as f32 / picture.1 as f32;
        if y >= 1.0 {
            row.fill(-most);
            return;
        }
        let past_y = ((y - self.center[1]).abs() - self.reach[1]).max(0.0);
        if past_y >= self.length {
            row.fill(0);
            return;
        }

        let len = row.len();
        if len == 0 {
            return;
        }
        let block_w = block.0 as f32;
        let pic_w = picture.0 as f32;
        let blocks_per_pic = pic_w / block_w;
        let center_x = self.center[0];
        let reach_x = self.reach[0];
        let length = self.length;
        let most_f = f32::from(most);

        #[expect(
            clippy::cast_possible_truncation,
            reason = "a share of an offset of at most 255"
        )]
        let offset_for_past = |past: f32| -> i16 {
            let share = 1.0 - (past / length).min(1.0);
            -((share * most_f).round() as i16)
        };
        let row_offset = offset_for_past(past_y);

        // Conservative column bounds (strictly inside each constant region, inset by 1 block
        // for floating-point rounding) so boundary blocks still evaluate the exact formula.
        let len_f = len as f32;
        let outer_span = reach_x + length;
        let inner_span = reach_x + past_y;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=len"
        )]
        let col_floor = |x: f32| (x * blocks_per_pic - 0.5).floor().clamp(0.0, len_f) as usize;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=len"
        )]
        let col_ceil = |x: f32| (x * blocks_per_pic - 0.5).ceil().clamp(0.0, len_f) as usize;

        let zero_left_end = col_floor(center_x - outer_span).saturating_sub(1);
        let mid_start = (col_ceil(center_x - inner_span) + 1).min(len);
        let mid_end = col_floor(center_x + inner_span).saturating_sub(1);
        let zero_right_start = (col_ceil(center_x + outer_span) + 1).min(len);

        row[..zero_left_end].fill(0);
        row[zero_right_start..].fill(0);

        let eval_range = |slice: &mut [i16], start: usize| {
            for (i, offset) in slice.iter_mut().enumerate() {
                let col = (start + i) as f32;
                let x = (col + 0.5) * block_w / pic_w;
                let past = ((x - center_x).abs() - reach_x).max(past_y);
                *offset = offset_for_past(past);
            }
        };

        if mid_start < mid_end {
            let left_ramp_end = mid_start.min(zero_right_start);
            if zero_left_end < left_ramp_end {
                eval_range(&mut row[zero_left_end..left_ramp_end], zero_left_end);
            }
            let flat_start = mid_start.max(zero_left_end);
            let flat_end = mid_end.min(zero_right_start);
            if flat_start < flat_end {
                row[flat_start..flat_end].fill(row_offset);
            }
            let right_ramp_start = mid_end.max(zero_left_end);
            if right_ramp_start < zero_right_start {
                eval_range(
                    &mut row[right_ramp_start..zero_right_start],
                    right_ramp_start,
                );
            }
        } else if zero_left_end < zero_right_start {
            eval_range(&mut row[zero_left_end..zero_right_start], zero_left_end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAMP: QpRamp = QpRamp {
        center: [0.5, 0.25],
        reach: [0.125, 0.125],
        length: 0.25,
        most: 8,
    };

    fn row(block_row: u32, largest: i16) -> Vec<i16> {
        let mut row = vec![1; 16];
        let most = RAMP.region_drop(1, largest);
        RAMP.write_row(&mut row, block_row, (64, 64), (1024, 1024), most);
        row
    }

    #[test]
    fn the_region_is_coded_finer_and_the_offset_shrinks_past_it() {
        // Row 3 crosses the region, whose columns are 6 to 9.
        assert_eq!(
            row(3, 51),
            [0, 0, -1, -3, -5, -7, -8, -8, -8, -8, -7, -5, -3, -1, 0, 0]
        );
        // Row 9 is 0.22 below the region.
        assert!(row(9, 51)[6..10].iter().all(|&offset| offset == -1));
        assert_eq!(row(15, 51), [0; 16]);
    }

    #[test]
    fn rows_below_the_colour_are_coded_as_finely_as_the_region() {
        assert_eq!(row(16, 51), [-8; 16]);
    }

    #[test]
    fn offsets_stay_within_what_the_driver_takes() {
        let row = row(3, 5);
        assert_eq!(row[6..10], [-5; 4]);
        assert!(row.iter().all(|offset| (-5..=0).contains(offset)));
    }

    #[test]
    fn a_qp_step_counts_as_several_steps_of_another_codec() {
        assert_eq!(RAMP.region_drop(6, 255), 48);
        assert_eq!(RAMP.region_drop(6, 40), 40);
        let mut row = vec![1; 16];
        RAMP.write_row(&mut row, 3, (64, 64), (1024, 1024), 48);
        assert_eq!(row[6..10], [-48; 4]);
        assert_eq!(row[..2], [0; 2]);
    }

    #[test]
    fn a_ramp_around_a_warp_covers_the_band_in_the_picture() {
        let axis = |center| kestrel_foveation::Axis {
            center,
            scale: 0.5,
            fovea: 0.1,
        };
        let foveation = Foveation {
            x: axis(0.5),
            y: axis(0.4),
        };
        let ramp = QpRamp::around_band(&foveation, 0.25, 6);
        assert_eq!(ramp.center, foveation.encoded_of([0.5, 0.4]));
        // A tenth of the eye to each side is a fifth of a picture half its size.
        assert!((ramp.reach[0] - 0.2).abs() < 1e-5, "{:?}", ramp.reach);
        assert!((ramp.reach[1] - 0.2).abs() < 1e-5, "{:?}", ramp.reach);
        assert!(ramp.is_valid());
    }

    #[test]
    fn a_ramp_needs_a_length_and_fractions() {
        assert!(RAMP.is_valid());
        assert!(
            !QpRamp {
                length: 0.0,
                ..RAMP
            }
            .is_valid()
        );
        assert!(
            !QpRamp {
                center: [1.5, 0.5],
                ..RAMP
            }
            .is_valid()
        );
        assert!(
            !QpRamp {
                reach: [f32::NAN, 0.5],
                ..RAMP
            }
            .is_valid()
        );
    }

    #[test]
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "test sizes fit f32 and offsets fit i16"
    )]
    fn write_row_is_bit_exact_with_scalar_reference() {
        let reference = |ramp: &QpRamp,
                         cols: usize,
                         block_row: u32,
                         block: (u32, u32),
                         picture: (u32, u32),
                         most: i16| {
            let y = (block_row as f32 + 0.5) * block.1 as f32 / picture.1 as f32;
            (0..cols)
                .map(|col| {
                    if y >= 1.0 {
                        return -most;
                    }
                    let x = (col as f32 + 0.5) * block.0 as f32 / picture.0 as f32;
                    let past_x = ((x - ramp.center[0]).abs() - ramp.reach[0]).max(0.0);
                    let past_y = ((y - ramp.center[1]).abs() - ramp.reach[1]).max(0.0);
                    let share = 1.0 - (past_x.max(past_y) / ramp.length).min(1.0);
                    -((share * f32::from(most)).round() as i16)
                })
                .collect::<Vec<_>>()
        };

        let ramps = [
            RAMP,
            QpRamp {
                center: [0.46, 0.52],
                reach: [0.15, 0.15],
                length: 0.25,
                most: 10,
            },
            QpRamp {
                center: [0.05, 0.95],
                reach: [0.0, 0.0],
                length: 0.05,
                most: 48,
            },
            QpRamp {
                center: [0.5, 0.5],
                reach: [0.4, 0.4],
                length: 0.5,
                most: 255,
            },
        ];
        for ramp in ramps {
            for (block, picture) in [
                ((16_u32, 16_u32), (2160_u32, 2160_u32)),
                ((64, 64), (2160, 2160)),
                ((32, 32), (1620, 1620)),
                ((16, 16), (1832, 1920)),
            ] {
                let cols = picture.0.div_ceil(block.0) as usize;
                let rows = picture.1.div_ceil(block.1) + 4;
                let most = i16::from(ramp.most);
                let mut got = vec![123_i16; cols];
                for block_row in 0..rows {
                    ramp.write_row(&mut got, block_row, block, picture, most);
                    let expected = reference(&ramp, cols, block_row, block, picture, most);
                    assert_eq!(
                        got, expected,
                        "ramp={ramp:?} block={block:?} row={block_row}"
                    );
                }
            }
        }
    }
}
