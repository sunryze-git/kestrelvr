//! The main window: a page for each state the daemon can be in, and the
//! pages of a running daemon behind a view switcher.

use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::bridge::{self, Bridge, Command, Event};
use crate::format;
use crate::pages::{AppsPage, DevicesPage, PairingPage, SettingsPage, StatusPage, VrViewPage};
use crate::view_feed::ViewFeed;

/// The names of the pages, in switcher order.
pub const PAGES: [&str; 5] = ["status", "headsets", "apps", "settings", "vr-view"];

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
    status: Rc<StatusPage>,
    pairing: Rc<PairingPage>,
    devices: Rc<DevicesPage>,
    apps: Rc<AppsPage>,
    settings: Rc<SettingsPage>,
    vr_view: Rc<VrViewPage>,
    pairing_tab: adw::ViewStackPage,
    /// Offers to make KestrelVR the default OpenXR runtime while it is not.
    runtime_banner: adw::Banner,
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
    let apps = AppsPage::new(&context);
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
    tab(apps.widget(), 2, "_Apps", "applications-games-symbolic");
    tab(settings.widget(), 3, "S_ettings", "emblem-system-symbolic");
    tab(vr_view.widget(), 4, "VR _View", "video-display-symbolic");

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
    views.add_named(
        &missing_view(&missing, context.bridge.clone()),
        Some("missing"),
    );
    views.add_named(&state_view(&no_bus), Some("no-bus"));
    let runtime_banner = runtime_banner(&context);
    let (main, narrow) = main_view(&context, &runtime_banner);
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
        status,
        pairing,
        devices,
        apps,
        settings,
        vr_view,
        pairing_tab,
        runtime_banner,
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

fn missing_view(page: &adw::StatusPage, bridge: Bridge) -> adw::ToolbarView {
    let start = gtk::Button::builder()
        .label("_Start Server")
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    start.connect_clicked(move |button| {
        button.set_sensitive(false);
        bridge.send(Command::StartServer);
    });
    page.set_child(Some(&start));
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
            Event::DaemonMissing(error) => {
                self.request_names.clear();
                self.status.server_left();
                self.show_missing(error.as_deref());
            }
            Event::DaemonNotAnswering => {
                self.missing.set_title("KestrelVR Server is not responding");
                self.missing.set_description(Some(&format!(
                    "The server has not answered in {} seconds. The dashboard will keep trying.",
                    bridge::CALL_TIMEOUT.as_secs()
                )));
                if let Some(button) = self.missing.child() {
                    button.set_visible(false);
                }
                self.views.set_visible_child_name("missing");
            }
            Event::Done {
                command: Command::StartServer,
                result: Err(error),
            } => self.show_missing(Some(&error)),
            Event::Snapshot(snapshot) => {
                self.status.update(&snapshot);
                self.pairing.update(&snapshot);
                self.devices.update(&snapshot);
                self.apps.update(&snapshot);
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
                        self.request_arrived(name);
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
                self.status.done(&command, &result);
                self.pairing.done(&command, &result);
                self.apps.done(&command, &result);
                self.settings.done(&command, &result);
                self.vr_view.done(&command, &result);
                self.command_done(&command, &result);
            }
        }
    }

    /// Shows where to enter the code. Only the Status page gives way to it,
    /// since the user may be typing on another page.
    fn request_arrived(&self, name: &str) {
        if self.context.is_showing("status") {
            self.context.show_page("headsets");
        }
        if self.context.is_showing("headsets") {
            self.context.toasts.upcast_ref::<gtk::Widget>().announce(
                &format!("{name} asks to pair"),
                gtk::AccessibleAnnouncementPriority::Medium,
            );
        } else {
            self.context.toast(&format!(
                "{name} asks to pair. Enter its code on the Headsets page."
            ));
        }
    }

    fn show_missing(&self, error: Option<&str>) {
        self.missing.set_title("KestrelVR Server is not running");
        self.missing.set_description(Some(&glib::markup_escape_text(
            error.unwrap_or("Start the server to connect a headset."),
        )));
        if let Some(button) = self.missing.child() {
            button.set_visible(true);
            button.set_sensitive(true);
        }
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
            (Command::AddApp { name, .. }, Ok(())) => {
                self.context.toast(&format!("Added {name}"));
            }
            (Command::RemoveApp { name, .. }, Ok(())) => {
                self.context.toast(&format!("Removed {name}"));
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
