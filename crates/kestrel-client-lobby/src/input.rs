//! Controller input for the lobby: where the aim rays meet the panel,
//! which hand owns the pointer, and the egui events, scrolling, menu
//! presses and moves of the panel that follow.

use std::f32::consts::FRAC_PI_4;
use std::ops::RangeInclusive;
use std::time::Duration;

use egui::{Event, Modifiers, PointerButton, Pos2, Rect, Vec2};
use kestrel_proto::input::{Buttons, InputRecord};
use kestrel_proto::{Hand, Pose, PoseFlags};

/// A trigger or grip presses above this value and releases below
/// [`RELEASE`], so one resting near a value does not press repeatedly.
const PRESS: f32 = 0.7;
const RELEASE: f32 = 0.3;
/// Trigger value below which the pointer counts as aimed. The controller
/// starts to tilt as the trigger travels, so a press lands where the pointer
/// was when the pull began.
const TRIGGER_AIMED: f32 = 0.1;

/// Thumbstick deflection below this does not scroll or move the panel.
const SCROLL_DEAD_ZONE: f32 = 0.25;

/// Points the content moves per second with the thumbstick pushed fully.
const SCROLL_SPEED: f32 = 1400.0;

/// Metres per second a held panel moves along the ray with the thumbstick
/// pushed fully.
const PUSH_SPEED: f32 = 1.0;

/// How near and far along the ray the thumbstick moves a held panel, in
/// metres.
const HOLD_DISTANCE_M: RangeInclusive<f32> = 0.5..=4.0;

/// The most a moved panel tilts up or down to face the head.
const MAX_PITCH: f32 = FRAC_PI_4;

/// Rounds of turning a held panel to the head and moving its centre to
/// keep the held point on the ray. Each round shrinks the error by about
/// the held point's distance from the centre over the head's.
const FACING_ROUNDS: usize = 8;

/// Rays closer to parallel with the quad than this miss it.
const MIN_APPROACH: f32 = 1e-4;

/// How far the ray reaches when it misses the panel, in metres.
const RAY_REACH_M: f32 = 0.6;

/// The aim ray's width in metres.
const RAY_WIDTH_M: f32 = 0.004;

/// Where the quad is and how big, in the reference space and in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadPlacement {
    /// Centre and orientation. The image faces +Z, with +X to its right
    /// and +Y up, as `XrCompositionLayerQuad` shows it.
    pub pose: Pose,
    /// Width and height in metres.
    pub size_m: [f32; 2],
    /// Width and height in points.
    pub size_points: Vec2,
    /// The part of the quad that has something drawn on it, in points. The
    /// grip holds the quad only there.
    pub drawn: Rect,
}

impl QuadPlacement {
    /// Where a ray along -Z of `aim`, the direction of an OpenXR aim pose,
    /// meets the plane of the quad's front face, in points, and how far
    /// along the ray that is in metres. `None` if it starts behind the quad
    /// or points away from it. Points outside the quad are returned as
    /// well.
    #[must_use]
    pub fn hit(&self, aim: &Pose) -> Option<(Pos2, f32)> {
        let inverse = conjugate(self.pose.orientation);
        let origin = rotate(inverse, sub(aim.position, self.pose.position));
        let direction = rotate(inverse, rotate(aim.orientation, [0.0, 0.0, -1.0]));
        if origin[2] <= 0.0 || direction[2] > -MIN_APPROACH {
            return None;
        }
        let distance = -origin[2] / direction[2];
        let x = origin[0] + distance * direction[0];
        let y = origin[1] + distance * direction[1];
        Some((self.point(x, y), distance))
    }

    /// The point in points at `x` metres right and `y` metres up of the
    /// quad's centre.
    fn point(&self, x: f32, y: f32) -> Pos2 {
        let [width, height] = self.size_m;
        Pos2::new(
            (x / width + 0.5) * self.size_points.x,
            (0.5 - y / height) * self.size_points.y,
        )
    }

    /// How far `point`, in points, is right of and above the quad's centre,
    /// in metres.
    fn metres(&self, point: Pos2) -> [f32; 2] {
        let [width, height] = self.size_m;
        [
            (point.x / self.size_points.x - 0.5) * width,
            (0.5 - point.y / self.size_points.y) * height,
        ]
    }

    /// The aim pose of a ray that starts `distance` metres in front of the
    /// quad at `from`, given in points, and points at `to` on the quad.
    /// Scripted input uses it in place of a controller.
    #[must_use]
    pub fn ray_between(&self, from: Pos2, distance: f32, to: Pos2) -> Pose {
        let on_quad = |point: Pos2, z: f32| {
            let [x, y] = self.metres(point);
            add(rotate(self.pose.orientation, [x, y, z]), self.pose.position)
        };
        let start = on_quad(from, distance);
        let end = on_quad(to, 0.0);
        Pose {
            orientation: looking_along(sub(end, start)),
            position: start,
        }
    }

    fn contains(&self, point: Pos2) -> bool {
        (0.0..=self.size_points.x).contains(&point.x)
            && (0.0..=self.size_points.y).contains(&point.y)
    }
}

/// One controller's state, as the lobby uses it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HandInput {
    /// The aim pose, or `None` while the controller is not tracked.
    pub aim: Option<Pose>,
    /// 0 to 1.
    pub trigger: f32,
    /// The grip, 0 to 1.
    pub squeeze: f32,
    /// x and y, each -1 to 1, with +y pushed away.
    pub thumbstick: [f32; 2],
    pub menu: bool,
}

/// The head and both controllers, left first.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ControllerState {
    /// The head pose, or `None` while it is not tracked.
    pub head: Option<Pose>,
    pub hands: [HandInput; 2],
}

