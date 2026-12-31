//! Loading the user's Workflows from the workflows folder, `$XDG_CONFIG_HOME/stead/workflows/`.
//!
//! The [`Monitor`] follows the folder and loads it at start, whenever its TypeScript or a setting
//! for the type check changes, and when a [`Reloader`] says so. A load is all or nothing: every
//! entry point is type-checked and evaluated, and only then does the new set replace the active
//! one, in one transaction. A set that is refused leaves the last good one active, and
//! [Needs you](crate::needs_you) says why until a later load succeeds.
//!
//! The active set is what [`database::workflows`](crate::database::workflows) has. A Run keeps the
//! sources of its version there, so it goes on when its Workflow changes or disappears.
//!
//! Steady also keeps the files in the folder that editors need. It doesn't make the folder: without
//! one, there are no Workflows.

use std::fs;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{self, Poll, Wake, Waker};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use stead_engine::LoadedFolder;

use crate::connections::Clock;
use crate::database::Database;
use crate::paths::Paths;
use crate::profile::Variables;
use crate::settings::sections::Workflows;
use crate::settings::watch::LiveSettings;
use crate::upgrade::Upgrader;

mod editor;
mod status;
mod typecheck;
mod watch;

use editor::EditorFiles;
use status::{LoadFailure, Problem};
use typecheck::TypeCheck;
use watch::{Folder, FolderWatch};

/// How often the folder is looked at when nothing says that it changed. That finds a folder that
/// was made or replaced, a change behind a link, and any change the system can't report.
const LOOK_INTERVAL: Duration = Duration::from_secs(2);
/// How long the folder has to stay the same after a change before it is loaded.
const DEBOUNCE: Duration = Duration::from_millis(150);
/// The longest that a folder which keeps changing waits.
const MAX_DEBOUNCE: Duration = Duration::from_secs(2);

/// How long after a failure that can pass by itself Steady tries again.
const RETRY_INTERVAL: Duration = Duration::from_secs(10);
/// How long evaluating Workflows may wait for something. There is nothing outside them that they
/// could wait for.
const STUCK_AFTER: Duration = Duration::from_secs(2);

/// What loading Workflows needs from Steady.
pub struct Context {
    /// Holds the active Workflows.
    pub database: Arc<Database>,
    /// Steady's clock.
    pub clock: Clock,
    /// Has the `workflows.typecheck` and `workflows.tsc` settings.
    pub settings: LiveSettings,
    /// Steady's environment.
    pub variables: Variables,
    /// Held off while `tsc` starts.
    pub upgrader: Arc<Upgrader>,
    /// Where the workflows folder is.
    pub paths: Paths,
    /// The `steady` that the shipped `tsc` and `stead.d.ts` are installed with.
    pub steady_binary: PathBuf,
}

/// What wakes the monitor.
enum Event {
    /// Something in the folder may have changed.
    Changed {
        /// What was removed or renamed, which ends a watch on it.
        stale_paths: Vec<PathBuf>,
        /// Whether other changes may have been missed.
        were_missed: bool,
    },
    /// Load the folder even if it's the same.
    Reload,
    /// Stop.
    Stop,
}

/// Has the workflows folder loaded again.
#[derive(Clone)]
pub struct Reloader(Sender<Event>);

impl Reloader {
    /// Asks for a load, also when nothing in the folder changed. It doesn't wait for it.
    pub fn reload(&self) {
        let _ = self.0.send(Event::Reload);
    }
}

/// Follows the workflows folder until it is dropped.
pub struct Monitor {
    events: Sender<Event>,
    is_stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts following the folder. The first load comes after this returns.
    pub fn start(context: Context) -> io::Result<Self> {
        let (events, inbox) = mpsc::channel();
        reload_on_new_settings(&context.settings, events.clone());
        let is_stopping = Arc::<AtomicBool>::default();
        let folder = context.paths.workflows();
        let declarations = typecheck::declarations(&context.steady_binary);
        let mut loader = Loader {
            watch: FolderWatch::new(events.clone()),
            editor_files: EditorFiles::new(&folder, &declarations),
            declarations,
            folder,
            seen: None,
            retry: None,
            is_stopping: Arc::clone(&is_stopping),
            context,
        };
        let thread = thread::Builder::new()
            .name("steady-workflows".to_owned())
            .spawn(move || loader.run(&inbox))?;
        Ok(Self {
            events,
            is_stopping,
            thread: Some(thread),
        })
    }

