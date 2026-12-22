//! Long-term X25519 keys and the files that hold them (docs/security.md,
//! "Keys on disk").
//!
//! The PC keeps `server.key` and `headsets.json`, a client `client.key` and
//! `servers.json`, all in one directory. Every file is written to a
//! temporary file and renamed into place. Files and the directory are
//! refused when another user owns them or can write them, and key files
//! also when another user can read them.

use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::mem;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use curve25519_dalek::MontgomeryPoint;
use kestrel_proto::discovery::Fingerprint;
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::Uid;
use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use thiserror::Error;
use zeroize::Zeroizing;

/// An X25519 public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey(pub [u8; 32]);

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({self})")
    }
}

impl PublicKey {
    /// The fingerprint a server advertises over mDNS (protocol.md section
    /// 10).
    #[must_use]
    pub fn fingerprint(&self) -> Fingerprint {
        let digest = Sha256::digest(self.0);
        let mut fingerprint = [0; 16];
        fingerprint.copy_from_slice(&digest[..16]);
        Fingerprint(fingerprint)
    }
}

/// The key is not 64 hexadecimal digits.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("a public key is 64 hexadecimal digits")]
pub struct InvalidPublicKey;

impl FromStr for PublicKey {
    type Err = InvalidPublicKey;

    fn from_str(hex: &str) -> Result<Self, Self::Err> {
        if hex.len() != 64 || !hex.is_ascii() {
            return Err(InvalidPublicKey);
        }
        let mut key = [0; 32];
        let (pairs, _) = hex.as_bytes().as_chunks::<2>();
        for (byte, pair) in key.iter_mut().zip(pairs) {
            let pair = std::str::from_utf8(pair).map_err(|_| InvalidPublicKey)?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| InvalidPublicKey)?;
        }
        Ok(Self(key))
    }
}

impl Serialize for PublicKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PublicKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let hex = String::deserialize(deserializer)?;
        hex.parse().map_err(de::Error::custom)
    }
}

/// An X25519 private key. Erased when dropped.
#[derive(Clone)]
pub(crate) struct SecretKey(Zeroizing<[u8; 32]>);

impl SecretKey {
    pub(crate) fn generate() -> io::Result<Self> {
        let mut key = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *key).map_err(io::Error::other)?;
        Ok(Self(key))
    }

    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn public_key(&self) -> PublicKey {
        PublicKey(MontgomeryPoint::mul_base_clamped(*self.0).to_bytes())
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey")
    }
}

/// Why a key file or a list of paired devices cannot be used.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum KeyStoreError {
    #[error("cannot use {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{} is owned by another user; remove it or take ownership of it", path.display())]
    NotOwned { path: PathBuf },
    #[error("{} can be {access} by other users; run `chmod {mode} {}`", path.display(), path.display())]
    Permissions {
        path: PathBuf,
        access: &'static str,
        mode: &'static str,
    },
    #[error("{} is not a 32-byte key file", path.display())]
    BadKey { path: PathBuf },
    #[error("{} is not a valid list: {source}", path.display())]
    BadList {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("no directory for keys: set KESTREL_CONFIG_DIR, XDG_CONFIG_HOME or HOME")]
    NoDirectory,
}

/// The key directory: `$KESTREL_CONFIG_DIR`, else
/// `$XDG_CONFIG_HOME/kestrelvr`, else `$HOME/.config/kestrelvr`.
///
/// # Errors
///
/// Fails if none of these variables is set.
pub fn default_dir() -> Result<PathBuf, KeyStoreError> {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(dir) = var("KESTREL_CONFIG_DIR") {
        return Ok(dir.into());
    }
    let config = var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or(KeyStoreError::NoDirectory)?;
    Ok(config.join("kestrelvr"))
}

/// A headset paired with this PC, as `headsets.json` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedHeadset {
    /// The device name from the headset's `Hello`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub public_key: PublicKey,
    /// When the headset paired, in RFC 3339.
    pub paired_at: String,
}

/// Most earlier addresses `servers.json` keeps for a server.
const MAX_EARLIER_ADDRESSES: usize = 7;

/// A server this client paired with, as `servers.json` lists it: one entry
/// for each key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedServer {
    /// The address the key was last stored under, as the user entered it or
    /// as the client found it.
    pub address: String,
    /// The addresses before it, latest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier_addresses: Vec<String>,
    /// The server name from `Welcome`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub public_key: PublicKey,
}

