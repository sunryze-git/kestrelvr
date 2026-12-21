//! The foveation warp between an eye image and the smaller picture it is encoded as.
//!
//! The warp is separable: each [`Axis`] keeps a band around its center at the eye image's
//! resolution and compresses the rest more toward the edges. On each side of the center the
//! encoded distance from the center `e` follows the eye image distance `d` as
//!
//! ```text
//! e = d / scale                                      for d <= fovea
//! e = fovea / scale + t / (scale * (1 + falloff * t))  for d > fovea, t = d - fovea
//! ```
//!
//! where `falloff` makes the side end at the same position in both images ([`Side`]). Both
//! directions and the slope have closed forms, so the server's conversion shader, the headset's
//! renderer and the CPU paths compute the same warp. Positions are fractions of the image's
//! width or height from its left or top edge, in both images. protocol.md section 5.3 carries
//! the parameters with each frame.

/// How far [`Axis::aligned`] moves the center to align the band, as a share of the eye image.
pub const MAX_ALIGNMENT_SHIFT: f32 = 0.01;

/// One eye's warp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Foveation {
    pub x: Axis,
    pub y: Axis,
}

impl Foveation {
    /// No warp: the encoded picture is the eye image, scaled uniformly if it is smaller.
    pub const IDENTITY: Self = Self {
        x: Axis::IDENTITY,
        y: Axis::IDENTITY,
    };

    /// Whether both axes are valid ([`Axis::is_valid`]).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.x.is_valid() && self.y.is_valid()
    }

    /// The encoded position of eye image position `source`.
    #[inline]
    #[must_use]
    pub fn encoded_of(&self, source: [f32; 2]) -> [f32; 2] {
        [self.x.encoded_of(source[0]), self.y.encoded_of(source[1])]
    }

    /// The eye image position of encoded position `encoded`.
    #[inline]
    #[must_use]
    pub fn source_of(&self, encoded: [f32; 2]) -> [f32; 2] {
        [self.x.source_of(encoded[0]), self.y.source_of(encoded[1])]
    }

    /// The warp as the shaders take it.
    #[inline]
    #[must_use]
    pub fn shader_warp(&self) -> ShaderWarp {
        let sides = |axis: &Axis| {
            let [before, after] = axis.sides();
            [before.fovea, before.falloff, after.fovea, after.falloff]
        };
        ShaderWarp {
            sides: [sides(&self.x), sides(&self.y)],
            center: [self.x.center, self.y.center],
            scale: [self.x.scale, self.y.scale],
        }
    }
}

/// One axis of the warp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Axis {
    /// The center of the full-resolution band, above 0 and below 1. It is at the same position
    /// in both images.
    pub center: f32,
    /// The encoded picture's length over the eye image's, above 0 and at most 1. At the center
    /// one eye image pixel maps to one encoded pixel.
    pub scale: f32,
    /// How far the full-resolution band reaches on each side of the center, as a share of the
    /// eye image, 0 to 0.5. A side keeps at most half of its encoded length for the band.
    pub fovea: f32,
}

impl Axis {
    pub const IDENTITY: Self = Self {
        center: 0.5,
        scale: 1.0,
        fovea: 0.0,
    };

    /// The axis of an eye image `source` pixels long encoded into `encoded` pixels. `center`
    /// is held within 0.25 and 0.75, then moved to the nearest position where the band's
    /// pixels map one to one onto encoded pixels, so that the band is not resampled. If the
    /// lengths are too close to find that position within [`MAX_ALIGNMENT_SHIFT`], the held
    /// center stays.
    #[must_use]
    pub fn aligned(source: u32, encoded: u32, center: f32, fovea: f32) -> Self {
        let encoded = encoded.min(source);
        #[expect(clippy::cast_precision_loss, reason = "image sizes are far below 2^24")]
        let scale = encoded as f32 / source.max(1) as f32;
        let center = center.clamp(0.25, 0.75);
        // Pixel p of the band lands at p - center * (source - encoded), which is a whole pixel
        // where the center is a multiple of 1 / (source - encoded).
        #[expect(clippy::cast_precision_loss, reason = "image sizes are far below 2^24")]
        let removed = (source - encoded).max(1) as f32;
        let snapped = (center * removed).round() / removed;
        Self {
            center: if (snapped - center).abs() <= MAX_ALIGNMENT_SHIFT {
                snapped
            } else {
                center
            },
            scale,
            fovea: fovea.clamp(0.0, 0.5),
        }
    }

