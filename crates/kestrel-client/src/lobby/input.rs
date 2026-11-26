//! Controller input for the lobby: where the aim rays meet the panel,
//! which hand owns the pointer, and the egui events, scrolling and menu
//! presses that follow.

use std::time::Duration;

use egui::{Event, Modifiers, PointerButton, Pos2, Vec2};
use kestrel_proto::input::{Buttons, InputRecord};
use kestrel_proto::{Hand, Pose, PoseFlags};

/// A trigger presses the pointer above this value and releases it below
/// [`TRIGGER_RELEASE`], so a trigger resting near one value does not click
/// repeatedly.
const TRIGGER_PRESS: f32 = 0.7;
const TRIGGER_RELEASE: f32 = 0.3;
/// Trigger value below which the pointer counts as aimed. The controller
/// starts to tilt as the trigger travels, so a press lands where the pointer
/// was when the pull began.
const TRIGGER_AIMED: f32 = 0.1;

/// Thumbstick deflection below this does not scroll.
const SCROLL_DEAD_ZONE: f32 = 0.25;

/// Points the content moves per second with the thumbstick pushed fully.
const SCROLL_SPEED: f32 = 1400.0;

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
}

impl QuadPlacement {
    /// A quad `distance` metres ahead of `head` at its height, upright and
    /// turned to face it. Only the head's heading counts, so a tilted head
    /// does not tilt the quad.
    #[must_use]
    pub fn facing(head: &Pose, distance: f32, size_m: [f32; 2], size_points: Vec2) -> Self {
        let ahead = rotate(head.orientation, [0.0, 0.0, -1.0]);
        let length = ahead[0].hypot(ahead[2]);
        let (x, z) = if length > MIN_APPROACH {
            (ahead[0] / length, ahead[2] / length)
        } else {
            (0.0, -1.0)
        };
        // The turn about Y that takes the quad's +Z to the way back to the head.
        let half_yaw = (-x).atan2(-z) / 2.0;
        Self {
            pose: Pose {
                orientation: [0.0, half_yaw.sin(), 0.0, half_yaw.cos()],
                position: add(head.position, [x * distance, 0.0, z * distance]),
            },
            size_m,
            size_points,
        }
    }

