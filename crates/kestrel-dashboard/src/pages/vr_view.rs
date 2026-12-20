//! The VR View page: what the headset shows, from the session's
//! `kestrelvr.view` PipeWire node, with the eye it shows and a window to
//! pop it out into.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use kestrel_dbus::SessionState;

use crate::bridge::{Command, Snapshot};
use crate::view_display::ViewDisplay;
use crate::view_feed::ViewFeed;
use crate::view_window::ViewWindow;
use crate::window::Context;

/// The setting [`EyePicker`] changes.
const VIEW_EYE: [(&str, &str); 2] = [("left", "Left eye"), ("right", "Right eye")];
const VIEW_EYE_KEY: &str = "view-eye";

#[derive(Debug)]
pub struct VrViewPage {
    page: gtk::Box,
    display: Rc<ViewDisplay>,
    feed: ViewFeed,
    eye: EyePicker,
    app_running: Cell<bool>,
    pop_out: RefCell<Option<ViewWindow>>,
}

/// Linked buttons for the `view-eye` setting, one per eye.
#[derive(Debug)]
struct EyePicker {
    widget: gtk::Box,
    buttons: Vec<gtk::ToggleButton>,
    /// The index in [`VIEW_EYE`] of the daemon's value.
    applied: Cell<usize>,
    /// Set while the buttons show the daemon's value, so that the change
    /// is not sent back.
    updating: Rc<Cell<bool>>,
}

impl VrViewPage {
    pub fn new(context: &Context, feed: &ViewFeed) -> Rc<Self> {
        let display = ViewDisplay::new(feed);
        let eye = EyePicker::new(context);
        let node = gtk::Label::builder()
            .label(format!("PipeWire source    {}", kestrel_view::NODE_NAME))
            .selectable(true)
            .xalign(0.0)
            .wrap(true)
            .hexpand(true)
            .css_classes(["dim-label", "caption"])
            .build();
        let pop_out = gtk::Button::builder()
            .label("P_op out")
            .use_underline(true)
            .tooltip_text("Show the view in its own window")
            .valign(gtk::Align::Center)
            .build();
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        eye.widget.set_hexpand(true);
        eye.widget.set_halign(gtk::Align::Start);
        controls.append(&eye.widget);
        controls.append(&pop_out);
        let bar = gtk::Box::new(gtk::Orientation::Vertical, 12);
        bar.append(&controls);
        bar.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        bar.append(&node);
        bar.set_visible(false);
        display.connect_showing_changed({
            let bar = bar.clone();
            move |showing| bar.set_visible(showing)
        });
        let page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(16)
            .margin_bottom(16)
            .margin_start(16)
            .margin_end(16)
            .build();
        page.append(display.widget());
        page.append(&bar);

        let page = Rc::new(Self {
            page,
            display,
            feed: feed.clone(),
            eye,
            app_running: Cell::new(false),
            pop_out: RefCell::default(),
        });
        pop_out.connect_clicked({
            let page = Rc::downgrade(&page);
            move |_| {
                if let Some(page) = page.upgrade() {
                    page.present_pop_out();
                }
            }
        });
        page
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.page.upcast_ref()
    }

    pub fn update(&self, snapshot: &Snapshot) {
        if let Some(value) = snapshot.settings.get(VIEW_EYE_KEY) {
            self.eye.set_applied(value);
        }
        let running = app_running(snapshot);
        self.app_running.set(running);
        self.display.set_app_running(running);
        if let Some(pop_out) = self.pop_out.borrow().as_ref() {
            pop_out.set_app_running(running);
        }
    }

    /// Shows the daemon's eye again when it refused a change from the
    /// picker. The window's toast says why.
    pub fn done(&self, command: &Command, result: &Result<(), String>) {
        if let (Command::SetSetting { key, .. }, Err(_)) = (command, result)
            && key == VIEW_EYE_KEY
        {
            self.eye.restore();
        }
    }