impl ControllerState {
    /// The state in one sample of the pose source.
    #[must_use]
    pub fn from_records(records: &[InputRecord]) -> Self {
        let valid = PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID;
        let mut state = Self::default();
        for record in records {
            match record {
                InputRecord::HeadPose(head) if head.flags.contains(valid) => {
                    state.head = Some(head.pose);
                }
                InputRecord::ControllerPose(pose) if pose.flags.contains(valid) => {
                    state.hands[pose.hand as usize].aim = Some(pose.aim);
                }
                InputRecord::ControllerInput(input) => {
                    let hand = &mut state.hands[input.hand as usize];
                    hand.trigger = input.trigger;
                    hand.squeeze = input.squeeze;
                    hand.thumbstick = input.thumbstick;
                    hand.menu = input.buttons.contains(Buttons::MENU_CLICK);
                }
                _ => {}
            }
        }
        state
    }
}

/// What one frame of controller input does to the lobby.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Routed {
    /// Pointer events for egui.
    pub events: Vec<Event>,
    /// Where the pointer is on the quad, in points.
    pub pointer: Option<Pos2>,
    /// Points to move scrolled content up by, so the view moves down.
    pub scroll: f32,
    /// The left menu button went down.
    pub menu_pressed: bool,
    /// The aim ray of the hand that owns the pointer: where it starts and
    /// how far it reaches.
    pub ray: Option<(Pose, f32)>,
    /// The owner's grip holds the quad.
    pub grabbed: bool,
}

/// A quad held with the grip.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Grab {
    /// Where the ray met the quad, in metres right of and above its centre.
    offset: [f32; 2],
    /// How far along the ray that point stays, in metres.
    distance: f32,
}

/// Turns controller input into pointer events on the quad. The hand that
/// last pulled its trigger or grip owns the pointer; the right hand does
/// at first. The owner's grip, pulled while its ray is on the quad and its
/// trigger is up, holds the quad, which then follows the ray.
#[derive(Debug)]
pub struct PointerRouter {
    owner: Hand,
    /// Per hand, whether its trigger is held past the press threshold.
    held: [bool; 2],
    /// Per hand, whether its grip is held past the press threshold.
    gripped: [bool; 2],
    /// Whether egui holds the primary button down.
    pressed: bool,
    position: Option<Pos2>,
    /// Where the pointer was the last time the owner's trigger was at rest.
    aimed: Option<Pos2>,
    menu_held: bool,
    grab: Option<Grab>,
    /// The owner's trigger was held when a grab ended, and presses again
    /// only after it is let go.
    trigger_waits: bool,
}

impl Default for PointerRouter {
    fn default() -> Self {
        Self {
            owner: Hand::Right,
            held: [false; 2],
            gripped: [false; 2],
            pressed: false,
            position: None,
            aimed: None,
            menu_held: false,
            grab: None,
            trigger_waits: false,
        }
    }
}

impl PointerRouter {
    /// The hand that owns the pointer.
    #[must_use]
    pub fn owner(&self) -> Hand {
        self.owner
    }

    /// Lets go of a held quad, as when it is hidden.
    pub fn drop_grab(&mut self) {
        if self.grab.take().is_some() {
            self.trigger_waits = self.held[self.owner as usize];
        }
    }

    /// Routes one frame of `input`, `elapsed` after the previous one, to
    /// the quad at `quad`, and moves the quad while it is held.
    pub fn update(
        &mut self,
        quad: &mut QuadPlacement,
        input: &ControllerState,
        elapsed: Duration,
    ) -> Routed {
        let mut routed = Routed::default();
        let menu = input.hands[Hand::Left as usize].menu;
        routed.menu_pressed = menu && !self.menu_held;
        self.menu_held = menu;

        let grip_pulled = self.follow_pulls(input, &mut routed);
        let index = self.owner as usize;
        if !self.gripped[index] {
            self.drop_grab();
        }
        if !self.held[index] {
            self.trigger_waits = false;
        }

        let owner = &input.hands[index];
        let on_quad = owner
            .aim
            .and_then(|aim| quad.hit(&aim).filter(|(point, _)| quad.contains(*point)));
        if grip_pulled[index]
            && self.grab.is_none()
            && !self.held[index]
            && !self.pressed
            && let Some((point, distance)) =
                on_quad.filter(|(point, _)| quad.drawn.contains(*point))
        {
            self.grab = Some(Grab {
                offset: quad.metres(point),
                distance,
            });
            if self.position.take().is_some() {
                routed.events.push(Event::PointerGone);
            }
            self.aimed = None;
        }
        if let Some(grab) = &mut self.grab {
            routed.grabbed = true;
            if let Some(aim) = owner.aim {
                // A panel picked up outside the range stays where it is
                // until the thumbstick moves it into the range.
                grab.distance = (grab.distance + push(owner.thumbstick[1], elapsed)).clamp(
                    HOLD_DISTANCE_M.start().min(grab.distance),
                    HOLD_DISTANCE_M.end().max(grab.distance),
                );
                let head = input.head.map(|head| head.position);
                quad.pose = carry(grab, &aim, head, quad.pose.orientation);
                routed.ray = Some((aim, grab.distance));
                routed.pointer = Some(quad.point(grab.offset[0], grab.offset[1]));
            }
            return routed;
        }

        routed.ray = owner.aim.map(|aim| {
            let reach = on_quad.map_or(RAY_REACH_M, |(_, distance)| distance);
            (aim, reach)
        });
        routed.scroll = scroll(owner.thumbstick[1], elapsed);
        let Some((position, _)) = on_quad else {
            if let Some(last) = self.position.take() {
                if self.pressed {
                    routed.events.push(button(last, false));
                    self.pressed = false;
                }
                routed.events.push(Event::PointerGone);
            }
            self.aimed = None;
            return routed;
        };
        routed.pointer = Some(position);
        let pressed = self.held[index] && !self.trigger_waits;
        // Pulling a trigger tilts the controller by a degree or two, which
        // moves the pointer further than egui lets a click move. While the
        // trigger is held, egui keeps the pointer where the press began, so
        // the release lands on the control that was pressed.
        if self.pressed && pressed {
            return routed;
        }
        if self.pressed
            && let Some(press) = self.position
        {
            routed.events.push(button(press, false));
            self.pressed = false;
        }
        if owner.trigger < TRIGGER_AIMED || self.aimed.is_none() {
            self.aimed = Some(position);
        }
        let at = if pressed {
            self.aimed.unwrap_or(position)
        } else {
            position
        };
        if self.position != Some(at) {
            routed.events.push(Event::PointerMoved(at));
        }
        self.position = Some(at);
        if pressed {
            routed.events.push(button(at, true));
            self.pressed = true;
        }
        routed
    }

