//! Persistent storage for this install's Ed25519 Device key.
//!
//! One key per install is shared across every Environment this client pairs with. The default
//! store keeps it at `$XDG_DATA_HOME/stead/device.key` with mode `0600` (or
//! `$STEAD_HOME/data/device.key` when `STEAD_HOME` is set), behind [`DeviceKeyStore`] so a later
//! app can substitute a platform keystore whose key never leaves the OS.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use stead_protocol::handshake::{DeviceSigner, Ed25519SigningKey};
use zeroize::Zeroizing;

use crate::lock;

/// The Device key's file name inside the data directory.
const DEVICE_KEY_NAME: &str = "device.key";

/// Maximum bytes read from `device.key` before rejecting it as corrupt.
const MAX_KEY_FILE_LEN: u64 = 256;

/// Where this install's Device key lives, from this process's environment.
///
/// It is `$STEAD_HOME/data/device.key` when `STEAD_HOME` is set, otherwise
/// `$XDG_DATA_HOME/stead/device.key` when `XDG_DATA_HOME` is set, otherwise
/// `$HOME/.local/share/stead/device.key`. A variable that is set but empty counts as unset.
pub fn device_key_path() -> io::Result<PathBuf> {
    device_key_path_from(|name| std::env::var_os(name))
}

fn device_key_path_from(var: impl Fn(&str) -> Option<OsString>) -> io::Result<PathBuf> {
    let var = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(stead_home) = var("STEAD_HOME") {
        return Ok(stead_home.join("data").join(DEVICE_KEY_NAME));
    }
    if let Some(data_home) = var("XDG_DATA_HOME") {
        return Ok(data_home.join("stead").join(DEVICE_KEY_NAME));
    }
    if let Some(home) = var("HOME") {
        return Ok(home
            .join(".local/share")
            .join("stead")
            .join(DEVICE_KEY_NAME));
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        "neither XDG_DATA_HOME nor HOME is set",
    ))
}

/// Persistent storage for this install's single Ed25519 Device key.
///
/// One key is shared across every Environment this client connects to over a network Route.
/// [`FileDeviceKeyStore`] is the default on-disk implementation; a later app can implement this
/// trait over a platform keystore.
pub trait DeviceKeyStore: Send + Sync {
    /// Returns the stored Device key if one already exists, or `Ok(None)` if this install has not
    /// generated one yet.
    fn load(&self) -> io::Result<Option<Arc<dyn DeviceSigner>>>;

    /// Returns the stored Device key, generating and persisting a fresh Ed25519 key if none exists
    /// yet.
    fn load_or_generate(&self) -> io::Result<Arc<dyn DeviceSigner>>;
}

/// A [`DeviceKeyStore`] backed by a mode `0600` file on disk (`$XDG_DATA_HOME/stead/device.key`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDeviceKeyStore {
    path: PathBuf,
}

impl FileDeviceKeyStore {
    /// A store at [`device_key_path`].
    pub fn from_env() -> io::Result<Self> {
        Ok(Self::new(device_key_path()?))
    }

    /// A store at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The path of the Device key file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_signing_key(&self) -> io::Result<Option<Ed25519SigningKey>> {
        let link_meta = match fs::symlink_metadata(&self.path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !link_meta.file_type().is_file() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("{} must be a regular file", self.path.display()),
            ));
        }
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let open_meta = file.metadata()?;
        if !open_meta.is_file()
            || open_meta.dev() != link_meta.dev()
            || open_meta.ino() != link_meta.ino()
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("{} must be a regular file", self.path.display()),
            ));
        }
        // Tighten permissions if the file was copied or restored with wider access.
        if open_meta.permissions().mode() & 0o077 != 0 {
            file.set_permissions(Permissions::from_mode(0o600))?;
        }
        // Pre-allocate to the read cap so secret bytes are never copied across heap reallocations.
        let mut text = Zeroizing::new(String::with_capacity(MAX_KEY_FILE_LEN as usize));
        file.take(MAX_KEY_FILE_LEN).read_to_string(&mut text)?;
        let seed = parse_seed_hex(&text).ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "{} does not hold a valid Ed25519 Device key",
                    self.path.display()
                ),
            )
        })?;
        Ok(Some(Ed25519SigningKey::from_seed(*seed)))
    }
}

impl DeviceKeyStore for FileDeviceKeyStore {
    fn load(&self) -> io::Result<Option<Arc<dyn DeviceSigner>>> {
        Ok(self
            .load_signing_key()?
            .map(|key| Arc::new(key) as Arc<dyn DeviceSigner>))
    }

