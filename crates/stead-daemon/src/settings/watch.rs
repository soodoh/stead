//! `steady.toml` on disk, and the settings that apply right now.
//!
//! The [`Watcher`] takes a new version of the file whole or not at all. When it refuses one, the
//! last good settings stay, or the defaults if there were none, and it reports what is wrong.
//! When it takes one, every [subscriber](LiveSettings::subscribe) hears of the new settings, so
//! no setting needs a restart.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::{Registry, Settings, SettingsError};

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

/// Follows a `steady.toml` until it is dropped.
pub struct Watcher {
    settings: LiveSettings,
    /// Dropped to stop the thread.
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    /// Loads the file at `path`, then follows it. After it has looked at any version, it calls
    /// `report` with what is wrong with it, or with `None` when that version applies now. The
    /// first call comes before this returns.
    ///
    /// Without a file, every setting has its default.
    ///
    /// It reads the file again and again rather than wait for the system to report a change.
    /// That works the same for a file that is replaced, linked from somewhere else, or on a
    /// network drive.
    pub fn start(
        path: PathBuf,
        registry: &'static Registry,
        report: impl FnMut(Option<&SettingsError>) + Send + 'static,
    ) -> io::Result<Self> {
        let defaults = load(registry, &Contents::Missing).expect("an empty file is good");
        let settings = LiveSettings::new(defaults);
        let mut file = File {
            seen: Contents::read(&path),
            path,
            registry,
            settings: settings.clone(),
            report,
        };
        file.load();
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("steady-settings".to_owned())
            .spawn(move || {
                let mut unsettled = None;
                loop {
                    let wait = match unsettled {
                        Some(_) => SETTLE_TIME,
                        None => POLL_INTERVAL,
                    };
                    match stopped.recv_timeout(wait) {
                        Err(RecvTimeoutError::Timeout) => {}
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                    }
                    unsettled = file.poll(unsettled);
                }
            })?;
        Ok(Self {
            settings,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// The settings that apply, for whoever needs them.
    pub fn settings(&self) -> &LiveSettings {
        &self.settings
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The watched file.
struct File<R> {
    path: PathBuf,
    registry: &'static Registry,
    settings: LiveSettings,
    report: R,
    /// The version that was looked at last, good or not.
    seen: Contents,
}

impl<R: FnMut(Option<&SettingsError>)> File<R> {
    /// Looks at the file, where the last look found the new version `unsettled`, if any. Returns
    /// the new version there is now, unless it has settled and was loaded.
    fn poll(&mut self, unsettled: Option<Contents>) -> Option<Contents> {
        let found = Contents::read(&self.path);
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
        let file = self.path.display();
        match load(self.registry, &self.seen) {
            Ok(settings) => {
                tracing::info!(%file, "settings loaded");
                for warning in settings.warnings() {
                    tracing::warn!(%file, %warning, "a setting does nothing or is out of date");
                }
                self.settings.replace(settings);
                (self.report)(None);
            }
            Err(error) => {
                tracing::error!(%file, %error, "the settings are refused; the last good ones stay");
                (self.report)(Some(&error));
            }
        }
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

fn load(registry: &Registry, contents: &Contents) -> Result<Settings, SettingsError> {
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
    // Steady has no Projects yet (#191), so overrides are always for none.
    registry.load(text, &BTreeSet::new())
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
        let mut file = File {
            path: path.clone(),
            registry: registry(),
            settings: LiveSettings::new(load(registry(), &Contents::Missing).unwrap()),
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
}
