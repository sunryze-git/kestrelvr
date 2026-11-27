//! VR games in a Steam library: those Steam lists for SteamVR in
//! `config/steamapps.vrmanifest`, and those the client's app cache marks
//! with OpenVR or OpenXR support. WiVRn reads the same cache. The layouts
//! are described at <https://github.com/SteamDatabase/SteamAppInfo>.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use serde::Deserialize;

/// The last byte of the magic number of an app cache with a string table.
const STRING_TABLE_VERSION: u8 = 0x29;

/// The first app cache version that is split into shards.
const SHARD_VERSION: u8 = 0x2a;

/// The oldest app cache version this reads.
const OLDEST_VERSION: u8 = 0x28;

/// Bytes of an app's header in a single-file cache, from the end of its
/// size field to its data.
const APP_HEADER_BYTES: usize = 4 + 4 + 8 + 20 + 4 + 20;

/// Bytes of a shard's header.
const SHARD_HEADER_BYTES: usize = 11 * 4;

/// Bytes of the hash before an app's data in a shard.
const SHARD_HASH_BYTES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    pub name: String,
    pub url: String,
}

/// One Steam installation, with what its app cache said last. The cache is
/// several megabytes, so it is only read again once it or the installed
/// apps have changed.
#[derive(Debug)]
pub struct Steam {
    root: PathBuf,
    cached: Option<(Stamp, BTreeMap<u32, String>)>,
}

/// What the app cache's answer depends on.
#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    installed: BTreeSet<u32>,
    files: Vec<(PathBuf, u64, Option<SystemTime>)>,
}

impl Steam {
    pub fn new(root: PathBuf) -> Self {
        Self { root, cached: None }
    }

    /// The installed VR games by app id.
    pub fn games(&mut self) -> BTreeMap<u32, Game> {
        let installed = self.installed();
        if installed.is_empty() {
            return BTreeMap::new();
        }
        let mut games: BTreeMap<u32, Game> = self
            .marked(&installed)
            .into_iter()
            .map(|(id, name)| {
                let game = Game {
                    name,
                    url: format!("steam://launch/{id}/VR"),
                };
                (id, game)
            })
            .collect();
        games.extend(
            self.listed()
                .into_iter()
                .filter(|(id, _)| installed.contains(id)),
        );
        games
    }

    /// The ids of the installed apps of every library folder.
    fn installed(&self) -> BTreeSet<u32> {
        ["steamapps/libraryfolders.vdf", "config/libraryfolders.vdf"]
            .iter()
            .find_map(|file| fs::read_to_string(self.root.join(file)).ok())
            .map_or_else(BTreeSet::new, |text| library_apps(&text))
    }

    /// The games Steam lists for SteamVR. Its list can be older than the
    /// library, since Steam does not write it while SteamVR is unused.
    fn listed(&self) -> BTreeMap<u32, Game> {
        let path = self.root.join("config/steamapps.vrmanifest");
        let Ok(manifest) = fs::read(&path) else {
            return BTreeMap::new();
        };
        match serde_json::from_slice::<VrManifest>(&manifest) {
            Ok(manifest) => manifest
                .applications
                .into_iter()
                .filter_map(VrApp::into_game)
                .collect(),
            Err(error) => {
                tracing::debug!("cannot read {}: {error}", path.display());
                BTreeMap::new()
            }
        }
    }

    /// The names of the `installed` apps that the app cache marks as VR.
    fn marked(&mut self, installed: &BTreeSet<u32>) -> BTreeMap<u32, String> {
        let stamp = Stamp {
            installed: installed.clone(),
            files: self.cache_files(),
        };
        if let Some((last, games)) = &self.cached
            && *last == stamp
        {
            return games.clone();
        }
        let mut games = BTreeMap::new();
        let unread = stamp
            .files
            .iter()
            .filter(|(path, ..)| {
                fs::read(path)
                    .ok()
                    .and_then(|bytes| read_app_cache(&bytes, installed, &mut games))
                    .is_none()
            })
            .count();
        if unread > 0 {
            tracing::warn!(
                "cannot read {unread} files of Steam's app cache in {}; VR games may be missing",
                self.root.display()
            );
        }
        self.cached = Some((stamp, games.clone()));
        games
    }

    /// The app cache's single file, or its shards, with what tells a new
    /// version of each from the last.
    fn cache_files(&self) -> Vec<(PathBuf, u64, Option<SystemTime>)> {
        let shards = fs::read_dir(self.root.join("appcache/appinfo"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "vdf"));
        let mut files: Vec<_> = std::iter::once(self.root.join("appcache/appinfo.vdf"))
            .chain(shards)
            .filter_map(|path| {
                let meta = fs::metadata(&path).ok()?;
                Some((path, meta.len(), meta.modified().ok()))
            })
            .collect();
        files.sort();
        files
    }
}

