//! The VR View page: what the headset shows, from the session's
//! `kestrelvr.view` PipeWire node, with a window to pop it out into.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use kestrel_dbus::SessionState;

use crate::bridge::Snapshot;
use crate::view_display::ViewDisplay;
use crate::view_feed::ViewFeed;
use crate::view_window::ViewWindow;

#[derive(Debug)]
pub struct VrViewPage {
    page: gtk::Box,
    display: Rc<ViewDisplay>,
    feed: ViewFeed,
    app_running: Cell<bool>,
    pop_out: RefCell<Option<ViewWindow>>,
}

impl VrViewPage {
    pub fn new(feed: &ViewFeed) -> Rc<Self> {
        let display = ViewDisplay::new(feed);
        let node = gtk::Label::builder()
            .label(format!(
                "Recorders can capture the PipeWire node {} or the pop-out window.",
                kestrel_view::NODE_NAME
            ))
            .xalign(0.0)
            .wrap(true)
            .hexpand(true)
            .css_classes(["dim-label", "caption"])
            .build();
        let pop_out = gtk::Button::builder()
            .label("P_op Out")
            .use_underline(true)
            .tooltip_text("Show the view in its own window")
            .valign(gtk::Align::Center)
            .build();
        let bar = gtk::Box::builder()
            .spacing(12)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(12)
            .margin_end(12)
            .build();
        bar.append(&node);
        bar.append(&pop_out);
        bar.set_visible(false);
        display.connect_showing_changed({
            let bar = bar.clone();
            move |showing| bar.set_visible(showing)
        });
        let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        page.append(display.widget());
        page.append(&bar);

        let page = Rc::new(Self {
            page,
            display,
            feed: feed.clone(),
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
        let running = app_running(snapshot);
        self.app_running.set(running);
        self.display.set_app_running(running);
        if let Some(pop_out) = self.pop_out.borrow().as_ref() {
            pop_out.set_app_running(running);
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
