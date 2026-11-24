//! The settings page: every setting the daemon has, each with its value
//! and a way back to the default.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use adw::prelude::*;

use super::set_invalid;
use crate::bridge::{Command, Snapshot};
use crate::window::Context;

/// The settings docs/server.md lists, with their titles.
const NAME: [(&str, &str); 1] = [("name", "Server name")];
const NETWORK: [(&str, &str); 3] = [
    ("listen", "Listen address"),
    ("udp-port", "UDP port"),
    ("advertised-udp-port", "Advertised UDP port"),
];
/// The on and off settings, with their titles and subtitles.
const PRIVACY: [(&str, &str, &str); 2] = [
    (
        "microphone",
        "Headset Microphone",
        "Plays the headset's microphone on this PC, where any app can record it. The headset \
         has to offer it too.",
    ),
    (
        "advertise",
        "Advertise on the Network",
        "Headsets can find this PC by name. Every network it listens on sees its name and key \
         fingerprint.",
    ),
];

#[derive(Debug)]
pub struct SettingsPage {
    context: Context,
    page: adw::PreferencesPage,
    other: adw::PreferencesGroup,
    rows: RefCell<BTreeMap<String, Rc<SettingRow>>>,
    switches: BTreeMap<String, SwitchSetting>,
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
        let name = adw::PreferencesGroup::builder()
            .title("Name")
            .description("Headsets show this name for the PC. Changes apply to the next session.")
            .build();
        let network = adw::PreferencesGroup::builder()
            .title("Network")
            .description(
                "Headsets connect to the listen address over TCP, and the stream uses UDP on the \
                 same IP. UDP port 0 picks a free port. Set an advertised UDP port only behind \
                 port forwarding or a relay. Changes apply to the next session.",
            )
            .build();
        let privacy = adw::PreferencesGroup::builder()
            .title("Privacy")
            .description("Both are off by default. Changes take effect at once.")
            .build();
        let other = adw::PreferencesGroup::builder()
            .title("Other")
            .visible(false)
            .build();
        let page = adw::PreferencesPage::new();
        page.add(&name);
        page.add(&network);
        page.add(&privacy);
        page.add(&other);
        let switches = PRIVACY
            .iter()
            .map(|(key, title, subtitle)| {
                let switch = SwitchSetting::new(context, key, title, subtitle);
                privacy.add(&switch.row);
                ((*key).to_owned(), switch)
            })
            .collect();
        let settings = Rc::new(Self {
            context: context.clone(),
            page,
            other,
            rows: RefCell::default(),
            switches,
        });
        for (group, known) in [(&name, &NAME[..]), (&network, &NETWORK[..])] {
            for (key, title) in known {
                settings.add_row(group, key, title);
            }
        }
        settings
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.page.upcast_ref()
    }

    pub fn update(self: &Rc<Self>, snapshot: &Snapshot) {
        for (key, value) in &snapshot.settings {
            if let Some(switch) = self.switches.get(key) {
                switch.set_applied(value == "on");
                continue;
            }
            let row = self.rows.borrow().get(key).cloned();
            let row = row.unwrap_or_else(|| {
                self.other.set_visible(true);
                self.add_row(&self.other, key, key)
            });
            row.set_applied(value);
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

    fn add_row(&self, group: &adw::PreferencesGroup, key: &str, title: &str) -> Rc<SettingRow> {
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
        group.add(&row);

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
