//! `steady.toml` and the secret store on disk, and everything Steady writes there.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock};

use sha2::{Digest, Sha256};
use stead_protocol::request::{ErrorCode, RequestError};
use stead_protocol::settings::{MAX_SETTINGS_LEN, SettingsEdit, SettingsRevision};

use super::atomic::{self, Access};
use super::edit::RootExclusion;
use super::secrets::{ExtractedSecrets, SecretStore};
use super::{Registry, Settings, SettingsError};

/// The files that the settings are in.
pub struct SettingsFiles {
    path: PathBuf,
    secrets: SecretStore,
    registry: &'static Registry,
    /// The repository paths of Steady's known Projects, compared against `[projects."<path>"]`.
    projects: RwLock<BTreeSet<String>>,
    changing: Mutex<()>,
}

impl SettingsFiles {
    /// The `steady.toml` at `path`, whose settings are those of `registry`, and the secret store
    /// at `secrets`. Neither has to be there.
    pub fn new(path: PathBuf, secrets: PathBuf, registry: &'static Registry) -> Self {
        Self {
            path,
            secrets: SecretStore::new(secrets),
            registry,
            projects: RwLock::default(),
            changing: Mutex::new(()),
        }
    }

    /// Replaces the set of known Project repository paths used when loading `steady.toml`.
    pub fn set_projects(&self, projects: BTreeSet<String>) {
        let mut current = self
            .projects
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *current = projects;
    }

    /// The repository paths of Steady's known Projects.
    pub fn projects(&self) -> BTreeSet<String> {
        self.projects
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether a Project with its repository at `repo_path` is known.
    pub fn has_project(&self, repo_path: &str) -> bool {
        self.projects
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(repo_path)
    }

    /// Where `steady.toml` is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The secret store.
    pub fn secrets(&self) -> &SecretStore {
        &self.secrets
    }

    /// The text of `steady.toml`, good or not, and its revision.
    pub fn text(&self) -> Result<(SettingsRevision, String), RequestError> {
        let bytes = self.read()?;
        let revision = revision_of(&bytes);
        let failed = |reason: &str| file_failed("read", reason);
        if bytes.len() > MAX_SETTINGS_LEN {
            return Err(failed("it is too long"));
        }
        let text = String::from_utf8(bytes).map_err(|error| failed(&error.to_string()))?;
        Ok((revision, text))
    }

    /// Waits until nothing else in Steady changes the files, and keeps it so until the result is
    /// dropped.
    pub fn change(&self) -> Changing<'_> {
        let changing = self.changing.lock();
        Changing {
            files: self,
            _lock: changing.unwrap_or_else(PoisonError::into_inner),
        }
    }

    /// Loads `text` as this Steady's `steady.toml`, matching overrides against Steady's known
    /// Projects.
    pub(super) fn load(&self, text: &str) -> Result<Settings, SettingsError> {
        let projects = self.projects();
        self.load_with_projects(text, &projects)
    }

    /// Loads `text` as this Steady's `steady.toml`, matching overrides against a caller-supplied
    /// snapshot of Steady's known Projects.
    pub(super) fn load_with_projects(
        &self,
        text: &str,
        projects: &BTreeSet<String>,
    ) -> Result<Settings, SettingsError> {
        self.registry.load(text, projects)
    }

    fn read(&self) -> Result<Vec<u8>, RequestError> {
        match fs::read(&self.path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            result => result.map_err(|error| file_failed("read", &error.to_string())),
        }
    }
}

/// The settings' files, which nothing else in Steady changes for now.
pub struct Changing<'a> {
    files: &'a SettingsFiles,
    _lock: MutexGuard<'a, ()>,
}

