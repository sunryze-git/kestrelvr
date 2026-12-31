//! The status page: what the session does, its live statistics, and the
//! daemon's address, pairing and headsets.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use kestrel_dbus::{SessionState, telemetry};

use super::{ValueRow, set_description};
use crate::bridge::{Command, Snapshot};
use crate::format;
use crate::latency::LatencyStrip;
use crate::window::Context;

#[derive(Debug)]
pub struct StatusPage {
    page: adw::PreferencesPage,
    session: Session,
    error: (adw::PreferencesGroup, adw::ActionRow),
    summary: Summary,
    latency: Latency,
    stats: Vec<StatGroup>,
    stream_settings: StreamSettings,
    pc: Pc,
    server: Server,
}

impl StatusPage {
    pub fn new(context: &Context) -> Rc<Self> {
        let session = Session::new(context);
        let error = error_group();
        let summary = Summary::new();
        let latency = Latency::new();
        let stats = stat_groups();
        let stream_settings = StreamSettings::new();
        let pc = Pc::new(context);
        let server = Server::new(context);
        let page = adw::PreferencesPage::new();
        page.add(&session.group);
        page.add(&error.0);
        page.add(&summary.group);
        page.add(&latency.group);
        let details_box = gtk::Box::new(gtk::Orientation::Vertical, 18);
        details_box.append(&stream_settings.group);
        for stats in &stats {
            details_box.append(&stats.group);
        }
        details_box.append(&pc.group);
        let details = gtk::Expander::builder()
            .label("Stream details")
            .child(&details_box)
            .build();
        details_box.set_margin_top(12);
        let group = adw::PreferencesGroup::new();
        group.add(&details);
        page.add(&group);
        page.add(&server.group);
        Rc::new(Self {
            page,
            session,
            error,
            summary,
            latency,
            stats,
            stream_settings,
            pc,
            server,
        })
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.page.upcast_ref()
    }

    pub fn update(&self, snapshot: &Snapshot) {
        self.session.update(snapshot);
        let (group, row) = &self.error;
        group.set_visible(!snapshot.last_error.is_empty());
        row.set_subtitle(&snapshot.last_error);
        self.summary.update(&snapshot.telemetry);
        self.latency.update(&snapshot.telemetry);
        for stats in &self.stats {
            stats.update(&snapshot.telemetry);
        }
        self.stream_settings.update(&snapshot.stream_settings);
        self.pc.update(snapshot);
        self.server.update(snapshot);
    }

    pub fn done(&self, command: &Command, result: &Result<(), String>) {
        if *command == Command::StopServer && result.is_err() {
            self.server.set_stopping(false);
        }
    }

    pub fn server_left(&self) {
        self.server.set_stopping(false);
    }
}

/// The headline: what the session does, and what to do next.
#[derive(Debug)]
struct Session {
    group: adw::PreferencesGroup,
    indicator: gtk::Box,
    title: gtk::Label,
    description: gtk::Label,
    actions: gtk::Box,
    pair: gtk::Button,
    end: gtk::Button,
}

impl Session {
    fn new(context: &Context) -> Self {
        let indicator = gtk::Box::builder()
            .valign(gtk::Align::Center)
            .css_classes(["session-indicator"])
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        let title = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-1"])
            .accessible_role(gtk::AccessibleRole::Heading)
            .build();
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        heading.append(&indicator);
        heading.append(&title);
        let description = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let pair = gtk::Button::builder()
            .label("Pair a _Headset")
            .use_underline(true)
            .css_classes(["pill", "suggested-action"])
            .build();
        pair.connect_clicked({
            let context = context.clone();
            move |_| {
                context.bridge.send(Command::StartPairing);
                context.show_page("headsets");
            }
        });
        let end = gtk::Button::builder()
            .label("_Disconnect")
            .use_underline(true)
            .tooltip_text("Disconnect the headset. Apps keep running, and it can connect again.")
            .css_classes(["pill"])
            .build();
        end.connect_clicked({
            let context = context.clone();
            move |_| context.bridge.send(Command::StopSession)
        });
        let actions = gtk::Box::builder()
            .spacing(12)
            .valign(gtk::Align::Center)
            .build();
        actions.append(&pair);
        actions.append(&end);
        let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
        column.append(&heading);
        column.append(&description);
        column.set_hexpand(true);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        header.append(&column);
        header.append(&actions);
        let group = adw::PreferencesGroup::new();
        group.add(&header);
        Self {
            group,
            indicator,
            title,
            description,
            actions,
            pair,
            end,
        }
    }

