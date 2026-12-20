//! The main window: a page for each state the daemon can be in, and the
//! pages of a running daemon behind a view switcher.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::bridge::{self, Bridge, Command, Event};
use crate::format;
use crate::pages::{DevicesPage, PairingPage, SettingsPage, StatusPage, VrViewPage};
use crate::view_feed::ViewFeed;

/// The names of the pages, in switcher order.
pub const PAGES: [&str; 4] = ["status", "headsets", "settings", "vr-view"];

const START_COMMAND: &str = "systemctl --user start kestrel-server";
const RESTART_COMMAND: &str = "systemctl --user restart kestrel-server";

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

    /// Shows `title` in a toast. `AdwToast` cuts its own title to one line,
    /// which hides the fix at the end of a long error message, so the title
    /// is a wrapping label. libadwaita then announces the toast without its
    /// text, so the text is announced here.
    pub fn toast(&self, title: &str) {
        let label = gtk::Label::builder()
            .label(title)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        let toast = adw::Toast::builder().custom_title(&label).build();
        self.toasts.add_toast(toast);
        self.toasts
            .upcast_ref::<gtk::Widget>()
            .announce(title, gtk::AccessibleAnnouncementPriority::Medium);
    }
}

/// The window's contents and what each event changes in them.
struct Window {
    context: Context,
    views: gtk::Stack,
    no_bus: adw::StatusPage,
    missing: adw::StatusPage,
    missing_command: Rc<Cell<&'static str>>,
    status: Rc<StatusPage>,
    pairing: Rc<PairingPage>,
    devices: Rc<DevicesPage>,
    settings: Rc<SettingsPage>,
    vr_view: Rc<VrViewPage>,
    pairing_tab: adw::ViewStackPage,
    /// Offers to make KestrelVR the default OpenXR runtime while it is not.
    runtime_banner: adw::Banner,
    tracker_banner: adw::Banner,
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
    let devices = DevicesPage::new(&context, &pairing);
    let settings = SettingsPage::new(&context);
    let vr_view = VrViewPage::new(&context, &ViewFeed::default());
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
    let pairing_tab = tab(
        pairing.widget().upcast_ref(),
        1,
        "_Headsets",
        "video-joined-displays-symbolic",
    );
    tab(settings.widget(), 2, "S_ettings", "emblem-system-symbolic");
    tab(vr_view.widget(), 3, "VR _View", "video-display-symbolic");

    let no_bus = adw::StatusPage::builder()
        .icon_name("dialog-error-symbolic")
        .title("Cannot reach the session bus")
        .build();
    let views = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .build();
    views.add_named(&loading_view(), Some("loading"));
    let missing = adw::StatusPage::builder()
        .icon_name("network-offline-symbolic")
        .build();
    let missing_command = Rc::new(Cell::new(START_COMMAND));
    views.add_named(&missing_view(&missing, &missing_command), Some("missing"));
    views.add_named(&state_view(&no_bus), Some("no-bus"));
    let runtime_banner = runtime_banner(&context);
    let (main, narrow) = main_view(&context, &runtime_banner);
    let tracker_banner = adw::Banner::builder()
        .title("Close VR apps and restart kestrel-server to add new SlimeVR trackers.")
        .button_label("Copy restart command")
        .build();
    tracker_banner.connect_button_clicked(|banner| banner.clipboard().set_text(RESTART_COMMAND));
    main.add_top_bar(&tracker_banner);
    views.add_named(&main, Some("main"));
    views.set_visible_child_name("loading");

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("KestrelVR")
        .default_width(860)
        .default_height(760)
        .width_request(360)
        .height_request(294)
        .content(&views)
        .build();
    window.add_breakpoint(narrow);
    window.add_action_entries([show_page_action(&context)]);
    // The pop-out belongs to the application, which would keep running
    // with only the pop-out open.
    window.connect_close_request({
        let vr_view = Rc::clone(&vr_view);
        move |_| {
            vr_view.close_pop_out();
            glib::Propagation::Proceed
        }
    });

    let mut window_state = Window {
        context,
        views,
        no_bus,
        missing,
        missing_command,
        status,
        pairing,
        devices,
        settings,
        vr_view,
        pairing_tab,
        runtime_banner,
        tracker_banner,
        request_names: HashMap::new(),
    };
    glib::spawn_future_local(async move {
        while let Ok(event) = events.recv().await {
            window_state.handle(event);
        }
    });
    window
}

