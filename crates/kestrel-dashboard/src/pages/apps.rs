//! The apps page: the VR apps on the PC, which of them start by themselves,
//! and a form that adds one by command.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use kestrel_dbus::{App, AppSource, SessionState};

use super::{holds_focus, set_invalid};
use crate::bridge::{Command, Snapshot};
use crate::window::Context;

#[derive(Debug)]
pub struct AppsPage {
    context: Context,
    page: adw::PreferencesPage,
    list: adw::PreferencesGroup,
    empty: adw::ActionRow,
    add_group: adw::PreferencesGroup,
    rows: RefCell<Vec<AppRow>>,
    name: adw::EntryRow,
    command: adw::EntryRow,
    add: gtk::Button,
    /// The daemon's last error, to show the ones that arrive while the page
    /// is open. `None` before the first snapshot.
    last_error: RefCell<Option<String>>,
}

#[derive(Debug)]
struct AppRow {
    id: String,
    name: String,
    source: String,
    row: adw::ActionRow,
    autostart: gtk::Switch,
    start: gtk::Button,
    /// The daemon's autostart choice.
    applied: Cell<bool>,
    /// Set while the switch shows the daemon's choice, so that the change is
    /// not sent back.
    updating: Rc<Cell<bool>>,
}

impl AppsPage {
    pub fn new(context: &Context) -> Rc<Self> {
        let page = adw::PreferencesPage::new();
        let heading = adw::PreferencesGroup::new();
        heading.add(
            &gtk::Label::builder()
                .label("Apps")
                .xalign(0.0)
                .css_classes(["title-1"])
                .accessible_role(gtk::AccessibleRole::Heading)
                .build(),
        );
        let list = adw::PreferencesGroup::builder()
            .description(
                "Start an app here or from the headset. Autostart apps start when a headset \
                 connects and no app is running.",
            )
            .build();
        let empty = adw::ActionRow::new();
        list.add(&empty);

        let name = adw::EntryRow::builder().title("Name").build();
        let command = adw::EntryRow::builder().title("Command").build();
        let add = gtk::Button::builder()
            .label("Add app")
            .halign(gtk::Align::End)
            .margin_top(12)
            .sensitive(false)
            .build();
        let add_group = adw::PreferencesGroup::builder()
            .title("Add an app")
            .description("The command runs in a shell on this PC.")
            .build();
        add_group.add(&name);
        add_group.add(&command);
        add_group.add(&add);

        page.add(&heading);
        page.add(&list);
        page.add(&add_group);
        let apps = Rc::new(Self {
            context: context.clone(),
            page,
            list,
            empty,
            add_group,
            rows: RefCell::default(),
            name,
            command,
            add,
            last_error: RefCell::default(),
        });
        apps.connect_form();
        apps
    }

    fn connect_form(self: &Rc<Self>) {
        let send = {
            let page = Rc::downgrade(self);
            move || {
                if let Some(page) = page.upgrade()
                    && page.add.is_sensitive()
                {
                    page.context.bridge.send(Command::AddApp {
                        name: page.name.text().trim().to_owned(),
                        command: page.command.text().trim().to_owned(),
                    });
                }
            }
        };
        for entry in [&self.name, &self.command] {
            entry.connect_changed({
                let page = Rc::downgrade(self);
                move |_| {
                    if let Some(page) = page.upgrade() {
                        page.form_changed();
                    }
                }
            });
            entry.connect_entry_activated({
                let send = send.clone();
                move |_| send()
            });
        }
        self.add.connect_clicked(move |_| send());
    }

    fn form_changed(&self) {
        let entries = [&self.name, &self.command];
        for entry in entries {
            set_invalid(entry, false);
        }
        self.add
            .set_sensitive(entries.iter().all(|entry| !entry.text().trim().is_empty()));
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.page.upcast_ref()
    }

    pub fn update(&self, snapshot: &Snapshot) {
        let apps = snapshot.app_list.as_deref().unwrap_or_default();
        if snapshot.app_list.is_some() {
            self.empty.set_title("No VR apps found");
            self.empty
                .set_subtitle("Install a VR game in Steam, or add an app below.");
        } else {
            self.empty.set_title("The running server is out of date");
            self.empty
                .set_subtitle("Restart KestrelVR Server to list and start apps.");
        }
        self.empty.set_visible(apps.is_empty());
        self.add_group.set_visible(snapshot.app_list.is_some());

        let is_shown = {
            let rows = self.rows.borrow();
            rows.len() == apps.len() && rows.iter().zip(apps).all(|(row, app)| row.is_for(app))
        };
        if !is_shown {
            self.replace_rows(apps);
        }
        let session_runs = matches!(
            snapshot.state.parse(),
            Ok(SessionState::Waiting | SessionState::Streaming | SessionState::LinkLost)
        );
        for (row, app) in self.rows.borrow().iter().zip(apps) {
            row.update(app, session_runs);
        }
        self.follow_error(&snapshot.last_error);
    }

