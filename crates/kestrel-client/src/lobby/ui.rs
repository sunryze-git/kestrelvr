//! Runs the lobby's egui frames: routes controller input to the panel,
//! draws the screen when something changed and places the panel and the
//! aim ray. The grip moves the panel, which then appears in the same place
//! relative to the head's heading.

use std::time::{Duration, Instant};

use egui::{
    ClippedPrimitive, Color32, Id, LayerId, Order, Pos2, RawInput, Rect, TexturesDelta, ViewportId,
};
use kestrel_proto::{Hand, Pose};

use super::fonts::Fonts;
use super::input::{
    ControllerState, PointerRouter, QuadPlacement, below_heading, place_by_heading, ray_quad,
    relative_to_heading,
};
use super::kit::{Kit, PANEL, WELL};
use super::model::{Lobby, Screen};
use super::screens::{self, ScreenState};

/// The panel's width in metres; its height follows its aspect. At
/// [`PANEL_DISTANCE_M`] it spans 53 by 35 degrees.
pub const PANEL_WIDTH_M: f32 = 1.3;

/// How far in front of the head the panel appears, in metres.
pub const PANEL_DISTANCE_M: f32 = 1.3;

/// Panel pixels per egui point. The panel's 1600 pixels across give 30 per
/// degree, above the Steam Frame's average of about 21 (2160 pixels over
/// about 105 degrees), so the compositor scales text down rather than up.
const PIXELS_PER_POINT: f32 = 1.25;

/// How far below the head's height the panel sits while the foveation
/// calibration shows the band, in radians. Its top edge, about 26.8
/// degrees down, then stays below the largest band Light foveated encoding
/// allows, 40% of the view, which reaches 25.5 degrees below the center of
/// Monado's 100-degree views (`server/monado/hmd.cpp`).
const CALIBRATION_PITCH: f32 = 0.77;

/// Where the panel stands before the head is tracked: 1.5 m up and
/// [`PANEL_DISTANCE_M`] ahead in the reference space.
const DEFAULT_PANEL: Pose = Pose {
    orientation: [0.0, 0.0, 0.0, 1.0],
    position: [0.0, 1.5, -PANEL_DISTANCE_M],
};

/// Where the panel appears relative to the head's heading until the grip
/// moves it: [`PANEL_DISTANCE_M`] ahead at the head's height, facing it.
const AHEAD: Pose = Pose {
    orientation: [0.0, 0.0, 0.0, 1.0],
    position: [0.0, 0.0, -PANEL_DISTANCE_M],
};

/// How often animations such as the searching rings are drawn.
const ANIMATION_INTERVAL: Duration = Duration::from_millis(33);

/// egui's distance a press may move and still click, in points. A held
/// controller trembles further than a mouse.
const MAX_CLICK_DISTANCE: f32 = 24.0;

/// The pointer dot's radius and the width of its dark ring.
const POINTER_RADIUS: f32 = 13.0;
const POINTER_RING: f32 = 4.0;

/// Where the panel goes in front of the head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spot {
    /// Where it appears outside the calibration, as the grip last left it.
    AppearsAt,
    /// Below the head, while the foveation calibration shows the band.
    Calibration,
}

/// egui's output for the panel, tessellated.
#[derive(Debug)]
pub struct Drawn {
    pub textures: TexturesDelta,
    pub primitives: Vec<ClippedPrimitive>,
    pub pixels_per_point: f32,
}

/// What a lobby frame shows and costs.
#[derive(Debug, Default)]
pub struct UiFrame {
    /// The panel's new image, or `None` to keep the last one.
    pub drawn: Option<Drawn>,
    /// Where the panel is, or `None` while it is hidden.
    pub panel: Option<QuadPlacement>,
    /// The aim ray's quad: its pose and its width and length in metres.
    pub ray: Option<(Pose, [f32; 2])>,
    /// A hand to tick: the pointer moved onto another control.
    pub tick: Option<Hand>,
    /// egui's input, layout and shapes.
    pub run: Duration,
    /// egui's tessellation.
    pub tessellate: Duration,
}

