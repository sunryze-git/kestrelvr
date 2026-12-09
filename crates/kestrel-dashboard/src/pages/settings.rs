//! The settings page: every setting the daemon has, each with its value
//! and a way back to the default.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use adw::prelude::*;
use kestrel_dbus::OpenXrRuntime;

use super::set_invalid;
use crate::bridge::{Command, Snapshot};
use crate::format;
use crate::window::Context;

/// The settings docs/server.md lists, with their titles.
const NAME: [(&str, &str); 1] = [("name", "Server name")];
const NETWORK: [(&str, &str); 3] = [
    ("listen", "Listen address"),
    ("udp-port", "UDP port"),
    ("advertised-udp-port", "Advertised UDP port"),
];
const STREAM: [(&str, &str); 1] = [("bitrate", "Bitrate per eye (Mbit/s)")];
/// The foveation setting's values, with their titles.
const FOVEATION: [(&str, &str); 4] = [
    ("off", "Off"),
    ("light", "Light"),
    ("medium", "Medium"),
    ("strong", "Strong"),
];
/// The view-eye setting's values, with their titles.
pub const VIEW_EYE: [(&str, &str); 2] = [("left", "Left"), ("right", "Right")];
/// An on and off setting: its key, title and subtitle.
type Switch = (&'static str, &'static str, &'static str);
/// The on and off settings of each group.
const BODY_TRACKING: [Switch; 1] = [(
    "slimevr",
    "SlimeVR Trackers",
    "Gives apps the trackers from the SlimeVR server on this PC",
)];
const CONTROLLERS: [Switch; 1] = [(
    "finger-tracking",
    "Finger Tracking",
    "Gives apps hand tracking from how far each finger curls around a Steam Frame controller",
)];
const PRIVACY: [Switch; 2] = [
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
    choices: BTreeMap<String, ChoiceSetting>,
    runtime: RuntimeRow,
}

/// The default OpenXR runtime, with the buttons that change it.
#[derive(Debug)]
struct RuntimeRow {
    row: adw::ActionRow,
    make_default: gtk::Button,
    restore: gtk::Button,
}

/// A setting with a few named values.
#[derive(Debug)]
struct ChoiceSetting {
    row: adw::ComboRow,
    values: &'static [(&'static str, &'static str)],
    /// The index of the daemon's value.
    applied: Cell<u32>,
    /// Set while the row shows the daemon's value, so that the change is
    /// not sent back.
    updating: Rc<Cell<bool>>,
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
        let stream = adw::PreferencesGroup::builder()
            .title("Stream")
            .description(
                "The bitrate each eye streams at, or the most in adaptive mode: 10 to 200 Mbit/s, \
                 or auto for 60 Mbit/s at 90 Hz and 80 at 120 Hz. A headset can choose a lower \
                 bitrate, its own foveated encoding or its own color depth. Changes apply to the \
                 next session.",
            )
            .build();
        let body = adw::PreferencesGroup::builder()
            .title("Full-Body Tracking")
            .description(
                "Changes apply when the session starts again, which waits until no app runs.",
            )
            .build();
        let controllers = adw::PreferencesGroup::builder()
            .title("Controllers")
            .description("Off by default. Changes take effect at once.")
            .build();
        let privacy = adw::PreferencesGroup::builder()
            .title("Privacy")
            .description("Both are off by default. Changes take effect at once.")
            .build();
        let view = adw::PreferencesGroup::builder()
            .title("VR View")
            .description("Changes take effect at once.")
            .build();
        let runtime_group = adw::PreferencesGroup::builder()
            .title("OpenXR Runtime")
            .description(
                "OpenXR apps load the default runtime unless XR_RUNTIME_JSON names another. \
                 Restore Previous returns to the runtime that Make Default replaced.",
            )
            .build();
        let runtime = RuntimeRow::new(context);
        runtime_group.add(&runtime.row);
        let other = adw::PreferencesGroup::builder()
            .title("Other")
            .visible(false)
            .build();
        let page = adw::PreferencesPage::new();
        page.add(&name);
        page.add(&network);
        page.add(&stream);
        page.add(&body);
        page.add(&controllers);
        page.add(&privacy);
        page.add(&view);
        page.add(&runtime_group);
        page.add(&other);
        let choices = choice_settings(context, &stream, &view);
        let switches = switch_settings(
            context,
            &stream,
            [
                (&body, &BODY_TRACKING[..]),
                (&controllers, &CONTROLLERS[..]),
                (&privacy, &PRIVACY[..]),
            ],
        );
        let settings = Rc::new(Self {
            context: context.clone(),
            page,
            other,
            rows: RefCell::default(),
            switches,
            choices,
            runtime,
        });
        for (group, known) in [
            (&name, &NAME[..]),
            (&network, &NETWORK[..]),
            (&stream, &STREAM[..]),
        ] {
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
        self.runtime.update(&snapshot.openxr_runtime);
        for (key, value) in &snapshot.settings {
            if let Some(switch) = self.switches.get(key) {
                switch.set_applied(value == "on");
                continue;
            }
            if let Some(choice) = self.choices.get(key) {
                choice.set_applied(value);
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
        if let Some(choice) = self.choices.get(key) {
            if result.is_err() {
                choice.restore();
            }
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

impl RuntimeRow {
    fn new(context: &Context) -> Self {
        let row = adw::ActionRow::builder()
            .title("Default Runtime")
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
        let restore = button("_Restore Previous", Command::RestorePreviousRuntime);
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

/// The on and off settings, added to their groups and keyed by setting:
/// `ten-bit` in `stream`, and those `groups` list.
fn switch_settings(
    context: &Context,
    stream: &adw::PreferencesGroup,
    groups: [(&adw::PreferencesGroup, &[Switch]); 3],
) -> BTreeMap<String, SwitchSetting> {
    let ten_bit = SwitchSetting::new(
        context,
        "ten-bit",
        "10-bit Color",
        "Streams 10 bits per color where this PC's GPU and the headset support it, which \
         lowers banding in the video's gradients",
    );
    stream.add(&ten_bit.row);
    let mut switches: BTreeMap<_, _> = groups
        .into_iter()
        .flat_map(|(group, known)| {
            known.iter().map(move |(key, title, subtitle)| {
                let switch = SwitchSetting::new(context, key, title, subtitle);
                group.add(&switch.row);
                ((*key).to_owned(), switch)
            })
        })
        .collect();
    switches.insert("ten-bit".to_owned(), ten_bit);
    switches
}

/// The settings with a few named values, added to their groups and keyed
/// by setting.
fn choice_settings(
    context: &Context,
    stream: &adw::PreferencesGroup,
    view: &adw::PreferencesGroup,
) -> BTreeMap<String, ChoiceSetting> {
    let foveation = ChoiceSetting::new(
        context,
        "foveation",
        "Foveated Encoding",
        "Encodes the edges of each eye at lower resolution, so the center gets more of the \
         bitrate",
        &FOVEATION,
    );
    stream.add(&foveation.row);
    let view_eye = ChoiceSetting::new(
        context,
        "view-eye",
        "Eye",
        "The headset eye the VR View shows",
        &VIEW_EYE,
    );
    view.add(&view_eye.row);
    [
        ("foveation".to_owned(), foveation),
        ("view-eye".to_owned(), view_eye),
    ]
    .into()
}

impl ChoiceSetting {
    fn new(
        context: &Context,
        key: &str,
        title: &str,
        subtitle: &str,
        values: &'static [(&'static str, &'static str)],
    ) -> Self {
        let titles: Vec<&str> = values.iter().map(|(_, title)| *title).collect();
        let row = adw::ComboRow::builder()
            .title(title)
            .subtitle(subtitle)
            .model(&gtk::StringList::new(&titles))
            .build();
        let updating = Rc::new(Cell::new(false));
        row.connect_selected_notify({
            let context = context.clone();
            let key = key.to_owned();
            let updating = Rc::clone(&updating);
            move |row| {
                let value = usize::try_from(row.selected())
                    .ok()
                    .and_then(|index| values.get(index));
                if let (false, Some((value, _))) = (updating.get(), value) {
                    context.bridge.send(Command::SetSetting {
                        key: key.clone(),
                        value: (*value).to_owned(),
                    });
                }
            }
        });
        Self {
            row,
            values,
            applied: Cell::new(0),
            updating,
        }
    }

    /// Shows the daemon's `value`.
    fn set_applied(&self, value: &str) {
        let index = self.values.iter().position(|(name, _)| *name == value);
        if let Some(index) = index.and_then(|index| u32::try_from(index).ok()) {
            self.applied.set(index);
            self.restore();
        }
    }

    /// Shows the daemon's value again, after it refused another.
    fn restore(&self) {
        self.updating.set(true);
        self.row.set_selected(self.applied.get());
        self.updating.set(false);
    }
}