    /// Whether the axis takes an eye image `source` pixels long to a picture `encoded` pixels
    /// long: its scale is their ratio, or 1 for a uniform scale.
    #[must_use]
    pub fn maps(&self, source: u32, encoded: u32) -> bool {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "image sizes are far below 2^24 and the scale is at most 1"
        )]
        let scaled = (source as f32 * self.scale).round() as u32;
        self.scale >= 1.0 || scaled == encoded
    }

    /// Whether every field is finite and within its range.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.center > 0.0
            && self.center < 1.0
            && self.scale > 0.0
            && self.scale <= 1.0
            && (0.0..=0.5).contains(&self.fovea)
    }

    /// The side before the center (left or top) and the side after it.
    #[inline]
    #[must_use]
    pub fn sides(&self) -> [Side; 2] {
        [
            Side::new(self.scale, self.fovea, self.center),
            Side::new(self.scale, self.fovea, 1.0 - self.center),
        ]
    }

    /// The encoded position of eye image position `source`, 0 to 1.
    #[inline]
    #[must_use]
    pub fn encoded_of(&self, source: f32) -> f32 {
        let (length, sign, distance) = self.side_geometry(source);
        if self.scale >= 1.0 || length <= 0.0 {
            return self.center + sign * (distance / self.scale);
        }
        let fovea = self.fovea.min(0.5 * self.scale * length);
        if distance <= fovea {
            return self.center + sign * (distance / self.scale);
        }
        let falloff = Side::falloff(self.scale, fovea, length);
        let beyond = distance - fovea;
        self.center + sign * (fovea / self.scale + beyond / (self.scale * (1.0 + falloff * beyond)))
    }

    /// The eye image position of encoded position `encoded`, 0 to 1.
    #[inline]
    #[must_use]
    pub fn source_of(&self, encoded: f32) -> f32 {
        let (length, sign, distance) = self.side_geometry(encoded);
        if self.scale >= 1.0 || length <= 0.0 {
            return self.center + sign * (distance * self.scale);
        }
        let fovea = self.fovea.min(0.5 * self.scale * length);
        let band = fovea / self.scale;
        if distance <= band {
            return self.center + sign * (distance * self.scale);
        }
        let falloff = Side::falloff(self.scale, fovea, length);
        let beyond = distance - band;
        self.center + sign * (fovea + self.scale * beyond / (1.0 - self.scale * falloff * beyond))
    }

    /// The eye image length one encoded length covers at encoded position `encoded`: `scale`
    /// in the band, less toward the edges.
    #[inline]
    #[must_use]
    pub fn source_span(&self, encoded: f32) -> f32 {
        let (length, _, distance) = self.side_geometry(encoded);
        if self.scale >= 1.0 || length <= 0.0 {
            return self.scale;
        }
        let fovea = self.fovea.min(0.5 * self.scale * length);
        let band = fovea / self.scale;
        if distance <= band || distance.is_nan() {
            return self.scale;
        }
        let falloff = Side::falloff(self.scale, fovea, length);
        let beyond = distance - band;
        let denominator = 1.0 - self.scale * falloff * beyond;
        self.scale / (denominator * denominator)
    }

    /// For each pixel of an eye image `source_len` pixels long, where its center falls in an
    /// encoded picture `encoded_len` pixels long, in pixels from the picture's edge: encoded
    /// pixel `i` covers `i` to `i + 1`.
    #[must_use]
    pub fn encoded_positions(&self, source_len: usize, encoded_len: usize) -> Vec<f32> {
        if source_len == 0 {
            return Vec::new();
        }
        #[expect(clippy::cast_precision_loss, reason = "image sizes are far below 2^24")]
        let (source_len_f, encoded_len_f) = (source_len as f32, encoded_len as f32);
        let [before, after] = self.sides();
        if !self.is_valid() {
            return (0..source_len)
                .map(|pixel| {
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "image sizes are far below 2^24"
                    )]
                    let source = (pixel as f32 + 0.5) / source_len_f;
                    self.encoded_of(source) * encoded_len_f
                })
                .collect();
        }
        let center = self.center;
        let scale = self.scale;
        let inv_scale = 1.0 / scale;
        let inv_source_len = 1.0 / source_len_f;
        let before_band = before.fovea / scale;
        let after_band = after.fovea / scale;

        // Partition pixel indices into left periphery, linear fovea band, and right periphery
        // so each contiguous segment runs without per-pixel side selection or Side::new calls.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=source_len"
        )]
        let index_for =
            |coord: f32| (coord * source_len_f - 0.5).ceil().clamp(0.0, source_len_f) as usize;
        let band_start = index_for(center - before.fovea);
        let band_end = index_for(center + after.fovea);

        let mut positions = vec![0.0_f32; source_len];
        let before_origin = (center - before_band) * encoded_len_f;
        let before_scale = encoded_len_f * inv_scale;
        let before_offset = center - before.fovea - 0.5 * inv_source_len;
        for (pixel, slot) in positions[..band_start].iter_mut().enumerate() {
            #[expect(clippy::cast_precision_loss, reason = "image sizes are far below 2^24")]
            let beyond = before_offset - pixel as f32 * inv_source_len;
            *slot = before_origin - (beyond * before_scale) / (1.0 + before.falloff * beyond);
        }
        let linear_slope = inv_source_len * inv_scale * encoded_len_f;
        let linear_origin = (center + (0.5 * inv_source_len - center) * inv_scale) * encoded_len_f;
        for (offset, slot) in positions[band_start..band_end].iter_mut().enumerate() {
            #[expect(clippy::cast_precision_loss, reason = "image sizes are far below 2^24")]
            let pixel = (band_start + offset) as f32;
            *slot = pixel.mul_add(linear_slope, linear_origin);
        }
        let after_origin = (center + after_band) * encoded_len_f;
        let after_scale = encoded_len_f * inv_scale;
        let after_offset = 0.5 * inv_source_len - center - after.fovea;
        for (offset, slot) in positions[band_end..].iter_mut().enumerate() {
            #[expect(clippy::cast_precision_loss, reason = "image sizes are far below 2^24")]
            let beyond = (band_end + offset) as f32 * inv_source_len + after_offset;
            *slot = after_origin + (beyond * after_scale) / (1.0 + after.falloff * beyond);
        }
        positions
    }

    #[inline]
    fn side_geometry(&self, position: f32) -> (f32, f32, f32) {
        if position < self.center {
            (self.center, -1.0, self.center - position)
        } else {
            (1.0 - self.center, 1.0, position - self.center)
        }
    }
}