impl PairedServer {
    /// Whether the server was reached at `address`.
    #[must_use]
    pub fn was_at(&self, address: &str) -> bool {
        self.address == address || self.earlier_addresses.iter().any(|known| known == address)
    }

    /// Adds the addresses and, if this entry has none, the name of an older
    /// entry with the same key.
    fn absorb(&mut self, older: Self) {
        for address in std::iter::once(older.address).chain(older.earlier_addresses) {
            if !self.was_at(&address) {
                self.earlier_addresses.push(address);
            }
        }
        self.earlier_addresses.truncate(MAX_EARLIER_ADDRESSES);
        self.name = self.name.take().or(older.name);
    }

    /// Forgets `address`, unless the server has no other: its key counts at
    /// any address.
    fn forget(&mut self, address: &str) {
        self.earlier_addresses.retain(|known| known != address);
        if self.address == address && !self.earlier_addresses.is_empty() {
            self.address = self.earlier_addresses.remove(0);
        }
    }
}

/// The server of `servers`, as [`ClientKeys::servers`] lists them, that was
/// last at `address`.
#[must_use]
pub fn server_at<'a>(servers: &'a [PairedServer], address: &str) -> Option<&'a PairedServer> {
    let latest =
        |at: &dyn Fn(&PairedServer) -> bool| servers.iter().rev().find(|&server| at(server));
    latest(&|server| server.address == address).or_else(|| latest(&|server| server.was_at(address)))
}

/// `servers` with one entry for each key. KestrelVR 26.12 stored one
/// for each address.
fn merged(servers: Vec<PairedServer>) -> Vec<PairedServer> {
    let mut merged: Vec<PairedServer> = Vec::with_capacity(servers.len());
    for mut server in servers {
        if let Some(index) = merged
            .iter()
            .position(|known| known.public_key == server.public_key)
        {
            server.absorb(merged.remove(index));
        }
        merged.push(server);
    }
    merged
}

/// The PC's key and its paired headsets. Cloning shares the store.
#[derive(Debug, Clone)]
pub struct ServerKeys(Arc<Store>);

impl ServerKeys {
    /// Opens the store in `dir`, creating the directory and `server.key` if
    /// they do not exist.
    ///
    /// # Errors
    ///
    /// Fails if a file cannot be read or written, or is not safe to use.
    pub fn open(dir: &Path) -> Result<Self, KeyStoreError> {
        Store::open(dir, "server.key", "headsets.json").map(|store| Self(Arc::new(store)))
    }

    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        self.0.secret.public_key()
    }

    pub(crate) fn secret(&self) -> &SecretKey {
        &self.0.secret
    }

    /// The paired headsets, read from `headsets.json` now, so that an entry
    /// the user deleted no longer counts.
    ///
    /// # Errors
    ///
    /// Fails if the list cannot be read or is not safe to use.
    pub fn headsets(&self) -> Result<Vec<PairedHeadset>, KeyStoreError> {
        self.0.read_list()
    }

    /// Whether `key` belongs to a paired headset.
    ///
    /// # Errors
    ///
    /// As [`headsets`](Self::headsets).
    pub fn is_paired(&self, key: &PublicKey) -> Result<bool, KeyStoreError> {
        Ok(self
            .headsets()?
            .iter()
            .any(|headset| headset.public_key == *key))
    }

    /// Adds a headset, or updates the name and time of the entry with the
    /// same key. Entries are matched by key only, never by name.
    ///
    /// # Errors
    ///
    /// Fails if the list cannot be read or written.
    pub fn add_headset(&self, key: PublicKey, name: Option<&str>) -> Result<(), KeyStoreError> {
        self.0.update_list(|headsets: &mut Vec<PairedHeadset>| {
            headsets.retain(|headset| headset.public_key != key);
            headsets.push(PairedHeadset {
                name: name.map(str::to_owned),
                public_key: key,
                paired_at: rfc3339(SystemTime::now()),
            });
        })
    }

    /// Removes the headset with `key`. Returns whether it was paired. A
    /// session that already authenticated it keeps running.
    ///
    /// # Errors
    ///
    /// Fails if the list cannot be read or written.
    pub fn remove_headset(&self, key: &PublicKey) -> Result<bool, KeyStoreError> {
        let mut removed = false;
        self.0.update_list(|headsets: &mut Vec<PairedHeadset>| {
            let before = headsets.len();
            headsets.retain(|headset| headset.public_key != *key);
            removed = headsets.len() != before;
        })?;
        Ok(removed)
    }
}