/// The header bar with the view switcher and `banner` over the pages, and
/// the breakpoint that moves the switcher to the bottom on narrow windows.
fn main_view(context: &Context, banner: &adw::Banner) -> (adw::ToolbarView, adw::Breakpoint) {
    let switcher = adw::ViewSwitcher::builder()
        .stack(&context.pages)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();
    let switcher_bar = adw::ViewSwitcherBar::builder()
        .stack(&context.pages)
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::builder().title_widget(&switcher).build());
    view.add_top_bar(banner);
    view.add_bottom_bar(&switcher_bar);
    context.toasts.set_child(Some(&context.pages));
    view.set_content(Some(&context.toasts));
    let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        760.0,
        adw::LengthUnit::Sp,
    ));
    narrow.add_setter(&switcher, "visible", Some(&false.to_value()));
    narrow.add_setter(&switcher_bar, "reveal", Some(&true.to_value()));
    (view, narrow)
}

fn runtime_banner(context: &Context) -> adw::Banner {
    let banner = adw::Banner::builder()
        .title("Kestrel is currently not the default OpenXR runtime.")
        .use_markup(false)
        .button_label("_Make Default")
        .build();
    let bridge = context.bridge.clone();
    banner.connect_button_clicked(move |_| bridge.send(Command::MakeDefaultRuntime));
    banner
}

fn loading_view() -> adw::ToolbarView {
    state_view(
        &adw::StatusPage::builder()
            .paintable(&adw::SpinnerPaintable::new(None::<&gtk::Widget>))
            .title("Connecting to kestrel-server")
            .build(),
    )
}

/// The page for a daemon that is not running or not answering. The Copy
/// Command button copies `command`, which [`Window::show_missing`] sets.
fn missing_view(page: &adw::StatusPage, command: &Rc<Cell<&'static str>>) -> adw::ToolbarView {
    let copy = gtk::Button::builder()
        .label("_Copy Command")
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    let command = Rc::clone(command);
    copy.connect_clicked(move |button| button.clipboard().set_text(command.get()));
    page.set_child(Some(&copy));
    state_view(page)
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
            Event::DaemonMissing => {
                // A restarted daemon numbers its requests from 1 again.
                self.request_names.clear();
                self.show_missing(
                    "kestrel-server is not running",
                    &format!(
                        "Start it with <tt>{START_COMMAND}</tt>. This window connects to it \
                         when it starts."
                    ),
                    START_COMMAND,
                );
            }
            Event::DaemonNotAnswering => self.show_missing(
                "kestrel-server is not answering",
                &format!(
                    "It is on the session bus but did not answer within {} s. Restart it with \
                     <tt>{RESTART_COMMAND}</tt>. This window keeps asking.",
                    bridge::CALL_TIMEOUT.as_secs()
                ),
                RESTART_COMMAND,
            ),
            Event::Snapshot(snapshot) => {
                self.tracker_banner.set_revealed(
                    snapshot.slimevr.state == kestrel_dbus::SlimeVrState::RestartRequired.as_str(),
                );
                self.status.update(&snapshot);
                self.pairing.update(&snapshot);
                self.devices.update(&snapshot);
                self.settings.update(&snapshot);
                self.vr_view.update(&snapshot);
                let waiting = u32::try_from(snapshot.requests.len()).unwrap_or(u32::MAX);
                self.pairing_tab.set_badge_number(waiting);
                self.pairing_tab.set_needs_attention(waiting > 0);
                self.runtime_banner
                    .set_revealed(!snapshot.openxr_runtime.kestrel);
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
                self.vr_view.done(&command, &result);
                self.command_done(&command, &result);
            }
        }
    }

    /// The page for a daemon that cannot be used, with `description` in
    /// Pango markup and Copy Command copying `command`.
    fn show_missing(&self, title: &str, description: &str, command: &'static str) {
        self.missing.set_title(title);
        self.missing.set_description(Some(description));
        self.missing_command.set(command);
        self.views.set_visible_child_name("missing");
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
            (Command::StopSession, Ok(())) => self.context.toast("Headset disconnected"),
            (Command::RestorePreviousRuntime, Ok(())) => {
                self.context
                    .toast("Returned to the previous OpenXR runtime");
            }
            _ => {}
        }
    }
}