/// One side of an axis's center, as both images see it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Side {
    /// How far the full-resolution band reaches into this side, in eye image lengths.
    pub fovea: f32,
    /// How fast the compression grows past the band. It makes the side's edge map to the
    /// encoded picture's edge.
    pub falloff: f32,
}

impl Side {
    /// The side of an axis with `scale` and `fovea` that is `length` long in both images.
    #[inline]
    fn new(scale: f32, fovea: f32, length: f32) -> Self {
        if scale >= 1.0 || length <= 0.0 {
            return Self {
                fovea: 0.0,
                falloff: 0.0,
            };
        }
        let fovea = fovea.min(0.5 * scale * length);
        let falloff = Self::falloff(scale, fovea, length);
        Self { fovea, falloff }
    }

    #[inline]
    fn falloff(scale: f32, fovea: f32, length: f32) -> f32 {
        // Solves fovea / scale + t / (scale * (1 + falloff * t)) = length at t = length - fovea.
        length * (1.0 - scale) / ((scale * length - fovea) * (length - fovea))
    }
}

/// [`Foveation`] in the layout the conversion and defoveation shaders take: per axis, x then y,
/// the band and falloff before the center and after it, then the centers and the scales.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShaderWarp {
    pub sides: [[f32; 4]; 2],
    pub center: [f32; 2],
    pub scale: [f32; 2],
}

impl ShaderWarp {
    /// Bytes of the std430 layout `vec4 sides[2]; vec2 center; vec2 scale;`.
    pub const SIZE: usize = 48;

    /// The std430 layout in native byte order, as push constants take it.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        let values = self
            .sides
            .iter()
            .flatten()
            .chain(&self.center)
            .chain(&self.scale);
        for (chunk, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(values) {
            chunk.copy_from_slice(&value.to_ne_bytes());
        }
        bytes
    }
}