/// The part of `steamapps.vrmanifest` this reads.
#[derive(Debug, Deserialize)]
struct VrManifest {
    #[serde(default)]
    applications: Vec<VrApp>,
}

#[derive(Debug, Deserialize)]
struct VrApp {
    app_key: String,
    url: Option<String>,
    #[serde(default)]
    strings: HashMap<String, VrStrings>,
}

#[derive(Debug, Deserialize)]
struct VrStrings {
    name: Option<String>,
}

impl VrApp {
    fn into_game(self) -> Option<(u32, Game)> {
        let id: u32 = self.app_key.strip_prefix("steam.app.")?.parse().ok()?;
        let english = self.strings.get("en_us").and_then(|text| text.name.clone());
        let name = english
            .or_else(|| self.strings.into_values().find_map(|text| text.name))
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| format!("Steam app {id}"));
        let url = self
            .url
            .filter(|url| url.starts_with("steam://"))
            .unwrap_or_else(|| format!("steam://launch/{id}/VR"));
        Some((id, Game { name, url }))
    }
}

/// The app ids in the `apps` blocks of `libraryfolders.vdf`. They tell what
/// is installed without access to the library folders themselves, which the
/// Flatpak lacks.
fn library_apps(text: &str) -> BTreeSet<u32> {
    let mut apps = BTreeSet::new();
    let mut blocks: Vec<String> = Vec::new();
    let mut key: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '{' => blocks.push(key.take().unwrap_or_default()),
            '}' => {
                blocks.pop();
                key = None;
            }
            '"' => {
                let mut string = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => string.extend(chars.next()),
                        c => string.push(c),
                    }
                }
                match key.take() {
                    None => key = Some(string),
                    Some(id) if blocks.last().is_some_and(|block| block == "apps") => {
                        apps.extend(id.parse::<u32>());
                    }
                    Some(_) => {}
                }
            }
            _ => {}
        }
    }
    apps
}

/// Adds the names of the `wanted` apps that the app cache file `bytes`
/// marks as VR to `games`. Returns `None` if the file is damaged or of an
/// unknown version, with the games found before that kept.
fn read_app_cache(
    bytes: &[u8],
    wanted: &BTreeSet<u32>,
    games: &mut BTreeMap<u32, String>,
) -> Option<()> {
    let mut reader = Reader { bytes, at: 0 };
    let [version, 0x44, 0x56, 0x07] = reader.u32()?.to_le_bytes() else {
        return None;
    };
    match version {
        OLDEST_VERSION..=STRING_TABLE_VERSION => read_single(&mut reader, version, wanted, games),
        SHARD_VERSION => read_shard(bytes, wanted, games),
        _ => None,
    }
}

fn read_single(
    reader: &mut Reader<'_>,
    version: u8,
    wanted: &BTreeSet<u32>,
    games: &mut BTreeMap<u32, String>,
) -> Option<()> {
    // The universe.
    reader.skip(4)?;
    let strings = if version >= STRING_TABLE_VERSION {
        let at = usize::try_from(reader.u64()?).ok()?;
        let mut table = Reader {
            bytes: reader.bytes,
            at,
        };
        let count = table.u32()?;
        Some(table.strings(count)?)
    } else {
        None
    };
    loop {
        let id = reader.u32()?;
        if id == 0 {
            return Some(());
        }
        let size = usize::try_from(reader.u32()?).ok()?;
        let app = reader.take(size)?;
        if wanted.contains(&id) {
            let common = read_common(app.get(APP_HEADER_BYTES..)?, strings.as_deref())?;
            games.extend(common.vr_name().map(|name| (id, name)));
        }
    }
}

fn read_shard(
    bytes: &[u8],
    wanted: &BTreeSet<u32>,
    games: &mut BTreeMap<u32, String>,
) -> Option<()> {
    // After the magic number: the universe, the shard's index and the
    // number of shards.
    let mut header = Reader { bytes, at: 16 };
    let index_count = header.u32()?;
    let index_size = usize::try_from(header.u32()?).ok()?;
    let string_count = header.u32()?;
    let strings_size = usize::try_from(header.u32()?).ok()?;
    let strings_at = SHARD_HEADER_BYTES.checked_add(index_size)?;
    let data_at = strings_at.checked_add(strings_size)?;
    let strings = Reader {
        bytes,
        at: strings_at,
    }
    .strings(string_count)?;
    let mut index = Reader {
        bytes: bytes.get(..strings_at)?,
        at: SHARD_HEADER_BYTES,
    };
    for _ in 0..index_count {
        let id = index.u32()?;
        let offset = usize::try_from(index.u32()?).ok()?;
        let size = usize::try_from(index.u32()?).ok()?;
        let rest = usize::try_from(index.u32()?).ok()?;
        index.skip(rest)?;
        if wanted.contains(&id) {
            let start = data_at.checked_add(offset)?;
            let app = bytes.get(start..start.checked_add(size)?)?;
            let common = read_common(app.get(SHARD_HASH_BYTES..)?, Some(&strings))?;
            games.extend(common.vr_name().map(|name| (id, name)));
        }
    }
    Some(())
}

