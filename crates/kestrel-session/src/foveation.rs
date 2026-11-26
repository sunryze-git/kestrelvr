//! Fixed foveation: how small each eye's encoded picture is and where its
//! full-resolution band sits.

use kestrel_foveation::{Axis, Foveation, encoded_len};
use kestrel_proto::Fov;
use kestrel_proto::control::{Hello, Thousandths};

/// The protocol minor version from which a headset undoes the warp.
pub const SINCE_MINOR: u16 = 6;

/// The least share of the eye's width and height the session encodes. It
/// is a chosen bound: the measurements stop at 0.6 (results/foveation.md).
pub const LEAST_SHARE: Thousandths = Thousandths(500);

/// How far the full-resolution band reaches to each side of the center, as
/// a share of the eye's width and height.
pub const FOVEA: f32 = 0.15;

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
/// the band around where the view's forward direction meets the image: the
/// point the eye looks at when it looks straight ahead.
pub fn fixed(eye: (u32, u32), picture: (u32, u32), fov: &Fov) -> Foveation {
    let (left, right) = (fov.angle_left.tan(), fov.angle_right.tan());
    let (up, down) = (fov.angle_up.tan(), fov.angle_down.tan());
    let center = |before: f32, after: f32| {
        let position = before / (before - after);
        if position.is_finite() { position } else { 0.5 }
    };
    Foveation {
        x: Axis::aligned(eye.0, picture.0, center(-left, -right), FOVEA),
        y: Axis::aligned(eye.1, picture.1, center(up, down), FOVEA),
    }
}

#[cfg(test)]
mod tests {
    use kestrel_proto::ViewSize;
    use kestrel_proto::control::{
        AudioSet, Capabilities, CodecSet, FecSet, ProtocolVersion, TrackingSet,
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
        let warp = fixed(eye, picture, &symmetric);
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
        let warp = fixed(eye, picture, &left_eye);
        let expected_x = 0.95f32.tan() / (0.95f32.tan() + 0.75f32.tan());
        assert!((warp.x.center - expected_x).abs() <= 0.5 / 216.0);
        assert!(warp.y.center < 0.5);
        assert!(((warp.x.center * 216.0).round() - warp.x.center * 216.0).abs() < 1e-3);
        assert!(warp.is_valid());
    }
}
