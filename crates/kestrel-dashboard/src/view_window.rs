//! The VR View's pop-out window. It is a normal top-level window, not a
//! dialog of the main window, so screen recorders list it, and in
//! fullscreen it shows only the frame.

use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::view_display::ViewDisplay;
use crate::view_feed::ViewFeed;

#[derive(Debug)]
pub struct ViewWindow {
    window: adw::Window,
    display: Rc<ViewDisplay>,
}

impl ViewWindow {
    pub fn new(application: Option<&gtk::Application>, feed: &ViewFeed) -> Self {
        let display = ViewDisplay::new(feed);
        display.picture().add_css_class("vr-view-frame");
        let fullscreen = gtk::Button::builder()
            .icon_name("view-fullscreen-symbolic")
            .tooltip_text("Fullscreen (F11)")
            .build();
        fullscreen.update_property(&[gtk::accessible::Property::Label("Fullscreen")]);
        let header = adw::HeaderBar::new();
        header.pack_end(&fullscreen);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(display.widget()));

        let window = adw::Window::builder()
            .title("VR View")
            .default_width(960)
            .default_height(540)
            .width_request(360)
            .height_request(294)
            .content(&view)
            .build();
        window.set_application(application);
        fullscreen.connect_clicked({
            let window = window.downgrade();
            move |_| {
                if let Some(window) = window.upgrade() {
                    toggle_fullscreen(window.upcast_ref());
                }
            }
        });
        window.connect_fullscreened_notify(move |window| {
            view.set_reveal_top_bars(!window.is_fullscreen());
        });
        window.add_controller(shortcuts());
        let double_click = gtk::GestureClick::new();
        double_click.connect_pressed({
            let window = window.downgrade();
            move |_, presses, _, _| {
                if let (2, Some(window)) = (presses, window.upgrade()) {
                    toggle_fullscreen(window.upcast_ref());
                }
            }
        });
        display.widget().add_controller(double_click);
        Self { window, display }
    }

    pub fn window(&self) -> &adw::Window {
        &self.window
    }

    pub fn set_app_running(&self, running: bool) {
        self.display.set_app_running(running);
    }
}

fn toggle_fullscreen(window: &gtk::Window) {
    window.set_fullscreened(!window.is_fullscreen());
}

/// F11 toggles fullscreen and Escape leaves it.
fn shortcuts() -> gtk::ShortcutController {
    let controller = gtk::ShortcutController::new();
    controller.set_scope(gtk::ShortcutScope::Managed);
    controller.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("F11"),
        Some(gtk::CallbackAction::new(|widget, _| {
            if let Some(window) = widget.downcast_ref::<gtk::Window>() {
                toggle_fullscreen(window);
            }
            glib::Propagation::Stop
        })),
    ));
    controller.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("Escape"),
        Some(gtk::CallbackAction::new(|widget, _| {
            match widget.downcast_ref::<gtk::Window>() {
                Some(window) if window.is_fullscreen() => {
                    window.unfullscreen();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        })),
    ));
    controller
}