/// The lobby's egui context and pointer.
pub struct LobbyUi {
    ctx: egui::Context,
    router: PointerRouter,
    placement: QuadPlacement,
    /// Where the panel was placed in front of a tracked head since it last
    /// appeared, if it was.
    placed: Option<Spot>,
    /// Where the panel appears, relative to the head's heading. Letting go
    /// of the grip sets it.
    appears_at: Pose,
    /// Whether the grip held the panel in the last frame.
    held: bool,
    screens: ScreenState,
    started: Instant,
    last_frame: Option<Instant>,
    /// When an animation or countdown needs the next draw.
    next_draw: Option<Instant>,
    hovered: Option<Id>,
    visible: bool,
    max_texture_side: usize,
}

impl std::fmt::Debug for LobbyUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LobbyUi")
            .field("placement", &self.placement)
            .field("visible", &self.visible)
            .finish_non_exhaustive()
    }
}

impl LobbyUi {
    /// A context with only `fonts`, for a GPU whose textures are at most
    /// `max_texture_side` pixels on a side.
    #[must_use]
    pub fn new(fonts: &Fonts, max_texture_side: usize, now: Instant) -> Self {
        let ctx = egui::Context::default();
        ctx.set_fonts(fonts.definitions());
        ctx.options_mut(|options| options.input_options.max_click_dist = MAX_CLICK_DISTANCE);
        let size_m = [PANEL_WIDTH_M, PANEL_WIDTH_M * PANEL.y / PANEL.x];
        Self {
            ctx,
            router: PointerRouter::default(),
            placement: QuadPlacement {
                pose: DEFAULT_PANEL,
                size_m,
                size_points: PANEL,
                drawn: screens::surface(Screen::Hidden),
            },
            placed: None,
            appears_at: AHEAD,
            held: false,
            screens: ScreenState::default(),
            started: now,
            last_frame: None,
            next_draw: None,
            hovered: None,
            visible: false,
            max_texture_side,
        }
    }