/// A client's key and the servers it paired with. Cloning shares the store.
#[derive(Debug, Clone)]
pub struct ClientKeys(Arc<Store>);

impl ClientKeys {
    /// Opens the store in `dir`, creating the directory and `client.key` if
    /// they do not exist.
    ///
    /// # Errors
    ///
    /// Fails if a file cannot be read or written, or is not safe to use.
    pub fn open(dir: &Path) -> Result<Self, KeyStoreError> {
        Store::open(dir, "client.key", "servers.json").map(|store| Self(Arc::new(store)))
    }

    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        self.0.secret.public_key()
    }

    pub(crate) fn secret(&self) -> &SecretKey {
        &self.0.secret
    }

    /// The paired servers, read from `servers.json` now, the one stored last
    /// at the end.
    ///
    /// # Errors
    ///
    /// Fails if the list cannot be read or is not safe to use.
    pub fn servers(&self) -> Result<Vec<PairedServer>, KeyStoreError> {
        self.0.read_list().map(merged)
    }

    /// The key of the server last reached at `address`.
    ///
    /// # Errors
    ///
    /// As [`servers`](Self::servers).
    pub fn server_key(&self, address: &str) -> Result<Option<PublicKey>, KeyStoreError> {
        Ok(server_at(&self.servers()?, address).map(|server| server.public_key))
    }

    /// Stores the server with `key` under `address`. It keeps the addresses
    /// it was stored under before. Another server that had `address` loses
    /// it if it has others.
    ///
    /// # Errors
    ///
    /// Fails if the list cannot be read or written.
    pub fn add_server(
        &self,
        address: &str,
        name: Option<&str>,
        key: PublicKey,
    ) -> Result<(), KeyStoreError> {
        self.0.update_list(|servers: &mut Vec<PairedServer>| {
            let mut listed = mem::take(servers);
            for server in listed.iter_mut().filter(|server| server.public_key != key) {
                server.forget(address);
            }
            listed.push(PairedServer {
                address: address.to_owned(),
                earlier_addresses: Vec::new(),
                name: name.map(str::to_owned),
                public_key: key,
            });
            *servers = merged(listed);
        })
    }
}

#[derive(Debug)]
struct Store {
    dir: PathBuf,
    secret: SecretKey,
    list: PathBuf,
    /// Held exclusively while the list is read, changed and replaced.
    lock: PathBuf,
}

/// What a file may allow other users.
#[derive(Clone, Copy)]
enum Access {
    /// Directory: nobody else may write.
    Directory,
    /// Private key: nobody else may read or write.
    Secret,
    /// List of paired devices: nobody else may write.
    List,
}

impl Store {
    fn open(dir: &Path, key_file: &str, list_file: &str) -> Result<Self, KeyStoreError> {
        let io_error = |source| KeyStoreError::Io {
            path: dir.to_owned(),
            source,
        };
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        match DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(error)),
        }
        let metadata = fs::metadata(dir).map_err(io_error)?;
        check(dir, &metadata, Access::Directory)?;
        let secret = load_or_create_key(&dir.join(key_file))?;
        Ok(Self {
            dir: dir.to_owned(),
            secret,
            list: dir.join(list_file),
            lock: dir.join(format!("{list_file}.lock")),
        })
    }

    fn read_list<T: DeserializeOwned>(&self) -> Result<Vec<T>, KeyStoreError> {
        let Some(bytes) = read_checked(&self.list, Access::List)? else {
            return Ok(Vec::new());
        };
        serde_json::from_slice(&bytes).map_err(|source| KeyStoreError::BadList {
            path: self.list.clone(),
            source,
        })
    }

    /// Blocks until no other thread or process is updating the list.
    fn lock_list(&self) -> Result<Flock<File>, KeyStoreError> {
        lock(&self.lock)
    }

    fn update_list<T: Serialize + DeserializeOwned>(
        &self,
        change: impl FnOnce(&mut Vec<T>),
    ) -> Result<(), KeyStoreError> {
        let _lock = self.lock_list()?;
        let mut list = self.read_list()?;
        change(&mut list);
        let mut json =
            serde_json::to_vec_pretty(&list).map_err(|source| KeyStoreError::BadList {
                path: self.list.clone(),
                source,
            })?;
        json.push(b'\n');
        let temp = write_temp(&self.dir, &self.list, &json)?;
        fs::rename(&temp, &self.list).map_err(|source| KeyStoreError::Io {
            path: self.list.clone(),
            source,
        })
    }
}

