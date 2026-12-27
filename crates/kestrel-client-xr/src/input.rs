//! Head, controller, hand and eye tracking from OpenXR.

use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kestrel_client_core::PoseSource;
use kestrel_proto::input::{
    Buttons, ControllerInput, ControllerPose, EyeGaze, Haptics, HeadPose, InputRecord,
};
use kestrel_proto::{Hand, Pose, PoseFlags, Velocity};
use openxr as xr;

use super::hands::HandTrackers;
use super::{Call as _, Error};

/// Oculus Touch bindings of each button, on the left and the right hand.
/// The Steam Frame's controllers emulate this profile by default
/// (architecture.md section 9).
const BUTTONS: [(&str, &str, Buttons, [Option<&str>; 2]); 9] = [
    (
        "primary_click",
        "A or X",
        Buttons::PRIMARY_CLICK,
        [Some("x/click"), Some("a/click")],
    ),
    (
        "primary_touch",
        "A or X touch",
        Buttons::PRIMARY_TOUCH,
        [Some("x/touch"), Some("a/touch")],
    ),
    (
        "secondary_click",
        "B or Y",
        Buttons::SECONDARY_CLICK,
        [Some("y/click"), Some("b/click")],
    ),
    (
        "secondary_touch",
        "B or Y touch",
        Buttons::SECONDARY_TOUCH,
        [Some("y/touch"), Some("b/touch")],
    ),
    (
        "menu_click",
        "Menu",
        Buttons::MENU_CLICK,
        [Some("menu/click"), None],
    ),
    (
        "thumbstick_click",
        "Thumbstick click",
        Buttons::THUMBSTICK_CLICK,
        [Some("thumbstick/click"); 2],
    ),
    (
        "thumbstick_touch",
        "Thumbstick touch",
        Buttons::THUMBSTICK_TOUCH,
        [Some("thumbstick/touch"); 2],
    ),
    (
        "trigger_touch",
        "Trigger touch",
        Buttons::TRIGGER_TOUCH,
        [Some("trigger/touch"); 2],
    ),
    (
        "thumbrest_touch",
        "Thumbrest touch",
        Buttons::THUMBREST_TOUCH,
        [Some("thumbrest/touch"); 2],
    ),
];

const HAND_PATHS: [&str; 2] = ["/user/hand/left", "/user/hand/right"];

/// Locates the head and controllers in the session's reference space, the
/// gaze in the head's view space and the hand joints in each controller's grip
/// space.
pub struct XrPoses {
    session: xr::Session<xr::Vulkan>,
    space: xr::Space,
    view: xr::Space,
    set: xr::ActionSet,
    controllers: Controllers,
    eyes: Option<Eyes>,
    hands: Option<HandTrackers>,
    /// Whether the session has input focus, which the sink follows. SteamVR
    /// 2.19.5 returns hand joints far out of place before focus while
    /// flagging them valid (results/frame-hand-tracking.md).
    focused: Arc<AtomicBool>,
}

/// The gaze pose of `XR_EXT_eye_gaze_interaction`.
struct Eyes {
    gaze: xr::Action<xr::Posef>,
    space: xr::Space,
}

struct Controllers {
    grip: xr::Action<xr::Posef>,
    trigger: xr::Action<f32>,
    squeeze: xr::Action<f32>,
    thumbstick: xr::Action<xr::Vector2f>,
    buttons: Vec<(xr::Action<bool>, Buttons)>,
    haptic: xr::Action<xr::Haptic>,
    hands: [HandSpaces; 2],
}

struct HandSpaces {
    hand: Hand,
    path: xr::Path,
    grip: xr::Space,
    aim: xr::Space,
}