/// What this reads of an app's `common` block.
#[derive(Debug, Default)]
struct Common {
    name: Option<String>,
    /// `openvrsupport` or `openxrsupport` is set.
    vr: bool,
}

impl Common {
    fn vr_name(self) -> Option<String> {
        self.name.filter(|_| self.vr)
    }
}

/// Reads the `common` block of an app's binary `KeyValues`, or returns
/// `None` if they are damaged. Keys are indices into `strings`, or text
/// without it.
fn read_common(bytes: &[u8], strings: Option<&[&[u8]]>) -> Option<Common> {
    const BLOCK: u8 = 0;
    const STRING: u8 = 1;
    const U32: u8 = 2;
    const F32: u8 = 3;
    const POINTER: u8 = 4;
    const COLOR: u8 = 6;
    const U64: u8 = 7;
    const END: u8 = 8;
    const I64: u8 = 10;

    let mut reader = Reader { bytes, at: 0 };
    let mut depth = 0_usize;
    let mut common_depth = None;
    let mut common = Common::default();
    loop {
        let kind = reader.u8()?;
        if kind == END {
            if common_depth == Some(depth) {
                return Some(common);
            }
            depth = match depth.checked_sub(1) {
                Some(depth) if depth > 0 => depth,
                // The app has no common block.
                _ => return Some(common),
            };
            continue;
        }
        let key = match strings {
            Some(strings) => *strings.get(usize::try_from(reader.u32()?).ok()?)?,
            None => reader.string()?,
        };
        let in_common = common_depth == Some(depth);
        match kind {
            BLOCK => {
                depth += 1;
                if common_depth.is_none() && key == b"common" {
                    common_depth = Some(depth);
                }
            }
            STRING => {
                let value = reader.string()?;
                if in_common && key == b"name" {
                    common.name = Some(String::from_utf8_lossy(value).into_owned());
                }
            }
            U32 => {
                let value = reader.u32()?;
                if in_common && (key == b"openvrsupport" || key == b"openxrsupport") {
                    common.vr |= value != 0;
                }
            }
            F32 | POINTER | COLOR => reader.skip(4)?,
            U64 | I64 => reader.skip(8)?,
            _ => return None,
        }
    }
}

