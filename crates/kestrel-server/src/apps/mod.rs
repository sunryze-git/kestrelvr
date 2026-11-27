//! The apps the headset can start (docs/server.md, "Apps"): VR games in the
//! Steam library, desktop entries of VR apps, and commands the user added.

mod desktop;
mod steam;

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::Context;
use kestrel_dbus::AppSource;
use serde::{Deserialize, Serialize};

use self::steam::Steam;

/// Steam's Flatpak.
const STEAM_FLATPAK: &str = "com.valvesoftware.Steam";

/// Longest name of an added app, in bytes.
const MAX_NAME_BYTES: usize = 100;

/// Longest slug in an added app's id, in bytes.
const MAX_SLUG_BYTES: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub id: String,
    pub name: String,
    pub source: AppSource,
    pub launch: Launch,
}

/// How an app starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// Open a `steam://` address in Steam or in its Flatpak.
    Steam { url: String, flatpak: bool },
    /// Run a program with arguments in a folder.
    Program {
        command: Vec<String>,
        directory: Option<PathBuf>,
    },
    /// Run a command line with `/bin/sh -c`.
    Shell(String),
}

/// `apps.json` in the key directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Choices {
    /// The apps the user added.
    pub added: Vec<Added>,
    /// The ids of the apps that start when a headset connects. An app that
    /// is not installed now keeps its place.
    pub autostart: Vec<String>,
}

/// An app the user added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Added {
    pub id: String,
    pub name: String,
    pub command: String,
}

impl Choices {
    /// Reads `path`, or returns none if there is no file.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "{} is not valid; fix it, or delete it to remove the added apps and autostart",
                    path.display()
                )
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Writes a temporary file next to `path` and renames it into place.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut json = serde_json::to_vec_pretty(self)?;
        json.push(b'\n');
        let temp = path.with_extension("json.tmp");
        let write = || -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(&json)?;
            file.sync_all()?;
            fs::rename(&temp, path)
        };
        write().with_context(|| format!("cannot write {}", path.display()))
    }

    /// Adds an app called `name` that runs `command`, and returns its id.
    /// The error is a message for the user.
    pub fn add(&mut self, name: &str, command: &str) -> Result<String, String> {
        let name = name.trim();
        let command = command.trim();
        if name.is_empty() || name.len() > MAX_NAME_BYTES || name.contains(char::is_control) {
            return Err(format!(
                "An app's name is one line of 1 to {MAX_NAME_BYTES} bytes."
            ));
        }
        if command.is_empty() || command.contains('\0') {
            return Err("An app needs a command that starts it.".into());
        }
        let slug = slug(name);
        // One of these is free, since each app takes at most one.
        let id = (1..=self.added.len() + 1)
            .map(|number| match number {
                1 => format!("added:{slug}"),
                _ => format!("added:{slug}-{number}"),
            })
            .find(|id| self.added.iter().all(|app| app.id != *id))
            .unwrap_or_default();
        // An app of this name that was removed must not pass its autostart on.
        self.autostart.retain(|autostart| *autostart != id);
        self.added.push(Added {
            id: id.clone(),
            name: name.to_owned(),
            command: command.to_owned(),
        });
        Ok(id)
    }

    /// Removes the added app `id` and its autostart. Returns whether there
    /// was one.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.added.len();
        self.added.retain(|app| app.id != id);
        if self.added.len() == before {
            return false;
        }
        self.autostart.retain(|autostart| autostart != id);
        true
    }

    pub fn starts_by_itself(&self, id: &str) -> bool {
        self.autostart.iter().any(|autostart| autostart == id)
    }

    /// Adds `id` to the apps that start by themselves, or removes it.
    pub fn set_autostart(&mut self, id: &str, on: bool) {
        if !on {
            self.autostart.retain(|autostart| autostart != id);
        } else if !self.starts_by_itself(id) {
            self.autostart.push(id.to_owned());
        }
    }
}

/// `name` in lowercase, with a hyphen for each run of other characters
/// than letters and digits.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            if slug.len() + c.len_utf8() > MAX_SLUG_BYTES {
                break;
            }
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() { "app" } else { slug }.to_owned()
}

/// Finds the installed apps.
#[derive(Debug)]
pub struct Catalog {
    steam: Vec<(Steam, bool)>,
    /// The folders with desktop entries, the user's first.
    desktop: Vec<PathBuf>,
}

