//! `steady.toml` on disk, and the settings that apply right now.
//!
//! The [`Watcher`] takes a new version of the file whole or not at all. When it refuses one, the
//! last good settings stay, or the defaults if there were none, and it reports what is wrong.
//! When it takes one, every [subscriber](LiveSettings::subscribe) hears of the new settings, so
//! no setting needs a restart.
//!
//! Credentials that someone typed into the file go into the secret store then, and the file gets
//! references to them. Steady writes the file for no other reason, unless a client asks for it.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::files::{Changing, SettingsFiles};
use super::{Settings, SettingsError};

/// How often the watcher looks at the file.
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long a new version has to stay the same before it counts. Some programs write a file in
/// place, and half of one can be a good file with settings missing.
const SETTLE_TIME: Duration = Duration::from_millis(50);

/// The settings that apply right now. Its clones share them.
#[derive(Clone)]
pub struct LiveSettings(Arc<Shared>);

struct Shared {
    current: RwLock<Arc<Settings>>,
    /// Locked while the settings change, so every subscriber hears of each change, in order.
    subscribers: Mutex<Vec<Subscriber>>,
}

type Subscriber = Box<dyn Fn(&Settings) + Send>;

impl LiveSettings {
    fn new(settings: Settings) -> Self {
        Self(Arc::new(Shared {
            current: RwLock::new(Arc::new(settings)),
            subscribers: Mutex::default(),
        }))
    }

    /// The settings. They don't change under the caller, so ask again for later ones.
    pub fn current(&self) -> Arc<Settings> {
        let current = self.0.current.read();
        Arc::clone(&current.unwrap_or_else(PoisonError::into_inner))
    }

    /// Calls `subscriber` with the settings now, and then with the new ones each time that the
    /// file changes, for as long as Steady runs. Not every setting has changed then, or any.
    ///
    /// It runs on the watcher's thread, so it must not block for long, and must not subscribe.
    pub fn subscribe(&self, subscriber: impl Fn(&Settings) + Send + 'static) {
        let mut subscribers = self.lock_subscribers();
        subscriber(&self.current());
        subscribers.push(Box::new(subscriber));
    }

    /// Has what is in `files` now apply at once, after Steady itself changed them. The watcher
    /// looks at that version too, a little later, and reports on it.
    ///
    /// Acquires [`SettingsFiles::change`] so concurrent `steady.toml` edits and watcher reloads
    /// cannot apply an older revision out of order. Callers already holding [`Changing`] must use
    /// [`catch_up_locked`](Self::catch_up_locked).
    pub fn catch_up(&self, files: &SettingsFiles) {
        let changing = files.change();
        self.catch_up_locked(&changing);
    }

    /// Like [`catch_up`](Self::catch_up), for a caller that already holds [`Changing`].
    pub fn catch_up_locked(&self, files: &Changing<'_>) {
        let files = files.files();
        if let Ok((_, text)) = files.text()
            && let Ok(settings) = files.load(&text)
        {
            self.replace(settings);
        }
    }

    fn replace(&self, settings: Settings) {
        let subscribers = self.lock_subscribers();
        let settings = Arc::new(settings);
        let mut current = self
            .0
            .current
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *current = Arc::clone(&settings);
        drop(current);
        for subscriber in &*subscribers {
            subscriber(&settings);
        }
    }

    fn lock_subscribers(&self) -> std::sync::MutexGuard<'_, Vec<Subscriber>> {
        let subscribers = self.0.subscribers.lock();
        subscribers.unwrap_or_else(PoisonError::into_inner)
    }
}

/// What wakes the settings watcher thread.
enum WatchCommand {
    /// Re-load `steady.toml` even when its bytes didn't change (e.g., Projects changed).
    Reload,
    /// Stop watching.
    Stop,
}

/// Triggers a settings reload on the [`Watcher`] when Steady's known Projects change.
#[derive(Clone)]
pub struct SettingsReloader(Sender<WatchCommand>);