    /// Updates which triggers and grips are held and hands the pointer to
    /// a hand that pulled either, unless the quad is held. Returns, per
    /// hand, whether its grip went down.
    fn follow_pulls(&mut self, input: &ControllerState, routed: &mut Routed) -> [bool; 2] {
        let mut grip_pulled = [false; 2];
        for hand in [Hand::Left, Hand::Right] {
            let index = hand as usize;
            let trigger_pulled = press(&mut self.held[index], input.hands[index].trigger);
            grip_pulled[index] = press(&mut self.gripped[index], input.hands[index].squeeze);
            if (trigger_pulled || grip_pulled[index]) && hand != self.owner && self.grab.is_none() {
                if self.pressed
                    && let Some(position) = self.position
                {
                    routed.events.push(button(position, false));
                    self.pressed = false;
                }
                self.owner = hand;
                self.aimed = None;
                self.trigger_waits = false;
            }
        }
        grip_pulled
    }
}

/// Updates `held` for a trigger or grip at `value` and returns whether it
/// went down.
fn press(held: &mut bool, value: f32) -> bool {
    let was_held = *held;
    *held = if was_held {
        value > RELEASE
    } else {
        value >= PRESS
    };
    *held && !was_held
}

/// Where a quad held at `grab` goes for the ray `aim`: the held point
/// stays `grab.distance` along the ray, and the quad turns to face `head`.
/// Without a head it keeps `orientation`.
fn carry(grab: &Grab, aim: &Pose, head: Option<Vec3>, orientation: Quat) -> Pose {
    let along = rotate(aim.orientation, [0.0, 0.0, -1.0]);
    let target = add(aim.position, along.map(|c| c * grab.distance));
    let offset = [grab.offset[0], grab.offset[1], 0.0];
    let mut pose = Pose {
        orientation,
        position: sub(target, rotate(orientation, offset)),
    };
    if let Some(head) = head {
        let mut from = target;
        for _ in 0..FACING_ROUNDS {
            pose.orientation = facing(sub(head, from), pose.orientation);
            pose.position = sub(target, rotate(pose.orientation, offset));
            from = pose.position;
        }
    }
    pose
}

/// The rotation that turns a quad's +Z towards `direction`, about Y and
/// then up or down by at most [`MAX_PITCH`], or `fallback` if `direction`
/// has no length.
fn facing(direction: Vec3, fallback: Quat) -> Quat {
    let level = direction[0].hypot(direction[2]);
    if level.hypot(direction[1]) < MIN_APPROACH {
        return fallback;
    }
    let yaw = direction[0].atan2(direction[2]);
    let pitch = direction[1].atan2(level).clamp(-MAX_PITCH, MAX_PITCH);
    let (yaw_sin, yaw_cos) = (yaw / 2.0).sin_cos();
    let (pitch_sin, pitch_cos) = (-pitch / 2.0).sin_cos();
    multiply(
        [0.0, yaw_sin, 0.0, yaw_cos],
        [pitch_sin, 0.0, 0.0, pitch_cos],
    )
}

/// The head's position, turned only by its heading: the turn about Y that
/// points -Z where the head looks.
fn heading(head: &Pose) -> Pose {
    let ahead = rotate(head.orientation, [0.0, 0.0, -1.0]);
    let yaw = if ahead[0].hypot(ahead[2]) > MIN_APPROACH {
        (-ahead[0]).atan2(-ahead[2])
    } else {
        0.0
    };
    let (sin, cos) = (yaw / 2.0).sin_cos();
    Pose {
        orientation: [0.0, sin, 0.0, cos],
        position: head.position,
    }
}

/// The pose `relative` gives in the frame of `head`'s heading.
#[must_use]
pub fn place_by_heading(head: &Pose, relative: &Pose) -> Pose {
    let heading = heading(head);
    Pose {
        orientation: multiply(heading.orientation, relative.orientation),
        position: add(
            heading.position,
            rotate(heading.orientation, relative.position),
        ),
    }
}

/// `pose` in the frame of `head`'s heading, as [`place_by_heading`] takes
/// it.
#[must_use]
pub fn relative_to_heading(head: &Pose, pose: &Pose) -> Pose {
    let heading = heading(head);
    let inverse = conjugate(heading.orientation);
    Pose {
        orientation: multiply(inverse, pose.orientation),
        position: rotate(inverse, sub(pose.position, heading.position)),
    }
}

/// A pose for [`place_by_heading`] `distance` metres from the head,
/// `pitch` radians below its heading, tilted back to face it.
#[must_use]
pub fn below_heading(distance: f32, pitch: f32) -> Pose {
    let (sin, cos) = (-pitch / 2.0).sin_cos();
    Pose {
        orientation: [sin, 0.0, 0.0, cos],
        position: [0.0, -distance * pitch.sin(), -distance * pitch.cos()],
    }
}

