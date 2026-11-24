//! `kestrel-dashboard`: the desktop client of `kestrel-server`. It shows the
//! session and its statistics, pairs and unpairs headsets and changes the
//! daemon's settings, all through the D-Bus API the `kestrel` CLI uses
//! (docs/dashboard.md).

mod bridge;
mod format;
mod latency;
mod pages;
mod window;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

/// The application id, which names the desktop file and the icon.
const APP_ID: &str = "io.github.sunryze_git.KestrelVR.Dashboard";

fn main() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    app.add_main_option(
        "page",
        glib::Char::from(0),
        glib::OptionFlags::NONE,
        glib::OptionArg::String,
        "Open a page: status, pairing, devices or settings",
        Some("PAGE"),
    );
    app.connect_startup(|app| {
        load_style();
        let quit = gio::ActionEntry::builder("quit")
            .activate(|app: &adw::Application, _, _| app.quit())
            .build();
        app.add_action_entries([quit]);
        app.set_accels_for_action("app.quit", &["<Control>q"]);
        app.set_accels_for_action("window.close", &["<Control>w"]);
        for (index, page) in window::PAGES.iter().enumerate() {
            app.set_accels_for_action(
                &format!("win.show-page::{page}"),
                &[&format!("<Alt>{}", index + 1)],
            );
        }
    });
    app.connect_command_line(open);
    app.run()
}

/// Opens the window, or raises it when the dashboard already runs, on the
/// page `--page` names.
fn open(app: &adw::Application, command_line: &gio::ApplicationCommandLine) -> glib::ExitCode {
    let page = command_line
        .options_dict()
        .lookup::<String>("page")
        .ok()
        .flatten();
    if let Some(page) = &page
        && !window::PAGES.contains(&page.as_str())
    {
        command_line.printerr_literal(&format!(
            "kestrel-dashboard: there is no page {page:?}; the pages are {}.\n",
            window::PAGES.join(", ")
        ));
        return glib::ExitCode::from(2);
    }
    let window = app
        .active_window()
        .unwrap_or_else(|| window::build(app).upcast());
    if let Some(page) = page {
        WidgetExt::activate_action(&window, "win.show-page", Some(&page.to_variant()))
            .unwrap_or_default();
    }
    window.present();
    glib::ExitCode::SUCCESS
}

fn load_style() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("style.css"));
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}