impl SettingsReloader {
    /// Asks the watcher to re-load `steady.toml` so warnings and Project overrides refresh.
    pub fn reload(&self) {
        let _ = self.0.send(WatchCommand::Reload);
    }
}

/// Follows a `steady.toml` until it is dropped.
pub struct Watcher {
    settings: LiveSettings,
    commands: Option<Sender<WatchCommand>>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    /// Loads the `steady.toml` of `files`, then follows it. After it has looked at any version,
    /// it calls `report` with what is wrong with it, or with `None` when that version applies
    /// now. The first call comes before this returns.
    ///
    /// Without a file, every setting has its default.
    ///
    /// It reads the file again and again rather than wait for the system to report a change.
    /// That works the same for a file that is replaced, linked from somewhere else, or on a
    /// network drive.
    pub fn start(
        files: Arc<SettingsFiles>,
        report: impl FnMut(Option<&SettingsError>) + Send + 'static,
    ) -> io::Result<Self> {
        let defaults = load(&files, &Contents::Missing).expect("an empty file is good");
        let settings = LiveSettings::new(defaults);
        let mut file = File {
            seen: Contents::read(files.path()),
            files,
            settings: settings.clone(),
            report,
        };
        file.load();
        let (commands, inbox) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("steady-settings".to_owned())
            .spawn(move || {
                let mut unsettled = None;
                loop {
                    let wait = match unsettled {
                        Some(_) => SETTLE_TIME,
                        None => POLL_INTERVAL,
                    };
                    match inbox.recv_timeout(wait) {
                        Err(RecvTimeoutError::Timeout) => {}
                        Ok(WatchCommand::Reload) => {
                            file.seen = Contents::read(file.files.path());
                            file.load();
                            unsettled = None;
                            continue;
                        }
                        Ok(WatchCommand::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    }
                    unsettled = file.poll(unsettled);
                }
            })?;
        Ok(Self {
            settings,
            commands: Some(commands),
            thread: Some(thread),
        })
    }

    /// The settings that apply, for whoever needs them.
    pub fn settings(&self) -> &LiveSettings {
        &self.settings
    }

    /// A handle that triggers a reload when Steady's Projects change.
    pub fn reloader(&self) -> SettingsReloader {
        SettingsReloader(
            self.commands
                .as_ref()
                .expect("the watcher is running")
                .clone(),
        )
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(WatchCommand::Stop);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The watched file.
struct File<R> {
    files: Arc<SettingsFiles>,
    settings: LiveSettings,
    report: R,
    /// The version that was looked at last, good or not.
    seen: Contents,
}

impl<R: FnMut(Option<&SettingsError>)> File<R> {
    /// Looks at the file, where the last look found the new version `unsettled`, if any. Returns
    /// the new version there is now, unless it has settled and was loaded.
    fn poll(&mut self, unsettled: Option<Contents>) -> Option<Contents> {
        let found = Contents::read(self.files.path());
        if found == self.seen {
            return None;
        }
        if unsettled.as_ref() != Some(&found) {
            return Some(found);
        }
        self.seen = found;
        self.load();
        None
    }

    /// Makes the version that was seen last apply, or reports what is wrong with it.
    fn load(&mut self) {
        let mut projects = self.files.projects();
        let loaded = load_with_projects(&self.files, &self.seen, &projects).map(|settings| {
            let moved = self.move_secrets(&mut projects);
            moved.unwrap_or(settings)
        });
        match loaded {
            Ok(settings) => {
                self.apply_loaded(settings, &projects);
            }
            Err(error) => {
                let file = self.files.path().display();
                tracing::error!(%file, %error, "the settings are refused; the last good ones stay");
                (self.report)(Some(&error));
            }
        }
    }

    /// Installs `settings` loaded against `projects` when neither `steady.toml` on disk nor the
    /// known Project set changed in the meantime.
    fn apply_loaded(&mut self, settings: Settings, projects: &BTreeSet<String>) -> bool {
        let file = self.files.path().display();
        // Serialize `LiveSettings::replace` against in-flight `Changing` edits and skip
        // installing a stale version when disk bytes or known Projects changed in the meantime;
        // the next poll or queued `WatchCommand::Reload` will load the newer state. Drop
        // `_changing` before `report` so no database write runs under the settings lock.
        let replaced = {
            let _changing = self.files.change();
            if Contents::read(self.files.path()) == self.seen && self.files.projects() == *projects
            {
                tracing::info!(%file, "settings loaded");
                for warning in settings.warnings() {
                    tracing::warn!(%file, %warning, "a setting does nothing or is out of date");
                }
                self.settings.replace(settings);
                true
            } else {
                false
            }
        };
        if replaced {
            (self.report)(None);
        }
        replaced
    }

    /// Moves the credentials in the good version that was seen last into the secret store.
    /// Returns the settings of the version that refers to them, if that is there now. When it
    /// fails, the credentials work where they are.
    fn move_secrets(&mut self, projects: &mut BTreeSet<String>) -> Option<Settings> {
        let Contents::Bytes(seen) = &self.seen else {
            return None;
        };
        let text = std::str::from_utf8(seen).ok()?;
        let new = match self.files.change().move_secrets(text) {
            Ok(new) => new?,
            Err(error) => {
                let file = self.files.path().display();
                tracing::warn!(%file, %error, "a credential stays in the settings; it can't be moved into the secret store");
                return None;
            }
        };
        let current_projects = self.files.projects();
        let settings = self
            .files
            .load_with_projects(&new, &current_projects)
            .ok()?;
        *projects = current_projects;
        self.seen = Contents::Bytes(new.into_bytes());
        Some(settings)
    }
}

/// What is at the file's path.
#[derive(PartialEq, Eq)]
enum Contents {
    Missing,
    Bytes(Vec<u8>),
    /// It can't be read, for this reason.
    Unreadable(String),
}

impl Contents {
    fn read(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => Self::Bytes(bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => Self::Missing,
            Err(error) => Self::Unreadable(error.to_string()),
        }
    }
}

fn load(files: &SettingsFiles, contents: &Contents) -> Result<Settings, SettingsError> {
    let projects = files.projects();
    load_with_projects(files, contents, &projects)
}

fn load_with_projects(
    files: &SettingsFiles,
    contents: &Contents,
    projects: &BTreeSet<String>,
) -> Result<Settings, SettingsError> {
    let unreadable = |reason: &str| {
        let message = format!("it can't be read: {reason}");
        SettingsError::new(None, &message)
    };
    let text = match contents {
        Contents::Missing => "",
        Contents::Bytes(bytes) => {
            std::str::from_utf8(bytes).map_err(|error| unreadable(&error.to_string()))?
        }
        Contents::Unreadable(reason) => return Err(unreadable(reason)),
    };
    files.load_with_projects(text, projects)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::super::registry;
    use super::super::sections::Archive;
    use super::*;

    fn after_days(settings: &Settings) -> u32 {
        settings.get::<Archive>().after_days
    }

    #[test]
    fn a_version_counts_once_it_stays_the_same_and_each_subscriber_hears_of_it() {
        let name = format!("steady-settings-{}.toml", std::process::id());
        let path = std::env::temp_dir().join(name);
        let write = |days: u32| fs::write(&path, format!("archive.after_days = {days}")).unwrap();
        let _ = fs::remove_file(&path);
        let reports = Cell::new(0);
        let secrets = path.with_extension("json");
        let files = SettingsFiles::new(path.clone(), secrets, registry());
        let mut file = File {
            settings: LiveSettings::new(load(&files, &Contents::Missing).unwrap()),
            files: Arc::new(files),
            report: |_: Option<&SettingsError>| reports.set(reports.get() + 1),
            seen: Contents::Missing,
        };
        let settings = file.settings.clone();
        let (heard, hears) = mpsc::channel();
        settings.subscribe(move |settings| heard.send(after_days(settings)).unwrap());
        assert!(file.poll(None).is_none());

        write(1);
        let unsettled = file.poll(None);
        write(2);
        let unsettled = file.poll(unsettled);
        assert_eq!((after_days(&settings.current()), reports.get()), (7, 0));
        assert!(file.poll(unsettled).is_none());
        assert_eq!((after_days(&settings.current()), reports.get()), (2, 1));

        // Back to what it was before it was looked at again.
        write(3);
        let unsettled = file.poll(None);
        write(2);
        assert!(file.poll(unsettled).is_none());
        assert_eq!(reports.get(), 1);
        assert_eq!(hears.try_iter().collect::<Vec<_>>(), [7, 2]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn stale_file_load_does_not_regress_live_settings_past_newer_disk_edit() {
        let name = format!("steady-settings-stale-{}.toml", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_file(&path);
        fs::write(&path, "archive.after_days = 10\n").unwrap();

        let reports = Cell::new(0);
        let secrets = path.with_extension("json");
        let files = Arc::new(SettingsFiles::new(path.clone(), secrets, registry()));
        let mut file = File {
            settings: LiveSettings::new(load(&files, &Contents::Missing).unwrap()),
            files: Arc::clone(&files),
            report: |_: Option<&SettingsError>| reports.set(reports.get() + 1),
            seen: Contents::read(&path),
        };
        let settings = file.settings.clone();
        let (heard, hears) = mpsc::channel();
        settings.subscribe(move |settings| heard.send(after_days(settings)).unwrap());

        // Another writer updates `steady.toml` under `files.change()` and catches up `LiveSettings`
        // before `file.load()` runs for the older `file.seen`.
        {
            let changing = files.change();
            let (base, _) = files.text().unwrap();
            changing
                .replace(&base, "archive.after_days = 25\n".to_owned())
                .unwrap();
            settings.catch_up_locked(&changing);
        }
        assert_eq!(after_days(&settings.current()), 25);

        // `file.load()` with stale `seen` (10) must NOT overwrite `LiveSettings` (25) or report.
        file.load();
        assert_eq!(after_days(&settings.current()), 25);
        assert_eq!(reports.get(), 0);
        assert_eq!(hears.try_iter().collect::<Vec<_>>(), [7, 25]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn stale_file_load_skips_install_when_known_projects_changed() {
        let name = format!("steady-settings-projects-{}.toml", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_file(&path);
        fs::write(&path, "[projects.\"/repo\"]\narchive.after_days = 10\n").unwrap();

        let reports = Cell::new(0);
        let secrets = path.with_extension("json");
        let files = Arc::new(SettingsFiles::new(path.clone(), secrets, registry()));
        let mut file = File {
            settings: LiveSettings::new(load(&files, &Contents::Missing).unwrap()),
            files: Arc::clone(&files),
            report: |_: Option<&SettingsError>| reports.set(reports.get() + 1),
            seen: Contents::read(&path),
        };
        let settings = file.settings.clone();

        // Snapshot loaded before `/repo` was registered carries an `UnmatchedProject` warning.
        let stale_projects = files.projects();
        let stale = load_with_projects(&files, &file.seen, &stale_projects).unwrap();
        assert_eq!(stale.warnings().len(), 1);

        // Concurrent Project discovery updates `files.projects()` and catches up `LiveSettings`.
        files.set_projects(BTreeSet::from(["/repo".to_owned()]));
        settings.catch_up(&files);
        assert!(settings.current().warnings().is_empty());

        // Installing the stale snapshot must be skipped so warnings do not regress.
        assert!(!file.apply_loaded(stale, &stale_projects));
        assert!(settings.current().warnings().is_empty());
        assert_eq!(reports.get(), 0);

        // A reload against the current Project set installs cleanly and reports.
        file.load();
        assert!(settings.current().warnings().is_empty());
        assert_eq!(reports.get(), 1);
        fs::remove_file(&path).unwrap();
    }
}