/// Reads little-endian values in order, and `None` past the end.
#[derive(Debug)]
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let taken = self.bytes.get(self.at..self.at.checked_add(count)?)?;
        self.at += count;
        Some(taken)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.take(count).map(|_| ())
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|bytes| bytes[0])
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// Text up to a zero byte.
    fn string(&mut self) -> Option<&'a [u8]> {
        let rest = self.bytes.get(self.at..)?;
        let length = rest.iter().position(|byte| *byte == 0)?;
        self.at += length + 1;
        Some(&rest[..length])
    }

    fn strings(&mut self, count: u32) -> Option<Vec<&'a [u8]>> {
        (0..count).map(|_| self.string()).collect()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const KEYS: [&str; 6] = [
        "appinfo",
        "common",
        "name",
        "openvrsupport",
        "openxrsupport",
        "extended",
    ];

    /// Writes an app's binary `KeyValues`, with keys as text in version 40.
    struct Writer {
        out: Vec<u8>,
        text_keys: bool,
    }

    impl Writer {
        fn key(&mut self, kind: u8, key: usize) {
            self.out.push(kind);
            if self.text_keys {
                self.out.extend(KEYS[key].as_bytes());
                self.out.push(0);
            } else {
                self.out.extend(u32::try_from(key).unwrap().to_le_bytes());
            }
        }

        fn string(&mut self, key: usize, value: &str) {
            self.key(1, key);
            self.out.extend(value.as_bytes());
            self.out.push(0);
        }

        fn number(&mut self, key: usize, value: u32) {
            self.key(2, key);
            self.out.extend(value.to_le_bytes());
        }

        /// An app whose `extended` block, before `common`, has values that
        /// must not count.
        fn app(text_keys: bool, name: &str, support: Option<usize>) -> Vec<u8> {
            let mut writer = Self {
                out: Vec::new(),
                text_keys,
            };
            writer.key(0, 0);
            writer.key(0, 5);
            writer.string(2, "Wrong name");
            writer.number(3, 1);
            writer.out.push(8);
            writer.key(0, 1);
            writer.string(2, name);
            writer.number(4, 0);
            if let Some(key) = support {
                writer.number(key, 1);
            }
            writer.out.extend([8, 8, 8]);
            writer.out
        }
    }

    fn string_table() -> Vec<u8> {
        KEYS.iter().flat_map(|key| key.bytes().chain([0])).collect()
    }

    fn u32s(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    fn apps(text_keys: bool) -> Vec<(u32, Vec<u8>)> {
        vec![
            (40, Writer::app(text_keys, "Not Installed", Some(3))),
            (10, Writer::app(text_keys, "OpenVR Game", Some(3))),
            (20, Writer::app(text_keys, "OpenXR Game", Some(4))),
            (30, Writer::app(text_keys, "Flat Game", None)),
        ]
    }

    fn single_file(version: u8) -> Vec<u8> {
        let has_table = version >= STRING_TABLE_VERSION;
        let mut body = Vec::new();
        for (id, data) in apps(!has_table) {
            let size = u32::try_from(APP_HEADER_BYTES + data.len()).unwrap();
            body.extend(u32s(&[id, size]));
            body.extend([0; APP_HEADER_BYTES]);
            body.extend(data);
        }
        body.extend([0; 4]);
        let mut file = vec![version, 0x44, 0x56, 0x07, 1, 0, 0, 0];
        if has_table {
            file.extend(u64::try_from(16 + body.len()).unwrap().to_le_bytes());
            file.extend(body);
            file.extend(u32s(&[u32::try_from(KEYS.len()).unwrap()]));
            file.extend(string_table());
        } else {
            file.extend(body);
        }
        file
    }

    pub fn shard() -> Vec<u8> {
        let mut index = Vec::new();
        let mut data = Vec::new();
        for (id, app) in apps(false) {
            let size = u32::try_from(SHARD_HASH_BYTES + app.len()).unwrap();
            // Three bytes follow the four fields of each index entry.
            index.extend(u32s(&[id, u32::try_from(data.len()).unwrap(), size, 3]));
            index.extend([0xff; 3]);
            data.extend([0; SHARD_HASH_BYTES]);
            data.extend(app);
        }
        let strings = string_table();
        let len = |bytes: &[u8]| u32::try_from(bytes.len()).unwrap();
        let mut file = vec![SHARD_VERSION, 0x44, 0x56, 0x07];
        file.extend(u32s(&[
            1,
            0,
            1,
            4,
            len(&index),
            u32::try_from(KEYS.len()).unwrap(),
            len(&strings),
            len(&data),
            0,
            0,
        ]));
        file.extend([index, strings, data].concat());
        file
    }

    fn found(bytes: &[u8]) -> (Option<()>, Vec<(u32, String)>) {
        let mut games = BTreeMap::new();
        let read = read_app_cache(bytes, &BTreeSet::from([10, 20, 30]), &mut games);
        (read, games.into_iter().collect())
    }

    #[test]
    fn every_app_cache_version_names_the_installed_vr_games() {
        for file in [single_file(0x28), single_file(0x29), shard()] {
            let version = file[0];
            let (read, games) = found(&file);
            assert_eq!(read, Some(()), "version {version:#x}");
            assert_eq!(
                games,
                [(10, "OpenVR Game".into()), (20, "OpenXR Game".into())],
                "version {version:#x}"
            );
        }
    }

    #[test]
    fn damaged_app_caches_never_panic() {
        for file in [single_file(0x28), single_file(0x29), shard()] {
            for end in 0..file.len() {
                assert_eq!(found(&file[..end]).0, None, "cut at {end}");
            }
            for at in 0..file.len() {
                let mut damaged = file.clone();
                damaged[at] ^= 0xff;
                let _ = found(&damaged);
            }
        }
        assert_eq!(found(&[0x2b, 0x44, 0x56, 0x07]).0, None);
    }

    #[test]
    fn only_ids_in_apps_blocks_are_installed() {
        let text = r#""libraryfolders"
{
	"0"
	{
		"path"		"/home/a \"b\"/Steam"
		"contentid"		"8774050762909860202"
		"apps"
		{
			"10"		"101701165"
			"20"		"0"
		}
	}
	"1"
	{
		"apps"
		{
			"30"		"5"
		}
		"totalsize"		"40"
	}
}"#;
        assert_eq!(library_apps(text), BTreeSet::from([10, 20, 30]));
        assert_eq!(library_apps("\"apps\" { \"1"), BTreeSet::new());
    }
}
