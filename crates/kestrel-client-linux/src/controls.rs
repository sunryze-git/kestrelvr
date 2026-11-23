//! Controller buttons and axes on the desktop: keys held in the window, or a
//! script that presses one control after another.

use std::collections::HashSet;
use std::fmt;

use kestrel_proto::Hand;
use kestrel_proto::input::{Buttons, ControllerInput};

/// A control of an Oculus Touch controller, as the desktop presses it.
/// Primary is A or X, secondary is B or Y.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Control {
    Trigger,
    Squeeze,
    Primary,
    Secondary,
    Menu,
    StickUp,
    StickDown,
    StickLeft,
    StickRight,
}

/// Controls held down, by hand.
pub type Held = HashSet<(Hand, Control)>;

/// What the script presses in each second of its cycle, for the first half
/// of the second. The menu button is left out: apps such as `hello_xr` quit
/// on it.
const SCRIPT: [(Hand, Control); 8] = [
    (Hand::Left, Control::Squeeze),
    (Hand::Right, Control::Squeeze),
    (Hand::Left, Control::Trigger),
    (Hand::Right, Control::Trigger),
    (Hand::Left, Control::Primary),
    (Hand::Left, Control::Secondary),
    (Hand::Right, Control::Primary),
    (Hand::Right, Control::Secondary),
];

/// The control the script holds `seconds` after it started.
pub fn scripted(seconds: f64) -> Option<(Hand, Control)> {
    if seconds < 0.0 || seconds.fract() >= 0.5 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "whole seconds since the start, which is not negative"
    )]
    let second = seconds as usize;
    Some(SCRIPT[second % SCRIPT.len()])
}

/// `hand`'s buttons and axes at `time`, from the controls held on it.
pub fn input(held: &Held, hand: Hand, time: i64) -> ControllerInput {
    let is_held = |control| held.contains(&(hand, control));
    let axis = |positive, negative| match (is_held(positive), is_held(negative)) {
        (true, false) => 1.0,
        (false, true) => -1.0,
        _ => 0.0,
    };
    let [x, y] = [
        axis(Control::StickRight, Control::StickLeft),
        axis(Control::StickUp, Control::StickDown),
    ];
    // The stick moves within a circle, so a diagonal is shorter than 1
    // on each axis.
    let scale = if x != 0.0 && y != 0.0 {
        std::f32::consts::FRAC_1_SQRT_2
    } else {
        1.0
    };
    let mut buttons = Buttons::empty();
    for (control, pressed) in [
        (
            Control::Primary,
            Buttons::PRIMARY_CLICK | Buttons::PRIMARY_TOUCH,
        ),
        (
            Control::Secondary,
            Buttons::SECONDARY_CLICK | Buttons::SECONDARY_TOUCH,
        ),
        (Control::Menu, Buttons::MENU_CLICK),
        (Control::Trigger, Buttons::TRIGGER_TOUCH),
    ] {
        if is_held(control) {
            buttons |= pressed;
        }
    }
    if x != 0.0 || y != 0.0 {
        buttons |= Buttons::THUMBSTICK_TOUCH;
    }
    ControllerInput {
        time,
        hand,
        buttons,
        trigger: if is_held(Control::Trigger) { 1.0 } else { 0.0 },
        squeeze: if is_held(Control::Squeeze) { 1.0 } else { 0.0 },
        thumbstick: [x * scale, y * scale],
    }
}

/// Names the held controls for the log, such as `left squeeze, right A`.
pub struct Names<'a>(pub &'a Held);

impl fmt::Display for Names<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<String> = self
            .0
            .iter()
            .map(|&(hand, control)| {
                let (side, primary, secondary) = match hand {
                    Hand::Left => ("left", "X", "Y"),
                    Hand::Right => ("right", "A", "B"),
                };
                let name = match control {
                    Control::Trigger => "trigger",
                    Control::Squeeze => "squeeze",
                    Control::Primary => primary,
                    Control::Secondary => secondary,
                    Control::Menu => "menu",
                    Control::StickUp => "thumbstick up",
                    Control::StickDown => "thumbstick down",
                    Control::StickLeft => "thumbstick left",
                    Control::StickRight => "thumbstick right",
                };
                format!("{side} {name}")
            })
            .collect();
        if names.is_empty() {
            return f.write_str("none");
        }
        names.sort();
        f.write_str(&names.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_presses_each_control_for_half_a_second() {
        assert_eq!(scripted(0.2), Some((Hand::Left, Control::Squeeze)));
        assert_eq!(scripted(0.7), None);
        assert_eq!(scripted(1.0), Some((Hand::Right, Control::Squeeze)));
        assert_eq!(scripted(7.4), Some((Hand::Right, Control::Secondary)));
        assert_eq!(scripted(8.1), Some((Hand::Left, Control::Squeeze)));
        assert_eq!(scripted(-1.0), None);
    }

    #[test]
    fn held_controls_become_buttons_and_axes() {
        let held = Held::from([
            (Hand::Right, Control::Primary),
            (Hand::Right, Control::Trigger),
            (Hand::Right, Control::StickUp),
            (Hand::Right, Control::StickLeft),
            (Hand::Left, Control::Squeeze),
        ]);
        let right = input(&held, Hand::Right, 0);
        assert_eq!(
            right.buttons,
            Buttons::PRIMARY_CLICK
                | Buttons::PRIMARY_TOUCH
                | Buttons::TRIGGER_TOUCH
                | Buttons::THUMBSTICK_TOUCH
        );
        assert_eq!((right.trigger, right.squeeze), (1.0, 0.0));
        let [x, y] = right.thumbstick;
        assert!((x + std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        assert!((y - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);

        let left = input(&held, Hand::Left, 0);
        assert_eq!(left.buttons, Buttons::empty());
        assert_eq!((left.squeeze, left.thumbstick), (1.0, [0.0, 0.0]));
    }

    #[test]
    fn opposite_stick_keys_cancel() {
        let held = Held::from([
            (Hand::Left, Control::StickUp),
            (Hand::Left, Control::StickDown),
        ]);
        let left = input(&held, Hand::Left, 0);
        assert_eq!(left.thumbstick, [0.0, 0.0]);
        assert_eq!(left.buttons, Buttons::empty());
    }

    #[test]
    fn names_follow_the_touch_labels() {
        let held = Held::from([
            (Hand::Right, Control::Primary),
            (Hand::Left, Control::Secondary),
        ]);
        assert_eq!(Names(&held).to_string(), "left Y, right A");
        assert_eq!(Names(&Held::new()).to_string(), "none");
    }
}