    /// Closes the pop-out window, as when the main window closes.
    pub fn close_pop_out(&self) {
        let pop_out = self.pop_out.borrow_mut().take();
        if let Some(pop_out) = pop_out {
            pop_out.window().close();
        }
    }

    /// Raises the pop-out window, opening it first if it is not open.
    fn present_pop_out(self: &Rc<Self>) {
        if let Some(pop_out) = self.pop_out.borrow().as_ref() {
            pop_out.window().present();
            return;
        }
        let application = self
            .page
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|window| window.application());
        let pop_out = ViewWindow::new(application.as_ref(), &self.feed);
        pop_out.set_app_running(self.app_running.get());
        pop_out.window().connect_close_request({
            let page = Rc::downgrade(self);
            move |_| {
                if let Some(page) = page.upgrade() {
                    page.pop_out.borrow_mut().take();
                }
                glib::Propagation::Proceed
            }
        });
        pop_out.window().present();
        *self.pop_out.borrow_mut() = Some(pop_out);
    }
}

impl EyePicker {
    fn new(context: &Context) -> Self {
        let widget = gtk::Box::builder()
            .css_classes(["linked"])
            .accessible_role(gtk::AccessibleRole::Group)
            .valign(gtk::Align::Center)
            .tooltip_text("The headset eye the view shows")
            .build();
        widget.update_property(&[gtk::accessible::Property::Label("Eye")]);
        let updating = Rc::new(Cell::new(false));
        let mut buttons: Vec<gtk::ToggleButton> = Vec::new();
        for (value, title) in VIEW_EYE {
            let button = gtk::ToggleButton::builder()
                .label(format!("_{title}"))
                .use_underline(true)
                .build();
            if let Some(first) = buttons.first() {
                button.set_group(Some(first));
            }
            button.connect_toggled({
                let context = context.clone();
                let updating = Rc::clone(&updating);
                move |button| {
                    if button.is_active() && !updating.get() {
                        context.bridge.send(Command::SetSetting {
                            key: VIEW_EYE_KEY.to_owned(),
                            value: value.to_owned(),
                        });
                    }
                }
            });
            widget.append(&button);
            buttons.push(button);
        }
        let picker = Self {
            widget,
            buttons,
            applied: Cell::new(0),
            updating,
        };
        picker.restore();
        picker
    }

    /// Shows the daemon's `value`.
    fn set_applied(&self, value: &str) {
        if let Some(index) = VIEW_EYE.iter().position(|(name, _)| *name == value) {
            self.applied.set(index);
            self.restore();
        }
    }

    /// Shows the daemon's value again.
    fn restore(&self) {
        self.updating.set(true);
        if let Some(button) = self.buttons.get(self.applied.get()) {
            button.set_active(true);
        }
        self.updating.set(false);
    }
}

/// Whether an app runs in the session, and so draws frames.
fn app_running(snapshot: &Snapshot) -> bool {
    snapshot.apps > 0
        && matches!(
            snapshot.state.parse(),
            Ok(SessionState::Waiting | SessionState::Streaming | SessionState::LinkLost)
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(state: SessionState, apps: u32) -> Snapshot {
        Snapshot {
            state: state.as_str().to_owned(),
            apps,
            ..Snapshot::default()
        }
    }

    #[test]
    fn an_app_runs_while_the_session_runs_with_apps() {
        for state in [
            SessionState::Waiting,
            SessionState::Streaming,
            SessionState::LinkLost,
        ] {
            assert!(app_running(&snapshot(state, 1)));
            assert!(!app_running(&snapshot(state, 0)));
        }
    }

    #[test]
    fn no_app_runs_without_a_session() {
        assert!(!app_running(&snapshot(SessionState::Idle, 1)));
        assert!(!app_running(&snapshot(SessionState::Starting, 1)));
        assert!(!app_running(&Snapshot::default()));
    }
}