impl XrPoses {
    /// Creates the controller actions, suggests bindings for the Oculus
    /// Touch and Khronos simple controller profiles and, with `eye_gaze`,
    /// for the eye gaze profile, and attaches them to `session`. With
    /// `hand_tracking` it also creates a hand tracker per controller, which
    /// it reads while `focused` holds. `space` is the reference space poses
    /// are located in.
    pub(crate) fn new(
        instance: &xr::Instance,
        session: &xr::Session<xr::Vulkan>,
        space: xr::Space,
        eye_gaze: bool,
        hand_tracking: bool,
        focused: Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        let view = session
            .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
            .call("xrCreateReferenceSpace")?;
        let set = instance
            .create_action_set("kestrel", "KestrelVR", 0)
            .call("xrCreateActionSet")?;
        let controllers = Controllers::new(instance, session, &set)?;
        let eyes = if eye_gaze {
            Eyes::new(instance, session, &set)
                .inspect_err(|error| tracing::warn!("eye tracking is off: {error}"))
                .ok()
        } else {
            None
        };
        let hands = if hand_tracking {
            HandTrackers::new(session)
                .inspect_err(|result| {
                    tracing::warn!(
                        "finger tracking is off: xrCreateHandTrackerEXT failed: XR_{result:?}"
                    );
                })
                .ok()
        } else {
            None
        };
        session
            .attach_action_sets(&[&set])
            .call("xrAttachSessionActionSets")?;
        Ok(Self {
            session: session.clone(),
            space,
            view,
            set,
            controllers,
            eyes,
            hands,
            focused,
        })
    }

    /// Whether the gaze is asked of the runtime.
    pub(crate) fn has_eye_gaze(&self) -> bool {
        self.eyes.is_some()
    }

    /// Whether the hand joints are asked of the runtime.
    pub(crate) fn has_hand_joints(&self) -> bool {
        self.hands.is_some()
    }

    fn try_sample(&mut self, time: i64, records: &mut Vec<InputRecord>) -> Result<(), Error> {
        let at = xr::Time::from_nanos(time);
        let (location, flags, velocity) = locate_moving(&self.view, &self.space, at)?;
        records.push(InputRecord::HeadPose(HeadPose {
            time,
            flags,
            pose: to_pose(location.pose),
            velocity,
        }));

        let controllers = &self.controllers;
        self.session
            .sync_actions(&[xr::ActiveActionSet::new(&self.set)])
            .call("xrSyncActions")?;
        if let Some(eyes) = &self.eyes
            && let Some(gaze) = eyes.sample(&self.session, &self.view, time)?
        {
            records.push(InputRecord::EyeGaze(gaze));
        }
        let focused = self.focused.load(Ordering::Relaxed);
        for hand in &controllers.hands {
            let grip_active = controllers
                .grip
                .is_active(&self.session, hand.path)
                .call("xrGetActionStatePose")?;
            if let Some(hands) = &mut self.hands {
                records.extend(
                    hands
                        .record(
                            self.session.instance(),
                            hand.hand,
                            &hand.grip,
                            time,
                            focused && grip_active,
                        )
                        .map(InputRecord::HandJoints),
                );
            }
            if !grip_active {
                continue;
            }
            let (grip, flags, velocity) = locate_moving(&hand.grip, &self.space, at)?;
            let aim = hand.aim.locate(&self.space, at).call("xrLocateSpace")?;
            records.push(InputRecord::ControllerPose(ControllerPose {
                time,
                hand: hand.hand,
                flags,
                grip: to_pose(grip.pose),
                aim: to_pose(aim.pose),
                velocity,
            }));
            records.push(InputRecord::ControllerInput(controllers.input(
                &self.session,
                hand,
                time,
            )?));
        }
        Ok(())
    }
}

impl std::fmt::Debug for XrPoses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XrPoses").finish_non_exhaustive()
    }
}

impl PoseSource for XrPoses {
    fn sample(&mut self, time: i64, records: &mut Vec<InputRecord>) {
        if let Err(error) = self.try_sample(time, records) {
            tracing::debug!("tracking not sampled: {error}");
        }
    }

    fn haptics(&mut self, haptics: &Haptics) {
        if let Err(error) = self.controllers.vibrate(&self.session, haptics) {
            tracing::warn!("controller vibration not applied: {error}");
        }
    }
}