/// A strength the headset's lobby and `kestrel config` offer by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    Light,
    Medium,
    Strong,
}

impl Level {
    pub const ALL: [Self; 3] = [Self::Light, Self::Medium, Self::Strong];

    /// The share of each eye's width and height encoded, in thousandths.
    #[must_use]
    pub const fn thousandths(self) -> u16 {
        match self {
            Self::Light => 800,
            Self::Medium => 750,
            Self::Strong => 700,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Medium => "medium",
            Self::Strong => "strong",
        }
    }

    /// The level called `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.name() == name)
    }
}

/// How far the full-resolution band reaches to each side of its center unless the user chooses,
/// in thousandths of the eye's width and height. results/foveation.md measured 150 against 100.
pub const DEFAULT_FOVEA: u16 = 150;

/// The reaches a user can choose, in thousandths of the eye's width and height.
pub const FOVEA_RANGE: std::ops::RangeInclusive<u16> = 100..=250;

/// The furthest the fixed center may look from straight ahead on each axis, in tenths of a
/// degree.
pub const MAX_GAZE_OFFSET: i16 = 150;

/// The reach a band keeps whole around the middle of an eye encoded at `share` thousandths of
/// its width and height: a side keeps at most half of its encoded length for the band
/// ([`Axis`]).
#[must_use]
pub const fn fovea_limit(share: u16) -> u16 {
    share / 4
}

/// `fovea` held to [`FOVEA_RANGE`] and to what `share` leaves for it ([`fovea_limit`]).
#[must_use]
pub fn fovea_within(fovea: u16, share: u16) -> u16 {
    fovea
        .min(fovea_limit(share))
        .clamp(*FOVEA_RANGE.start(), *FOVEA_RANGE.end())
}

