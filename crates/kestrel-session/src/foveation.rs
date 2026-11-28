//! Foveation: how small each eye's encoded picture is and where its
//! full-resolution band sits.

use kestrel_foveation::{Axis, Foveation, encoded_len};
use kestrel_proto::Fov;
use kestrel_proto::control::{Hello, Thousandths};

/// The protocol minor version from which a headset undoes the warp.
pub const SINCE_MINOR: u16 = 6;

/// The least share of the eye's width and height the session encodes. It
/// is a chosen bound: the measurements stop at 0.6 (results/foveation.md).
pub const LEAST_SHARE: Thousandths = Thousandths(500);

/// The share to encode for a headset that sent `hello`: what it asks for,
/// or else `pc_share`, held to [`LEAST_SHARE`] and above. A headset that
/// cannot undo the warp gets the whole eye.
pub fn share(hello: &Hello, pc_share: Thousandths) -> Thousandths {
    if hello.version.minor < SINCE_MINOR {
        return Thousandths::ONE;
    }
    hello
        .foveation
        .unwrap_or(pc_share)
        .clamp(LEAST_SHARE, Thousandths::ONE)
}

/// The encoded picture's width and height for an eye of `eye` size at
/// `share`.
pub fn picture_size(eye: (u32, u32), share: Thousandths) -> (u32, u32) {
    (
        encoded_len(eye.0, share.ratio()),
        encoded_len(eye.1, share.ratio()),
    )
}

/// The warp from an eye of `eye` size to a picture of `picture` size, with
/// a band reaching `fovea` of the eye to each side of where `direction`
/// meets the eye's image. The direction is in the head's view space, -Z
/// ahead. Monado's views look along the head (`server/monado/hmd.cpp`), so
/// it is also the direction in the eye's view. The direction counts as
/// far away, so both eyes look along it and their vergence is left out.
/// [`Axis::aligned`] holds the band's center within the middle half of the
/// eye, and a band wider than its side allows is narrowed on that side.
pub fn warp(
    eye: (u32, u32),
    picture: (u32, u32),
    fov: &Fov,
    direction: [f32; 3],
    fovea: f32,
) -> Foveation {
    let [x, y] = image_position(fov, direction);
    Foveation {
        x: Axis::aligned(eye.0, picture.0, x, fovea),
        y: Axis::aligned(eye.1, picture.1, y, fovea),
    }
}

/// Where `direction` meets the image of a view with `fov`, as fractions of
/// its width and height from its left and top edge. A direction that does
/// not point ahead, or a degenerate field of view, gives the middle.
pub fn image_position(fov: &Fov, direction: [f32; 3]) -> [f32; 2] {
    let [x, y, z] = direction;
    if z >= -f32::EPSILON {
        return [0.5, 0.5];
    }
    let (left, right) = (fov.angle_left.tan(), fov.angle_right.tan());
    let (up, down) = (fov.angle_up.tan(), fov.angle_down.tan());
    let position = |from: f32, at: f32, to: f32| {
        let position = (at - from) / (to - from);
        if position.is_finite() { position } else { 0.5 }
    };
    [position(left, x / -z, right), position(up, y / -z, down)]
}

#[cfg(test)]
mod tests {
    use kestrel_proto::ViewSize;
    use kestrel_proto::control::{
        AudioSet, BlendSet, Capabilities, CodecSet, FecSet, ProtocolVersion, TrackingSet,
    };

    use super::*;

    fn hello(minor: u16, foveation: Option<Thousandths>) -> Hello {
        Hello {
            version: ProtocolVersion { major: 1, minor },
            capabilities: Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::empty(),
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            device_name: None,
            view_size: ViewSize {
                width: 2160,
                height: 2160,
            },
            refresh_rates_millihertz: Vec::new(),
            vendor_id: None,
            display_refresh_millihertz: None,
            foveation,
            codec: None,
            blend: BlendSet::empty(),
            eye_fovs: None,
            ipd_micrometers: None,
        }
    }

    #[test]
    fn the_headset_chooses_within_the_least_share() {
        let pc = Thousandths(800);
        assert_eq!(share(&hello(6, None), pc), pc);
        assert_eq!(
            share(&hello(6, Some(Thousandths(650))), pc),
            Thousandths(650)
        );
        assert_eq!(
            share(&hello(6, Some(Thousandths(1000))), pc),
            Thousandths::ONE
        );
        assert_eq!(share(&hello(6, Some(Thousandths(100))), pc), LEAST_SHARE);
        assert_eq!(
            share(&hello(6, Some(Thousandths(1500))), pc),
            Thousandths::ONE
        );
    }