impl Changing<'_> {
    /// The underlying settings files, for callers already holding this lock.
    pub(super) fn files(&self) -> &SettingsFiles {
        self.files
    }

    /// Makes `edits` to `steady.toml`, all or none. It writes only if the file is still at
    /// `base`, and only if the result is good. Returns the revision that the file is at then.
    pub fn edit(
        &self,
        base: &SettingsRevision,
        edits: &[SettingsEdit],
    ) -> Result<SettingsRevision, RequestError> {
        let (old, text) = self.read_text_at(base)?;
        let new = self.files.registry.edit(&text, edits)?;
        self.write(&old, new)
    }

    /// Like [`edit`](Self::edit), but makes `text` the whole file.
    pub fn replace(
        &self,
        base: &SettingsRevision,
        text: String,
    ) -> Result<SettingsRevision, RequestError> {
        let old = self.read_at(base)?;
        self.write(&old, text)
    }

    /// Rewrites `[projects."<from>"]` overrides in `steady.toml` to `[projects."<to>"]` via
    /// compare-and-swap. Returns `Ok(None)` without touching the file when `steady.toml` has no
    /// overrides for `from`.
    pub fn rename_project(
        &self,
        base: &SettingsRevision,
        from: &str,
        to: &str,
    ) -> Result<Option<SettingsRevision>, RequestError> {
        let (old, text) = self.read_text_at(base)?;
        let Some(new) = self.files.registry.rename_project(&text, from, to)? else {
            return Ok(None);
        };
        self.write(&old, new).map(Some)
    }

    /// Appends each [`RootExclusion`] to the matching `[[projects.roots]]` entry in `steady.toml`
    /// via compare-and-swap. Returns `Ok(None)` without touching the file when no edit is needed.
    pub fn exclude_in_roots(
        &self,
        base: &SettingsRevision,
        exclusions: &[RootExclusion],
    ) -> Result<Option<SettingsRevision>, RequestError> {
        let (old, text) = self.read_text_at(base)?;
        let Some(new) = self.files.registry.exclude_in_roots(&text, exclusions)? else {
            return Ok(None);
        };
        self.write(&old, new).map(Some)
    }

    /// The secret store.
    pub fn secrets(&self) -> &SecretStore {
        &self.files.secrets
    }

    /// Moves the credentials in `steady.toml`, whose good text is `text`, into the secret store.
    /// Returns the file's text with the references to them, or `None` when it stays as it is:
    /// without any, or because the file isn't `text` any more.
    pub(super) fn move_secrets(&self, text: &str) -> io::Result<Option<String>> {
        let Some(ExtractedSecrets { text: new, secrets }) = self.store_secrets_of(text)? else {
            return Ok(None);
        };
        let replacement = atomic::prepare(&self.files.path, new.as_bytes(), Access::Unchanged)?;
        // As late as possible, since an editor may save the file at any time.
        if fs::read(&self.files.path)? != text.as_bytes() {
            return Ok(None);
        }
        replacement.put_in_place()?;
        log_moved(&secrets);
        Ok(Some(new))
    }

    fn read_at(&self, base: &SettingsRevision) -> Result<Vec<u8>, RequestError> {
        let old = self.files.read()?;
        if revision_of(&old) != *base {
            return Err(conflict());
        }
        Ok(old)
    }

    fn read_text_at(&self, base: &SettingsRevision) -> Result<(Vec<u8>, String), RequestError> {
        let old = self.read_at(base)?;
        let text = std::str::from_utf8(&old)
            .map_err(|error| RequestError {
                code: ErrorCode::InvalidSettings,
                message: error.to_string(),
            })?
            .to_owned();
        Ok((old, text))
    }

    /// Makes `new` the file in place of `old`, if it is good.
    fn write(&self, old: &[u8], new: String) -> Result<SettingsRevision, RequestError> {
        if new.len() > MAX_SETTINGS_LEN {
            let message = format!("steady.toml can't be longer than {MAX_SETTINGS_LEN} bytes");
            return Err(SettingsError::new(None, &message).into());
        }
        self.files.load(&new)?;
        let extracted = self.store_secrets_of(&new).map_err(|error| RequestError {
            code: ErrorCode::SecretStoreFailed,
            message: format!("a credential can't go into the secret store: {error}"),
        })?;
        let (new, secrets) = match extracted {
            Some(extracted) => (extracted.text, extracted.secrets),
            None => (new, BTreeMap::new()),
        };
        if new.as_bytes() != old {
            let failed = |error: io::Error| file_failed("written", &error.to_string());
            let replacement = atomic::prepare(&self.files.path, new.as_bytes(), Access::Unchanged)
                .map_err(failed)?;
            // An editor may have saved the file in the meantime.
            if self.files.read()? != old {
                return Err(conflict());
            }
            replacement.put_in_place().map_err(failed)?;
        }
        log_moved(&secrets);
        Ok(revision_of(new.as_bytes()))
    }

    /// Puts the credentials in `text`, a good `steady.toml`, into the secret store. Returns them and
    /// the text that refers to them, or `None` without any.
    ///
    /// They are stored before the file refers to them, so that a crash in between loses nothing:
    /// the next time, each has the same name.
    fn store_secrets_of(&self, text: &str) -> io::Result<Option<ExtractedSecrets>> {
        let registry = self.files.registry;
        // Most files have none, and don't need the store.
        if registry
            .extract_secrets(text, &Default::default())
            .is_none()
        {
            return Ok(None);
        }
        let store = &self.files.secrets;
        let Some(extracted) = registry.extract_secrets(text, &store.read()?) else {
            return Ok(None);
        };
        store.add(&extracted.secrets)?;
        Ok(Some(extracted))
    }
}

/// Logs that the settings refer to `secrets` now, by their names alone.
fn log_moved(secrets: &BTreeMap<String, String>) {
    for name in secrets.keys() {
        tracing::info!(secret = %name, "moved a credential from the settings into the secret store");
    }
}

impl From<SettingsError> for RequestError {
    fn from(error: SettingsError) -> Self {
        Self {
            code: ErrorCode::InvalidSettings,
            message: error.to_string(),
        }
    }
}

fn conflict() -> RequestError {
    RequestError {
        code: ErrorCode::SettingsConflict,
        message: "steady.toml has changed since that revision".to_owned(),
    }
}

fn file_failed(what: &str, reason: &str) -> RequestError {
    RequestError {
        code: ErrorCode::SettingsFileFailed,
        message: format!("steady.toml can't be {what}: {reason}"),
    }
}

fn revision_of(bytes: &[u8]) -> SettingsRevision {
    let hash: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    SettingsRevision::new(hash)
}
