//! Starting apps for the headset (docs/server.md, "Apps").

use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kestrel_dbus::{AppSource, Error, SessionState};
use kestrel_session_link::{AppList, ToSession};
use tracing::{info, warn};

use super::{Announcements, Change, Daemon, State, lock};
use crate::apps::{self, App, Catalog, Choices};

/// How long an app may take from its start to connecting to the session
/// before the start counts as failed. Steam games can compile shaders
/// first.
const STARTING_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the session may take to report that an app has gone after its
/// process exited.
const DISCONNECT_DELAY: Duration = Duration::from_secs(1);

/// Where the daemon finds apps and keeps the user's choices.
#[derive(Debug)]
pub struct AppFiles {
    pub catalog: Arc<Mutex<Catalog>>,
    /// `apps.json` in the key directory, and what it held at start.
    pub choices_path: PathBuf,
    pub choices: Choices,
}

#[derive(Debug, Default)]
pub struct Launcher {
    choices: Choices,
    apps: Vec<App>,
    /// The apps that were started and have not connected, oldest first.
    starting: Vec<Starting>,
    /// Starts taken as connected while others still waited, so one of the
    /// others may have connected instead. An app that disconnects clears
    /// them, since it may be any of them.
    guessed: Vec<Starting>,
    /// Why the last start failed, for the headset.
    error: Option<String>,
    /// Counts starts, so a start's timer and process leave later ones alone.
    starts: u64,
}

#[derive(Debug)]
struct Starting {
    number: u64,
    id: String,
    name: String,
}

impl Launcher {
    pub fn new(choices: Choices) -> Self {
        Self {
            choices,
            ..Self::default()
        }
    }

    pub fn is_starting(&self) -> bool {
        !self.starting.is_empty()
    }

    /// Takes the `count` oldest starts as connected.
    fn connected(&mut self, count: usize) {
        let count = count.min(self.starting.len());
        self.guessed.extend(self.starting.drain(..count));
        self.settle();
    }

    /// With no start waiting, every guess was right.
    fn settle(&mut self) {
        if self.starting.is_empty() {
            self.guessed.clear();
        }
    }

    fn starts(&self, id: &str) -> bool {
        self.starting.iter().any(|starting| starting.id == id)
    }

    /// The list the session passes to the headset.
    pub fn for_session(&self) -> ToSession {
        ToSession::AppList(AppList {
            apps: self
                .apps
                .iter()
                .map(|app| kestrel_session_link::App {
                    id: app.id.clone(),
                    name: app.name.clone(),
                    steam: app.source == AppSource::Steam,
                    starting: self.starts(&app.id),
                })
                .collect(),
            error: self.error.clone(),
        })
    }
}

impl Daemon {
    /// The `AppList` property.
    pub fn app_list(&self) -> Vec<kestrel_dbus::App> {
        let state = self.state();
        let launcher = &state.launcher;
        launcher
            .apps
            .iter()
            .map(|app| kestrel_dbus::App {
                id: app.id.clone(),
                name: app.name.clone(),
                source: app.source.as_str().into(),
                autostart: launcher.choices.starts_by_itself(&app.id),
                starting: launcher.starts(&app.id),
            })
            .collect()
    }