/// The encoded length of an eye image `source` pixels long at `share` of its length: even, and
/// at least 2.
#[must_use]
pub fn encoded_len(source: u32, share: f32) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "image sizes are far below 2^24 and the share is at most 1"
    )]
    let half = (source as f32 * share.clamp(0.0, 1.0) / 2.0).round() as u32;
    (half * 2).clamp(2, source.max(2))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn axis() -> impl Strategy<Value = Axis> {
        (0.05f32..0.95, 0.3f32..=1.0, 0.0f32..=0.5).prop_map(|(center, scale, fovea)| Axis {
            center,
            scale,
            fovea,
        })
    }

    #[test]
    fn the_identity_changes_nothing() {
        for position in [0.0, 0.1, 0.5, 0.77, 1.0] {
            assert!((Axis::IDENTITY.encoded_of(position) - position).abs() < 1e-6);
            assert!((Axis::IDENTITY.source_of(position) - position).abs() < 1e-6);
            assert!((Axis::IDENTITY.source_span(position) - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn the_band_keeps_full_resolution_and_the_edges_are_compressed() {
        let axis = Axis::aligned(2160, 1404, 0.5, 0.1);
        assert_eq!(axis.center, 0.5);
        assert!((axis.scale - 0.65).abs() < 1e-6);
        // One eye image pixel per encoded pixel in the band.
        let band_edge = axis.encoded_of(0.6);
        assert!((axis.source_span(0.5) / axis.scale - 1.0).abs() < 1e-6);
        assert!((axis.source_span(band_edge - 1e-4) / axis.scale - 1.0).abs() < 1e-6);
        // At the edge one encoded pixel covers ((L - r) / (sL - r))^2 eye image pixels.
        let edge = axis.source_span(1.0) / axis.scale;
        let expected = ((0.5f32 - 0.1) / (0.65 * 0.5 - 0.1)).powi(2);
        assert!((edge - expected).abs() < 1e-3, "{edge} {expected}");
    }

    #[test]
    fn an_aligned_band_maps_pixels_one_to_one() {
        // The eye widths of the Steam Frame at 100% and 125%, the Quest 3 and the Quest 2.
        for source in [2160u32, 2704, 2064, 2208, 1832] {
            for level in Level::ALL {
                let encoded = encoded_len(source, f32::from(level.thousandths()) / 1000.0);
                for center in [0.25, 0.43, 0.463_67, 0.52, 0.75] {
                    let axis = Axis::aligned(source, encoded, center, 0.15);
                    assert!((axis.center - center).abs() <= MAX_ALIGNMENT_SHIFT);
                    let positions = axis.encoded_positions(source as usize, encoded as usize);
                    #[expect(clippy::cast_precision_loss, reason = "image sizes are small")]
                    let middle = axis.center * encoded as f32;
                    // The band's pixels sit on encoded pixel centers, one encoded pixel apart.
                    let center = positions.partition_point(|&position| position < middle);
                    for pair in positions[center - 150..center + 150].windows(2) {
                        assert!(
                            (pair[1] - pair[0] - 1.0).abs() < 2e-3
                                && (pair[0].fract() - 0.5).abs() < 2e-3,
                            "{source} to {encoded} at {}: {pair:?}",
                            axis.center
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_axis_maps_the_sizes_it_was_made_for() {
        let axis = Axis::aligned(1832, 1466, 0.5, 0.15);
        assert!(axis.maps(1832, 1466));
        assert!(!axis.maps(2160, 1466));
        assert!(!axis.maps(1832, 1728));
        assert!(Axis::IDENTITY.maps(2160, 1728));
    }

    #[test]
    fn a_picture_almost_as_long_as_the_eye_keeps_the_center() {
        // Aligned centers are 1/2 apart, so the nearest one to 0.7 is 0.5.
        let axis = Axis::aligned(1832, 1830, 0.7, 0.15);
        assert_eq!(axis.center, 0.7);
        assert!(axis.is_valid());
        assert_eq!(Axis::aligned(1832, 1832, 0.7, 0.15).center, 0.7);
    }

    #[test]
    fn a_band_wider_than_a_side_allows_is_narrowed() {
        let axis = Axis {
            center: 0.3,
            scale: 0.5,
            fovea: 0.2,
        };
        let [before, after] = axis.sides();
        assert!((before.fovea - 0.075).abs() < 1e-6);
        assert!((after.fovea - 0.175).abs() < 1e-6);
        assert!((axis.encoded_of(0.0)).abs() < 1e-6);
        assert!((axis.encoded_of(1.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn the_encoded_length_is_even_and_at_most_the_source() {
        assert_eq!(encoded_len(2160, 0.65), 1404);
        assert_eq!(encoded_len(2160, 0.651), 1406);
        assert_eq!(encoded_len(2160, 1.0), 2160);
        assert_eq!(encoded_len(2160, 2.0), 2160);
        assert_eq!(encoded_len(2160, 0.0), 2);
    }

    #[test]
    fn the_band_fits_what_the_share_leaves() {
        assert_eq!(fovea_within(DEFAULT_FOVEA, Level::Light.thousandths()), 150);
        assert_eq!(fovea_within(250, Level::Light.thousandths()), 200);
        assert_eq!(fovea_within(250, Level::Strong.thousandths()), 175);
        assert_eq!(fovea_within(250, 1000), 250);
        assert_eq!(fovea_within(20, 1000), 100);
        // The largest band at the limit is not narrowed.
        let limit = f32::from(fovea_limit(700)) / 1000.0;
        let axis = Axis {
            center: 0.5,
            scale: 0.7,
            fovea: limit,
        };
        assert!(
            axis.sides()
                .iter()
                .all(|side| (side.fovea - limit).abs() < 1e-6)
        );
    }

    #[test]
    fn shader_layout_is_std430() {
        let warp = ShaderWarp {
            sides: [[1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0]],
            center: [9.0, 10.0],
            scale: [11.0, 12.0],
        };
        let bytes = warp.to_bytes();
        assert_eq!(bytes[16..20], 5.0f32.to_ne_bytes());
        assert_eq!(bytes[32..36], 9.0f32.to_ne_bytes());
        assert_eq!(bytes[44..48], 12.0f32.to_ne_bytes());
    }

    proptest! {
        #[test]
        fn the_inverse_undoes_the_warp(axis in axis(), source in 0.0f32..=1.0) {
            let encoded = axis.encoded_of(source);
            prop_assert!((0.0..=1.0 + 1e-6).contains(&encoded));
            prop_assert!((axis.source_of(encoded) - source).abs() < 1e-5);
        }

        #[test]
        fn the_warp_is_monotonic_and_keeps_the_edges(axis in axis(), a in 0.0f32..=1.0, b in 0.0f32..=1.0) {
            let (low, high) = if a <= b { (a, b) } else { (b, a) };
            prop_assert!(axis.encoded_of(low) <= axis.encoded_of(high) + 1e-6);
            prop_assert!(axis.encoded_of(0.0).abs() < 1e-5);
            prop_assert!((axis.encoded_of(1.0) - 1.0).abs() < 1e-5);
            prop_assert!((axis.encoded_of(axis.center) - axis.center).abs() < 1e-6);
        }

        #[test]
        fn the_span_is_the_slope_of_the_inverse(axis in axis(), encoded in 0.01f32..0.99) {
            let step = 1e-3;
            let slope = (axis.source_of(encoded + step) - axis.source_of(encoded - step)) / (2.0 * step);
            let span = axis.source_span(encoded);
            prop_assert!((slope - span).abs() < 2e-2 * span.max(1.0), "{slope} {span}");
            prop_assert!(span >= axis.scale * (1.0 - 1e-5));
        }

        #[test]
        fn encoded_positions_matches_encoded_of(
            axis in axis(),
            source_len in 1usize..=256,
            encoded_len in 1usize..=256,
        ) {
            let positions = axis.encoded_positions(source_len, encoded_len);
            prop_assert_eq!(positions.len(), source_len);
            #[expect(clippy::cast_precision_loss, reason = "test lengths are at most 256")]
            let (src_f, enc_f) = (source_len as f32, encoded_len as f32);
            for (pixel, &got) in positions.iter().enumerate() {
                #[expect(clippy::cast_precision_loss, reason = "test lengths are at most 256")]
                let expected = axis.encoded_of((pixel as f32 + 0.5) / src_f) * enc_f;
                prop_assert!(
                    (got - expected).abs() < 2e-4,
                    "pixel {pixel}: got {got}, expected {expected}, axis={axis:?}"
                );
            }
        }
    }

    #[test]
    fn encoded_positions_empty_and_bit_exact_single_eval() {
        let axis = Axis::aligned(2160, 1512, 0.38, 0.15);
        assert_eq!(axis.encoded_positions(0, 1512), [] as [f32; 0]);
        let [before, after] = axis.sides();
        for i in 0..=100 {
            let pos = f32::from(u8::try_from(i).expect("<= 100")) / 100.0;
            let (side, sign) = if pos < axis.center {
                (before, -1.0_f32)
            } else {
                (after, 1.0_f32)
            };
            let dist = (pos - axis.center).abs();
            let ref_enc = axis.center
                + sign
                    * if dist <= side.fovea {
                        dist / axis.scale
                    } else {
                        let beyond = dist - side.fovea;
                        side.fovea / axis.scale
                            + beyond / (axis.scale * (1.0 + side.falloff * beyond))
                    };
            let band = side.fovea / axis.scale;
            let ref_src = axis.center
                + sign
                    * if dist <= band {
                        dist * axis.scale
                    } else {
                        let beyond = dist - band;
                        side.fovea
                            + axis.scale * beyond / (1.0 - axis.scale * side.falloff * beyond)
                    };
            let beyond_span = (dist - band).max(0.0);
            let denom = 1.0 - axis.scale * side.falloff * beyond_span;
            let ref_span = axis.scale / (denom * denom);

            assert_eq!(
                axis.encoded_of(pos).to_bits(),
                ref_enc.to_bits(),
                "enc {pos}"
            );
            assert_eq!(
                axis.source_of(pos).to_bits(),
                ref_src.to_bits(),
                "src {pos}"
            );
            assert_eq!(
                axis.source_span(pos).to_bits(),
                ref_span.to_bits(),
                "span {pos}"
            );
        }
    }

    #[test]
    fn handles_negative_fovea_and_nan_without_panicking() {
        let negative = Axis {
            center: 0.5,
            scale: 0.5,
            fovea: -0.1,
        };
        let positions = negative.encoded_positions(16, 16);
        assert_eq!(positions.len(), 16);
        for (pixel, position) in positions.iter().enumerate() {
            let source = (f32::from(u8::try_from(pixel).unwrap()) + 0.5) / 16.0;
            let expected = negative.encoded_of(source) * 16.0;
            assert_eq!(position.to_bits(), expected.to_bits(), "pixel {pixel}");
        }
        let valid = Axis::aligned(2160, 1512, 0.5, 0.15);
        assert_eq!(valid.source_span(f32::NAN), valid.scale);
    }
}
