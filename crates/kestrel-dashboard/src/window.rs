//! The main window: a page for each state the daemon can be in, and the
//! four pages of a running daemon behind a view switcher.

use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::bridge::{Bridge, Command, Event};
use crate::format;
use crate::pages::{DevicesPage, PairingPage, SettingsPage, StatusPage};

/// The names of the pages, in switcher order.
pub const PAGES: [&str; 4] = ["status", "pairing", "devices", "settings"];

const START_COMMAND: &str = "systemctl --user start kestrel-server";

/// What every page may use: the daemon, page navigation and toasts.
#[derive(Debug, Clone)]
pub struct Context {
    pub bridge: Bridge,
    pub pages: adw::ViewStack,
    pub toasts: adw::ToastOverlay,
}

impl Context {
    pub fn show_page(&self, name: &str) {
        self.pages.set_visible_child_name(name);
    }

    pub fn is_showing(&self, page: &str) -> bool {
        self.pages.visible_child_name().as_deref() == Some(page)
    }

    pub fn toast(&self, title: &str) {
        let toast = adw::Toast::builder().title(title).use_markup(false).build();
        self.toasts.add_toast(toast);
    }
}

/// The window's contents and what each event changes in them.
struct Window {
    context: Context,
    views: gtk::Stack,
    no_bus: adw::StatusPage,
    status: Rc<StatusPage>,
    pairing: Rc<PairingPage>,
    devices: Rc<DevicesPage>,
    settings: Rc<SettingsPage>,
    pairing_tab: adw::ViewStackPage,
    /// The name of each pairing request seen, by id, for the toast when
    /// it ends; the request may be gone from the snapshot by then.
    request_names: HashMap<u64, String>,
}

pub fn build(app: &adw::Application) -> adw::ApplicationWindow {
    let (bridge, events) = Bridge::start();
    let context = Context {
        bridge,
        pages: adw::ViewStack::new(),
        toasts: adw::ToastOverlay::new(),
    };
    let status = StatusPage::new(&context);
    let pairing = PairingPage::new(&context);
    let devices = DevicesPage::new(&context);
    let settings = SettingsPage::new(&context);
    let tab = |widget: &gtk::Widget, index: usize, title: &str, icon: &str| {
        let page = context
            .pages
            .add_titled_with_icon(widget, Some(PAGES[index]), title, icon);
        page.set_use_underline(true);
        page
    };
    tab(
        status.widget(),
        0,
        "_Status",
        "network-wireless-signal-excellent-symbolic",
    );
    let pairing_tab = tab(pairing.widget(), 1, "_Pairing", "insert-link-symbolic");
    tab(
        devices.widget(),
        2,
        "_Devices",
        "video-joined-displays-symbolic",
    );
    tab(settings.widget(), 3, "S_ettings", "emblem-system-symbolic");

    let no_bus = adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title("Cannot reach the session bus")
        .build();
    let views = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    views.add_named(&loading_view(), Some("loading"));
    views.add_named(&missing_view(), Some("missing"));
    views.add_named(&state_view(&no_bus), Some("no-bus"));
    let (main, narrow) = main_view(&context);
    views.add_named(&main, Some("main"));
    views.set_visible_child_name("loading");

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("KestrelVR")
        .default_width(760)
        .default_height(820)
        .width_request(360)
        .height_request(294)
        .content(&views)
        .build();
    window.add_breakpoint(narrow);
    window.add_action_entries([show_page_action(&context)]);

    let mut window_state = Window {
        context,
        views,
        no_bus,
        status,
        pairing,
        devices,
        settings,
        pairing_tab,
        request_names: HashMap::new(),
    };
    glib::spawn_future_local(async move {
        while let Ok(event) = events.recv().await {
            window_state.handle(event);
        }
    });
    window
}

/// The header bar with the view switcher over the pages, and the
/// breakpoint that moves the switcher to the bottom on narrow windows.
fn main_view(context: &Context) -> (adw::ToolbarView, adw::Breakpoint) {
    let switcher = adw::ViewSwitcher::builder()
        .stack(&context.pages)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    let switcher_bar = adw::ViewSwitcherBar::builder()
        .stack(&context.pages)
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::builder().title_widget(&switcher).build());
    view.add_bottom_bar(&switcher_bar);
    context.toasts.set_child(Some(&context.pages));
    view.set_content(Some(&context.toasts));
    let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        550.0,
        adw::LengthUnit::Sp,
    ));
    narrow.add_setter(&switcher, "visible", Some(&false.to_value()));
    narrow.add_setter(&switcher_bar, "reveal", Some(&true.to_value()));
    (view, narrow)
}