fn load_or_create_key(path: &Path) -> Result<SecretKey, KeyStoreError> {
    if read_checked(path, Access::Secret)?.is_none() {
        // The lock keeps a key another process created first. A hard link would too, but
        // Android's SELinux policy denies `link` in an app's data directory.
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let _lock = lock(Path::new(&lock_path))?;
        if read_checked(path, Access::Secret)?.is_none() {
            let dir = path.parent().unwrap_or(Path::new("."));
            let secret = SecretKey::generate().map_err(|source| KeyStoreError::Io {
                path: path.to_owned(),
                source,
            })?;
            let temp = write_temp(dir, path, secret.bytes())?;
            fs::rename(&temp, path).map_err(|source| {
                let _ = fs::remove_file(&temp);
                KeyStoreError::Io {
                    path: path.to_owned(),
                    source,
                }
            })?;
            return Ok(secret);
        }
    }
    let bytes = read_checked(path, Access::Secret)?.ok_or_else(|| KeyStoreError::BadKey {
        path: path.to_owned(),
    })?;
    let key: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| KeyStoreError::BadKey {
            path: path.to_owned(),
        })?;
    Ok(SecretKey(Zeroizing::new(key)))
}

/// Takes an exclusive `flock` on the lock file at `path`, creating it with mode 0600.
fn lock(path: &Path) -> Result<Flock<File>, KeyStoreError> {
    let io_error = |source| KeyStoreError::Io {
        path: path.to_owned(),
        source,
    };
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(io_error)?;
    Flock::lock(file, FlockArg::LockExclusive)
        .map_err(|(_, errno)| io_error(io::Error::from(errno)))
}

/// Reads `path` after checking who owns it and who may access it. Returns
/// `None` if it does not exist.
fn read_checked(path: &Path, access: Access) -> Result<Option<Zeroizing<Vec<u8>>>, KeyStoreError> {
    let io_error = |source| KeyStoreError::Io {
        path: path.to_owned(),
        source,
    };
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    check(path, &file.metadata().map_err(io_error)?, access)?;
    let mut bytes = Zeroizing::new(Vec::new());
    file.read_to_end(&mut bytes).map_err(io_error)?;
    Ok(Some(bytes))
}

fn check(path: &Path, metadata: &fs::Metadata, access: Access) -> Result<(), KeyStoreError> {
    if metadata.uid() != Uid::current().as_raw() {
        return Err(KeyStoreError::NotOwned {
            path: path.to_owned(),
        });
    }
    let others = metadata.mode() & 0o077;
    let (allowed, access, mode) = match access {
        Access::Directory => (0o055, "written", "700"),
        Access::Secret => (0, "read", "600"),
        Access::List => (0o044, "written", "600"),
    };
    if others & !allowed != 0 {
        return Err(KeyStoreError::Permissions {
            path: path.to_owned(),
            access,
            mode,
        });
    }
    Ok(())
}

/// Writes `contents` to a new private file next to `target` and returns its
/// path.
fn write_temp(dir: &Path, target: &Path, contents: &[u8]) -> Result<PathBuf, KeyStoreError> {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let mut suffix = [0; 8];
    getrandom::fill(&mut suffix).map_err(|error| KeyStoreError::Io {
        path: target.to_owned(),
        source: io::Error::other(error),
    })?;
    let temp = dir.join(format!(".{name}.{:016x}", u64::from_le_bytes(suffix)));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(contents)?;
            file.sync_all()
        });
    written.map_err(|source| {
        let _ = fs::remove_file(&temp);
        KeyStoreError::Io {
            path: temp.clone(),
            source,
        }
    })?;
    Ok(temp)
}