impl Catalog {
    /// Looks in this user's Steam installations and data directories, or
    /// the host's from inside KestrelVR's Flatpak.
    pub fn from_env() -> Self {
        let home = env::home_dir().unwrap_or_default();
        let user_data = home.join(".local/share");
        let mut data: Vec<PathBuf> = Vec::new();
        if in_flatpak() {
            // The sandbox has its own XDG directories.
            data.push(user_data.clone());
            data.push("/run/host/usr/local/share".into());
            data.push("/run/host/usr/share".into());
        } else {
            data.push(absolute("XDG_DATA_HOME").unwrap_or_else(|| user_data.clone()));
            let system = env::var_os("XDG_DATA_DIRS").filter(|dirs| !dirs.is_empty());
            data.extend(env::split_paths(
                &system.unwrap_or_else(|| "/usr/local/share:/usr/share".into()),
            ));
        }
        let steam = [
            (user_data.join("Steam"), false),
            (home.join(".steam/steam"), false),
            (
                home.join(".var/app")
                    .join(STEAM_FLATPAK)
                    .join(".local/share/Steam"),
                true,
            ),
        ];
        Self::new(steam, data)
    }

    fn new(steam: impl IntoIterator<Item = (PathBuf, bool)>, data: Vec<PathBuf>) -> Self {
        let mut roots: Vec<(PathBuf, bool)> = Vec::new();
        for (root, flatpak) in steam {
            // ~/.steam/steam is usually a link to the first.
            let root = root.canonicalize().unwrap_or(root);
            if roots.iter().all(|(known, _)| *known != root) {
                roots.push((root, flatpak));
            }
        }
        Self {
            steam: roots
                .into_iter()
                .map(|(root, flatpak)| (Steam::new(root), flatpak))
                .collect(),
            desktop: data
                .into_iter()
                .map(|dir| dir.join("applications"))
                .collect(),
        }
    }

    /// Every app: Steam games, then desktop entries, then `added`, each
    /// sorted by name.
    pub fn scan(&mut self, added: &[Added]) -> Vec<App> {
        let mut games = BTreeMap::new();
        for (steam, flatpak) in &mut self.steam {
            for (id, game) in steam.games() {
                games.entry(id).or_insert((game, *flatpak));
            }
        }
        let games = games.into_iter().map(|(id, (game, flatpak))| App {
            id: format!("steam:{id}"),
            name: game.name,
            source: AppSource::Steam,
            launch: Launch::Steam {
                url: game.url,
                flatpak,
            },
        });
        let installed = desktop::entries(&self.desktop)
            .into_iter()
            .map(|(id, entry)| App {
                id: format!("desktop:{id}"),
                name: entry.name,
                source: AppSource::Installed,
                launch: Launch::Program {
                    command: entry.command,
                    directory: entry.directory,
                },
            });
        let added = added.iter().map(|app| App {
            id: app.id.clone(),
            name: app.name.clone(),
            source: AppSource::Added,
            launch: Launch::Shell(app.command.clone()),
        });
        let mut apps: Vec<App> = games.chain(installed).chain(added).collect();
        apps.sort_by_cached_key(|app| (app.source, app.name.to_lowercase()));
        apps
    }
}