    fn update(&self, snapshot: &Snapshot) {
        let (title, description) = format::session_headline(snapshot);
        self.title.set_label(&title);
        self.description.set_visible(!description.is_empty());
        self.description.set_label(&description);
        let state = snapshot.state.parse().ok();
        for (class, on) in [
            ("live", state == Some(SessionState::Streaming)),
            ("lost", state == Some(SessionState::LinkLost)),
        ] {
            if on {
                self.indicator.add_css_class(class);
            } else {
                self.indicator.remove_css_class(class);
            }
        }
        let pair = snapshot.devices.is_empty() && !snapshot.pairing && !snapshot.takes_requests;
        let end = matches!(
            state,
            Some(SessionState::Streaming | SessionState::LinkLost)
        );
        self.pair.set_visible(pair);
        self.end.set_visible(end);
        self.actions.set_visible(pair || end);
    }
}

fn error_group() -> (adw::PreferencesGroup, adw::ActionRow) {
    let row = adw::ActionRow::builder()
        .title("Last error")
        .use_markup(false)
        .subtitle_selectable(true)
        .css_classes(["property"])
        .build();
    row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
    let group = adw::PreferencesGroup::new();
    group.add(&row);
    (group, row)
}

#[derive(Debug)]
struct Summary {
    group: adw::PreferencesGroup,
    values: [gtk::Label; 4],
}

impl Summary {
    fn new() -> Self {
        let group = adw::PreferencesGroup::new();
        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(true)
            .min_children_per_line(2)
            .max_children_per_line(4)
            .row_spacing(12)
            .column_spacing(8)
            .build();
        let values = ["Latency", "Frame rate", "Video sent", "Packet loss"].map(|name| {
            let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
            let title = gtk::Label::builder()
                .label(name)
                .xalign(0.0)
                .css_classes(["dim-label"])
                .build();
            let value = gtk::Label::builder()
                .xalign(0.0)
                .css_classes(["title-2", "numeric"])
                .build();
            column.append(&title);
            column.append(&value);
            grid.insert(&column, -1);
            value
        });
        group.add(&grid);
        Self { group, values }
    }

    fn update(&self, telemetry: &HashMap<String, f64>) {
        let readings = [
            telemetry
                .get(&telemetry::p50_key("commit-to-presented"))
                .map(|v| format::milliseconds(*v)),
            telemetry
                .get(telemetry::FRAME_RATE)
                .map(|v| format!("{v:.1} fps")),
            telemetry
                .get(telemetry::VIDEO_MBPS)
                .map(|v| format::mbps(*v)),
            telemetry.get(telemetry::LOSS_PERCENT).map(|v| percent(*v)),
        ];
        self.group.set_visible(readings.iter().any(Option::is_some));
        for (label, reading) in self.values.iter().zip(readings) {
            label.set_label(reading.as_deref().unwrap_or("N/A"));
        }
    }
}

/// The median frame's breakdown, and every stage on request.
#[derive(Debug)]
struct Latency {
    group: adw::PreferencesGroup,
    strip: LatencyStrip,
    stages: Vec<StageRow>,
}

impl Latency {
    fn new() -> Self {
        let strip = LatencyStrip::new();
        let expander = adw::ExpanderRow::builder()
            .title("Measured stages")
            .subtitle("Median and 99th percentile of each stage over the last second")
            .build();
        let stages: Vec<StageRow> = format::STAGE_LABELS
            .iter()
            .map(|(stage, label)| {
                let row = StageRow::new(stage, label);
                expander.add_row(&row.row);
                row
            })
            .collect();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .margin_top(18)
            .css_classes(["boxed-list"])
            .build();
        list.append(&expander);
        let group = adw::PreferencesGroup::builder()
            .title("Frame latency")
            .build();
        group.add(strip.widget());
        group.add(&list);
        Self {
            group,
            strip,
            stages,
        }
    }

    fn update(&self, values: &HashMap<String, f64>) {
        let breakdown = format::breakdown(values);
        self.group.set_visible(breakdown.is_some());
        if let Some(breakdown) = breakdown {
            self.strip.set(breakdown);
        }
        for stage in &self.stages {
            stage.set(format::latency(values, stage.stage));
        }
    }
}

#[derive(Debug)]
struct StageRow {
    stage: &'static str,
    row: adw::ActionRow,
    median: gtk::Label,
    p99: gtk::Label,
}

impl StageRow {
    fn new(stage: &'static str, label: &str) -> Self {
        let median = gtk::Label::builder()
            .xalign(1.0)
            .css_classes(["numeric", "stat-column"])
            .build();
        let p99 = gtk::Label::builder()
            .xalign(1.0)
            .css_classes(["numeric", "stat-column", "dim-label"])
            .build();
        let row = adw::ActionRow::builder().title(label).build();
        row.add_suffix(&median);
        row.add_suffix(&p99);
        Self {
            stage,
            row,
            median,
            p99,
        }
    }