    /// The panel's size in pixels, for its swapchain.
    #[must_use]
    pub fn size_px() -> [u32; 2] {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the panel's size is a small whole number"
        )]
        let size = [PANEL.x * PIXELS_PER_POINT, PANEL.y * PIXELS_PER_POINT].map(|side| side as u32);
        size
    }

    /// Places the panel in front of `head` once it is tracked, each time the
    /// panel appears, and when the calibration starts or stops showing the
    /// band, which puts it below the head.
    fn place(&mut self, spot: Spot, head: Option<Pose>) {
        if self.placed == Some(spot) {
            return;
        }
        let Some(head) = head else {
            return;
        };
        let relative = match spot {
            Spot::AppearsAt => self.appears_at,
            Spot::Calibration => below_heading(PANEL_DISTANCE_M, CALIBRATION_PITCH),
        };
        self.placement.pose = place_by_heading(&head, &relative);
        self.placed = Some(spot);
    }

    /// Sets the part of the panel the grip holds. The grip does not move the
    /// panel off the calibration's spot, which keeps it clear of the band.
    fn set_held_surface(&mut self, spot: Spot, screen: Screen) {
        self.placement.drawn = match spot {
            Spot::AppearsAt => screens::surface(screen),
            Spot::Calibration => {
                self.router.drop_grab();
                Rect::NOTHING
            }
        };
    }

    /// Runs one frame at `now` with `input`, and draws the screen if it
    /// changed.
    pub fn frame(&mut self, lobby: &mut Lobby, input: &ControllerState, now: Instant) -> UiFrame {
        let elapsed = self
            .last_frame
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last));
        self.last_frame = Some(now);
        let mut frame = UiFrame::default();

        let spot = if lobby.is_calibrating() {
            Spot::Calibration
        } else {
            Spot::AppearsAt
        };
        self.set_held_surface(spot, lobby.screen());
        let routed = self.router.update(&mut self.placement, input, elapsed);
        if routed.menu_pressed {
            lobby.menu_button();
        }
        let visible = lobby.screen() != Screen::Hidden;
        let appeared = visible && !self.visible;
        self.visible = visible;
        let held = routed.grabbed && visible;
        let held_changed = self.follow_hold(held, input.head);
        if !visible {
            self.router.drop_grab();
            self.placed = None;
            return frame;
        }
        self.place(spot, input.head);
        if held_changed && held {
            frame.tick = Some(self.router.owner());
        }
        frame.panel = Some(self.placement);
        frame.ray = routed.ray.map(|(aim, reach)| {
            let eye = input.head.map_or(aim.position, |head| head.position);
            ray_quad(&aim, reach, eye)
        });

        let due = self.next_draw.is_some_and(|at| at <= now);
        let changed = lobby.take_changed();
        if !(appeared
            || changed
            || due
            || held_changed
            || !routed.events.is_empty()
            || routed.scroll != 0.0)
        {
            return frame;
        }
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, PANEL)),
            time: Some(now.saturating_duration_since(self.started).as_secs_f64()),
            predicted_dt: elapsed.as_secs_f32(),
            max_texture_side: Some(self.max_texture_side),
            events: routed.events,
            focused: true,
            ..RawInput::default()
        };
        raw.viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(PIXELS_PER_POINT);
        let time = now.saturating_duration_since(self.started).as_secs_f64();
        let mut hovered = None;
        let mut next_draw = None;
        let started = Instant::now();
        let output = self.ctx.run_ui(raw, |ui| {
            let mut kit = Kit::new(ui, time);
            screens::draw(&mut kit, lobby, &mut self.screens, routed.scroll, held, now);
            hovered = kit.hovered;
            next_draw = match (kit.animating, kit.repaint_after) {
                (true, after) => {
                    Some(after.map_or(ANIMATION_INTERVAL, |after| after.min(ANIMATION_INTERVAL)))
                }
                (false, after) => after,
            };
            if let Some(pointer) = routed.pointer {
                let painter = ui
                    .ctx()
                    .layer_painter(LayerId::new(Order::Foreground, Id::unique("pointer")));
                painter.circle_filled(pointer, POINTER_RADIUS, WELL);
                painter.circle_filled(pointer, POINTER_RADIUS - POINTER_RING, Color32::WHITE);
            }
        });
        frame.run = started.elapsed();
        let egui_delay = output
            .viewport_output
            .get(&ViewportId::ROOT)
            .map_or(Duration::MAX, |viewport| viewport.repaint_delay);
        let delay = next_draw.map_or(egui_delay, |delay| delay.min(egui_delay));
        self.next_draw = (delay < Duration::MAX).then(|| now + delay);

        if hovered.is_some() && hovered != self.hovered {
            frame.tick = Some(self.router.owner());
        }
        self.hovered = hovered;

        let started = Instant::now();
        let primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        frame.tessellate = started.elapsed();
        frame.drawn = Some(Drawn {
            textures: output.textures_delta,
            primitives,
            pixels_per_point: output.pixels_per_point,
        });
        frame
    }

    /// Notes whether the grip holds the panel, and where it then appears
    /// once let go. Returns whether that changed.
    fn follow_hold(&mut self, grabbed: bool, head: Option<Pose>) -> bool {
        if self.held
            && !grabbed
            && let Some(head) = head
        {
            self.appears_at = relative_to_heading(&head, &self.placement.pose);
        }
        let changed = grabbed != self.held;
        self.held = grabbed;
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_2};

    use egui::pos2;

    use super::super::model::{PAIRING_TIME, Page};

    use super::super::scenes;
    use super::*;

    /// Once the pairing code ran out, the screen waits for the PC.
    #[test]
    fn an_expired_pairing_code_is_not_drawn_again() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let mut scene = scenes::all(config.path(), started)
            .into_iter()
            .find(|scene| scene.name == "2-pairing")
            .expect("the pairing scene");
        let mut ui = LobbyUi::new(&fonts, 8192, started);
        let input = scenes::input(None, false);
        let expired = started + PAIRING_TIME;
        // egui draws its first frames more than once.
        let draws_in_second = |ui: &mut LobbyUi, lobby: &mut Lobby, second: u64| {
            (0..100)
                .filter(|step| {
                    let now = expired + Duration::from_millis(second * 1000 + step * 10);
                    let drawn = ui.frame(lobby, &input, now).drawn;
                    drawn.map(|mut drawn| drawn.textures.clear()).is_some()
                })
                .count()
        };
        assert!(draws_in_second(&mut ui, &mut scene.lobby, 0) > 0);
        assert_eq!(draws_in_second(&mut ui, &mut scene.lobby, 1), 0);
    }

    /// The back button is 57 pixels tall, from 23 to 80. A ray 6 pixels
    /// above it still clicks it.
    #[test]
    fn a_ray_just_off_a_short_control_still_clicks_it() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let mut scene = scenes::all(config.path(), started)
            .into_iter()
            .find(|scene| scene.name == "3a-connecting")
            .expect("the connecting scene");
        let mut ui = LobbyUi::new(&fonts, 8192, started);
        let mut input = scenes::input(Some(pos2(80.0, 17.0)), false);
        let mut now = started;
        for trigger in [0.0, 1.0, 0.0] {
            input.hands[1].trigger = trigger;
            if let Some(mut drawn) = ui.frame(&mut scene.lobby, &input, now).drawn {
                drawn.textures.clear();
            }
            now += Duration::from_millis(100);
        }
        assert_eq!(scene.lobby.screen(), Screen::Pcs);
    }

    /// A hard trigger pull tilts the controller, so the pointer moves well
    /// past egui's click distance between press and release.
    #[test]
    fn a_press_that_moves_the_pointer_still_clicks() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let mut scene = scenes::all(config.path(), started)
            .into_iter()
            .find(|scene| scene.name == "3a-connecting")
            .expect("the connecting scene");
        let mut ui = LobbyUi::new(&fonts, 8192, started);
        let mut now = started;
        for (pointer, trigger) in [
            (pos2(80.0, 25.0), 0.0),
            (pos2(80.0, 25.0), 1.0),
            (pos2(80.0, 160.0), 1.0),
            (pos2(80.0, 160.0), 0.0),
        ] {
            let mut input = scenes::input(Some(pointer), false);
            input.hands[1].trigger = trigger;
            if let Some(mut drawn) = ui.frame(&mut scene.lobby, &input, now).drawn {
                drawn.textures.clear();
            }
            now += Duration::from_millis(100);
        }
        assert_eq!(scene.lobby.screen(), Screen::Pcs);
    }

    /// The controller tilts while the trigger travels to the press point,
    /// so the press lands where the pointer was when the pull began.
    #[test]
    fn a_press_lands_where_the_pull_began() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let mut scene = scenes::all(config.path(), started)
            .into_iter()
            .find(|scene| scene.name == "3a-connecting")
            .expect("the connecting scene");
        let mut ui = LobbyUi::new(&fonts, 8192, started);
        let mut now = started;
        for (pointer, trigger) in [
            (pos2(80.0, 25.0), 0.0),
            (pos2(80.0, 90.0), 0.4),
            (pos2(80.0, 160.0), 1.0),
            (pos2(80.0, 160.0), 0.0),
        ] {
            let mut input = scenes::input(Some(pointer), false);
            input.hands[1].trigger = trigger;
            if let Some(mut drawn) = ui.frame(&mut scene.lobby, &input, now).drawn {
                drawn.textures.clear();
            }
            now += Duration::from_millis(100);
        }
        assert_eq!(scene.lobby.screen(), Screen::Pcs);
    }

    /// Runs one frame 100 ms after the last and drops its drawing.
    fn step(
        ui: &mut LobbyUi,
        lobby: &mut Lobby,
        input: &ControllerState,
        now: &mut Instant,
    ) -> UiFrame {
        let mut frame = ui.frame(lobby, input, *now);
        if let Some(drawn) = &mut frame.drawn {
            drawn.textures.clear();
        }
        *now += Duration::from_millis(100);
        frame
    }

    /// Holding the panel by the back button and letting go stays on the
    /// screen.
    #[test]
    fn the_grip_on_a_button_does_not_click_it() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let mut now = Instant::now();
        let mut scene = scenes::all(config.path(), now)
            .into_iter()
            .find(|scene| scene.name == "3a-connecting")
            .expect("the connecting scene");
        let mut ui = LobbyUi::new(&fonts, 8192, now);
        let mut input = scenes::input(Some(pos2(80.0, 25.0)), false);
        for squeeze in [0.0, 1.0, 1.0, 0.0, 0.0] {
            input.hands[1].squeeze = squeeze;
            step(&mut ui, &mut scene.lobby, &input, &mut now);
        }
        assert_eq!(scene.lobby.screen(), Screen::Connecting);
    }

    /// A head at 1.5 m turned by `yaw` about Y.
    fn head(yaw: f32) -> Pose {
        let (sin, cos) = (yaw / 2.0).sin_cos();
        Pose {
            orientation: [0.0, sin, 0.0, cos],
            position: [0.0, 1.5, 0.0],
        }
    }

    #[test]
    fn a_moved_menu_comes_back_where_it_was_left_relative_to_the_heading() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let mut now = Instant::now();
        let mut scene = scenes::all(config.path(), now)
            .into_iter()
            .find(|scene| scene.name == "5-in-stream")
            .expect("the in-stream scene");
        let lobby = &mut scene.lobby;
        let mut ui = LobbyUi::new(&fonts, 8192, now);
        let mut input = ControllerState {
            head: Some(head(0.0)),
            ..ControllerState::default()
        };
        let placed = step(&mut ui, lobby, &input, &mut now).panel.expect("shown");

        // Hold the centre and swing the ray to the top left.
        let from = pos2(900.0, 700.0);
        input.hands[1].squeeze = 1.0;
        for to in [pos2(640.0, 400.0), pos2(200.0, 300.0)] {
            input.hands[1].aim = Some(placed.ray_between(from, 0.5, to));
            step(&mut ui, lobby, &input, &mut now);
        }
        input.hands[1].squeeze = 0.0;
        let moved = step(&mut ui, lobby, &input, &mut now).panel.expect("shown");
        assert!(moved.pose.position[0] < placed.pose.position[0] - 0.1);

        // Close the menu, turn a quarter left and open it again.
        input.hands[1].aim = None;
        for (yaw, menu) in [(0.0, true), (0.0, false), (FRAC_PI_2, true)] {
            input.head = Some(head(yaw));
            input.hands[0].menu = menu;
            step(&mut ui, lobby, &input, &mut now);
        }
        input.hands[0].menu = false;
        let back = step(&mut ui, lobby, &input, &mut now).panel.expect("shown");
        let [x, y, z] = moved.pose.position;
        let [back_x, back_y, back_z] = back.pose.position;
        let error = (back_x - z).hypot(back_y - y).hypot(back_z + x);
        assert!(error < 1e-4, "{back:?} is not {moved:?} turned");
        // A quarter turn about Y, then the moved orientation.
        let [qx, qy, qz, qw] = moved.pose.orientation.map(|c| c * FRAC_1_SQRT_2);
        let turned = [qx + qz, qy + qw, qz - qx, qw - qy];
        let alignment: f32 = back
            .pose
            .orientation
            .iter()
            .zip(turned)
            .map(|(a, b)| a * b)
            .sum();
        assert!(
            alignment.abs() > 0.99999,
            "{back:?} is not {moved:?} turned"
        );
    }

    #[test]
    fn the_calibration_lowers_the_panel_and_gives_back_the_moved_place() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let mut now = Instant::now();
        let mut scene = scenes::all(config.path(), now)
            .into_iter()
            .find(|scene| scene.name == "5-in-stream")
            .expect("the in-stream scene");
        let lobby = &mut scene.lobby;
        let mut ui = LobbyUi::new(&fonts, 8192, now);
        let mut input = ControllerState {
            head: Some(head(0.0)),
            ..ControllerState::default()
        };
        let placed = step(&mut ui, lobby, &input, &mut now).panel.expect("shown");

        // Move the menu to the left.
        let from = pos2(900.0, 700.0);
        input.hands[1].squeeze = 1.0;
        for to in [pos2(640.0, 400.0), pos2(200.0, 400.0)] {
            input.hands[1].aim = Some(placed.ray_between(from, 0.5, to));
            step(&mut ui, lobby, &input, &mut now);
        }
        input.hands[1].squeeze = 0.0;
        input.hands[1].aim = None;
        let moved = step(&mut ui, lobby, &input, &mut now).panel.expect("shown");

        lobby.show_page(Page::Calibration);
        let lowered = step(&mut ui, lobby, &input, &mut now).panel.expect("shown");
        let below = place_by_heading(
            &head(0.0),
            &below_heading(PANEL_DISTANCE_M, CALIBRATION_PITCH),
        );
        assert_eq!(lowered.pose, below);

        // The grip on the lowered panel does not move it.
        input.hands[1].squeeze = 1.0;
        for to in [pos2(640.0, 400.0), pos2(200.0, 300.0)] {
            input.hands[1].aim = Some(lowered.ray_between(from, 0.5, to));
            let frame = step(&mut ui, lobby, &input, &mut now);
            assert_eq!(frame.panel.expect("shown").pose, below);
        }
        input.hands[1].squeeze = 0.0;
        input.hands[1].aim = None;
        step(&mut ui, lobby, &input, &mut now);

        lobby.back();
        let back = step(&mut ui, lobby, &input, &mut now).panel.expect("shown");
        assert_eq!(back.pose, moved.pose);
    }
}