    /// Looks for apps again and announces a change.
    pub async fn refresh_apps(&self) {
        let catalog = Arc::clone(&self.catalog);
        let added = self.state().launcher.choices.added.clone();
        let scan = {
            let added = added.clone();
            tokio::task::spawn_blocking(move || lock(&catalog).scan(&added))
        };
        let Ok(apps) = scan.await else {
            warn!("looking for apps failed");
            return;
        };
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            // A change during the scan starts one of its own.
            if state.launcher.choices.added != added || state.launcher.apps == apps {
                return;
            }
            info!("found {} apps the headset can start", apps.len());
            state.launcher.apps = apps;
            state.apps_changed(&mut announcements);
        }
        self.announce(announcements).await;
    }

    /// Adds an app that runs `command` and returns its id.
    pub async fn add_app(&self, name: &str, command: &str) -> Result<String, Error> {
        let id = {
            let mut state = self.state();
            let mut choices = state.launcher.choices.clone();
            let id = choices.add(name, command).map_err(Error::InvalidArgument)?;
            self.save_choices(&mut state, choices)?;
            id
        };
        info!("added the app {id}");
        self.refresh_apps().await;
        Ok(id)
    }

    /// Removes an app that [`add_app`](Self::add_app) added.
    pub async fn remove_app(&self, id: &str) -> Result<(), Error> {
        {
            let mut state = self.state();
            let mut choices = state.launcher.choices.clone();
            if !choices.remove(id) {
                return Err(Error::NoSuchApp(format!(
                    "No added app has the id {id:?}. Run kestrel apps to list them. Only apps \
                     added with kestrel apps add can be removed."
                )));
            }
            self.save_choices(&mut state, choices)?;
            // A new app can take the id, and its start is another one.
            let launcher = &mut state.launcher;
            launcher.starting.retain(|start| start.id != id);
            launcher.guessed.retain(|start| start.id != id);
            launcher.settle();
        }
        info!("removed the app {id}");
        self.refresh_apps().await;
        Ok(())
    }

    /// Sets whether the app `id` starts when a headset connects. An app
    /// that is not installed any more can still be turned off.
    pub async fn set_autostart(&self, id: &str, on: bool) -> Result<(), Error> {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let launcher = &state.launcher;
            if launcher.choices.starts_by_itself(id) == on {
                if on || launcher.apps.iter().any(|app| app.id == id) {
                    return Ok(());
                }
                return Err(no_such_app(id));
            }
            if on && launcher.apps.iter().all(|app| app.id != id) {
                return Err(no_such_app(id));
            }
            let mut choices = launcher.choices.clone();
            choices.set_autostart(id, on);
            self.save_choices(&mut state, choices)?;
            announcements.change(Change::AppList);
        }
        self.announce(announcements).await;
        Ok(())
    }

    fn save_choices(&self, state: &mut State, choices: Choices) -> Result<(), Error> {
        choices
            .save(&self.choices_path)
            .map_err(|error| Error::Failed(format!("{error:#}.")))?;
        state.launcher.choices = choices;
        Ok(())
    }

    /// Starts the app `id`, unless it is starting already.
    pub async fn start_app(self: &Arc<Self>, id: &str) -> Result<(), Error> {
        let mut announcements = Announcements::default();
        let started = {
            let mut state = self.state();
            if matches!(state.session, SessionState::Idle | SessionState::Starting) {
                return Err(Error::Failed(
                    "The KestrelVR session is not running, so the app could not connect to it. \
                     Run kestrel status to see why."
                        .into(),
                ));
            }
            let app = state.launcher.apps.iter().find(|app| app.id == id);
            let app = app.cloned().ok_or_else(|| no_such_app(id))?;
            if state.launcher.starts(id) {
                return Ok(());
            }
            state.launcher.error = None;
            let started = self.spawn_app(&mut state, &app, &mut announcements);
            state.apps_changed(&mut announcements);
            started
        };
        self.announce(announcements).await;
        started
    }

    /// Starts the autostart apps for a headset that has just connected,
    /// unless an app runs or is starting.
    pub(super) fn autostart(
        self: &Arc<Self>,
        state: &mut State,
        announcements: &mut Announcements,
    ) {
        state.launcher.error = None;
        if state.apps == 0 && !state.launcher.is_starting() {
            let launcher = &state.launcher;
            let (apps, missing): (Vec<_>, Vec<_>) = launcher
                .choices
                .autostart
                .iter()
                .map(|id| launcher.apps.iter().find(|app| app.id == *id).ok_or(id))
                .partition(Result::is_ok);
            for id in missing.into_iter().filter_map(Result::err) {
                warn!("the autostart app {id} is not installed; it is skipped");
            }
            let apps: Vec<App> = apps.into_iter().flatten().cloned().collect();
            for app in apps {
                // The error is kept for the headset and in LastError.
                let _ = self.spawn_app(state, &app, announcements);
            }
        }
        state.apps_changed(announcements);
    }

    /// Runs `app` and marks it as starting, or records why it cannot run.
    fn spawn_app(
        self: &Arc<Self>,
        state: &mut State,
        app: &App,
        announcements: &mut Announcements,
    ) -> Result<(), Error> {
        let spawned = apps::command(&app.launch, self.runtime.kestrel_manifest())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                let message = format!("Cannot start {}: {error}.", app.name);
                state.start_failed(message.clone(), announcements);
                return Err(Error::Failed(message));
            }
        };
        info!("starting {} ({})", app.name, app.id);
        let launcher = &mut state.launcher;
        launcher.starts += 1;
        let number = launcher.starts;
        launcher.starting.push(Starting {
            number,
            id: app.id.clone(),
            name: app.name.clone(),
        });
        tokio::spawn({
            let daemon = Arc::clone(self);
            async move {
                match child.wait().await {
                    // A program that hands over to another, as Steam's does.
                    Ok(status) if status.success() => {}
                    Ok(status) => daemon.start_exited(number, status).await,
                    Err(error) => warn!("cannot wait for an app's process: {error}"),
                }
            }
        });
        tokio::spawn({
            let daemon = Arc::clone(self);
            async move {
                tokio::time::sleep(STARTING_TIMEOUT).await;
                daemon.start_timed_out(number).await;
            }
        });
        Ok(())
    }

    /// The process of start `number` failed. The start did too if its app
    /// had not connected.
    async fn start_exited(&self, number: u64, status: ExitStatus) {
        let is_start = |start: &Starting| start.number == number;
        if self.state().launcher.guessed.iter().any(is_start) {
            tokio::time::sleep(DISCONNECT_DELAY).await;
        }
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let launcher = &mut state.launcher;
            let start = if let Some(index) = launcher.starting.iter().position(is_start) {
                launcher.starting.remove(index)
            } else if let Some(index) = launcher.guessed.iter().position(is_start) {
                // No app has disconnected, so another start's app connected.
                let start = launcher.guessed.remove(index);
                launcher.connected(1);
                start
            } else {
                return;
            };
            launcher.settle();
            state.start_failed(exited(&start.name, status), &mut announcements);
            state.apps_changed(&mut announcements);
        }
        self.announce(announcements).await;
    }

    /// The time for start `number` is up, if it still waits for its app.
    async fn start_timed_out(&self, number: u64) {
        let mut announcements = Announcements::default();
        {
            let mut state = self.state();
            let launcher = &mut state.launcher;
            let waiting = &mut launcher.starting;
            let Some(index) = waiting.iter().position(|start| start.number == number) else {
                return;
            };
            let start = waiting.remove(index);
            let names: Vec<&str> = launcher
                .guessed
                .iter()
                .chain([&start])
                .map(|start| start.name.as_str())
                .collect();
            let message = format!(
                "{} did not connect within {} minutes. Check that KestrelVR is the default \
                 OpenXR runtime.",
                names.join(" or "),
                STARTING_TIMEOUT.as_secs() / 60
            );
            launcher.settle();
            state.start_failed(message, &mut announcements);
            state.apps_changed(&mut announcements);
        }
        self.announce(announcements).await;
    }
}