    fn set(&self, latency: Option<(f64, f64)>) {
        self.row.set_visible(latency.is_some());
        let Some((median, p99)) = latency else {
            return;
        };
        let median = format::milliseconds(median);
        let p99 = format!("p99 {}", format::milliseconds(p99));
        set_description(&self.row, &format!("Median {median}, {p99}"));
        self.median.set_label(&median);
        self.p99.set_label(&p99);
    }
}

/// A group of statistics, shown while the last second has any of them.
#[derive(Debug)]
struct StatGroup {
    group: adw::PreferencesGroup,
    stats: Vec<Stat>,
}

/// A statistic: its row, its key and how to show its value.
#[derive(Debug)]
struct Stat {
    row: ValueRow,
    key: &'static str,
    show: fn(f64) -> String,
}

/// A statistic's title, key and how to show its value.
type StatSpec = (&'static str, &'static str, fn(f64) -> String);

fn stat_groups() -> Vec<StatGroup> {
    vec![
        StatGroup::new(
            "Encoder",
            [("Encoder bitrate", telemetry::ENCODER_MBPS, per_eye_mbps)],
        ),
        StatGroup::new(
            "Network",
            [
                (
                    "Received by the headset",
                    telemetry::RECEIVED_MBPS,
                    format::mbps,
                ),
                ("Send rate allowed", telemetry::SEND_RATE_MBPS, format::mbps),
                ("Parity", telemetry::PARITY, parity),
                ("Send rate lowered", telemetry::RATE_DECREASES, times),
            ],
        ),
        StatGroup::new(
            "Recovery",
            [
                (
                    "Recovery requests",
                    telemetry::RECOVERY_REQUESTS,
                    format::count,
                ),
                ("Recovery frames", telemetry::RECOVERY_FRAMES, format::count),
                ("Keyframes", telemetry::KEYFRAMES, format::count),
            ],
        ),
    ]
}

impl StatGroup {
    fn new<const N: usize>(title: &str, stats: [StatSpec; N]) -> Self {
        let group = adw::PreferencesGroup::builder().title(title).build();
        let stats = stats
            .into_iter()
            .map(|(title, key, show)| {
                let row = ValueRow::new(title);
                group.add(&row.row);
                Stat { row, key, show }
            })
            .collect();
        Self { group, stats }
    }

    fn update(&self, values: &HashMap<String, f64>) {
        let mut shown = false;
        for stat in &self.stats {
            let value = values.get(stat.key);
            stat.row.row.set_visible(value.is_some());
            if let Some(value) = value {
                stat.row.set(&(stat.show)(*value));
                shown = true;
            }
        }
        self.group.set_visible(shown);
    }
}

/// The settings the stream runs with, shown while a headset streams.
#[derive(Debug)]
struct StreamSettings {
    group: adw::PreferencesGroup,
    rows: Vec<(&'static str, ValueRow)>,
}

impl StreamSettings {
    const TITLES: [&str; 7] = [
        "Codec",
        "Eye size",
        "Refresh rate",
        "Bitrate",
        "Pacing",
        "Parity",
        "Foveation",
    ];

    fn new() -> Self {
        let group = adw::PreferencesGroup::builder()
            .title("Active stream")
            .build();
        let rows = Self::TITLES
            .into_iter()
            .map(|title| {
                let row = ValueRow::new(title);
                group.add(&row.row);
                (title, row)
            })
            .collect();
        Self { group, rows }
    }

    fn update(&self, values: &HashMap<String, String>) {
        let shown = format::stream_settings(values);
        for (title, row) in &self.rows {
            let value = shown
                .iter()
                .find(|(shown_title, _)| shown_title == title)
                .map(|(_, value)| value);
            row.row.set_visible(value.is_some());
            if let Some(value) = value {
                row.set(value);
            }
        }
        self.group.set_visible(!shown.is_empty());
    }
}

/// The daemon's address, pairing, headsets, microphone and version.
#[derive(Debug)]
struct Pc {
    group: adw::PreferencesGroup,
    address: ValueRow,
    pairing: ValueRow,
    devices: ValueRow,
    microphone: ValueRow,
    slimevr: ValueRow,
    version: ValueRow,
}

impl Pc {
    fn new(context: &Context) -> Self {
        let address = ValueRow::new("Listening on");
        let pairing = ValueRow::new("Pairing");
        let devices = ValueRow::new("Paired headsets");
        let microphone = ValueRow::new("Headset microphone");
        let slimevr = ValueRow::new("SlimeVR");
        let version = ValueRow::new("kestrel-server version");
        for (row, page) in [
            (&pairing, "headsets"),
            (&devices, "headsets"),
            (&microphone, "settings"),
        ] {
            row.row.set_activatable(true);
            row.row
                .add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            row.row.connect_activated({
                let context = context.clone();
                move |_| context.show_page(page)
            });
        }
        let group = adw::PreferencesGroup::builder().title("This PC").build();
        for row in [
            &address,
            &pairing,
            &devices,
            &microphone,
            &slimevr,
            &version,
        ] {
            group.add(&row.row);
        }
        Self {
            group,
            address,
            pairing,
            devices,
            microphone,
            slimevr,
            version,
        }
    }