fn loading_view() -> adw::ToolbarView {
    state_view(
        &adw::StatusPage::builder()
            .paintable(&adw::SpinnerPaintable::new(None::<&gtk::Widget>))
            .title("Connecting to kestrel-server")
            .build(),
    )
}

fn missing_view() -> adw::ToolbarView {
    let copy = gtk::Button::builder()
        .label("_Copy Command")
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    copy.connect_clicked(|button| button.clipboard().set_text(START_COMMAND));
    state_view(
        &adw::StatusPage::builder()
            .icon_name("network-offline-symbolic")
            .title("kestrel-server is not running")
            .description(format!(
                "Start it with <tt>{START_COMMAND}</tt>. This window connects to it when it \
                 starts."
            ))
            .child(&copy)
            .build(),
    )
}

/// A full-window page with its own header bar, for the views without the
/// switcher.
fn state_view(content: &adw::StatusPage) -> adw::ToolbarView {
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(content));
    view
}

/// `win.show-page`, which the Alt+number shortcuts call.
fn show_page_action(context: &Context) -> gio::ActionEntry<adw::ApplicationWindow> {
    let context = context.clone();
    gio::ActionEntry::builder("show-page")
        .parameter_type(Some(glib::VariantTy::STRING))
        .activate(move |_, _, page| {
            if let Some(page) = page.and_then(glib::Variant::str) {
                context.show_page(page);
            }
        })
        .build()
}

impl Window {
    fn handle(&mut self, event: Event) {
        match event {
            Event::NoBus(error) => {
                self.no_bus
                    .set_description(Some(&glib::markup_escape_text(&format!(
                        "The dashboard talks to kestrel-server on the D-Bus session bus, and \
                         connecting to it failed: {error}. Start the dashboard from a desktop \
                         session."
                    ))));
                self.views.set_visible_child_name("no-bus");
            }
            Event::DaemonMissing => self.views.set_visible_child_name("missing"),
            Event::Snapshot(snapshot) => {
                self.status.update(&snapshot);
                self.pairing.update(&snapshot);
                self.devices.update(&snapshot);
                self.settings.update(&snapshot);
                let waiting = u32::try_from(snapshot.requests.len()).unwrap_or(u32::MAX);
                self.pairing_tab.set_badge_number(waiting);
                self.pairing_tab.set_needs_attention(waiting > 0);
                for request in &snapshot.requests {
                    let name = format::device_name(&request.name);
                    if !self.request_names.contains_key(&request.id) {
                        self.context.toasts.upcast_ref::<gtk::Widget>().announce(
                            &format!("{name} asks to pair"),
                            gtk::AccessibleAnnouncementPriority::Medium,
                        );
                    }
                    self.request_names.insert(request.id, name.to_owned());
                }
                self.views.set_visible_child_name("main");
            }
            Event::PairingFinished {
                id,
                result,
                message,
            } => self.pairing_finished(id, &result, &message),
            Event::Done { command, result } => {
                self.pairing.done(&command, &result);
                self.settings.done(&command, &result);
                self.command_done(&command, &result);
            }
        }
    }

    /// Toasts for requests that ended without this window's doing.
    fn pairing_finished(&mut self, id: u64, result: &str, message: &str) {
        let name = self.request_names.remove(&id);
        match result {
            "paired" => {
                let name = name.as_deref().unwrap_or("the headset");
                self.context.toast(&format!("Paired with {name}"));
            }
            "timed-out" | "disconnected" | "failed" => self.context.toast(message),
            _ => {}
        }
    }

    /// Toasts for the commands' outcomes the pages do not show themselves.
    fn command_done(&self, command: &Command, result: &Result<(), String>) {
        match (command, result) {
            (_, Err(message)) => self.context.toast(message),
            (Command::RevokeDevice { name, .. }, Ok(())) => {
                self.context
                    .toast(&format!("Unpaired {}", format::device_name(name)));
            }
            (Command::StopSession, Ok(())) => self.context.toast("Session ended"),
            _ => {}
        }
    }
}
