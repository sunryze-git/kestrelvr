//! Turns a controller's aim ray into egui pointer events on the lobby quad.

use egui::{Event, Modifiers, PointerButton, Pos2, Vec2};
use kestrel_proto::Pose;

/// The trigger presses the pointer above this value and releases it below
/// [`TRIGGER_RELEASE`], so a trigger resting near one value does not click
/// repeatedly.
const TRIGGER_PRESS: f32 = 0.7;
const TRIGGER_RELEASE: f32 = 0.3;

/// Rays closer to parallel with the quad than this miss it.
const MIN_APPROACH: f32 = 1e-4;

/// Where the quad is and how big, in the reference space and in egui points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadPlacement {
    /// Centre and orientation. The image faces +Z, with +X to its right
    /// and +Y up, as `XrCompositionLayerQuad` shows it.
    pub pose: Pose,
    /// Width and height in metres.
    pub size_m: [f32; 2],
    /// Width and height in egui points.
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

    /// Where a ray along -Z of `aim`, the direction of an OpenXR aim pose,
    /// meets the plane of the quad's front face, in egui points. `None` if
    /// it starts behind the quad or points away from it. Points outside the
    /// quad are returned as well.
    #[must_use]
    pub fn hit(&self, aim: &Pose) -> Option<Pos2> {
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
        Some(Pos2::new(
            (x / width + 0.5) * self.size_points.x,
            (0.5 - y / height) * self.size_points.y,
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

/// One hand's controller state for the pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerInput {
    /// The aim pose, or `None` while the controller is not tracked.
    pub aim: Option<Pose>,
    /// 0 to 1.
    pub trigger: f32,
}

/// Turns successive [`PointerInput`]s into egui pointer events: a move
/// while the ray is on the quad, a primary button press and release with
/// the trigger, and `PointerGone` when the ray leaves.
#[derive(Debug, Default)]
pub struct RayPointer {
    position: Option<Pos2>,
    pressed: bool,
}

impl RayPointer {
    /// Appends the events for `input` to `events` and returns where the
    /// pointer is on the quad, if it is.
    pub fn update(
        &mut self,
        quad: &QuadPlacement,
        input: PointerInput,
        events: &mut Vec<Event>,
    ) -> Option<Pos2> {
        let position = input
            .aim
            .and_then(|aim| quad.hit(&aim))
            .filter(|point| quad.contains(*point));
        let Some(position) = position else {
            if let Some(last) = self.position.take() {
                if self.pressed {
                    events.push(button(last, false));
                    self.pressed = false;
                }
                events.push(Event::PointerGone);
            }
            return None;
        };
        if self.position != Some(position) {
            events.push(Event::PointerMoved(position));
        }
        self.position = Some(position);
        let pressed = if self.pressed {
            input.trigger > TRIGGER_RELEASE
        } else {
            input.trigger >= TRIGGER_PRESS
        };
        if pressed != self.pressed {
            events.push(button(position, pressed));
            self.pressed = pressed;
        }
        Some(position)
    }
}

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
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

fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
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
    let length = direction.iter().map(|c| c * c).sum::<f32>().sqrt();
    let to = direction.map(|c| c / length);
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

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_1_SQRT_2;

    use super::*;

    const IDENTITY: Quat = [0.0, 0.0, 0.0, 1.0];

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

    #[test]
    fn a_ray_straight_ahead_hits_the_centre() {
        let hit = quad().hit(&aim([0.0, 1.5, 0.0], IDENTITY));
        assert_near(hit.expect("hits"), Pos2::new(320.0, 160.0));
    }

    #[test]
    fn right_and_up_in_metres_are_right_and_up_in_points() {
        // 0.25 m right and 0.125 m up of the centre: three quarters across,
        // one quarter down.
        let hit = quad().hit(&aim([0.25, 1.625, 0.0], IDENTITY));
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
        let hit = quad.hit(&aim([0.0, 1.5, 0.0], left));
        assert_near(hit.expect("hits"), Pos2::new(320.0, 160.0));
    }

    #[test]
    fn scripted_rays_hit_their_target() {
        let mut quad = quad();
        quad.pose.orientation = [0.1, 0.3, -0.05, 0.95];
        let length = quad
            .pose
            .orientation
            .iter()
            .map(|c| c * c)
            .sum::<f32>()
            .sqrt();
        quad.pose.orientation = quad.pose.orientation.map(|c| c / length);
        for target in [Pos2::new(10.0, 20.0), Pos2::new(600.0, 300.0)] {
            let ray = quad.ray_between(Pos2::new(320.0, 400.0), 0.6, target);
            assert_near(quad.hit(&ray).expect("hits"), target);
        }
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
            assert_near(quad.hit(&level).expect("hits"), Pos2::new(320.0, 160.0));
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
    fn the_trigger_clicks_once_with_hysteresis() {
        let quad = quad();
        let mut pointer = RayPointer::default();
        let mut events = Vec::new();
        let ray = Some(aim([0.0, 1.5, 0.0], IDENTITY));
        for trigger in [0.0, 0.69, 0.75, 0.5, 0.31, 0.29, 0.5] {
            pointer.update(&quad, PointerInput { aim: ray, trigger }, &mut events);
        }
        let centre = Pos2::new(320.0, 160.0);
        assert!(matches!(events[0], Event::PointerMoved(pos) if (pos - centre).length() < 0.01));
        let buttons: Vec<bool> = events
            .iter()
            .filter_map(|event| match event {
                Event::PointerButton { pressed, .. } => Some(*pressed),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, [true, false]);
    }

    #[test]
    fn leaving_the_quad_releases_and_clears_the_pointer() {
        let quad = quad();
        let mut pointer = RayPointer::default();
        let mut events = Vec::new();
        let on = Some(aim([0.0, 1.5, 0.0], IDENTITY));
        let off = Some(aim([2.0, 1.5, 0.0], IDENTITY));
        pointer.update(
            &quad,
            PointerInput {
                aim: on,
                trigger: 1.0,
            },
            &mut events,
        );
        events.clear();
        let position = pointer.update(
            &quad,
            PointerInput {
                aim: off,
                trigger: 1.0,
            },
            &mut events,
        );
        assert_eq!(position, None);
        assert!(matches!(
            events[0],
            Event::PointerButton { pressed: false, .. }
        ));
        assert!(matches!(events[1], Event::PointerGone));
        events.clear();
        pointer.update(
            &quad,
            PointerInput {
                aim: None,
                trigger: 0.0,
            },
            &mut events,
        );
        assert_eq!(events, []);
    }
}