impl Eyes {
    /// Creates the gaze action in `set`, suggests its binding and creates
    /// its space, which needs no subaction path.
    fn new(
        instance: &xr::Instance,
        session: &xr::Session<xr::Vulkan>,
        set: &xr::ActionSet,
    ) -> Result<Self, Error> {
        let path = |string: &str| instance.string_to_path(string).call("xrStringToPath");
        let gaze = set
            .create_action::<xr::Posef>("eye_gaze", "Eye gaze", &[])
            .call("xrCreateAction")?;
        instance
            .suggest_interaction_profile_bindings(
                path("/interaction_profiles/ext/eye_gaze_interaction")?,
                &[xr::Binding::new(
                    &gaze,
                    path("/user/eyes_ext/input/gaze_ext/pose")?,
                )],
            )
            .call("xrSuggestInteractionProfileBindings")?;
        let space = gaze
            .create_space(session, xr::Path::NULL, xr::Posef::IDENTITY)
            .call("xrCreateActionSpace")?;
        Ok(Self { gaze, space })
    }

    /// The gaze at `time` in `view`, or `None` while the action is not
    /// active, such as without input focus.
    fn sample(
        &self,
        session: &xr::Session<xr::Vulkan>,
        view: &xr::Space,
        time: i64,
    ) -> Result<Option<EyeGaze>, Error> {
        if !self
            .gaze
            .is_active(session, xr::Path::NULL)
            .call("xrGetActionStatePose")?
        {
            return Ok(None);
        }
        let location = self
            .space
            .locate(view, xr::Time::from_nanos(time))
            .call("xrLocateSpace")?;
        Ok(Some(gaze_record(&location, time)))
    }
}

/// The gaze record of `location`, the gaze pose in the view space. The
/// pose looks along its -Z axis.
fn gaze_record(location: &xr::SpaceLocation, time: i64) -> EyeGaze {
    let orientation_bits = (xr::SpaceLocationFlags::ORIENTATION_VALID
        | xr::SpaceLocationFlags::ORIENTATION_TRACKED)
        .into_raw();
    let bits = location.location_flags.into_raw() & orientation_bits;
    let xr::Quaternionf { x, y, z, w } = location.pose.orientation;
    EyeGaze {
        time,
        flags: PoseFlags::from_bits_truncate(u8::try_from(bits).unwrap_or_default()),
        direction: [
            -2.0 * (x * z + w * y),
            -2.0 * (y * z - w * x),
            -(1.0 - 2.0 * (x * x + y * y)),
        ],
    }
}

