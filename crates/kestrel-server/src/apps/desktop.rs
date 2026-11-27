//! Apps whose desktop entry has the category `X-WiVRn-VR`, which WiVRn
//! introduced and VR apps such as WayVR set
//! (<https://specifications.freedesktop.org/desktop-entry-spec/latest/>).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const CATEGORY: &str = "X-WiVRn-VR";

/// Folders below `applications` to look through.
const MAX_DEPTH: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// The program and its arguments.
    pub command: Vec<String>,
    /// The folder to start it in.
    pub directory: Option<PathBuf>,
}

/// The VR apps in `applications` folders by desktop file id. An entry
/// replaces those with its id in later folders, also when it hides the app.
pub fn entries(folders: &[PathBuf]) -> BTreeMap<String, Entry> {
    let mut entries = BTreeMap::new();
    for folder in folders {
        add_folder(folder, "", MAX_DEPTH, &mut entries);
    }
    entries
        .into_iter()
        .filter_map(|(id, entry)| Some((id, entry?)))
        .collect()
}

fn add_folder(
    folder: &Path,
    prefix: &str,
    depth: usize,
    entries: &mut BTreeMap<String, Option<Entry>>,
) {
    for file in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = file.path();
        let Ok(name) = file.file_name().into_string() else {
            continue;
        };
        if path.is_dir() {
            if depth > 1 {
                add_folder(&path, &format!("{prefix}{name}-"), depth - 1, entries);
            }
        } else if let Some(name) = name.strip_suffix(".desktop") {
            let id = format!("{prefix}{name}");
            if !entries.contains_key(&id)
                && let Ok(text) = fs::read_to_string(&path)
            {
                entries.insert(id, parse(&text));
            }
        }
    }
}

/// The app of a desktop entry, if it is a VR app that is not hidden.
fn parse(text: &str) -> Option<Entry> {
    let keys: BTreeMap<&str, &str> = text
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim_end(), value.trim_start()))
        .collect();
    let is_true = |key: &str| keys.get(key) == Some(&"true");
    if !keys.get("Categories")?.split(';').any(|c| c == CATEGORY)
        || *keys.get("Type")? != "Application"
        || is_true("Hidden")
        || is_true("NoDisplay")
    {
        return None;
    }
    let name = unescape(keys.get("Name")?);
    // The command that starts the app on the active OpenXR runtime, where
    // the plain one may choose OpenVR.
    let exec = keys.get("X-XR-Plugin-Exec").or_else(|| keys.get("Exec"))?;
    let command = split_exec(&unescape(exec), &name)?;
    Some(Entry {
        name,
        command,
        directory: keys
            .get("Path")
            .filter(|path| !path.is_empty())
            .map(|path| unescape(path).into()),
    })
}

/// Resolves the escapes of a `string` value.
fn unescape(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => text.push(' '),
            Some('n') => text.push('\n'),
            Some('t') => text.push('\t'),
            Some('r') => text.push('\r'),
            Some('\\') => text.push('\\'),
            other => {
                text.push('\\');
                text.extend(other);
            }
        }
    }
    text
}

/// The arguments of an `Exec` value, with its quotes resolved, `%c` as
/// `name` and the fields for files, addresses and icons left out. `None`
/// without a program or with an open quote.
fn split_exec(exec: &str, name: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut arg: Option<String> = None;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                arg.get_or_insert_default();
            }
            '\\' if quoted => arg.get_or_insert_default().extend(chars.next()),
            '%' if !quoted => match chars.next() {
                Some('%') => arg.get_or_insert_default().push('%'),
                Some('c') => arg.get_or_insert_default().push_str(name),
                _ => {}
            },
            c if c.is_whitespace() && !quoted => args.extend(arg.take()),
            c => arg.get_or_insert_default().push(c),
        }
    }
    args.extend(arg);
    (!quoted && args.first().is_some_and(|program| !program.is_empty())).then_some(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAYVR: &str = "[Desktop Entry]\nType=Application\nName=WayVR\nName[de]=WayVR DE\n\
        Exec=wayvr\nTerminal=true\nCategories=Utility;X-WiVRn-VR;\n\
        X-XR-Plugin-Exec=wayvr --openxr\n\n[Desktop Action x]\nName=Other\nExec=other\n";

    #[test]
    fn a_vr_entry_starts_with_its_openxr_command() {
        assert_eq!(
            parse(WAYVR),
            Some(Entry {
                name: "WayVR".into(),
                command: vec!["wayvr".into(), "--openxr".into()],
                directory: None,
            })
        );
    }

    #[test]
    fn entries_that_are_hidden_or_not_vr_apps_are_left_out() {
        for (from, to) in [
            ("X-WiVRn-VR", "X-WiVRn-VR2"),
            ("Type=Application", "Type=Link"),
            ("Terminal=true", "Hidden=true"),
            ("Terminal=true", "NoDisplay=true"),
            ("Name=WayVR\n", ""),
            ("wayvr --openxr", "\"wayvr"),
            ("wayvr --openxr", ""),
        ] {
            assert_eq!(parse(&WAYVR.replacen(from, to, 1)), None, "{from} as {to}");
        }
    }

    #[test]
    fn exec_values_split_as_the_specification_says() {
        let split = |exec: &str| split_exec(&unescape(exec), "The App").unwrap();
        assert_eq!(split("app %U --flag"), ["app", "--flag"]);
        assert_eq!(
            split(r#""/opt/My App/run" "a \\"b\\" \\$c" 100%% %c"#),
            ["/opt/My App/run", "a \"b\" $c", "100%", "The App"]
        );
        assert_eq!(split("app --empty \"\""), ["app", "--empty", ""]);
    }

    #[test]
    fn earlier_folders_replace_and_hide_later_ones() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user");
        let system = dir.path().join("system");
        fs::create_dir_all(system.join("vendor")).unwrap();
        fs::create_dir_all(&user).unwrap();
        fs::write(system.join("a.desktop"), WAYVR).unwrap();
        fs::write(system.join("b.desktop"), WAYVR).unwrap();
        fs::write(system.join("vendor/c.desktop"), WAYVR).unwrap();
        fs::write(
            user.join("a.desktop"),
            WAYVR.replace("Name=WayVR", "Name=Mine"),
        )
        .unwrap();
        fs::write(user.join("b.desktop"), "[Desktop Entry]\nHidden=true\n").unwrap();
        let entries = entries(&[user, system, dir.path().join("missing")]);
        let names: Vec<_> = entries
            .iter()
            .map(|(id, entry)| (id.as_str(), entry.name.as_str()))
            .collect();
        assert_eq!(names, [("a", "Mine"), ("vendor-c", "WayVR")]);
    }
}
