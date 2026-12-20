//! PC settings and OpenXR runtime selection.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use adw::prelude::*;
use kestrel_dbus::OpenXrRuntime;

use super::set_invalid;
use crate::bridge::{Command, Snapshot};
use crate::format;
use crate::window::Context;

const ADVANCED: [(&str, &str); 4] = [
    ("listen", "Listen address"),
    ("udp-port", "UDP port"),
    ("advertised-udp-port", "Advertised UDP port"),
    ("bitrate", "Bitrate limit per eye (Mbit/s or auto)"),
];

#[derive(Debug)]
pub struct SettingsPage {
    context: Context,
    page: adw::PreferencesPage,
    rows: RefCell<BTreeMap<String, Rc<SettingRow>>>,
    switches: BTreeMap<String, SwitchSetting>,
    runtime: RuntimeRow,
}

/// The default OpenXR runtime, with the buttons that change it.
#[derive(Debug)]
struct RuntimeRow {
    row: adw::ActionRow,
    make_default: gtk::Button,
    restore: gtk::Button,
}

/// A setting that is `on` or `off`.
#[derive(Debug)]
struct SwitchSetting {
    row: adw::SwitchRow,
    /// Set while the row shows the daemon's value, so that the change is
    /// not sent back.
    updating: Rc<Cell<bool>>,
}

#[derive(Debug)]
struct SettingRow {
    key: String,
    row: adw::EntryRow,
    apply: gtk::Button,
    /// The daemon's value.
    applied: RefCell<String>,
}

impl SettingsPage {
    pub fn new(context: &Context) -> Rc<Self> {
        let page = adw::PreferencesPage::new();
        let group = |title: &str| {
            let group = adw::PreferencesGroup::builder().title(title).build();
            page.add(&group);
            group
        };
        group("").add(
            &gtk::Label::builder()
                .label("Settings")
                .xalign(0.0)
                .css_classes(["title-1"])
                .accessible_role(gtk::AccessibleRole::Heading)
                .build(),
        );
        let server = group("Server");
        let privacy = group("Privacy");
        let controllers = group("Controllers");
        let runtime_group = group("OpenXR");
        let runtime = RuntimeRow::new(context);
        runtime_group.add(&runtime.row);
        let advanced = adw::ExpanderRow::builder()
            .title("Advanced")
            .subtitle("Network ports and bandwidth")
            .build();
        group("").add(&advanced);
        let switches = [
            (
                "advertise",
                "Network discovery",
                "Share this PC’s name and key fingerprint on each network it listens on.",
            ),
            (
                "microphone",
                "Allow headset microphone",
                "Apps on this PC can record audio when the headset shares it.",
            ),
            (
                "finger-tracking",
                "Finger tracking",
                "Use hand tracking from Steam Frame controllers.",
            ),
        ]
        .into_iter()
        .map(|(key, title, subtitle)| {
            (
                key.to_owned(),
                SwitchSetting::new(context, key, title, subtitle),
            )
        })
        .collect();
        let settings = Rc::new(Self {
            context: context.clone(),
            page,
            rows: RefCell::default(),
            switches,
            runtime,
        });
        server.add(&settings.add_row("name", "PC name").row);
        server.add(&settings.switches["advertise"].row);
        privacy.add(&settings.switches["microphone"].row);
        controllers.add(&settings.switches["finger-tracking"].row);
        for (key, title) in ADVANCED {
            advanced.add_row(&settings.add_row(key, title).row);
        }
        settings
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.page.upcast_ref()
    }

    pub fn update(self: &Rc<Self>, snapshot: &Snapshot) {
        self.runtime.update(&snapshot.openxr_runtime);
        for (key, value) in &snapshot.settings {
            if let Some(switch) = self.switches.get(key) {
                switch.set_applied(value == "on");
                continue;
            }
            if let Some(row) = self.rows.borrow().get(key) {
                row.set_applied(value);
            }
        }
    }

    pub fn done(&self, command: &Command, result: &Result<(), String>) {
        let (Command::SetSetting { key, .. } | Command::ResetSetting(key)) = command else {
            return;
        };
        if let (Some(switch), Err(_)) = (self.switches.get(key), result) {
            // The daemon kept its value, so the switch goes back to it.
            switch.set_applied(!switch.row.is_active());
            return;
        }
        let Some(row) = self.rows.borrow().get(key).cloned() else {
            return;
        };
        match result {
            Ok(()) => {
                set_invalid(&row.row, false);
                row.row.set_text(&row.applied.borrow());
            }
            Err(_) => set_invalid(&row.row, true),
        }
    }