/// The absolute path in the environment variable `name`.
fn absolute(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn in_flatpak() -> bool {
    env::var_os("FLATPAK_ID").is_some()
}

/// The command that starts `launch` on the PC, with `manifest` as the
/// OpenXR runtime. Steam starts its games in its own environment, so they
/// find KestrelVR as the default runtime instead.
pub fn command(launch: &Launch, manifest: Option<&Path>) -> tokio::process::Command {
    let line = command_line(launch, manifest, in_flatpak());
    let mut command = tokio::process::Command::new(&line.program);
    command.args(&line.args).envs(line.env);
    if let Some(directory) = line.directory {
        command.current_dir(directory);
    }
    command
}

#[derive(Debug, PartialEq, Eq)]
struct CommandLine {
    program: OsString,
    args: Vec<OsString>,
    env: Option<(&'static str, OsString)>,
    directory: Option<PathBuf>,
}

fn command_line(launch: &Launch, manifest: Option<&Path>, in_flatpak: bool) -> CommandLine {
    let mut words: Vec<OsString> = Vec::new();
    let mut directory = None;
    match launch {
        Launch::Steam { url, flatpak } => {
            if *flatpak {
                words.extend(["flatpak", "run", STEAM_FLATPAK].map(OsString::from));
            } else {
                words.push("steam".into());
            }
            words.push(url.into());
        }
        Launch::Program {
            command,
            directory: folder,
        } => {
            words.extend(command.iter().map(OsString::from));
            directory.clone_from(folder);
        }
        Launch::Shell(line) => words.extend(["/bin/sh".into(), "-c".into(), line.into()]),
    }
    let env = manifest
        .filter(|_| !matches!(launch, Launch::Steam { .. }))
        .map(|manifest| ("XR_RUNTIME_JSON", manifest.as_os_str().to_owned()));
    if !in_flatpak {
        let program = words.remove(0);
        return CommandLine {
            program,
            args: words,
            env,
            directory,
        };
    }
    let option = |name: &str, value: OsString| {
        let mut option = OsString::from(name);
        option.push(value);
        option
    };
    let mut args = vec![OsString::from("--host")];
    // Without this the host gets the sandbox's folder, which it may lack.
    let directory = directory.or_else(env::home_dir).unwrap_or("/".into());
    args.push(option("--directory=", directory.into_os_string()));
    args.extend(env.map(|(name, value)| option(&format!("--env={name}="), value)));
    args.extend(words);
    CommandLine {
        program: "flatpak-spawn".into(),
        args,
        env: None,
        directory: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: impl AsRef<[u8]>) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn library(ids: &[u32]) -> String {
        let apps: Vec<_> = ids.iter().map(|id| format!("\"{id}\" \"1\"")).collect();
        let apps = apps.join("\n");
        format!("\"libraryfolders\" {{ \"0\" {{ \"apps\" {{ {apps} }} }} }}")
    }

    /// The apps' ids, names and Steam addresses.
    fn games(apps: &[App]) -> Vec<(&str, &str, &str)> {
        apps.iter()
            .map(|app| {
                let Launch::Steam { url, .. } = &app.launch else {
                    panic!("{app:?} is not a game");
                };
                (app.id.as_str(), app.name.as_str(), url.as_str())
            })
            .collect()
    }

    #[test]
    fn steam_games_come_from_steamvrs_list_and_the_app_cache() {
        let dir = tempfile::tempdir().unwrap();
        let steam = dir.path().join("Steam");
        let manifest = steam.join("config/steamapps.vrmanifest");
        write(
            &manifest,
            r#"{"source": "steam", "applications": [
                {"app_key": "steam.app.10", "url": "steam://launch/10/othervr",
                 "strings": {"en_us": {"name": "Listed Game"}}},
                {"app_key": "steam.app.50", "strings": {"de_de": {"name": "German Game"}}},
                {"app_key": "steam.app.60", "strings": {"en_us": {"name": "Uninstalled"}}},
                {"app_key": "system.generated.x", "strings": {}}
            ]}"#,
        );
        write(&steam.join("appcache/appinfo/0.vdf"), steam::tests::shard());
        let folders = steam.join("steamapps/libraryfolders.vdf");
        write(&folders, library(&[10, 20, 30, 50]));
        // The same installation through a link is listed once.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&steam, &link).unwrap();

        let mut catalog = Catalog::new([(steam, false), (link, false)], Vec::new());
        assert_eq!(
            games(&catalog.scan(&[])),
            [
                ("steam:50", "German Game", "steam://launch/50/VR"),
                ("steam:10", "Listed Game", "steam://launch/10/othervr"),
                ("steam:20", "OpenXR Game", "steam://launch/20/VR"),
            ]
        );

        write(&manifest, "damaged");
        write(&folders, library(&[10, 40]));
        assert_eq!(
            games(&catalog.scan(&[])),
            [
                ("steam:40", "Not Installed", "steam://launch/40/VR"),
                ("steam:10", "OpenVR Game", "steam://launch/10/VR"),
            ],
            "the app cache is read again for newly installed apps"
        );
    }

    #[test]
    fn desktop_entries_and_added_apps_follow_the_games() {
        let dir = tempfile::tempdir().unwrap();
        write(
            &dir.path().join("applications/wayvr.desktop"),
            "[Desktop Entry]\nType=Application\nName=WayVR\nExec=wayvr\nPath=/opt\n\
             Categories=X-WiVRn-VR;\n",
        );
        let mut choices = Choices::default();
        choices.add("A Desktop", "xrdesktop --vr").unwrap();
        let mut catalog = Catalog::new([], vec![dir.path().to_owned()]);
        assert_eq!(
            catalog.scan(&choices.added),
            [
                App {
                    id: "desktop:wayvr".into(),
                    name: "WayVR".into(),
                    source: AppSource::Installed,
                    launch: Launch::Program {
                        command: vec!["wayvr".into()],
                        directory: Some("/opt".into()),
                    },
                },
                App {
                    id: "added:a-desktop".into(),
                    name: "A Desktop".into(),
                    source: AppSource::Added,
                    launch: Launch::Shell("xrdesktop --vr".into()),
                },
            ]
        );
    }

    #[test]
    fn commands_run_on_the_host_from_a_flatpak() {
        let manifest = Path::new("/data/openxr_kestrel.json");
        let line = |launch: &Launch, in_flatpak| {
            let line = command_line(launch, Some(manifest), in_flatpak);
            let words = std::iter::once(&line.program).chain(&line.args);
            let words: Vec<_> = words
                .map(|word| word.to_str().unwrap().to_owned())
                .collect();
            (words.join(" "), line.env.is_some(), line.directory)
        };
        let program = Launch::Program {
            command: vec!["wayvr".into(), "--openxr".into()],
            directory: Some("/opt".into()),
        };
        assert_eq!(
            line(&program, false),
            ("wayvr --openxr".into(), true, Some("/opt".into()))
        );
        assert_eq!(
            line(&program, true),
            (
                "flatpak-spawn --host --directory=/opt \
                 --env=XR_RUNTIME_JSON=/data/openxr_kestrel.json wayvr --openxr"
                    .into(),
                false,
                None
            )
        );
        let shell = Launch::Shell("a | b".into());
        assert_eq!(line(&shell, false).0, "/bin/sh -c a | b");
        let game = |flatpak| Launch::Steam {
            url: "steam://launch/1/VR".into(),
            flatpak,
        };
        assert_eq!(
            line(&game(false), false),
            ("steam steam://launch/1/VR".into(), false, None)
        );
        assert_eq!(
            line(&game(true), false).0,
            "flatpak run com.valvesoftware.Steam steam://launch/1/VR"
        );
        assert!(!line(&game(false), true).0.contains("XR_RUNTIME_JSON"));
    }

    #[test]
    fn added_apps_get_a_free_id_from_their_name() {
        let mut choices = Choices::default();
        let id = choices.add(" Desktop: XR! ", " xrdesktop ").unwrap();
        assert_eq!(id, "added:desktop-xr");
        assert_eq!(choices.added[0].name, "Desktop: XR!");
        assert_eq!(choices.added[0].command, "xrdesktop");
        assert_eq!(
            choices.add("Desktop XR", "x").unwrap(),
            "added:desktop-xr-2"
        );
        assert_eq!(choices.add("!!!", "x").unwrap(), "added:app");
        let long = choices.add(&"\u{e9}".repeat(50), "x").unwrap();
        assert_eq!(long.len(), "added:".len() + MAX_SLUG_BYTES);
        for (name, command) in [
            ("", "x"),
            ("App", " "),
            (&*"a".repeat(101), "x"),
            ("a\nb", "x"),
        ] {
            assert!(choices.add(name, command).is_err(), "{name:?} {command:?}");
        }
    }

    #[test]
    fn choices_are_saved_and_a_removed_app_loses_its_autostart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("apps.json");
        assert_eq!(Choices::load(&path).unwrap(), Choices::default());
        let mut choices = Choices::default();
        let id = choices.add("Game", "game --vr").unwrap();
        for app in [&id, "steam:1", "steam:1"] {
            choices.set_autostart(app, true);
        }
        assert_eq!(choices.autostart, [id.as_str(), "steam:1"]);
        choices.save(&path).unwrap();
        assert_eq!(Choices::load(&path).unwrap(), choices);

        assert!(!choices.remove("steam:1"));
        assert!(choices.remove(&id));
        assert_eq!(choices.autostart, ["steam:1"]);
        choices.set_autostart("steam:1", false);
        assert_eq!(choices, Choices::default());
        fs::write(&path, "damaged").unwrap();
        assert!(Choices::load(&path).is_err());
    }
}