/// How far a thumbstick at `y` is pushed past the dead zone, -1 to 1.
fn deflection(y: f32) -> f32 {
    if y.abs() < SCROLL_DEAD_ZONE {
        return 0.0;
    }
    y.signum() * (y.abs() - SCROLL_DEAD_ZONE) / (1.0 - SCROLL_DEAD_ZONE)
}

/// Points to scroll for a thumbstick at `y` held for `elapsed`. Pulling the
/// stick back moves down the page.
fn scroll(y: f32, elapsed: Duration) -> f32 {
    -deflection(y) * SCROLL_SPEED * elapsed.as_secs_f32().min(0.1)
}

/// Metres a held quad moves away along the ray for a thumbstick at `y`
/// held for `elapsed`. Pushing the stick away moves it away.
fn push(y: f32, elapsed: Duration) -> f32 {
    deflection(y) * PUSH_SPEED * elapsed.as_secs_f32().min(0.1)
}

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

/// The pose and size of a thin quad that shows a ray from `aim` along its
/// -Z, `length` metres long, turned about the ray to face `eye`.
#[must_use]
pub fn ray_quad(aim: &Pose, length: f32, eye: [f32; 3]) -> (Pose, [f32; 2]) {
    let along = rotate(aim.orientation, [0.0, 0.0, -1.0]);
    let middle = add(aim.position, along.map(|c| c * length / 2.0));
    let to_eye = sub(eye, middle);
    // The quad's normal: the part of the way to the eye across the ray.
    let across = dot(to_eye, along);
    let mut normal = sub(to_eye, along.map(|c| c * across));
    if length_of(normal) < MIN_APPROACH {
        normal = rotate(aim.orientation, [0.0, 1.0, 0.0]);
    }
    let normal = normalize(normal);
    // +Y of the quad runs along the ray, +Z faces the eye.
    let x = cross(along, normal);
    let pose = Pose {
        orientation: from_axes(x, along, normal),
        position: middle,
    };
    (pose, [RAY_WIDTH_M, length])
}

type Vec3 = [f32; 3];
/// x, y, z, w, as in `XrQuaternionf`.
type Quat = [f32; 4];

fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: Vec3, b: Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn length_of(v: Vec3) -> f32 {
    dot(v, v).sqrt()
}

fn normalize(v: Vec3) -> Vec3 {
    let length = length_of(v);
    v.map(|c| c / length)
}

fn conjugate([x, y, z, w]: Quat) -> Quat {
    [-x, -y, -z, w]
}