    fn add_row(&self, key: &str, title: &str) -> Rc<SettingRow> {
        let row = adw::EntryRow::builder()
            .title(title)
            .use_markup(false)
            .build();
        let apply = gtk::Button::builder()
            .icon_name("object-select-symbolic")
            .valign(gtk::Align::Center)
            .tooltip_text("Apply")
            .visible(false)
            .css_classes(["flat", "circular", "suggested-action"])
            .build();
        apply.update_property(&[gtk::accessible::Property::Label(&format!("Apply {title}"))]);
        let reset = gtk::Button::builder()
            .icon_name("edit-undo-symbolic")
            .valign(gtk::Align::Center)
            .tooltip_text("Reset to Default")
            .css_classes(["flat"])
            .build();
        reset.update_property(&[gtk::accessible::Property::Label(&format!(
            "Reset {title} to its default"
        ))]);
        row.add_suffix(&apply);
        row.add_suffix(&reset);

        let setting = Rc::new(SettingRow {
            key: key.to_owned(),
            row,
            apply,
            applied: RefCell::default(),
        });
        let send = {
            let context = self.context.clone();
            let setting = Rc::downgrade(&setting);
            move || {
                let Some(setting) = setting.upgrade() else {
                    return;
                };
                if setting.is_edited() {
                    context.bridge.send(Command::SetSetting {
                        key: setting.key.clone(),
                        value: setting.row.text().trim().to_owned(),
                    });
                }
            }
        };
        setting.row.connect_entry_activated({
            let send = send.clone();
            move |_| send()
        });
        setting.apply.connect_clicked(move |_| send());
        reset.connect_clicked({
            let context = self.context.clone();
            let key = key.to_owned();
            move |_| context.bridge.send(Command::ResetSetting(key.clone()))
        });
        setting.row.connect_changed({
            let setting = Rc::downgrade(&setting);
            move |row| {
                set_invalid(row, false);
                if let Some(setting) = setting.upgrade() {
                    setting.apply.set_visible(setting.is_edited());
                }
            }
        });
        self.rows
            .borrow_mut()
            .insert(key.to_owned(), Rc::clone(&setting));
        setting
    }
}

impl SettingRow {
    fn is_edited(&self) -> bool {
        self.row.text() != *self.applied.borrow()
    }

    /// Takes the daemon's value, and shows it unless the row holds an edit
    /// not applied yet.
    fn set_applied(&self, value: &str) {
        let previous = self.applied.replace(value.to_owned());
        if value != previous && self.row.text() == previous {
            self.row.set_text(value);
        }
        self.apply.set_visible(self.is_edited());
    }
}

impl RuntimeRow {
    fn new(context: &Context) -> Self {
        let row = adw::ActionRow::builder()
            .title("Default runtime")
            .use_markup(false)
            .subtitle_selectable(true)
            .build();
        let button = |label: &str, command: Command| {
            let button = gtk::Button::builder()
                .label(label)
                .use_underline(true)
                .valign(gtk::Align::Center)
                .visible(false)
                .build();
            let bridge = context.bridge.clone();
            button.connect_clicked(move |_| bridge.send(command.clone()));
            row.add_suffix(&button);
            button
        };
        // No mnemonic: the banner's Make Default button shows whenever this
        // one does and takes Alt+M.
        let make_default = button("Make Default", Command::MakeDefaultRuntime);
        let restore = button("_Restore previous", Command::RestorePreviousRuntime);
        Self {
            row,
            make_default,
            restore,
        }
    }

    fn update(&self, runtime: &OpenXrRuntime) {
        self.row.set_subtitle(&format::openxr_runtime(runtime));
        self.make_default.set_visible(!runtime.kestrel);
        self.restore.set_visible(runtime.can_restore);
    }
}

impl SwitchSetting {
    fn new(context: &Context, key: &str, title: &str, subtitle: &str) -> Self {
        let row = adw::SwitchRow::builder()
            .title(title)
            .subtitle(subtitle)
            .build();
        let updating = Rc::new(Cell::new(false));
        row.connect_active_notify({
            let context = context.clone();
            let key = key.to_owned();
            let updating = Rc::clone(&updating);
            move |row| {
                if !updating.get() {
                    context.bridge.send(Command::SetSetting {
                        key: key.clone(),
                        value: if row.is_active() { "on" } else { "off" }.to_owned(),
                    });
                }
            }
        });
        Self { row, updating }
    }

    fn set_applied(&self, on: bool) {
        self.updating.set(true);
        self.row.set_active(on);
        self.updating.set(false);
    }
}