    /// A handle that has the folder loaded again.
    pub fn reloader(&self) -> Reloader {
        Reloader(self.events.clone())
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.is_stopping.store(true, Ordering::SeqCst);
        let _ = self.events.send(Event::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Has the folder loaded again when a setting that decides how it is type-checked changes.
fn reload_on_new_settings(settings: &LiveSettings, events: Sender<Event>) {
    let last = Mutex::new(None);
    settings.subscribe(move |settings| {
        let workflows = settings.get::<Workflows>();
        let new = (workflows.typecheck, workflows.tsc.clone());
        let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
        if last.as_ref().is_some_and(|last| *last != new) {
            let _ = events.send(Event::Reload);
        }
        *last = Some(new);
    });
}

/// Loads the folder, on a thread of its own.
struct Loader {
    context: Context,
    folder: PathBuf,
    watch: FolderWatch,
    editor_files: EditorFiles,
    /// The types of the `stead` module.
    declarations: String,
    /// What was in the folder when it was loaded last, whether or not that was refused.
    seen: Option<Folder>,
    /// The last load's failure, if it can pass without a change to the folder, and when to load
    /// again.
    retry: Option<(LoadFailure, Instant)>,
    is_stopping: Arc<AtomicBool>,
}

impl Loader {
    fn run(&mut self, inbox: &Receiver<Event>) {
        let mut must_load = true;
        loop {
            // Watched before it is read, so that no change goes unnoticed.
            self.watch.follow(&self.folder);
            self.look(must_load);
            match self.wait(inbox) {
                Some(reload) => must_load = reload,
                None => return,
            }
        }
    }

    /// Waits until it is time to look at the folder again, and returns whether to load it even if
    /// it's the same, or `None` to stop.
    fn wait(&mut self, inbox: &Receiver<Event>) -> Option<bool> {
        let mut settled_by = None;
        loop {
            let wait = settled_by.map_or(LOOK_INTERVAL, |settled_by: Instant| {
                DEBOUNCE.min(settled_by.saturating_duration_since(Instant::now()))
            });
            match inbox.recv_timeout(wait) {
                Ok(Event::Changed {
                    stale_paths,
                    were_missed,
                }) => {
                    self.watch.invalidate(&stale_paths, were_missed);
                    settled_by.get_or_insert_with(|| Instant::now() + MAX_DEBOUNCE);
                }
                Ok(Event::Reload) => return Some(true),
                Err(RecvTimeoutError::Timeout) => return Some(false),
                Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    /// Loads the folder if it changed, or if it `must_load`.
    fn look(&mut self, must_load: bool) {
        self.editor_files.keep();
        let found = Folder::read(&self.folder);
        let is_retry_due = matches!(&self.retry, Some((_, at)) if Instant::now() >= *at);
        if !must_load && !is_retry_due && self.seen.as_ref() == Some(&found) {
            return;
        }
        // Until this load counts.
        self.seen = None;
        let loaded = self.load(&found);
        // What was checked and what was evaluated can only differ if the folder changed meanwhile.
        // Then neither result counts, and the next look loads what is there now.
        if self.is_stopping() || Folder::read(&self.folder) != found {
            return;
        }
        let last = self.retry.take().map(|(failure, _)| failure);
        let failure = loaded.as_ref().err().filter(|failure| failure.can_pass);
        let retry = failure.map(|failure| (failure.clone(), Instant::now() + RETRY_INTERVAL));
        let is_known = failure.is_some() && failure == last.as_ref();
        let now = (self.context.clock)();
        if is_known || status::publish(&self.context.database, &self.folder, loaded, now) {
            self.seen = Some(found);
            self.retry = retry;
        }
    }

    fn load(&self, found: &Folder) -> Result<LoadedFolder, LoadFailure> {
        if *found == Folder::Missing {
            return Ok(LoadedFolder::default());
        }
        // `tsc` names files by their real paths. Without one, reading the folder says why.
        let root = fs::canonicalize(&self.folder).unwrap_or_else(|_| self.folder.clone());
        let entry_points = stead_engine::entry_points(&root)?;
        let settings = self.context.settings.current();
        let settings = settings.get::<Workflows>();
        if settings.typecheck && !entry_points.is_empty() {
            let tsc = typecheck::find_tsc(
                settings.tsc.as_deref(),
                &self.context.steady_binary,
                &self.context.variables,
            )?;
            let check = TypeCheck {
                tsc: &tsc,
                root: &root,
                work_dir: &self.context.paths.workflow_check(),
                declarations: &self.declarations,
            };
            let files = entry_points
                .iter()
                .map(PathBuf::from)
                .chain(found.declaration_files());
            check.run(files, &self.context.upgrader, &|| self.is_stopping())?;
        }
        let loaded = block_on(stead_engine::load_folder(&root)).ok_or_else(|| {
            LoadFailure::from(Problem::new(
                "a top-level `await` in one of the Workflows never settles",
            ))
        })?;
        Ok(loaded?)
    }

    fn is_stopping(&self) -> bool {
        self.is_stopping.load(Ordering::SeqCst)
    }
}

/// Runs `future` to its end on this thread, or returns `None` once it has waited for
/// [`STUCK_AFTER`] without anything waking it.
fn block_on<T>(future: impl Future<Output = T>) -> Option<T> {
    struct Unpark(Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut context = task::Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Some(output);
        }
        let stuck_at = Instant::now() + STUCK_AFTER;
        thread::park_timeout(STUCK_AFTER);
        if Instant::now() >= stuck_at {
            return None;
        }
    }
}