/// The rotation `b` then `a`.
fn multiply(a: Quat, b: Quat) -> Quat {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

/// Rotates `v` by the unit quaternion `q`.
fn rotate(q: Quat, v: Vec3) -> Vec3 {
    let axis = [q[0], q[1], q[2]];
    let t = cross(axis, v).map(|component| 2.0 * component);
    add(add(v, t.map(|component| q[3] * component)), cross(axis, t))
}

/// The rotation that turns -Z towards `direction`, about the shortest arc.
fn looking_along(direction: Vec3) -> Quat {
    let to = normalize(direction);
    let from = [0.0, 0.0, -1.0];
    let dot = -to[2];
    if dot < -1.0 + 1e-6 {
        // Opposite directions: half a turn about Y.
        return [0.0, 1.0, 0.0, 0.0];
    }
    let [x, y, z] = cross(from, to);
    let w = 1.0 + dot;
    let norm = (x * x + y * y + z * z + w * w).sqrt();
    [x / norm, y / norm, z / norm, w / norm]
}

/// The rotation whose X, Y and Z axes are the given orthonormal vectors.
fn from_axes(x: Vec3, y: Vec3, z: Vec3) -> Quat {
    let trace = x[0] + y[1] + z[2];
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [
            (y[2] - z[1]) / s,
            (z[0] - x[2]) / s,
            (x[1] - y[0]) / s,
            s / 4.0,
        ]
    } else if x[0] > y[1] && x[0] > z[2] {
        let s = (1.0 + x[0] - y[1] - z[2]).sqrt() * 2.0;
        [
            s / 4.0,
            (y[0] + x[1]) / s,
            (z[0] + x[2]) / s,
            (y[2] - z[1]) / s,
        ]
    } else if y[1] > z[2] {
        let s = (1.0 + y[1] - x[0] - z[2]).sqrt() * 2.0;
        [
            (y[0] + x[1]) / s,
            s / 4.0,
            (z[1] + y[2]) / s,
            (z[0] - x[2]) / s,
        ]
    } else {
        let s = (1.0 + z[2] - x[0] - y[1]).sqrt() * 2.0;
        [
            (z[0] + x[2]) / s,
            (z[1] + y[2]) / s,
            s / 4.0,
            (x[1] - y[0]) / s,
        ]
    };
    let norm = q.iter().map(|c| c * c).sum::<f32>().sqrt();
    q.map(|c| c / norm)
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_1_SQRT_2;

    use kestrel_proto::Velocity;
    use kestrel_proto::input::{ControllerInput, ControllerPose, HeadPose};

    use super::*;

    const IDENTITY: Quat = [0.0, 0.0, 0.0, 1.0];
    const FRAME: Duration = Duration::from_millis(11);

    /// A 1 m by 0.5 m quad, 640 by 320 points, 1.5 m up and 1 m ahead
    /// (-Z), facing back along +Z.
    fn quad() -> QuadPlacement {
        QuadPlacement {
            pose: Pose {
                orientation: IDENTITY,
                position: [0.0, 1.5, -1.0],
            },
            size_m: [1.0, 0.5],
            size_points: Vec2::new(640.0, 320.0),
            drawn: Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 320.0)),
        }
    }

    fn aim(position: Vec3, orientation: Quat) -> Pose {
        Pose {
            orientation,
            position,
        }
    }

    fn assert_near(actual: Pos2, expected: Pos2) {
        assert!(
            (actual - expected).length() < 0.01,
            "{actual:?} is not {expected:?}"
        );
    }

    fn hit_point(quad: &QuadPlacement, aim: &Pose) -> Option<Pos2> {
        quad.hit(aim).map(|(point, _)| point)
    }

    #[test]
    fn a_ray_straight_ahead_hits_the_centre_one_metre_on() {
        let (point, distance) = quad().hit(&aim([0.0, 1.5, 0.0], IDENTITY)).expect("hits");
        assert_near(point, Pos2::new(320.0, 160.0));
        assert!((distance - 1.0).abs() < 1e-5);
    }

    #[test]
    fn right_and_up_in_metres_are_right_and_up_in_points() {
        // 0.25 m right and 0.125 m up of the centre: three quarters across,
        // one quarter down.
        let hit = hit_point(&quad(), &aim([0.25, 1.625, 0.0], IDENTITY));
        assert_near(hit.expect("hits"), Pos2::new(480.0, 80.0));
    }

    #[test]
    fn rays_from_behind_or_pointing_away_miss() {
        let quad = quad();
        assert_eq!(quad.hit(&aim([0.0, 1.5, -2.0], IDENTITY)), None);
        let backwards = [0.0, 1.0, 0.0, 0.0];
        assert_eq!(quad.hit(&aim([0.0, 1.5, 0.0], backwards)), None);
        let sideways = [0.0, FRAC_1_SQRT_2, 0.0, FRAC_1_SQRT_2];
        assert_eq!(quad.hit(&aim([0.0, 1.5, 0.0], sideways)), None);
    }

    #[test]
    fn follows_a_turned_quad() {
        // Turned 90 degrees about Y: the quad faces +X and stands 1 m to the
        // left. A ray from the origin pointing left hits its centre.
        let mut quad = quad();
        quad.pose = Pose {
            orientation: [0.0, FRAC_1_SQRT_2, 0.0, FRAC_1_SQRT_2],
            position: [-1.0, 1.5, 0.0],
        };
        let left = [0.0, FRAC_1_SQRT_2, 0.0, FRAC_1_SQRT_2];
        let hit = hit_point(&quad, &aim([0.0, 1.5, 0.0], left));
        assert_near(hit.expect("hits"), Pos2::new(320.0, 160.0));
    }

    #[test]
    fn scripted_rays_hit_their_target() {
        let mut quad = quad();
        let orientation: Quat = [0.1, 0.3, -0.05, 0.95];
        let length = orientation.iter().map(|c| c * c).sum::<f32>().sqrt();
        quad.pose.orientation = orientation.map(|c| c / length);
        for target in [Pos2::new(10.0, 20.0), Pos2::new(600.0, 300.0)] {
            let ray = quad.ray_between(Pos2::new(320.0, 400.0), 0.6, target);
            assert_near(hit_point(&quad, &ray).expect("hits"), target);
        }
    }

    /// A head turned by `yaw` and pitched down a little, at 1.6 m.
    fn head_turned(yaw: f32) -> Pose {
        let (sin, cos) = (yaw / 2.0).sin_cos();
        let pitch = [-0.2_f32.sin(), 0.0, 0.0, 0.2_f32.cos()];
        Pose {
            orientation: multiply([0.0, sin, 0.0, cos], pitch),
            position: [0.3, 1.6, -0.2],
        }
    }

    #[test]
    fn placed_ahead_by_heading_it_faces_the_head_whichever_way_it_turns() {
        let ahead = Pose {
            orientation: IDENTITY,
            position: [0.0, 0.0, -1.2],
        };
        for yaw in [0.0_f32, 1.0, -2.5, 3.1] {
            let head = head_turned(yaw);
            let mut quad = quad();
            quad.pose = place_by_heading(&head, &ahead);
            assert!((quad.pose.position[1] - 1.6).abs() < 1e-5);
            // A level ray from the head along its heading hits the centre.
            let (sin, cos) = (yaw / 2.0).sin_cos();
            let level = Pose {
                orientation: [0.0, sin, 0.0, cos],
                position: head.position,
            };
            assert_near(
                hit_point(&quad, &level).expect("hits"),
                Pos2::new(320.0, 160.0),
            );
        }
    }

    #[test]
    fn a_quad_below_the_heading_faces_the_head_from_below() {
        let size_points = Vec2::new(1280.0, 800.0);
        let size_m = [1.3, 0.8125];
        let pitch = 0.6_f32;
        for yaw in [0.0_f32, 1.0, -2.5] {
            let head = head_turned(yaw);
            let quad = QuadPlacement {
                pose: place_by_heading(&head, &below_heading(1.3, pitch)),
                size_m,
                size_points,
                drawn: Rect::from_min_size(Pos2::ZERO, size_points),
            };
            let (sin, cos) = (yaw / 2.0).sin_cos();
            let down = |angle: f32| Pose {
                orientation: multiply(
                    [0.0, sin, 0.0, cos],
                    [(-angle / 2.0).sin(), 0.0, 0.0, (-angle / 2.0).cos()],
                ),
                position: head.position,
            };
            // The centre lies `pitch` below the heading, 1.3 m away.
            let (centre, distance) = quad.hit(&down(pitch)).expect("hits the centre");
            assert_near(centre, Pos2::new(640.0, 400.0));
            assert!((distance - 1.3).abs() < 1e-4, "{distance}");
            // Facing the head, the top edge is half the height above the
            // centre as the head sees it: atan(0.40625 / 1.3) higher.
            let top = quad
                .hit(&down(pitch - (0.40625_f32 / 1.3).atan()))
                .expect("hits the top edge");
            assert_near(top.0, Pos2::new(640.0, 0.0));
        }
    }

    #[test]
    fn a_pose_relative_to_the_heading_turns_with_it() {
        let pose = Pose {
            orientation: facing([0.3, 0.4, 1.0], IDENTITY),
            position: [0.5, 1.2, -1.0],
        };
        let relative = relative_to_heading(&head_turned(0.4), &pose);
        // The same head gives the pose back.
        let back = place_by_heading(&head_turned(0.4), &relative);
        assert!(length_of(sub(back.position, pose.position)) < 1e-5);
        // Turned by another 1.2 radians, the pose turns with the head about
        // its position.
        let turned = place_by_heading(&head_turned(1.6), &relative);
        let spin = [0.0, 0.6_f32.sin(), 0.0, 0.6_f32.cos()];
        let head = head_turned(0.0).position;
        let expected = add(head, rotate(spin, sub(pose.position, head)));
        assert!(length_of(sub(turned.position, expected)) < 1e-5);
        let normal = rotate(turned.orientation, [0.0, 0.0, 1.0]);
        let expected = rotate(spin, rotate(pose.orientation, [0.0, 0.0, 1.0]));
        assert!(dot(normal, expected) > 0.99999);
    }

    fn hands(right: HandInput, left: HandInput) -> ControllerState {
        ControllerState {
            head: None,
            hands: [left, right],
        }
    }

    fn pointing(trigger: f32) -> HandInput {
        HandInput {
            aim: Some(aim([0.0, 1.5, 0.0], IDENTITY)),
            trigger,
            ..HandInput::default()
        }
    }

    fn buttons(events: &[Event]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::PointerButton { pressed, .. } => Some(*pressed),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_trigger_clicks_once_with_hysteresis() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        let mut events = Vec::new();
        for trigger in [0.0, 0.69, 0.75, 0.5, 0.31, 0.29, 0.5] {
            let routed = pointer.update(
                &mut quad,
                &hands(pointing(trigger), HandInput::default()),
                FRAME,
            );
            events.extend(routed.events);
        }
        let centre = Pos2::new(320.0, 160.0);
        assert!(matches!(events[0], Event::PointerMoved(pos) if (pos - centre).length() < 0.01));
        assert_eq!(buttons(&events), [true, false]);
    }

    #[test]
    fn leaving_the_quad_releases_and_clears_the_pointer() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        let off = HandInput {
            aim: Some(aim([2.0, 1.5, 0.0], IDENTITY)),
            trigger: 1.0,
            ..HandInput::default()
        };
        pointer.update(
            &mut quad,
            &hands(pointing(1.0), HandInput::default()),
            FRAME,
        );
        let routed = pointer.update(&mut quad, &hands(off, HandInput::default()), FRAME);
        assert_eq!(routed.pointer, None);
        assert!(matches!(
            routed.events[0],
            Event::PointerButton { pressed: false, .. }
        ));
        assert!(matches!(routed.events[1], Event::PointerGone));
        let routed = pointer.update(&mut quad, &ControllerState::default(), FRAME);
        assert_eq!(routed.events, []);
        assert_eq!(routed.ray, None);
    }

    #[test]
    fn the_hand_that_last_pulled_its_trigger_owns_the_pointer() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        // The left hand points at the top left quarter, the right at the
        // centre.
        let left = |trigger| HandInput {
            aim: Some(aim([-0.25, 1.625, 0.0], IDENTITY)),
            trigger,
            ..HandInput::default()
        };
        let routed = pointer.update(&mut quad, &hands(pointing(0.0), left(0.0)), FRAME);
        assert_near(
            routed.pointer.expect("on the quad"),
            Pos2::new(320.0, 160.0),
        );
        assert_eq!(pointer.owner(), Hand::Right);

        let routed = pointer.update(&mut quad, &hands(pointing(0.0), left(1.0)), FRAME);
        assert_eq!(pointer.owner(), Hand::Left);
        assert_near(routed.pointer.expect("on the quad"), Pos2::new(160.0, 80.0));
        assert_eq!(buttons(&routed.events), [true]);

        // The right trigger takes the pointer back. The left hand's press
        // is released first, where it was.
        let routed = pointer.update(&mut quad, &hands(pointing(1.0), left(1.0)), FRAME);
        assert_eq!(pointer.owner(), Hand::Right);
        assert_eq!(buttons(&routed.events), [false, true]);
        match routed.events[0] {
            Event::PointerButton { pos, .. } => assert_near(pos, Pos2::new(160.0, 80.0)),
            ref other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_owners_thumbstick_scrolls_and_the_left_menu_button_presses_once() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        let mut right = pointing(0.0);
        right.thumbstick = [0.0, -1.0];
        let mut left = HandInput {
            thumbstick: [0.0, 1.0],
            menu: true,
            ..HandInput::default()
        };
        let routed = pointer.update(&mut quad, &hands(right, left), Duration::from_millis(10));
        assert!((routed.scroll - 14.0).abs() < 1e-3, "{}", routed.scroll);
        assert!(routed.menu_pressed);
        let routed = pointer.update(&mut quad, &hands(right, left), FRAME);
        assert!(!routed.menu_pressed);
        right.thumbstick = [0.0, 0.2];
        left.menu = false;
        let routed = pointer.update(&mut quad, &hands(right, left), FRAME);
        assert!(routed.scroll.abs() < f32::EPSILON);
    }

    #[test]
    fn the_ray_ends_on_the_panel_or_reaches_a_little_way() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        let routed = pointer.update(
            &mut quad,
            &hands(pointing(0.0), HandInput::default()),
            FRAME,
        );
        let (_, reach) = routed.ray.expect("a ray");
        assert!((reach - 1.0).abs() < 1e-5);
        let away = HandInput {
            aim: Some(aim([0.0, 1.5, 0.0], [0.0, 1.0, 0.0, 0.0])),
            ..HandInput::default()
        };
        let routed = pointer.update(&mut quad, &hands(away, HandInput::default()), FRAME);
        assert_eq!(routed.ray.map(|(_, reach)| reach), Some(RAY_REACH_M));
    }

    #[test]
    fn the_ray_quad_runs_along_the_ray_and_faces_the_eye() {
        let aim = aim([0.2, 1.2, -0.3], looking_along([0.1, 0.3, -1.0]));
        let eye = [0.0, 1.6, 0.0];
        let (pose, size) = ray_quad(&aim, 0.8, eye);
        assert_eq!(size, [RAY_WIDTH_M, 0.8]);
        let along = rotate(aim.orientation, [0.0, 0.0, -1.0]);
        let y = rotate(pose.orientation, [0.0, 1.0, 0.0]);
        assert!(dot(y, along) > 0.9999, "{y:?} {along:?}");
        // The quad starts at the controller and ends `length` along the ray.
        let start = sub(pose.position, y.map(|c| c * 0.4));
        assert!(length_of(sub(start, aim.position)) < 1e-5);
        // Its face turns to the eye as far as turning about the ray allows.
        let z = rotate(pose.orientation, [0.0, 0.0, 1.0]);
        let to_eye = normalize(sub(eye, pose.position));
        let best = (1.0 - dot(to_eye, along).powi(2)).sqrt();
        assert!((dot(z, to_eye) - best).abs() < 1e-4);
    }

    #[test]
    fn controller_state_comes_from_valid_records() {
        let valid = PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID;
        let pose = aim([0.1, 1.0, -0.2], IDENTITY);
        let records = [
            InputRecord::HeadPose(HeadPose {
                time: 0,
                flags: valid,
                pose,
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerPose(ControllerPose {
                time: 0,
                hand: Hand::Left,
                flags: PoseFlags::empty(),
                grip: pose,
                aim: pose,
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerPose(ControllerPose {
                time: 0,
                hand: Hand::Right,
                flags: valid,
                grip: pose,
                aim: pose,
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerInput(ControllerInput {
                time: 0,
                hand: Hand::Left,
                buttons: Buttons::MENU_CLICK,
                trigger: 0.4,
                squeeze: 0.6,
                thumbstick: [0.0, 0.5],
            }),
        ];
        let state = ControllerState::from_records(&records);
        assert_eq!(state.head, Some(pose));
        assert_eq!(state.hands[0].aim, None);
        assert!(state.hands[0].menu);
        assert!((state.hands[0].trigger - 0.4).abs() < f32::EPSILON);
        assert!((state.hands[0].squeeze - 0.6).abs() < f32::EPSILON);
        assert_eq!(state.hands[1].aim, Some(pose));
    }

    /// The right hand pointing from `position` along `direction`, with its
    /// trigger and grip at the given values.
    fn holding(position: Vec3, direction: Vec3, trigger: f32, squeeze: f32) -> HandInput {
        HandInput {
            aim: Some(aim(position, looking_along(direction))),
            trigger,
            squeeze,
            ..HandInput::default()
        }
    }

    const HEAD: Vec3 = [0.0, 1.6, 0.0];

    fn with_head(right: HandInput) -> ControllerState {
        ControllerState {
            head: Some(aim(HEAD, IDENTITY)),
            hands: [HandInput::default(), right],
        }
    }

    /// The angle between the quad's face and the way to the head, in
    /// radians.
    fn off_facing(quad: &QuadPlacement) -> f32 {
        let normal = rotate(quad.pose.orientation, [0.0, 0.0, 1.0]);
        dot(normal, normalize(sub(HEAD, quad.pose.position)))
            .min(1.0)
            .acos()
    }

    #[test]
    fn a_held_quad_keeps_the_held_point_on_the_ray_and_faces_the_head() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        // Three quarters across and a quarter down, 1 m along the ray.
        let grab = Pos2::new(480.0, 80.0);
        let routed = pointer.update(
            &mut quad,
            &with_head(holding([0.25, 1.625, 0.0], [0.0, 0.0, -1.0], 0.0, 1.0)),
            FRAME,
        );
        assert!(routed.grabbed);
        assert_near(routed.pointer.expect("the held point"), grab);
        for (position, direction) in [
            ([0.3, 1.2, -0.1], [-1.0, 0.2, -0.4]),
            ([0.1, 1.0, 0.2], [0.8, 0.9, -0.5]),
            ([-0.2, 1.4, 0.0], [0.0, -0.3, 1.0]),
        ] {
            let hand = holding(position, direction, 0.0, 1.0);
            let routed = pointer.update(&mut quad, &with_head(hand), FRAME);
            assert!(routed.grabbed);
            assert_eq!(routed.events, []);
            let (point, distance) = quad.hit(&hand.aim.unwrap()).expect("hits");
            assert_near(point, grab);
            assert!((distance - 1.0).abs() < 1e-4, "{distance}");
            assert_near(routed.pointer.expect("the held point"), grab);
            assert!(off_facing(&quad) < 0.01, "{}", off_facing(&quad));
        }
        // Let go: the quad stays and the pointer is back.
        let hand = holding([-0.2, 1.4, 0.0], [0.0, -0.3, 1.0], 0.0, 0.0);
        let still = quad;
        let routed = pointer.update(&mut quad, &with_head(hand), FRAME);
        assert!(!routed.grabbed);
        assert_eq!(quad, still);
        assert!(matches!(routed.events[..], [Event::PointerMoved(_)]));
    }

    #[test]
    fn a_held_quad_tilts_to_the_head_only_so_far() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        pointer.update(
            &mut quad,
            &with_head(holding([0.0, 1.5, 0.0], [0.0, 0.0, -1.0], 0.0, 1.0)),
            FRAME,
        );
        // Down at the floor in front of the feet.
        let down = holding([0.0, 1.5, -0.1], [0.0, -1.0, -0.05], 0.0, 1.0);
        pointer.update(&mut quad, &with_head(down), FRAME);
        let normal = rotate(quad.pose.orientation, [0.0, 0.0, 1.0]);
        assert!((normal[1] - MAX_PITCH.sin()).abs() < 1e-4, "{normal:?}");
        let right = rotate(quad.pose.orientation, [1.0, 0.0, 0.0]);
        assert!(right[1].abs() < 1e-5, "the quad rolled: {right:?}");
    }

    #[test]
    fn the_thumbstick_moves_a_held_quad_along_the_ray() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        let mut hand = holding([0.0, 1.5, 0.0], [0.0, 0.0, -1.0], 0.0, 1.0);
        pointer.update(&mut quad, &with_head(hand), FRAME);
        hand.thumbstick = [0.0, 1.0];
        let routed = pointer.update(&mut quad, &with_head(hand), Duration::from_millis(100));
        assert!(routed.scroll.abs() < f32::EPSILON);
        let (_, reach) = routed.ray.expect("a ray");
        assert!((reach - 1.1).abs() < 1e-5, "{reach}");
        hand.thumbstick = [0.0, -1.0];
        for _ in 0..20 {
            pointer.update(&mut quad, &with_head(hand), Duration::from_millis(100));
        }
        let (_, distance) = quad.hit(&hand.aim.unwrap()).expect("hits");
        assert!((distance - HOLD_DISTANCE_M.start()).abs() < 1e-5);
    }

    #[test]
    fn a_quad_held_nearer_than_the_range_stays_until_pushed_away() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        let mut hand = holding([0.0, 1.5, -0.7], [0.0, 0.0, -1.0], 0.0, 1.0);
        let mut reaches = Vec::new();
        for y in [0.0, 0.0, -1.0, 1.0] {
            hand.thumbstick = [0.0, y];
            let routed = pointer.update(&mut quad, &with_head(hand), Duration::from_millis(100));
            reaches.push(routed.ray.expect("a ray").1);
        }
        let expected = [0.3, 0.3, 0.3, 0.4];
        assert!(
            reaches
                .iter()
                .zip(expected)
                .all(|(a, b)| (a - b).abs() < 1e-5),
            "{reaches:?}"
        );
    }

    #[test]
    fn the_grip_never_clicks() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        let mut events = Vec::new();
        let mut grabbed = Vec::new();
        // Grip, pull the trigger while holding, let go of the grip and then
        // of the trigger.
        for (trigger, squeeze) in [(0.0, 0.0), (0.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0)] {
            let routed = pointer.update(
                &mut quad,
                &with_head(holding([0.0, 1.5, 0.0], [0.0, 0.0, -1.0], trigger, squeeze)),
                FRAME,
            );
            grabbed.push(routed.grabbed);
            events.extend(routed.events);
        }
        assert_eq!(grabbed, [false, true, true, false, false]);
        assert_eq!(buttons(&events), Vec::<bool>::new());
        // The next pull clicks.
        let routed = pointer.update(
            &mut quad,
            &with_head(holding([0.0, 1.5, 0.0], [0.0, 0.0, -1.0], 1.0, 0.0)),
            FRAME,
        );
        assert_eq!(buttons(&routed.events), [true]);
    }

    #[test]
    fn the_grip_does_not_hold_while_the_trigger_presses() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        let mut events = Vec::new();
        for (trigger, squeeze) in [(1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
            let routed = pointer.update(
                &mut quad,
                &with_head(holding([0.0, 1.5, 0.0], [0.0, 0.0, -1.0], trigger, squeeze)),
                FRAME,
            );
            assert!(!routed.grabbed);
            events.extend(routed.events);
        }
        assert_eq!(buttons(&events), [true, false]);
        assert_eq!(quad, self::quad());
    }

    #[test]
    fn the_grip_on_the_undrawn_part_of_the_quad_holds_nothing() {
        let mut quad = quad();
        quad.drawn = Rect::from_center_size(Pos2::new(320.0, 160.0), Vec2::new(200.0, 100.0));
        let mut pointer = PointerRouter::default();
        // Right of the drawn part, at (480, 160).
        let routed = pointer.update(
            &mut quad,
            &with_head(holding([0.25, 1.5, 0.0], [0.0, 0.0, -1.0], 0.0, 1.0)),
            FRAME,
        );
        assert!(!routed.grabbed);
        assert_eq!(quad.pose.position, [0.0, 1.5, -1.0]);
        let mut pointer = PointerRouter::default();
        let routed = pointer.update(
            &mut quad,
            &with_head(holding([0.0, 1.5, 0.0], [0.0, 0.0, -1.0], 0.0, 1.0)),
            FRAME,
        );
        assert!(routed.grabbed);
    }

    #[test]
    fn the_grip_off_the_quad_holds_nothing() {
        let mut quad = quad();
        let mut pointer = PointerRouter::default();
        for direction in [[1.0, 0.0, -0.1], [0.0, 0.0, -1.0]] {
            let routed = pointer.update(
                &mut quad,
                &with_head(holding([0.0, 1.5, 0.0], direction, 0.0, 1.0)),
                FRAME,
            );
            assert!(!routed.grabbed);
        }
    }
}