    /// A quad like [`facing`](Self::facing), `pitch` radians below the
    /// head's height as the head sees it, and tilted back to face it.
    #[must_use]
    pub fn facing_below(
        head: &Pose,
        distance: f32,
        pitch: f32,
        size_m: [f32; 2],
        size_points: Vec2,
    ) -> Self {
        let level = Self::facing(head, distance * pitch.cos(), size_m, size_points);
        let [_, yaw_sin, _, yaw_cos] = level.pose.orientation;
        let (tilt_sin, tilt_cos) = (-pitch / 2.0).sin_cos();
        let [x, y, z] = level.pose.position;
        Self {
            pose: Pose {
                // The heading's turn about Y, then the tilt about the quad's X.
                orientation: [
                    yaw_cos * tilt_sin,
                    yaw_sin * tilt_cos,
                    -yaw_sin * tilt_sin,
                    yaw_cos * tilt_cos,
                ],
                position: [x, y - distance * pitch.sin(), z],
            },
            ..level
        }
    }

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
        let [width, height] = self.size_m;
        Some((
            Pos2::new(
                (x / width + 0.5) * self.size_points.x,
                (0.5 - y / height) * self.size_points.y,
            ),
            distance,
        ))
    }

    /// The aim pose of a ray that starts `distance` metres in front of the
    /// quad at `from`, given in points, and points at `to` on the quad.
    /// Scripted input uses it in place of a controller.
    #[must_use]
    pub fn ray_between(&self, from: Pos2, distance: f32, to: Pos2) -> Pose {
        let on_quad = |point: Pos2, z: f32| {
            let [width, height] = self.size_m;
            let local = [
                (point.x / self.size_points.x - 0.5) * width,
                (0.5 - point.y / self.size_points.y) * height,
                z,
            ];
            add(rotate(self.pose.orientation, local), self.pose.position)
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
}

/// Turns controller input into pointer events on the quad. The hand that
/// last pulled its trigger owns the pointer; the right hand does at first.
#[derive(Debug)]
pub struct PointerRouter {
    owner: Hand,
    /// Per hand, whether its trigger is held past the press threshold.
    held: [bool; 2],
    /// Whether egui holds the primary button down.
    pressed: bool,
    position: Option<Pos2>,
    /// Where the pointer was the last time the owner's trigger was at rest.
    aimed: Option<Pos2>,
    menu_held: bool,
}

impl Default for PointerRouter {
    fn default() -> Self {
        Self {
            owner: Hand::Right,
            held: [false; 2],
            pressed: false,
            position: None,
            aimed: None,
            menu_held: false,
        }
    }
}

impl PointerRouter {
    /// The hand that owns the pointer.
    #[must_use]
    pub fn owner(&self) -> Hand {
        self.owner
    }

    /// Routes one frame of `input`, `elapsed` after the previous one, to
    /// the quad at `quad`.
    pub fn update(
        &mut self,
        quad: &QuadPlacement,
        input: &ControllerState,
        elapsed: Duration,
    ) -> Routed {
        let mut routed = Routed::default();
        let menu = input.hands[Hand::Left as usize].menu;
        routed.menu_pressed = menu && !self.menu_held;
        self.menu_held = menu;

        for hand in [Hand::Left, Hand::Right] {
            let trigger = input.hands[hand as usize].trigger;
            let held = &mut self.held[hand as usize];
            let was_held = *held;
            *held = if was_held {
                trigger > TRIGGER_RELEASE
            } else {
                trigger >= TRIGGER_PRESS
            };
            if *held && !was_held && hand != self.owner {
                if self.pressed
                    && let Some(position) = self.position
                {
                    routed.events.push(button(position, false));
                    self.pressed = false;
                }
                self.owner = hand;
                self.aimed = None;
            }
        }

        let owner = &input.hands[self.owner as usize];
        let hit = owner.aim.and_then(|aim| {
            quad.hit(&aim)
                .map(|(point, distance)| (aim, point, distance))
        });
        routed.ray = owner.aim.map(|aim| {
            let reach = hit
                .filter(|(_, point, _)| quad.contains(*point))
                .map_or(RAY_REACH_M, |(_, _, distance)| distance);
            (aim, reach)
        });
        routed.scroll = scroll(owner.thumbstick[1], elapsed);
        let position = hit
            .map(|(_, point, _)| point)
            .filter(|point| quad.contains(*point));
        let Some(position) = position else {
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
        let pressed = self.held[self.owner as usize];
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
}

/// Points to scroll for a thumbstick at `y` held for `elapsed`. Pulling the
/// stick back moves down the page.
fn scroll(y: f32, elapsed: Duration) -> f32 {
    if y.abs() < SCROLL_DEAD_ZONE {
        return 0.0;
    }
    let strength = (y.abs() - SCROLL_DEAD_ZONE) / (1.0 - SCROLL_DEAD_ZONE);
    -y.signum() * strength * SCROLL_SPEED * elapsed.as_secs_f32().min(0.1)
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

    #[test]
    fn faces_the_head_whichever_way_it_turns() {
        let size_points = Vec2::new(640.0, 320.0);
        for yaw in [0.0_f32, 1.0, -2.5, 3.1] {
            let (sin, cos) = (yaw / 2.0).sin_cos();
            // Turned by `yaw` and pitched down a little.
            let pitch = [-0.2_f32.sin(), 0.0, 0.0, 0.2_f32.cos()];
            let head = Pose {
                orientation: multiply([0.0, sin, 0.0, cos], pitch),
                position: [0.3, 1.6, -0.2],
            };
            let quad = QuadPlacement::facing(&head, 1.2, [1.0, 0.5], size_points);
            assert!((quad.pose.position[1] - 1.6).abs() < 1e-5);
            // A level ray from the head along its heading hits the centre.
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
    fn a_lowered_quad_faces_the_head_from_below() {
        let size_points = Vec2::new(1280.0, 800.0);
        let size_m = [1.0, 0.625];
        let pitch = 0.6_f32;
        for yaw in [0.0_f32, 1.0, -2.5] {
            let (sin, cos) = (yaw / 2.0).sin_cos();
            let head = Pose {
                orientation: [0.0, sin, 0.0, cos],
                position: [0.3, 1.6, -0.2],
            };
            let quad = QuadPlacement::facing_below(&head, 1.2, pitch, size_m, size_points);
            let down = |angle: f32| Pose {
                orientation: multiply(
                    [0.0, sin, 0.0, cos],
                    [(-angle / 2.0).sin(), 0.0, 0.0, (-angle / 2.0).cos()],
                ),
                position: head.position,
            };
            // The centre lies `pitch` below the heading, 1.2 m away.
            let (centre, distance) = quad.hit(&down(pitch)).expect("hits the centre");
            assert_near(centre, Pos2::new(640.0, 400.0));
            assert!((distance - 1.2).abs() < 1e-4, "{distance}");
            // Facing the head, the top edge is half the height above the
            // centre as the head sees it: atan(0.3125 / 1.2) higher.
            let top = quad
                .hit(&down(pitch - (0.3125_f32 / 1.2).atan()))
                .expect("hits the top edge");
            assert_near(top.0, Pos2::new(640.0, 0.0));
        }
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
        let quad = quad();
        let mut pointer = PointerRouter::default();
        let mut events = Vec::new();
        for trigger in [0.0, 0.69, 0.75, 0.5, 0.31, 0.29, 0.5] {
            let routed = pointer.update(
                &quad,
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
        let quad = quad();
        let mut pointer = PointerRouter::default();
        let off = HandInput {
            aim: Some(aim([2.0, 1.5, 0.0], IDENTITY)),
            trigger: 1.0,
            ..HandInput::default()
        };
        pointer.update(&quad, &hands(pointing(1.0), HandInput::default()), FRAME);
        let routed = pointer.update(&quad, &hands(off, HandInput::default()), FRAME);
        assert_eq!(routed.pointer, None);
        assert!(matches!(
            routed.events[0],
            Event::PointerButton { pressed: false, .. }
        ));
        assert!(matches!(routed.events[1], Event::PointerGone));
        let routed = pointer.update(&quad, &ControllerState::default(), FRAME);
        assert_eq!(routed.events, []);
        assert_eq!(routed.ray, None);
    }

    #[test]
    fn the_hand_that_last_pulled_its_trigger_owns_the_pointer() {
        let quad = quad();
        let mut pointer = PointerRouter::default();
        // The left hand points at the top left quarter, the right at the
        // centre.
        let left = |trigger| HandInput {
            aim: Some(aim([-0.25, 1.625, 0.0], IDENTITY)),
            trigger,
            ..HandInput::default()
        };
        let routed = pointer.update(&quad, &hands(pointing(0.0), left(0.0)), FRAME);
        assert_near(
            routed.pointer.expect("on the quad"),
            Pos2::new(320.0, 160.0),
        );
        assert_eq!(pointer.owner(), Hand::Right);

        let routed = pointer.update(&quad, &hands(pointing(0.0), left(1.0)), FRAME);
        assert_eq!(pointer.owner(), Hand::Left);
        assert_near(routed.pointer.expect("on the quad"), Pos2::new(160.0, 80.0));
        assert_eq!(buttons(&routed.events), [true]);

        // The right trigger takes the pointer back. The left hand's press
        // is released first, where it was.
        let routed = pointer.update(&quad, &hands(pointing(1.0), left(1.0)), FRAME);
        assert_eq!(pointer.owner(), Hand::Right);
        assert_eq!(buttons(&routed.events), [false, true]);
        match routed.events[0] {
            Event::PointerButton { pos, .. } => assert_near(pos, Pos2::new(160.0, 80.0)),
            ref other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_owners_thumbstick_scrolls_and_the_left_menu_button_presses_once() {
        let quad = quad();
        let mut pointer = PointerRouter::default();
        let mut right = pointing(0.0);
        right.thumbstick = [0.0, -1.0];
        let mut left = HandInput {
            thumbstick: [0.0, 1.0],
            menu: true,
            ..HandInput::default()
        };
        let routed = pointer.update(&quad, &hands(right, left), Duration::from_millis(10));
        assert!((routed.scroll - 14.0).abs() < 1e-3, "{}", routed.scroll);
        assert!(routed.menu_pressed);
        let routed = pointer.update(&quad, &hands(right, left), FRAME);
        assert!(!routed.menu_pressed);
        right.thumbstick = [0.0, 0.2];
        left.menu = false;
        let routed = pointer.update(&quad, &hands(right, left), FRAME);
        assert!(routed.scroll.abs() < f32::EPSILON);
    }

    #[test]
    fn the_ray_ends_on_the_panel_or_reaches_a_little_way() {
        let quad = quad();
        let mut pointer = PointerRouter::default();
        let routed = pointer.update(&quad, &hands(pointing(0.0), HandInput::default()), FRAME);
        let (_, reach) = routed.ray.expect("a ray");
        assert!((reach - 1.0).abs() < 1e-5);
        let away = HandInput {
            aim: Some(aim([0.0, 1.5, 0.0], [0.0, 1.0, 0.0, 0.0])),
            ..HandInput::default()
        };
        let routed = pointer.update(&quad, &hands(away, HandInput::default()), FRAME);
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
                squeeze: 0.0,
                thumbstick: [0.0, 0.5],
            }),
        ];
        let state = ControllerState::from_records(&records);
        assert_eq!(state.head, Some(pose));
        assert_eq!(state.hands[0].aim, None);
        assert!(state.hands[0].menu);
        assert!((state.hands[0].trigger - 0.4).abs() < f32::EPSILON);
        assert_eq!(state.hands[1].aim, Some(pose));
    }
}