impl State {
    /// `count` apps are connected. Each one more is taken for the oldest
    /// start's, since the session does not tell which app connected.
    pub(super) fn set_apps(&mut self, count: u32, announcements: &mut Announcements) {
        if self.apps == count {
            return;
        }
        let connected = usize::try_from(count.saturating_sub(self.apps)).unwrap_or(usize::MAX);
        if connected == 0 {
            self.launcher.guessed.clear();
        }
        self.apps = count;
        announcements.change(Change::Apps);
        if connected > 0 && self.launcher.is_starting() {
            self.launcher.connected(connected);
            self.apps_changed(announcements);
        }
    }

    /// The session ended, so nothing is left to connect to.
    pub(super) fn forget_starts(&mut self, announcements: &mut Announcements) {
        if self.launcher.is_starting() {
            self.launcher.starting.clear();
            self.launcher.guessed.clear();
            announcements.change(Change::AppList);
        }
    }

    /// Tells the session and D-Bus clients the apps again.
    fn apps_changed(&mut self, announcements: &mut Announcements) {
        self.send(self.launcher.for_session());
        announcements.change(Change::AppList);
    }

    fn start_failed(&mut self, message: String, announcements: &mut Announcements) {
        self.launcher.error = Some(message.clone());
        self.set_error(message, announcements);
    }
}

fn no_such_app(id: &str) -> Error {
    Error::NoSuchApp(format!(
        "No app has the id {id:?}. Run kestrel apps to list them."
    ))
}

fn exited(name: &str, status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        // The shell's status for a command it cannot find.
        (Some(127), _) => format!("{name} did not start: its command was not found."),
        (Some(code), _) => format!("{name} exited with status {code} before it connected."),
        (None, Some(signal)) => format!("{name} stopped on signal {signal} before it connected."),
        (None, None) => format!("{name} exited before it connected."),
    }
}