    fn update(&self, snapshot: &Snapshot) {
        self.address.set(if snapshot.address.is_empty() {
            "Not listening"
        } else {
            &snapshot.address
        });
        self.pairing.set(&match (
            snapshot.pairing || snapshot.takes_requests,
            snapshot.requests.len(),
        ) {
            (false, _) => "Off".to_owned(),
            (true, 0) => "On".to_owned(),
            (true, 1) => "On, 1 request waits".to_owned(),
            (true, count) => format!("On, {count} requests wait"),
        });
        self.devices.set(&snapshot.devices.len().to_string());
        self.microphone.set(
            match snapshot.settings.get("microphone").map(String::as_str) {
                Some("on") => "On",
                _ => "Off",
            },
        );
        self.slimevr.set(&format::slimevr(snapshot));
        self.version.set(&snapshot.version);
    }
}

/// Stops the server, which closing the window leaves running.
#[derive(Debug)]
struct Server {
    group: adw::PreferencesGroup,
    stop: gtk::Button,
    /// What stopping interrupts, if anything.
    interrupts: Rc<RefCell<Option<String>>>,
}

impl Server {
    fn new(context: &Context) -> Self {
        let interrupts = Rc::new(RefCell::new(None::<String>));
        let stop = gtk::Button::builder()
            .label("S_top Server")
            .use_underline(true)
            .valign(gtk::Align::Center)
            .build();
        stop.connect_clicked({
            let context = context.clone();
            let interrupts = Rc::clone(&interrupts);
            move |button| match interrupts.borrow().as_deref() {
                Some(interrupts) => confirm_stop(&context, button, interrupts),
                None => stop_server(&context, button),
            }
        });
        let row = adw::ActionRow::builder()
            .title("KestrelVR Server")
            .subtitle("Keeps running after this window closes.")
            .build();
        row.add_suffix(&stop);
        let group = adw::PreferencesGroup::new();
        group.add(&row);
        Self {
            group,
            stop,
            interrupts,
        }
    }

    fn update(&self, snapshot: &Snapshot) {
        self.interrupts.replace(format::stop_interrupts(snapshot));
    }

    fn set_stopping(&self, stopping: bool) {
        set_stopping(&self.stop, stopping);
    }
}

fn set_stopping(button: &gtk::Button, stopping: bool) {
    button.set_sensitive(!stopping);
    button.set_label(if stopping { "Stopping" } else { "S_top Server" });
}

fn stop_server(context: &Context, button: &gtk::Button) {
    set_stopping(button, true);
    context.bridge.send(Command::StopServer);
}

fn confirm_stop(context: &Context, button: &gtk::Button, interrupts: &str) {
    let dialog = adw::AlertDialog::builder()
        .heading("Stop KestrelVR Server?")
        .body(interrupts)
        .default_response("cancel")
        .close_response("cancel")
        .build();
    dialog.add_responses(&[("cancel", "_Cancel"), ("stop", "_Stop Server")]);
    dialog.set_response_appearance("stop", adw::ResponseAppearance::Destructive);
    dialog.connect_response(Some("stop"), {
        let context = context.clone();
        let button = button.clone();
        move |_, _| stop_server(&context, &button)
    });
    dialog.present(Some(button));
}

fn per_eye_mbps(mbps: f64) -> String {
    format!("{} per eye", format::mbps(mbps))
}

fn percent(loss: f64) -> String {
    format!("{loss:.2}%")
}

fn parity(ratio: f64) -> String {
    format!("{:.0}% of data shards", ratio * 100.0)
}

fn times(count: f64) -> String {
    match count {
        count if count < 0.5 => "Never".to_owned(),
        count if count < 1.5 => "Once".to_owned(),
        count => format!("{count:.0} times"),
    }
}