    fn load_or_generate(&self) -> io::Result<Arc<dyn DeviceSigner>> {
        if let Some(key) = self.load()? {
            return Ok(key);
        }
        let parent = self
            .path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;

        // Hold an advisory lock on the parent directory while creating the file so filesystems
        // without hard-link support still serialize concurrent first-run generation.
        let dir_lock = File::open(parent).ok().and_then(|dir| {
            dir.lock().ok()?;
            Some(dir)
        });
        if let Some(key) = self.load()? {
            return Ok(key);
        }

        let key = Ed25519SigningKey::generate();
        let seed = Zeroizing::new(key.seed_bytes());
        let encoded = encode_seed_hex(&seed);

        let (mut file, tmp) = TempFile::create_new(parent, self.path.file_name())?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        drop(file);

        match fs::hard_link(&tmp.path, &self.path) {
            Ok(()) => {
                drop(tmp);
                sync_dir(parent);
                Ok(Arc::new(key))
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                drop(tmp);
                self.load()?.ok_or_else(|| {
                    io::Error::new(
                        ErrorKind::NotFound,
                        format!("{} disappeared while loading", self.path.display()),
                    )
                })
            }
            Err(error) if error.kind() == ErrorKind::Unsupported && dir_lock.is_some() => {
                if let Some(existing) = self.load()? {
                    drop(tmp);
                    return Ok(existing);
                }
                fs::rename(&tmp.path, &self.path)?;
                sync_dir(parent);
                Ok(Arc::new(key))
            }
            Err(error) => Err(error),
        }
    }
}

/// An in-memory [`DeviceKeyStore`], for tests and ephemeral clients.
#[derive(Debug, Default)]
pub struct InMemoryDeviceKeyStore {
    key: Mutex<Option<Arc<dyn DeviceSigner>>>,
}

impl InMemoryDeviceKeyStore {
    /// An empty store that generates an Ed25519 key on its first [`DeviceKeyStore::load_or_generate`].
    pub fn new() -> Self {
        Self::default()
    }

    /// A store pre-populated with `signer`.
    pub fn with_key(signer: impl DeviceSigner + 'static) -> Self {
        Self {
            key: Mutex::new(Some(Arc::new(signer))),
        }
    }
}

impl DeviceKeyStore for InMemoryDeviceKeyStore {
    fn load(&self) -> io::Result<Option<Arc<dyn DeviceSigner>>> {
        Ok(lock(&self.key).clone())
    }

    fn load_or_generate(&self) -> io::Result<Arc<dyn DeviceSigner>> {
        let mut stored = lock(&self.key);
        if let Some(key) = &*stored {
            return Ok(Arc::clone(key));
        }
        let generated: Arc<dyn DeviceSigner> = Arc::new(Ed25519SigningKey::generate());
        *stored = Some(Arc::clone(&generated));
        Ok(generated)
    }
}

/// Removes a freshly created temporary key file on drop so errors never leave private key
/// material behind, without ever deleting a pre-existing file.
struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn create_new(parent: &Path, base_name: Option<&std::ffi::OsStr>) -> io::Result<(File, Self)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = base_name.unwrap_or_else(|| std::ffi::OsStr::new(DEVICE_KEY_NAME));
        for _ in 0..64 {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut name = OsString::from(".");
            name.push(base);
            name.push(format!(".{}.{n}.tmp", std::process::id()));
            let path = parent.join(name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => return Ok((file, Self { path })),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "could not allocate a temporary file in {}",
                parent.display()
            ),
        ))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn sync_dir(dir: &Path) {
    let _ = File::open(dir).and_then(|dir| dir.sync_all());
}

fn encode_seed_hex(seed: &[u8; Ed25519SigningKey::SEED_LEN]) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(Ed25519SigningKey::SEED_LEN * 2 + 1));
    for byte in seed {
        let _ = write!(out, "{byte:02x}");
    }
    out.push('\n');
    out
}

fn parse_seed_hex(text: &str) -> Option<Zeroizing<[u8; Ed25519SigningKey::SEED_LEN]>> {
    let hex = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    let bytes = hex.as_bytes();
    if bytes.len() != Ed25519SigningKey::SEED_LEN * 2 {
        return None;
    }
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let mut seed = Zeroizing::new([0u8; Ed25519SigningKey::SEED_LEN]);
    for (slot, &[high, low]) in seed.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *slot = digit(high)? << 4 | digit(low)?;
    }
    Some(seed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn resolve(vars: &[(&str, &str)]) -> io::Result<PathBuf> {
        let vars: HashMap<String, OsString> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        device_key_path_from(|name| vars.get(name).cloned())
    }

    #[test]
    fn it_is_under_xdg_data_home() {
        assert_eq!(
            resolve(&[("XDG_DATA_HOME", "/data"), ("HOME", "/home/me")]).unwrap(),
            PathBuf::from("/data/stead/device.key")
        );
    }

    #[test]
    fn without_xdg_data_home_it_falls_back_to_home() {
        assert_eq!(
            resolve(&[("HOME", "/Users/me")]).unwrap(),
            PathBuf::from("/Users/me/.local/share/stead/device.key")
        );
    }

    #[test]
    fn stead_home_overrides_xdg_and_home() {
        assert_eq!(
            resolve(&[
                ("STEAD_HOME", "/home/me/.stead-dev"),
                ("XDG_DATA_HOME", "/data"),
                ("HOME", "/home/me"),
            ])
            .unwrap(),
            PathBuf::from("/home/me/.stead-dev/data/device.key")
        );
    }

    #[test]
    fn empty_variables_count_as_unset() {
        assert_eq!(
            resolve(&[
                ("STEAD_HOME", ""),
                ("XDG_DATA_HOME", ""),
                ("HOME", "/home/me"),
            ])
            .unwrap(),
            PathBuf::from("/home/me/.local/share/stead/device.key")
        );
    }

    #[test]
    fn missing_all_variables_fails_with_not_found() {
        let err = resolve(&[]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }
}