    /// Shows a failed start, which the daemon reports in `LastError`.
    fn follow_error(&self, error: &str) {
        let previous = self.last_error.replace(Some(error.to_owned()));
        if !error.is_empty()
            && previous.is_some_and(|previous| previous != error)
            && self.context.is_showing("apps")
        {
            self.context.toast(error);
        }
    }

    fn replace_rows(&self, apps: &[App]) {
        let old_rows = self.rows.take();
        let focused = old_rows.iter().position(|row| holds_focus(&row.row));
        let rows: Vec<AppRow> = apps
            .iter()
            .map(|app| AppRow::new(&self.context, app))
            .collect();
        for row in &rows {
            self.list.add(&row.row);
        }
        // The new rows take the focus before the old ones go, so GTK does
        // not move it elsewhere.
        if let Some(index) = focused {
            match rows.get(index).or(rows.last()) {
                Some(row) => row.row.grab_focus(),
                None => self.name.grab_focus(),
            };
        }
        for row in old_rows {
            self.list.remove(&row.row);
        }
        *self.rows.borrow_mut() = rows;
    }

    pub fn done(&self, command: &Command, result: &Result<(), String>) {
        match (command, result) {
            (Command::AddApp { .. }, Ok(())) => {
                self.name.set_text("");
                self.command.set_text("");
                self.name.grab_focus();
            }
            (Command::AddApp { .. }, Err(_)) => {
                set_invalid(&self.name, true);
                set_invalid(&self.command, true);
            }
            (Command::SetAutostart { id, .. }, Err(_)) => {
                // The daemon kept its choice, so the switch goes back to it.
                if let Some(row) = self.rows.borrow().iter().find(|row| row.id == *id) {
                    row.show_autostart(row.applied.get());
                }
            }
            _ => {}
        }
    }
}

impl AppRow {
    fn new(context: &Context, app: &App) -> Self {
        let source = match app.source.parse() {
            Ok(AppSource::Steam) => "Steam game",
            Ok(AppSource::Installed) => "Installed app",
            Ok(AppSource::Added) => "Added by command",
            Err(_) => "App",
        };
        let row = adw::ActionRow::builder()
            .title(app.name.as_str())
            .use_markup(false)
            .subtitle(source)
            .build();

        let caption = gtk::Label::builder()
            .label("Autostart")
            .css_classes(["dim-label", "caption"])
            .build();
        let autostart = gtk::Switch::builder().valign(gtk::Align::Center).build();
        autostart.update_property(&[gtk::accessible::Property::Label(&format!(
            "Autostart {}",
            app.name
        ))]);
        let updating = Rc::new(Cell::new(false));
        autostart.connect_active_notify({
            let bridge = context.bridge.clone();
            let id = app.id.clone();
            let updating = Rc::clone(&updating);
            move |switch| {
                if !updating.get() {
                    bridge.send(Command::SetAutostart {
                        id: id.clone(),
                        on: switch.is_active(),
                    });
                }
            }
        });

        // Wide enough for "Starting", so the switches stay in one column.
        let start = gtk::Button::builder()
            .valign(gtk::Align::Center)
            .width_request(92)
            .build();
        start.connect_clicked({
            let bridge = context.bridge.clone();
            let id = app.id.clone();
            move |_| bridge.send(Command::StartApp(id.clone()))
        });

        if app.source == AppSource::Added.as_str() {
            row.add_suffix(&remove_button(context, app));
        }
        row.add_suffix(&caption);
        row.add_suffix(&autostart);
        row.add_suffix(&start);
        Self {
            id: app.id.clone(),
            name: app.name.clone(),
            source: app.source.clone(),
            row,
            autostart,
            start,
            applied: Cell::new(false),
            updating,
        }
    }

    fn is_for(&self, app: &App) -> bool {
        self.id == app.id && self.name == app.name && self.source == app.source
    }

    fn update(&self, app: &App, session_runs: bool) {
        self.applied.set(app.autostart);
        self.show_autostart(app.autostart);
        // The button stays sensitive while the app starts, so it keeps the
        // keyboard focus. The daemon ignores a second start.
        let label = if app.starting {
            self.start.add_css_class("flat");
            "Starting"
        } else {
            self.start.remove_css_class("flat");
            "Start"
        };
        self.start.set_label(label);
        self.start
            .update_property(&[gtk::accessible::Property::Label(&format!(
                "{label} {}",
                self.name
            ))]);
        self.start.set_sensitive(session_runs);
        self.start
            .set_tooltip_text((!session_runs).then_some("The session is not running. See Status."));
    }

    fn show_autostart(&self, on: bool) {
        self.updating.set(true);
        self.autostart.set_active(on);
        self.updating.set(false);
    }
}

fn remove_button(context: &Context, app: &App) -> gtk::Button {
    let remove = gtk::Button::builder()
        .icon_name("user-trash-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("Remove")
        .css_classes(["flat"])
        .build();
    remove.update_property(&[gtk::accessible::Property::Label(&format!(
        "Remove {}",
        app.name
    ))]);
    remove.connect_clicked({
        let bridge = context.bridge.clone();
        let command = Command::RemoveApp {
            id: app.id.clone(),
            name: app.name.clone(),
        };
        move |_| bridge.send(command.clone())
    });
    remove
}