    #[test]
    fn a_headset_before_protocol_1_6_gets_the_whole_eye() {
        let asked = Some(Thousandths(650));
        assert_eq!(share(&hello(5, asked), Thousandths(800)), Thousandths::ONE);
        assert_eq!(picture_size((2160, 2160), Thousandths::ONE), (2160, 2160));
    }

    const AHEAD: [f32; 3] = [0.0, 0.0, -1.0];

    #[test]
    fn the_band_sits_where_the_view_looks_straight_ahead() {
        let eye = (2160, 2160);
        let picture = picture_size(eye, Thousandths(700));
        assert_eq!(picture, (1512, 1512));
        let symmetric = Fov {
            angle_left: -0.8,
            angle_right: 0.8,
            angle_up: 0.8,
            angle_down: -0.8,
        };
        let warp = warp(eye, picture, &symmetric, AHEAD, 0.15);
        assert!((warp.x.center - 0.5).abs() < f32::EPSILON);
        assert!((warp.y.center - 0.5).abs() < f32::EPSILON);
        // Wider to the left than to the right, and lower than up: the band
        // moves right and up, to the pixel grid both images share
        // (216 = gcd(2160, 1512)).
        let left_eye = Fov {
            angle_left: -0.95,
            angle_right: 0.75,
            angle_up: 0.8,
            angle_down: -0.9,
        };
        let warp = super::warp(eye, picture, &left_eye, AHEAD, 0.15);
        let expected_x = 0.95f32.tan() / (0.95f32.tan() + 0.75f32.tan());
        assert!((warp.x.center - expected_x).abs() <= 0.5 / 216.0);
        assert!(warp.y.center < 0.5);
        assert!(((warp.x.center * 216.0).round() - warp.x.center * 216.0).abs() < 1e-3);
        assert!(warp.is_valid());
    }

    /// Where a direction `right` and `up` radians from straight ahead meets
    /// an image spanning `left` to `right` and `up` to `down` tangents.
    fn expected(fov: &Fov, [right, up]: [f32; 2]) -> [f32; 2] {
        let (x, y) = (right.tan(), up.tan() / right.cos());
        [
            (x - fov.angle_left.tan()) / (fov.angle_right.tan() - fov.angle_left.tan()),
            (fov.angle_up.tan() - y) / (fov.angle_up.tan() - fov.angle_down.tan()),
        ]
    }

    #[test]
    fn a_gaze_meets_each_eyes_image_through_its_own_field_of_view() {
        let left_eye = Fov {
            angle_left: -0.95,
            angle_right: 0.75,
            angle_up: 0.8,
            angle_down: -0.9,
        };
        let right_eye = Fov {
            angle_left: -0.75,
            angle_right: 0.95,
            ..left_eye
        };
        let looked = [0.2, -0.1];
        let direction = crate::gaze::direction_of(looked);
        for fov in [left_eye, right_eye] {
            let [x, y] = image_position(&fov, direction);
            let [expected_x, expected_y] = expected(&fov, looked);
            assert!((x - expected_x).abs() < 1e-5, "{x} {expected_x}");
            assert!((y - expected_y).abs() < 1e-5, "{y} {expected_y}");
        }
        // The same gaze lies further right in the left eye's image, which
        // reaches further left.
        assert!(image_position(&left_eye, direction)[0] > image_position(&right_eye, direction)[0]);
        assert_eq!(image_position(&left_eye, [0.0, 0.0, 1.0]), [0.5, 0.5]);
    }

    #[test]
    fn the_band_stays_inside_the_eye_however_far_the_gaze_goes() {
        let eye = (2160, 2160);
        let picture = picture_size(eye, Thousandths(800));
        let fov = Fov {
            angle_left: -0.87,
            angle_right: 0.87,
            angle_up: 0.87,
            angle_down: -0.87,
        };
        let far_right_and_down = crate::gaze::direction_of([1.2, -1.2]);
        let warp = warp(eye, picture, &fov, far_right_and_down, 0.2);
        assert!((warp.x.center - 0.75).abs() < 0.01 && (warp.y.center - 0.75).abs() < 0.01);
        for axis in [warp.x, warp.y] {
            let [before, after] = axis.sides();
            assert!(axis.center - before.fovea >= 0.0 && axis.center + after.fovea <= 1.0);
            // The short side keeps at most half of its encoded length.
            assert!(after.fovea <= 0.5 * axis.scale * (1.0 - axis.center) + 1e-6);
            assert!((before.fovea - 0.2).abs() < 1e-6);
        }
        assert!(warp.is_valid());
    }
}