/// `time` in UTC as RFC 3339, to the second.
fn rfc3339(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, of_day) = (seconds / 86_400, seconds % 86_400);
    // Civil date from days since 1970-01-01, after Howard Hinnant's
    // `civil_from_days`.
    let days = days + 719_468;
    let era = days / 146_097;
    let of_era = days % 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let day_of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use super::*;

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn keys_persist_and_files_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("kestrelvr");
        let first = ServerKeys::open(&store).unwrap();
        let again = ServerKeys::open(&store).unwrap();
        assert_eq!(first.public_key(), again.public_key());
        assert_eq!(
            fs::metadata(&store).unwrap().mode() & 0o777,
            0o700,
            "a new directory is private"
        );
        assert_eq!(
            fs::metadata(store.join("server.key")).unwrap().mode() & 0o777,
            0o600
        );
        first
            .add_headset(PublicKey([1; 32]), Some("Frame"))
            .unwrap();
        assert_eq!(
            fs::metadata(store.join("headsets.json")).unwrap().mode() & 0o777,
            0o600
        );
        let leftovers: Vec<_> = fs::read_dir(&store)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    #[test]
    fn fingerprint_is_the_start_of_the_keys_sha256() {
        assert_eq!(
            PublicKey([0; 32]).fingerprint().to_string(),
            "66687aadf862bd776c8fc18b8e9f8e20"
        );
    }

    #[test]
    fn headsets_are_matched_by_key_not_name() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ServerKeys::open(dir.path()).unwrap();
        let (first, second) = (PublicKey([1; 32]), PublicKey([2; 32]));
        keys.add_headset(first, Some("Steam Frame")).unwrap();
        keys.add_headset(second, Some("Steam Frame")).unwrap();
        assert!(keys.is_paired(&first).unwrap());
        assert!(keys.is_paired(&second).unwrap());
        keys.add_headset(first, Some("Renamed")).unwrap();
        let headsets = keys.headsets().unwrap();
        assert_eq!(headsets.len(), 2);
        assert_eq!(headsets[1].name.as_deref(), Some("Renamed"));
        assert!(!keys.is_paired(&PublicKey([3; 32])).unwrap());
    }

    #[test]
    fn removed_headsets_are_no_longer_paired() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ServerKeys::open(dir.path()).unwrap();
        let (first, second) = (PublicKey([1; 32]), PublicKey([2; 32]));
        keys.add_headset(first, Some("Steam Frame")).unwrap();
        keys.add_headset(second, None).unwrap();
        assert!(keys.remove_headset(&first).unwrap());
        assert!(!keys.remove_headset(&first).unwrap());
        assert!(!keys.is_paired(&first).unwrap());
        assert!(keys.is_paired(&second).unwrap());
    }

    #[test]
    fn an_address_has_the_key_stored_last() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ClientKeys::open(dir.path()).unwrap();
        keys.add_server("pc:9770", Some("old"), PublicKey([1; 32]))
            .unwrap();
        keys.add_server("other:9770", None, PublicKey([2; 32]))
            .unwrap();
        keys.add_server("pc:9770", Some("new"), PublicKey([3; 32]))
            .unwrap();
        assert_eq!(
            keys.server_key("pc:9770").unwrap(),
            Some(PublicKey([3; 32]))
        );
        // The PC that was there before may have moved.
        assert_eq!(keys.servers().unwrap().len(), 3);
        assert_eq!(keys.server_key("unknown:9770").unwrap(), None);
    }

    #[test]
    fn a_server_at_several_addresses_is_one_entry() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ClientKeys::open(dir.path()).unwrap();
        // As KestrelVR 26.12 wrote it.
        let hex = PublicKey([7; 32]).to_string();
        let list = dir.path().join("servers.json");
        let entry = |address: &str| {
            format!(r#"{{"address": "{address}", "name": "polaris", "public_key": "{hex}"}}"#)
        };
        fs::write(
            &list,
            format!(
                "[{}, {}, {}]",
                entry("10.26.0.56:9770"),
                entry("10.35.78.30:9770"),
                entry("10.35.78.20:9770")
            ),
        )
        .unwrap();
        set_mode(&list, 0o600);

        let polaris = PairedServer {
            address: "10.35.78.20:9770".to_owned(),
            earlier_addresses: vec!["10.35.78.30:9770".to_owned(), "10.26.0.56:9770".to_owned()],
            name: Some("polaris".to_owned()),
            public_key: PublicKey([7; 32]),
        };
        assert_eq!(keys.servers().unwrap(), [polaris]);
        for address in ["10.26.0.56:9770", "10.35.78.30:9770", "10.35.78.20:9770"] {
            assert_eq!(
                keys.server_key(address).unwrap(),
                Some(PublicKey([7; 32])),
                "{address}"
            );
        }

        // Another PC takes over one of its addresses.
        keys.add_server("10.35.78.20:9770", None, PublicKey([8; 32]))
            .unwrap();
        assert_eq!(
            keys.server_key("10.35.78.20:9770").unwrap(),
            Some(PublicKey([8; 32]))
        );
        assert_eq!(
            keys.server_key("10.26.0.56:9770").unwrap(),
            Some(PublicKey([7; 32]))
        );

        // The list of addresses stays short.
        for port in 1..=20 {
            keys.add_server(&format!("pc:{port}"), None, PublicKey([7; 32]))
                .unwrap();
        }
        let servers = keys.servers().unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[1].address, "pc:20");
        assert_eq!(servers[1].earlier_addresses.len(), MAX_EARLIER_ADDRESSES);
        assert_eq!(servers[1].name.as_deref(), Some("polaris"));
    }

    #[test]
    fn servers_that_swap_addresses_keep_their_keys() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ClientKeys::open(dir.path()).unwrap();
        let [first, second] = [PublicKey([1; 32]), PublicKey([2; 32])];
        keys.add_server("pc:1", None, first).unwrap();
        keys.add_server("pc:2", None, second).unwrap();

        keys.add_server("pc:2", None, first).unwrap();
        assert_eq!(keys.servers().unwrap().len(), 2);
        assert_eq!(keys.server_key("pc:2").unwrap(), Some(first));

        keys.add_server("pc:1", None, second).unwrap();
        assert_eq!(keys.server_key("pc:1").unwrap(), Some(second));
        assert_eq!(keys.server_key("pc:2").unwrap(), Some(first));
    }

    #[test]
    fn deleted_entries_stop_counting_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ServerKeys::open(dir.path()).unwrap();
        keys.add_headset(PublicKey([1; 32]), None).unwrap();
        fs::write(dir.path().join("headsets.json"), "[]").unwrap();
        assert!(!keys.is_paired(&PublicKey([1; 32])).unwrap());
    }

    #[test]
    fn readable_key_is_refused_with_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        ClientKeys::open(dir.path()).unwrap();
        let key = dir.path().join("client.key");
        set_mode(&key, 0o640);
        let error = ClientKeys::open(dir.path()).unwrap_err();
        assert!(matches!(
            error,
            KeyStoreError::Permissions { access: "read", .. }
        ));
        assert_eq!(
            error.to_string(),
            format!(
                "{} can be read by other users; run `chmod 600 {}`",
                key.display(),
                key.display()
            )
        );
    }

    #[test]
    fn writable_list_or_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ServerKeys::open(dir.path()).unwrap();
        keys.add_headset(PublicKey([1; 32]), None).unwrap();
        let list = dir.path().join("headsets.json");
        set_mode(&list, 0o644);
        assert!(
            keys.is_paired(&PublicKey([1; 32])).unwrap(),
            "readable is fine"
        );
        set_mode(&list, 0o662);
        assert!(matches!(
            keys.is_paired(&PublicKey([1; 32])),
            Err(KeyStoreError::Permissions {
                access: "written",
                ..
            })
        ));
        set_mode(&list, 0o600);
        set_mode(dir.path(), 0o770);
        assert!(matches!(
            ServerKeys::open(dir.path()),
            Err(KeyStoreError::Permissions { mode: "700", .. })
        ));
        set_mode(dir.path(), 0o755);
        ServerKeys::open(dir.path()).unwrap();
    }

    #[test]
    fn short_key_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("server.key");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&key)
            .unwrap()
            .write_all(&[7; 31])
            .unwrap();
        assert!(matches!(
            ServerKeys::open(dir.path()),
            Err(KeyStoreError::BadKey { .. })
        ));
    }

    #[test]
    fn public_key_hex_round_trips() {
        let key = PublicKey(std::array::from_fn(|i| u8::try_from(i * 7).unwrap()));
        let hex = key.to_string();
        assert_eq!(hex.len(), 64);
        assert_eq!(hex.parse(), Ok(key));
        assert_eq!("00".parse::<PublicKey>(), Err(InvalidPublicKey));
        assert_eq!("zz".repeat(32).parse::<PublicKey>(), Err(InvalidPublicKey));
    }

    #[test]
    fn public_key_matches_x25519() {
        // RFC 7748 section 6.1, Alice's key pair.
        let secret = SecretKey(Zeroizing::new(
            *b"\x77\x07\x6d\x0a\x73\x18\xa5\x7d\x3c\x16\xc1\x72\x51\xb2\x66\x45\
               \xdf\x4c\x2f\x87\xeb\xc0\x99\x2a\xb1\x77\xfb\xa5\x1d\xb9\x2c\x2a",
        ));
        assert_eq!(
            secret.public_key().to_string(),
            "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
        );
    }

    #[test]
    fn times_are_rfc3339_utc() {
        let at = |seconds| rfc3339(UNIX_EPOCH + Duration::from_secs(seconds));
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(1_795_436_540), "2026-11-23T12:22:20Z");
    }
}