impl Controllers {
    /// Creates the controller actions in `set`, suggests their bindings and
    /// creates the hands' spaces.
    fn new(
        instance: &xr::Instance,
        session: &xr::Session<xr::Vulkan>,
        set: &xr::ActionSet,
    ) -> Result<Self, Error> {
        let path = |string: &str| instance.string_to_path(string).call("xrStringToPath");
        let hand_paths = [path(HAND_PATHS[0])?, path(HAND_PATHS[1])?];
        let grip = set
            .create_action::<xr::Posef>("grip_pose", "Grip pose", &hand_paths)
            .call("xrCreateAction")?;
        let aim = set
            .create_action::<xr::Posef>("aim_pose", "Aim pose", &hand_paths)
            .call("xrCreateAction")?;
        let trigger = set
            .create_action::<f32>("trigger", "Trigger", &hand_paths)
            .call("xrCreateAction")?;
        let squeeze = set
            .create_action::<f32>("squeeze", "Squeeze", &hand_paths)
            .call("xrCreateAction")?;
        let thumbstick = set
            .create_action::<xr::Vector2f>("thumbstick", "Thumbstick", &hand_paths)
            .call("xrCreateAction")?;
        let haptic = set
            .create_action::<xr::Haptic>("haptic", "Vibration", &hand_paths)
            .call("xrCreateAction")?;
        let buttons = BUTTONS
            .iter()
            .map(|&(name, localized, bit, _)| {
                set.create_action::<bool>(name, localized, &hand_paths)
                    .call("xrCreateAction")
                    .map(|action| (action, bit))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let mut touch = Vec::new();
        let mut simple = Vec::new();
        for hand in HAND_PATHS {
            let input = |name: &str| path(&format!("{hand}/input/{name}"));
            touch.push(xr::Binding::new(&grip, input("grip/pose")?));
            touch.push(xr::Binding::new(&aim, input("aim/pose")?));
            touch.push(xr::Binding::new(&trigger, input("trigger/value")?));
            touch.push(xr::Binding::new(&squeeze, input("squeeze/value")?));
            touch.push(xr::Binding::new(&thumbstick, input("thumbstick")?));
            simple.push(xr::Binding::new(&grip, input("grip/pose")?));
            simple.push(xr::Binding::new(&aim, input("aim/pose")?));
            simple.push(xr::Binding::new(&trigger, input("select/click")?));
            let output = path(&format!("{hand}/output/haptic"))?;
            touch.push(xr::Binding::new(&haptic, output));
            simple.push(xr::Binding::new(&haptic, output));
        }
        for ((action, _), (_, _, _, sources)) in buttons.iter().zip(BUTTONS) {
            for (hand, source) in HAND_PATHS.iter().zip(sources) {
                if let Some(source) = source {
                    touch.push(xr::Binding::new(
                        action,
                        path(&format!("{hand}/input/{source}"))?,
                    ));
                }
            }
        }
        if let Some((menu, _)) = buttons.iter().find(|(_, bit)| *bit == Buttons::MENU_CLICK) {
            for hand in HAND_PATHS {
                simple.push(xr::Binding::new(
                    menu,
                    path(&format!("{hand}/input/menu/click"))?,
                ));
            }
        }
        for (profile, bindings) in [
            ("/interaction_profiles/oculus/touch_controller", &touch),
            ("/interaction_profiles/khr/simple_controller", &simple),
        ] {
            instance
                .suggest_interaction_profile_bindings(path(profile)?, bindings)
                .call("xrSuggestInteractionProfileBindings")?;
        }

        let hand_spaces = |index: usize| -> Result<HandSpaces, Error> {
            let path = hand_paths[index];
            Ok(HandSpaces {
                hand: if index == 0 { Hand::Left } else { Hand::Right },
                path,
                grip: grip
                    .create_space(session, path, xr::Posef::IDENTITY)
                    .call("xrCreateActionSpace")?,
                aim: aim
                    .create_space(session, path, xr::Posef::IDENTITY)
                    .call("xrCreateActionSpace")?,
            })
        };
        let hands = [hand_spaces(0)?, hand_spaces(1)?];
        Ok(Self {
            grip,
            trigger,
            squeeze,
            thumbstick,
            buttons,
            haptic,
            hands,
        })
    }

    /// Starts or stops a vibration with `xrApplyHapticFeedback` or
    /// `xrStopHapticFeedback`, and logs the call's result at debug level.
    /// The runtime ignores vibrations while the session is not focused and
    /// says so with `XR_SESSION_NOT_FOCUSED`.
    fn vibrate(&self, session: &xr::Session<xr::Vulkan>, haptics: &Haptics) -> Result<(), Error> {
        let hand = &self.hands[haptics.hand as usize];
        let info = xr::sys::HapticActionInfo {
            ty: xr::sys::HapticActionInfo::TYPE,
            next: ptr::null(),
            action: self.haptic.as_raw(),
            subaction_path: hand.path,
        };
        let fp = session.instance().fp();
        let (call, result) = match Vibration::from(haptics) {
            Vibration::Stop => {
                // SAFETY: the session and the action belong to one instance, and `info` is a
                // valid `XrHapticActionInfo` for the duration of the call.
                let result =
                    unsafe { (fp.stop_haptic_feedback)(session.as_raw(), &raw const info) };
                ("xrStopHapticFeedback", result)
            }
            Vibration::Apply(vibration) => {
                let vibration = xr::sys::HapticVibration {
                    ty: xr::sys::HapticVibration::TYPE,
                    next: ptr::null(),
                    duration: vibration.duration,
                    frequency: vibration.frequency_hz,
                    amplitude: vibration.amplitude,
                };
                // SAFETY: as above, and `vibration` is a valid `XrHapticVibration`, which
                // starts with the `XrHapticBaseHeader` the call takes.
                let result = unsafe {
                    (fp.apply_haptic_feedback)(
                        session.as_raw(),
                        &raw const info,
                        ptr::from_ref(&vibration).cast(),
                    )
                };
                ("xrApplyHapticFeedback", result)
            }
        };
        tracing::debug!("{call} {haptics:?}: XR_{result:?}");
        if result.into_raw() < 0 {
            return Err(Error::OpenXr { call, result });
        }
        Ok(())
    }

    fn input(
        &self,
        session: &xr::Session<xr::Vulkan>,
        hand: &HandSpaces,
        time: i64,
    ) -> Result<ControllerInput, Error> {
        let mut buttons = Buttons::empty();
        for (action, bit) in &self.buttons {
            if action
                .state(session, hand.path)
                .call("xrGetActionStateBoolean")?
                .current_state
            {
                buttons |= *bit;
            }
        }
        let value = |action: &xr::Action<f32>| {
            action
                .state(session, hand.path)
                .call("xrGetActionStateFloat")
                .map(|state| state.current_state)
        };
        let thumbstick = self
            .thumbstick
            .state(session, hand.path)
            .call("xrGetActionStateVector2f")?
            .current_state;
        Ok(ControllerInput {
            time,
            hand: hand.hand,
            buttons,
            trigger: value(&self.trigger)?,
            squeeze: value(&self.squeeze)?,
            thumbstick: [thumbstick.x, thumbstick.y],
        })
    }
}

/// What a haptics record asks of the runtime (protocol.md section 6).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Vibration {
    Stop,
    Apply(VibrationParameters),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct VibrationParameters {
    duration: xr::Duration,
    /// 0 is `XR_FREQUENCY_UNSPECIFIED`.
    frequency_hz: f32,
    amplitude: f32,
}

impl From<&Haptics> for Vibration {
    fn from(haptics: &Haptics) -> Self {
        let duration = match haptics.duration_ns {
            0 => return Self::Stop,
            ..0 => xr::Duration::MIN_HAPTIC,
            ns => xr::Duration::from_nanos(ns),
        };
        Self::Apply(VibrationParameters {
            duration,
            frequency_hz: haptics.frequency_hz.max(0.0),
            amplitude: if haptics.amplitude.is_finite() {
                haptics.amplitude.clamp(0.0, 1.0)
            } else {
                0.0
            },
        })
    }
}

/// Time between the two poses a velocity is taken from.
const VELOCITY_SPAN_NS: i64 = 10_000_000;

/// Locates `space` in `base` at `at`, with velocities taken from the
/// runtime's poses at `at` and `VELOCITY_SPAN_NS` earlier. SteamVR 2.19.4 on
/// the Steam Frame reports controller angular velocities turned about 42
/// degrees around the vertical axis from its poses and about 25 ms behind
/// them, which tilts a fast roll into pitch once Monado predicts with it.
fn locate_moving(
    space: &xr::Space,
    base: &xr::Space,
    at: xr::Time,
) -> Result<(xr::SpaceLocation, PoseFlags, Velocity), Error> {
    let now = space.locate(base, at).call("xrLocateSpace")?;
    let before = space
        .locate(base, xr::Time::from_nanos(at.as_nanos() - VELOCITY_SPAN_NS))
        .call("xrLocateSpace")?;
    let (flags, velocity) = velocity_between(&before, &now, VELOCITY_SPAN_NS);
    Ok((now, flags, velocity))
}

/// Pose flags of `now`, and the linear and angular velocity that move
/// `before` to `now` in `span_ns`, valid where both poses are valid.
fn velocity_between(
    before: &xr::SpaceLocation,
    now: &xr::SpaceLocation,
    span_ns: i64,
) -> (PoseFlags, Velocity) {
    let location = now.location_flags.into_raw() & 0xf;
    let mut flags = PoseFlags::from_bits_truncate(u8::try_from(location).unwrap_or_default());
    let both = |flag: xr::SpaceLocationFlags| {
        before.location_flags.contains(flag) && now.location_flags.contains(flag)
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "a span of milliseconds fits an f32"
    )]
    let seconds = span_ns as f32 / 1e9;
    let mut velocity = Velocity::default();
    if both(xr::SpaceLocationFlags::POSITION_VALID) {
        let (a, b) = (before.pose.position, now.pose.position);
        velocity.linear = [
            (b.x - a.x) / seconds,
            (b.y - a.y) / seconds,
            (b.z - a.z) / seconds,
        ];
        flags |= PoseFlags::LINEAR_VELOCITY_VALID;
    }
    if both(xr::SpaceLocationFlags::ORIENTATION_VALID) {
        let turn = rotation_between(before.pose.orientation, now.pose.orientation);
        velocity.angular = turn.map(|component| component / seconds);
        flags |= PoseFlags::ANGULAR_VELOCITY_VALID;
    }
    (flags, velocity)
}

/// The rotation from `from` to `to` in the base space, as an axis scaled by
/// its angle in radians, the short way round.
fn rotation_between(from: xr::Quaternionf, to: xr::Quaternionf) -> [f32; 3] {
    // to * from⁻¹, with from⁻¹ the conjugate of a unit quaternion.
    let (a, b) = (
        to,
        xr::Quaternionf {
            x: -from.x,
            y: -from.y,
            z: -from.z,
            w: from.w,
        },
    );
    let mut delta = [
        a.w * b.x + a.x * b.w + a.y * b.z - a.z * b.y,
        a.w * b.y - a.x * b.z + a.y * b.w + a.z * b.x,
        a.w * b.z + a.x * b.y - a.y * b.x + a.z * b.w,
        a.w * b.w - a.x * b.x - a.y * b.y - a.z * b.z,
    ];
    if delta[3] < 0.0 {
        delta = delta.map(|component| -component);
    }
    let sin_half = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
    if sin_half < f32::EPSILON {
        return [0.0; 3];
    }
    let angle = 2.0 * sin_half.atan2(delta[3]);
    [delta[0], delta[1], delta[2]].map(|component| component / sin_half * angle)
}

pub(crate) fn to_pose(pose: xr::Posef) -> Pose {
    let xr::Quaternionf { x, y, z, w } = pose.orientation;
    let xr::Vector3f {
        x: px,
        y: py,
        z: pz,
    } = pose.position;
    Pose {
        orientation: [x, y, z, w],
        position: [px, py, pz],
    }
}

pub(crate) fn to_posef(pose: &Pose) -> xr::Posef {
    let [x, y, z, w] = pose.orientation;
    let [px, py, pz] = pose.position;
    xr::Posef {
        orientation: xr::Quaternionf { x, y, z, w },
        position: xr::Vector3f {
            x: px,
            y: py,
            z: pz,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(flags: xr::SpaceLocationFlags, turn_y: f32, x: f32) -> xr::SpaceLocation {
        let half = turn_y / 2.0;
        xr::SpaceLocation {
            location_flags: flags,
            pose: xr::Posef {
                orientation: xr::Quaternionf {
                    x: 0.0,
                    y: half.sin(),
                    z: 0.0,
                    w: half.cos(),
                },
                position: xr::Vector3f { x, y: 1.5, z: 0.0 },
            },
        }
    }

    #[test]
    fn velocity_comes_from_the_two_poses() {
        let valid = xr::SpaceLocationFlags::ORIENTATION_VALID
            | xr::SpaceLocationFlags::POSITION_VALID
            | xr::SpaceLocationFlags::ORIENTATION_TRACKED;
        let before = location(valid, 0.3, 0.2);
        let now = location(valid, 0.32, 0.21);
        let (flags, velocity) = velocity_between(&before, &now, 10_000_000);
        assert_eq!(
            flags,
            PoseFlags::ORIENTATION_VALID
                | PoseFlags::POSITION_VALID
                | PoseFlags::ORIENTATION_TRACKED
                | PoseFlags::LINEAR_VELOCITY_VALID
                | PoseFlags::ANGULAR_VELOCITY_VALID
        );
        let [lx, ly, lz] = velocity.linear;
        assert!((lx - 1.0).abs() < 1e-3 && ly.abs() < 1e-3 && lz.abs() < 1e-3);
        let [ax, ay, az] = velocity.angular;
        assert!(ax.abs() < 1e-3 && (ay - 2.0).abs() < 1e-2 && az.abs() < 1e-3);
    }

    #[test]
    fn velocity_is_left_out_where_a_pose_is_not_valid() {
        let before = location(xr::SpaceLocationFlags::ORIENTATION_VALID, 0.0, 0.0);
        let now = location(
            xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID,
            0.1,
            1.0,
        );
        let (flags, velocity) = velocity_between(&before, &now, 10_000_000);
        assert_eq!(
            flags,
            PoseFlags::ORIENTATION_VALID
                | PoseFlags::POSITION_VALID
                | PoseFlags::ANGULAR_VELOCITY_VALID
        );
        assert_eq!(velocity.linear, [0.0; 3]);
    }

    #[test]
    fn rotation_takes_the_short_way_round() {
        let quarter = |angle: f32| xr::Quaternionf {
            x: 0.0,
            y: 0.0,
            z: (angle / 2.0).sin(),
            w: (angle / 2.0).cos(),
        };
        // 350 degrees to 10 degrees is +20 degrees, not -340.
        let [_, _, z] = rotation_between(quarter(350f32.to_radians()), quarter(10f32.to_radians()));
        assert!((z - 20f32.to_radians()).abs() < 1e-4);
    }

    #[test]
    fn haptics_records_follow_openxr() {
        let record = |duration_ns, frequency_hz, amplitude| {
            Vibration::from(&Haptics {
                hand: Hand::Left,
                duration_ns,
                frequency_hz,
                amplitude,
            })
        };
        assert_eq!(record(0, 160.0, 1.0), Vibration::Stop);
        assert_eq!(
            record(-1, 0.0, 0.5),
            Vibration::Apply(VibrationParameters {
                duration: xr::Duration::MIN_HAPTIC,
                frequency_hz: 0.0,
                amplitude: 0.5,
            })
        );
        assert_eq!(
            record(-7, 0.0, 0.5),
            record(-1, 0.0, 0.5),
            "any negative duration is the runtime's shortest"
        );
        assert_eq!(
            record(20_000_000, 160.0, 1.5),
            Vibration::Apply(VibrationParameters {
                duration: xr::Duration::from_nanos(20_000_000),
                frequency_hz: 160.0,
                amplitude: 1.0,
            })
        );
        for amplitude in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(
                record(20_000_000, 160.0, amplitude),
                record(20_000_000, 160.0, 0.0),
                "a non-finite amplitude is silent"
            );
        }
    }

    #[test]
    fn the_gaze_looks_along_its_poses_minus_z_with_its_orientation_flags() {
        let all = xr::SpaceLocationFlags::ORIENTATION_VALID
            | xr::SpaceLocationFlags::ORIENTATION_TRACKED
            | xr::SpaceLocationFlags::POSITION_VALID;
        let gaze = gaze_record(&location(all, 0.3, 0.0), 7);
        assert_eq!(gaze.time, 7);
        assert_eq!(
            gaze.flags,
            PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED
        );
        assert!(gaze.is_tracked());
        let expected = [-0.3f32.sin(), 0.0, -0.3f32.cos()];
        for (actual, expected) in gaze.direction.iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-6, "{:?}", gaze.direction);
        }
        let untracked = gaze_record(
            &location(xr::SpaceLocationFlags::ORIENTATION_VALID, 0.0, 0.0),
            7,
        );
        assert!(!untracked.is_tracked());
    }

    #[test]
    fn poses_round_trip() {
        let pose = Pose {
            orientation: [0.1, 0.2, 0.3, 0.9],
            position: [1.0, 1.6, -2.0],
        };
        assert_eq!(to_pose(to_posef(&pose)), pose);
    }
}
