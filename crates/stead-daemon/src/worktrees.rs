//! Worktrees: where a new Thread works, making the Worktree if it is a new one, and setting it up.
//!
//! - [`Worktrees::place`] decides where a new Thread works;
//! - [`Worktrees::make`] makes a Worktree for one, and [`Worktrees::create`] one for a workflow;
//! - [`Worktrees::bring_back`] makes a Worktree again whose directory is gone, before a Turn starts
//!   or a Terminal opens there;
//! - the [`Supervisor`] runs `worktree.setup_command` in every directory that was made, and renames
//!   the branch of a Worktree once its Thread has a title.
//!
//! Until a Worktree is [ready](Stage::Ready), the messages for its Threads wait in the outbox. How
//! far it is, and the Terminal that its setup command runs in, are in the
//! [database](crate::database::worktrees). The supervisor only ever does what that says is due, so
//! a Steady that restarts goes on from there.

pub mod cleanup;
mod git;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::terminal::{TerminalEndReason, TerminalOnExit, TerminalState};
use stead_protocol::thread::WorkspaceStrategy;
use stead_protocol::thread_log::{NoticeLevel, ThreadId};

use crate::connections::Clock;
use crate::database::worktrees::{self as db_worktrees, Stage, StoredWorktree};
use crate::database::{
    Database, WriteTx, harness_sessions, open_items, projects as db_projects,
    terminals as db_terminals, threads as db_threads,
};
use crate::paths::Paths;
use crate::profile::{ProfileSource, Profiles, expand_home};
use crate::projects::{Clones, git as project_git};
use crate::random;
use crate::settings::Settings;
use crate::settings::sections::{self, NewWorkspace};
use crate::terminals::{ARCHIVED_THREAD_REFUSAL, SpawnWorktreeSetup, Terminals};
use crate::threads::{self, index, refuse};
use crate::upgrade::Upgrader;

use git::{Git, Head};

/// The longest part of a branch's name that comes from a title or a caller, in characters.
const MAX_SLUG_LEN: usize = 40;
/// How many names to try before giving up on finding one that is free.
const NAME_ATTEMPTS: usize = 16;
/// How often a caller that waits for a setup command looks whether Steady is stopping.
const STOP_INTERVAL: Duration = Duration::from_millis(200);
/// The name of a setup Terminal's Tab.
const SETUP_TAB: &str = "setup";

/// What Worktrees are made with.
pub struct Context {
    /// The database.
    pub database: Arc<Database>,
    /// Tells the time.
    pub clock: Clock,
    /// Where Worktrees go by default.
    pub paths: Paths,
    /// Live settings and environment variables.
    pub profiles: ProfileSource,
    /// Held off while git runs.
    pub upgrader: Arc<Upgrader>,
    /// The slow requests under way, which end early when Steady stops.
    pub requests: Arc<Clones>,
}

/// A Worktree to make.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewWorktree {
    /// The path of the Project's repository.
    pub repo: String,
    /// The ref to start from. By default, it is the default branch of `origin`, or else what the
    /// Project's checkout is on.
    pub base: Option<String>,
    /// What to name the branch after. Without this, the branch is renamed once a Thread in the
    /// Worktree has a title.
    pub branch: Option<String>,
    /// Whether to fetch the base from `origin` first, instead of what `worktree.fetch_base` says.
    pub fetch: Option<bool>,
}

/// A Worktree that git has made, but that isn't anybody's yet.
#[derive(Clone, Debug)]
pub struct Made {
    id: i64,
    repo: String,
    /// Its directory.
    pub path: String,
    /// Its branch.
    pub branch: String,
    /// Why it may start from an old version of its base, if that couldn't be fetched.
    pub stale_base: Option<String>,
}

/// Where a new Thread works.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    /// In this directory, which is there.
    In(String),
    /// In a Worktree to be made.
    New(NewWorktree),
}

/// Why a workflow didn't get its Worktree.
#[derive(Debug)]
pub enum CreateError {
    /// It couldn't be made.
    Refused(RequestError),
    /// It is there, but its setup command failed.
    SetupFailed {
        /// Its directory.
        path: String,
        /// How the command failed.
        reason: String,
    },
    /// Steady is stopping. The next one goes on with the setup command.
    Stopping,
    /// The database failed.
    Database(rusqlite::Error),
}

impl std::fmt::Display for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(error) => f.write_str(&error.message),
            Self::SetupFailed { path, reason } => {
                write!(f, "the setup of the Worktree at `{path}` failed: {reason}")
            }
            Self::Stopping => f.write_str("Steady is stopping"),
            Self::Database(error) => write!(f, "the database failed: {error}"),
        }
    }
}

impl std::error::Error for CreateError {}

impl From<rusqlite::Error> for CreateError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

/// Makes Worktrees, and makes them again.
pub struct Worktrees {
    context: Context,
    /// Serializes cleanup sweeps, `worktree_prune`, and Thread-delete Worktree removals. Always
    /// acquired before `upgrader.hold_off()` and `bringing_back`.
    cleanup_lock: Mutex<()>,
    /// Held while a missing Worktree is made again, so that only one caller does.
    bringing_back: Mutex<()>,
    /// Id of the Worktree currently being inspected/removed by cleanup while holding
    /// `bringing_back`, or `0` when none. Prevents `bring_back`'s lock-free fast path from
    /// bypassing `bringing_back` while that Worktree is being removed.
    cleaning_worktree: AtomicI64,
    /// Monotonic counter bumped whenever a cleanup section starts or finishes under
    /// `bringing_back`, preventing ABA in `bring_back`'s lock-free fast path.
    cleanup_epoch: AtomicU64,
    /// Told each time the supervisor has done what was due.
    looked: (Mutex<()>, Condvar),
}

/// Clears `Worktrees::cleaning_worktree` and bumps `cleanup_epoch` when dropped (always dropped
/// before `bringing_back`).
pub(super) struct CleaningGuard<'a> {
    cleaning_worktree: &'a AtomicI64,
    cleanup_epoch: &'a AtomicU64,
}

impl Drop for CleaningGuard<'_> {
    fn drop(&mut self) {
        self.cleaning_worktree.store(0, Ordering::SeqCst);
        self.cleanup_epoch.fetch_add(1, Ordering::SeqCst);
    }
}

/// Standard refusal text when a caller tries to attach to or launch inside a Worktree that is
/// currently marked [`Stage::Removing`].
pub(crate) fn removing_message(path: &str) -> String {
    format!("the Worktree at `{path}` is being removed")
}

/// Looks up the Steady Worktree containing `dir`, falling back to `canonicalize(dir)` when the raw
/// lookup misses (so symlinks or non-canonical paths such as `/tmp` -> `/private/tmp` still match
/// canonical `worktrees.path` rows).
pub(crate) fn containing_canonical(
    connection: &rusqlite::Connection,
    dir: &Path,
) -> rusqlite::Result<Option<StoredWorktree>> {
    if let Some(worktree) = db_worktrees::containing(connection, dir)? {
        return Ok(Some(worktree));
    }
    if let Ok(canonical) = dir.canonicalize()
        && canonical != dir
    {
        return db_worktrees::containing(connection, &canonical);
    }
    Ok(None)
}

impl Worktrees {
    /// Discards what the last Steady was still making, which nobody has used.
    pub fn new(context: Context) -> rusqlite::Result<Self> {
        let worktrees = Self {
            context,
            cleanup_lock: Mutex::new(()),
            bringing_back: Mutex::new(()),
            cleaning_worktree: AtomicI64::new(0),
            cleanup_epoch: AtomicU64::new(0),
            looked: (Mutex::new(()), Condvar::new()),
        };
        let holding_off = worktrees.context.upgrader.hold_off();
        for unfinished in worktrees.context.database.read(db_worktrees::all)? {
            if unfinished.stage == Stage::Making {
                worktrees.discard(unfinished.id, &unfinished)?;
            }
        }
        drop(holding_off);
        Ok(worktrees)
    }

    /// The slow requests under way.
    pub fn requests(&self) -> &Clones {
        &self.context.requests
    }

    /// Runs `work` with git for the repository at `repo`.
    fn with_git<T>(&self, repo: &str, work: impl FnOnce(&Git<'_>) -> T) -> T {
        let home = (self.context.profiles.variables)("HOME");
        work(&Git {
            repo: Path::new(repo),
            home: home.as_deref(),
            is_stopping: &|| self.context.requests.is_stopping(),
        })
    }

    /// Marks `id` as currently being cleaned while the caller holds `bringing_back`.
    pub(super) fn mark_cleaning(&self, id: i64) -> CleaningGuard<'_> {
        self.cleanup_epoch.fetch_add(1, Ordering::SeqCst);
        self.cleaning_worktree.store(id, Ordering::SeqCst);
        CleaningGuard {
            cleaning_worktree: &self.cleaning_worktree,
            cleanup_epoch: &self.cleanup_epoch,
        }
    }

    /// Refuses paths inside a Worktree that is currently marked [`Stage::Removing`].
    fn refuse_if_removing(&self, dir: &Path) -> Result<(), RequestError> {
        let canonical = dir.canonicalize().ok();
        let lookup = canonical.as_deref().unwrap_or(dir);
        let worktree = self
            .context
            .database
            .read(|connection| db_worktrees::containing(connection, lookup))
            .map_err(|error| worktree_failed(database_failed(error)))?;
        if let Some(worktree) = worktree
            && worktree.stage == Stage::Removing
        {
            return Err(worktree_failed(removing_message(&worktree.path)));
        }
        Ok(())
    }

    /// Decides where a new Thread works whose `cwd` is in the Project with its repository at
    /// `project`, if it is in one. `title` is the Thread's, if it gets one now.
    pub fn place(
        &self,
        cwd: &str,
        workspace: Option<&WorkspaceStrategy>,
        title: Option<&str>,
        project: Option<&str>,
    ) -> Result<Placement, RequestError> {
        let Some(repo) = project else {
            return match workspace {
                None | Some(WorkspaceStrategy::Checkout) => {
                    self.refuse_if_removing(Path::new(cwd))?;
                    Ok(Placement::In(cwd.to_owned()))
                }
                Some(_) => Err(invalid_workspace(
                    "a Thread needs a Project to work in a Worktree, and its cwd is in none",
                )),
            };
        };
        let linked_root = self.with_git(repo, |git| git.linked_root(Path::new(cwd)));
        let new_worktree = |base: Option<&String>, branch: Option<&str>| {
            let is_given = |text: &&str| !text.trim().is_empty();
            Placement::New(NewWorktree {
                repo: repo.to_owned(),
                base: base.map(|base| base.trim().to_owned()),
                branch: branch.filter(is_given).or(title).map(str::to_owned),
                fetch: None,
            })
        };
        match workspace {
            Some(WorkspaceStrategy::NewWorktree { base, branch }) => {
                let base = base.as_ref().filter(|base| !base.trim().is_empty());
                Ok(new_worktree(base, branch.as_deref()))
            }
            Some(WorkspaceStrategy::ExistingWorktree { path }) => {
                self.existing(repo, path).map(Placement::In)
            }
            Some(WorkspaceStrategy::Checkout) if linked_root.is_some() => {
                Ok(Placement::In(repo.to_owned()))
            }
            Some(WorkspaceStrategy::Checkout) => {
                self.refuse_if_removing(Path::new(cwd))?;
                Ok(Placement::In(cwd.to_owned()))
            }
            // Whoever asks from inside a Worktree has chosen one. Its path is stored in full.
            None if linked_root.is_some() => {
                let dir = Path::new(cwd).canonicalize().ok();
                let dir = dir
                    .and_then(|dir| dir.to_str().map(str::to_owned))
                    .unwrap_or_else(|| cwd.to_owned());
                self.bring_back(None, Path::new(&dir))
                    .map_err(worktree_failed)?;
                if self
                    .with_git(repo, |git| git.linked_root(Path::new(&dir)))
                    .is_none()
                {
                    return Err(invalid_workspace(format!(
                        "`{dir}` isn't a Worktree of the Thread's Project"
                    )));
                }
                Ok(Placement::In(dir))
            }
            None => {
                self.refuse_if_removing(Path::new(cwd))?;
                let profiles = self.context.profiles.current();
                Ok(match profiles.threads_for(project).default_workspace {
                    NewWorkspace::Checkout => Placement::In(cwd.to_owned()),
                    NewWorkspace::Worktree => new_worktree(None, None),
                })
            }
        }
    }

    /// The directory of the Worktree at `path`, which is one of the repository at `repo`.
    fn existing(&self, repo: &str, path: &str) -> Result<String, RequestError> {
        let dir = Path::new(path);
        if !dir.is_absolute() {
            return Err(invalid_workspace("the Worktree's path isn't absolute"));
        }
        self.bring_back(None, dir).map_err(worktree_failed)?;
        let is_of_project = project_git::resolve_repo(dir).is_ok_and(|found| found == repo);
        let root = is_of_project
            .then(|| self.with_git(repo, |git| git.linked_root(dir)))
            .flatten()
            .and_then(|root| root.to_str().map(str::to_owned));
        root.ok_or_else(|| {
            invalid_workspace(format!("`{path}` isn't a Worktree of the Thread's Project"))
        })
    }

    /// Has git make a Worktree. The caller gives it to somebody with [`adopt`], or
    /// [undoes](Self::undo) it, and holds off an upgrade until then.
    pub fn make(&self, new: &NewWorktree) -> rusqlite::Result<Result<Made, RequestError>> {
        let settings = self.context.profiles.settings.current();
        let settings = settings.for_project::<sections::Worktree>(&new.repo);
        let parent = match self.parent_dir(&new.repo, settings.dir.as_deref()) {
            Ok(parent) => parent,
            Err(reason) => return Ok(Err(worktree_failed(reason))),
        };
        let fetch = new.fetch.unwrap_or(settings.fetch_base);
        let start = self.with_git(&new.repo, |git| git.start(new.base.as_deref(), fetch));
        let start = match start {
            Ok(start) => start,
            Err(reason) => return Ok(Err(worktree_failed(reason))),
        };
        let named = new.branch.as_deref().and_then(slug);
        let free = self.with_git(&new.repo, |git| {
            (0..NAME_ATTEMPTS).find_map(|_| {
                let branch = branch_name(&settings.branch_prefix, named.as_deref())?;
                let path = parent.join(hyphenated(&branch));
                (!git.has_branch(&branch) && !path.exists()).then_some((branch, path))
            })
        });
        let Some((branch, path)) = free else {
            let reason = "there is no free name for its branch".to_owned();
            return Ok(Err(worktree_failed(reason)));
        };
        let Some(stored_path) = path.to_str().map(str::to_owned) else {
            let reason = format!("the path `{}` isn't UTF-8", path.display());
            return Ok(Err(worktree_failed(reason)));
        };
        // Recorded first, so that the next Steady discards what this one can't finish.
        let id = self.context.database.write({
            let (repo, path, branch) = (new.repo.clone(), stored_path.clone(), branch.clone());
            let is_named = named.is_some();
            move |tx| db_worktrees::insert(tx, &repo, &path, &branch, is_named)
        })?;
        let made = Made {
            id,
            repo: new.repo.clone(),
            path: stored_path,
            branch,
            stale_base: start.stale,
        };
        let added = self.with_git(&new.repo, |git| {
            git.add_new(&path, &made.branch, &start.commit)
        });
        if let Err(reason) = added {
            self.undo(&made)?;
            return Ok(Err(worktree_failed(reason)));
        }
        Ok(Ok(made))
    }

    /// The directory that the Worktrees of the repository at `repo` go in, which it makes.
    fn parent_dir(&self, repo: &str, dir: Option<&str>) -> Result<PathBuf, String> {
        let variables = &self.context.profiles.variables;
        let dir = match dir.filter(|dir| !dir.trim().is_empty()) {
            Some(dir) => expand_home(dir, variables),
            None => self.context.paths.worktrees(),
        };
        if !dir.is_absolute() {
            return Err("`worktree.dir` must be an absolute path".to_owned());
        }
        let project = Path::new(repo).file_name();
        let dir = dir.join(project.unwrap_or("repository".as_ref()));
        // Git records where a Worktree really is.
        std::fs::create_dir_all(&dir)
            .and_then(|()| dir.canonicalize())
            .map_err(|error| format!("cannot make the directory `{}`: {error}", dir.display()))
    }

    /// Removes a Worktree that was [made](Self::make) for nothing.
    pub fn undo(&self, made: &Made) -> rusqlite::Result<()> {
        let stored = self
            .context
            .database
            .read(|connection| db_worktrees::get(connection, made.id))?;
        match stored {
            Some(stored) => self.discard(made.id, &stored),
            None => Ok(()),
        }
    }

    /// Removes a Worktree that nobody has used, and forgets it once it is gone. What can't be
    /// removed now, the next Steady tries again.
    fn discard(&self, id: i64, unused: &StoredWorktree) -> rusqlite::Result<()> {
        let path = Path::new(&unused.path);
        let discarded = self.with_git(&unused.repo, |git| git.discard(path, &unused.branch));
        // Git does nothing any more once Steady is stopping, and says nothing true either.
        if self.requests().is_stopping() {
            return Ok(());
        }
        if let Err(reason) = discarded {
            tracing::warn!(
                path = unused.path,
                reason,
                "cannot remove an unused Worktree"
            );
            if Path::new(&unused.repo).exists() {
                return Ok(());
            }
        }
        self.context
            .database
            .write(move |tx| db_worktrees::delete(tx, id))
    }

    /// Makes a Worktree for a workflow, and runs the Project's setup command in it. It returns once
    /// that has succeeded, and with an error when it fails. The setup Terminal belongs to the
    /// Project, because there is no Thread yet that could have its Tab.
    pub fn create(&self, new: &NewWorktree) -> Result<Made, CreateError> {
        let made = {
            let _holding_off = self.context.upgrader.hold_off();
            let made = self.make(new)?.map_err(CreateError::Refused)?;
            let (now, profiles) = ((self.context.clock)(), self.context.profiles.current());
            let adopted = made.clone();
            self.context
                .database
                .write(move |tx| adopt(tx, &adopted, None, &profiles, now))?;
            made
        };
        let mut looked = self.looked.0.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let worktree = self
                .context
                .database
                .read(|connection| db_worktrees::get(connection, made.id))?;
            match worktree.as_ref().map(|worktree| worktree.stage) {
                Some(Stage::Ready) => return Ok(made),
                Some(Stage::SetupFailed) | None => {
                    let reason = self.failure(worktree.as_ref())?;
                    let path = made.path;
                    return Err(CreateError::SetupFailed { path, reason });
                }
                Some(_) => {}
            }
            if self.context.requests.is_stopping() {
                return Err(CreateError::Stopping);
            }
            looked = self
                .looked
                .1
                .wait_timeout(looked, STOP_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// How the setup command of `worktree` failed, as far as its Terminal says.
    fn failure(&self, worktree: Option<&StoredWorktree>) -> rusqlite::Result<String> {
        let terminal_id = worktree.and_then(|worktree| worktree.setup_terminal_id.clone());
        let terminal = match terminal_id {
            Some(id) => self
                .context
                .database
                .read(|connection| db_terminals::get(connection, &id))?,
            None => None,
        };
        Ok(match terminal.map(|terminal| terminal.state) {
            Some(TerminalState::Ended { reason }) => describe(&reason),
            _ => "it didn't run to its end".to_owned(),
        })
    }

    /// Makes the Worktree again that `dir` is in, if its directory is gone, or a Steady was
    /// stopped while it did so. It refuses when something else is in the place of the directory.
    /// `thread_id` is the Thread that is to work there. The setup command then runs again too,
    /// since the Worktree is as empty as a new one. The error is why there is no Worktree, for the
    /// user, unless Steady is stopping: then the next one goes on with it.
    ///
    /// The caller holds off an upgrade meanwhile.
    pub fn bring_back(&self, thread_id: Option<&ThreadId>, dir: &Path) -> Result<(), String> {
        let canonical = dir.canonicalize().ok();
        let lookup = canonical.as_deref().unwrap_or(dir);
        let find = |connection: &_| db_worktrees::containing(connection, lookup);
        let find = || self.context.database.read(find).map_err(database_failed);
        let whole = |worktree: &StoredWorktree| worktree.stage != Stage::BringingBack;
        let epoch_before = self.cleanup_epoch.load(Ordering::SeqCst);
        let Some(worktree) = find()? else {
            return Ok(());
        };
        if worktree.stage == Stage::Removing {
            return Err(removing_message(&worktree.path));
        }
        // Looked at before the stage, which changes before git makes any directory, and never
        // bypassed while cleanup starts, runs, or finishes on this Worktree (guarded by both
        // `cleaning_worktree` and monotonic `cleanup_epoch` to prevent ABA).
        if self.cleaning_worktree.load(Ordering::SeqCst) != worktree.id
            && is_there(&worktree)
            && find()?.is_none_or(|wt| whole(&wt) && wt.stage != Stage::Removing)
            && self.cleaning_worktree.load(Ordering::SeqCst) != worktree.id
            && self.cleanup_epoch.load(Ordering::SeqCst) == epoch_before
        {
            return Ok(());
        }
        let _bringing_back = self
            .bringing_back
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Someone else may have done it, or removed it, meanwhile.
        let Some(worktree) = find()? else {
            return Ok(());
        };
        if worktree.stage == Stage::Removing {
            return Err(removing_message(&worktree.path));
        }
        if whole(&worktree) {
            if is_there(&worktree) {
                return Ok(());
            }
            // Whatever is there instead can be somebody's work. Only an empty directory goes.
            let path = Path::new(&worktree.path);
            if path.symlink_metadata().is_ok() && std::fs::remove_dir(path).is_err() {
                return Err(format!(
                    "`{}` has files in it but isn't a git worktree any more; move them away, and \
                     Stead makes the Worktree again",
                    worktree.path
                ));
            }
        }
        self.make_again(thread_id, worktree)
    }

    /// Goes on with a Worktree that a Steady was stopped from making again, unless someone is at
    /// it.
    fn go_on_bringing_back(&self, worktree: &StoredWorktree) {
        let _holding_off = self.context.upgrader.hold_off();
        let Ok(_bringing_back) = self.bringing_back.try_lock() else {
            // Whoever holds it has the supervisor look again afterwards.
            return;
        };
        let id = worktree.id;
        let find = |connection: &_| db_worktrees::get(connection, id);
        let result = match self.context.database.read(find) {
            Ok(Some(worktree)) if worktree.stage == Stage::BringingBack => {
                self.make_again(None, worktree)
            }
            Ok(_) => Ok(()),
            Err(error) => Err(database_failed(error)),
        };
        if let Err(reason) = result
            && self
                .context
                .database
                .read(find)
                .ok()
                .flatten()
                .is_some_and(|wt| wt.stage != Stage::Removing)
        {
            // The next Turn or Terminal there tries again, and tells the user.
            tracing::warn!(path = worktree.path, reason, "cannot make a Worktree again");
        }
    }

    /// Has git make a missing Worktree again, for the one that holds `bringing_back`.
    fn make_again(
        &self,
        thread_id: Option<&ThreadId>,
        worktree: StoredWorktree,
    ) -> Result<(), String> {
        let StoredWorktree { id, stage, .. } = worktree;
        let path = PathBuf::from(&worktree.path);
        let database = &self.context.database;
        let settle = |stage: Stage| -> rusqlite::Result<bool> {
            let (now, profiles) = ((self.context.clock)(), self.context.profiles.current());
            database.write(move |tx| {
                // `ThreadDelete { remove_worktree: true }` can mark the Worktree `Removing` while
                // `make_again` runs; keep `Removing` so `remove_marked` finishes removing it once
                // `bringing_back` unlocks.
                if db_worktrees::get(tx, id)?.is_none_or(|wt| wt.stage == Stage::Removing) {
                    return Ok(false);
                }
                set_stage(tx, id, stage, &profiles, now)?;
                Ok(true)
            })
        };
        let before = if stage == Stage::BringingBack {
            Stage::Ready
        } else {
            let (now, profiles) = ((self.context.clock)(), self.context.profiles.current());
            let setup_thread = thread_id.cloned().or(worktree.setup_thread_id);
            let started = database.write(move |tx| {
                if db_worktrees::get(tx, id)?.is_none_or(|wt| wt.stage == Stage::Removing) {
                    return Ok(false);
                }
                db_worktrees::set_setup_thread(tx, id, setup_thread.as_ref())?;
                for thread_id in db_worktrees::threads_in(tx, id)? {
                    // It still runs in the directory that was removed.
                    harness_sessions::mark_process_stale(tx, &thread_id)?;
                }
                set_stage(tx, id, Stage::BringingBack, &profiles, now)?;
                Ok(true)
            });
            if !started.map_err(database_failed)? {
                return Err(removing_message(&worktree.path));
            }
            stage
        };

        // The agent can have changed to another branch, or to none. This is recorded first, because
        // git forgets it below.
        let known = self.with_git(&worktree.repo, |git| git.head_at(&path));
        let stopping = || self.requests().is_stopping();
        if stopping() {
            return Err("Steady is stopping".to_owned());
        }
        let head = known.unwrap_or_else(|| match &worktree.detached_at {
            Some(commit) => Head::Commit(commit.clone()),
            None => Head::Branch(worktree.branch.clone()),
        });
        let (branch, detached_at) = match &head {
            Head::Branch(branch) => (branch.clone(), None),
            Head::Commit(commit) => (worktree.branch.clone(), Some(commit.clone())),
        };
        let is_named = worktree.is_named || branch != worktree.branch;
        let recorded = database.write(move |tx| {
            if db_worktrees::get(tx, id)?.is_none_or(|wt| wt.stage == Stage::Removing) {
                return Ok(false);
            }
            db_worktrees::set_branch(tx, id, &branch, is_named)?;
            db_worktrees::set_detached_at(tx, id, detached_at.as_deref())?;
            Ok(true)
        });
        if !recorded.map_err(database_failed)? {
            return Err(removing_message(&worktree.path));
        }

        let added = self.with_git(&worktree.repo, |git| {
            git.add_again(&path, &head).inspect_err(|_| {
                if !stopping() {
                    let _ = git.clear(&path);
                }
            })
        });
        match added {
            Ok(()) => {
                tracing::info!(path = worktree.path, ?head, "made a missing Worktree again");
                let settings = self.context.profiles.settings.current();
                let stage = first_stage(&settings, &worktree.repo);
                // From here on git has it on record again.
                let still_alive = database
                    .write(move |tx| {
                        if db_worktrees::get(tx, id)?.is_none_or(|wt| wt.stage == Stage::Removing) {
                            return Ok(false);
                        }
                        db_worktrees::set_detached_at(tx, id, None)?;
                        Ok(true)
                    })
                    .and_then(|alive| if alive { settle(stage) } else { Ok(false) })
                    .map_err(database_failed)?;
                if !still_alive {
                    return Err(removing_message(&worktree.path));
                }
                Ok(())
            }
            Err(reason) if stopping() => Err(reason),
            Err(reason) => {
                // The next try needs what it was on. Half a Worktree stays out of use.
                if !git::is_worktree(&path) {
                    settle(before).map_err(database_failed)?;
                }
                Err(format!(
                    "the Worktree at `{}` is gone, and can't be made again: {reason}",
                    worktree.path
                ))
            }
        }
    }
}

/// Whether the directory of a Worktree is there, with a git worktree in it.
pub(crate) fn is_there(worktree: &StoredWorktree) -> bool {
    git::is_worktree(Path::new(&worktree.path))
}

fn database_failed(error: rusqlite::Error) -> String {
    format!("the database failed: {error}")
}

/// Where a Worktree of the repository at `repo` starts out, once its directory is there.
fn first_stage(settings: &Settings, repo: &str) -> Stage {
    match setup_command(settings, repo) {
        Some(_) => Stage::SetupDue,
        None => Stage::Ready,
    }
}

/// Gives a Worktree that was [made](Worktrees::make) to `thread_id`, or to a workflow. Its setup
/// command is then due, if the Project has one.
pub fn adopt(
    tx: &mut WriteTx<'_>,
    made: &Made,
    thread_id: Option<&ThreadId>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    db_worktrees::set_setup_thread(tx, made.id, thread_id)?;
    if let (Some(thread_id), Some(stale_base)) = (thread_id, &made.stale_base) {
        threads::add_notice(tx, thread_id, NoticeLevel::Warning, stale_base, now)?;
    }
    let stage = first_stage(profiles.settings(), &made.repo);
    set_stage(tx, made.id, stage, profiles, now)
}

/// Records how far a Worktree is, and what that means for the Threads in it.
fn set_stage(
    tx: &mut WriteTx<'_>,
    id: i64,
    stage: Stage,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    db_worktrees::set_stage(tx, id, stage)?;
    for thread_id in db_worktrees::threads_in(tx, id)? {
        let state = harness_sessions::mapping(tx, &thread_id)?.thread_state();
        db_threads::set_state(tx, &thread_id, state)?;
        index::publish(tx, &thread_id, profiles, now)?;
        if stage == Stage::Ready {
            tx.wake_harness(&thread_id);
        }
    }
    Ok(())
}

/// Answers `thread_setup_retry`. The setup command is the one that the settings have now, because
/// the user may just have mended it.
pub fn retry_setup(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let retried = ResponseBody::ThreadSetupRetried;
    leave_failed_setup(tx, thread_id, Stage::SetupDue, retried, profiles, now)
}

/// Answers `thread_setup_continue`.
pub fn continue_anyway(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let continued = ResponseBody::ThreadSetupContinued;
    leave_failed_setup(tx, thread_id, Stage::Ready, continued, profiles, now)
}

/// Has the Worktree of a Thread go on to `stage`, if its setup has failed, and gives the `answer`.
fn leave_failed_setup(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    stage: Stage,
    answer: ResponseBody,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if db_threads::state(tx, thread_id)?.is_none() {
        let message = "there is no such Thread";
        return Ok(refuse(ErrorCode::UnknownThread, message));
    }
    let worktree = db_worktrees::of_thread(tx, thread_id)?;
    let Some(worktree) = worktree.filter(|worktree| worktree.stage == Stage::SetupFailed) else {
        let message = "the setup of the Thread's Worktree hasn't failed";
        return Ok(refuse(ErrorCode::SetupNotFailed, message));
    };
    db_worktrees::set_setup_thread(tx, worktree.id, Some(thread_id))?;
    db_threads::touch_activity(tx, thread_id, now)?;
    set_stage(tx, worktree.id, stage, profiles, now)?;
    Ok(Outcome::Result(answer))
}

/// The command that sets up the Worktrees of the repository at `repo`, if it has one.
fn setup_command(settings: &Settings, repo: &str) -> Option<String> {
    let settings = settings.for_project::<sections::Worktree>(repo);
    let command = settings.setup_command.as_ref();
    command
        .filter(|command| !command.trim().is_empty())
        .cloned()
}

/// A fresh name for a branch, after `named` if that is given.
fn branch_name(prefix: &str, named: Option<&str>) -> Option<String> {
    let name = match named {
        Some(slug) => format!("{slug}-{}", random::hex::<4>().ok()?),
        None => random::hex::<8>().ok()?,
    };
    Some(match prefix.trim().trim_matches('/') {
        "" => name,
        prefix => format!("{prefix}/{name}"),
    })
}

/// The part of a branch's name that `text` comes to, if it has any letter or digit for one.
fn slug(text: &str) -> Option<String> {
    let mut slug = hyphenated(text);
    if slug.len() > MAX_SLUG_LEN {
        // At the end of a word, if there is one.
        let cut = slug[..=MAX_SLUG_LEN].rfind('-').unwrap_or(MAX_SLUG_LEN);
        slug.truncate(cut);
    }
    (!slug.is_empty()).then_some(slug)
}

/// The letters and digits of `text`, in lowercase, with a `-` between its words. A branch's name
/// becomes the name of its directory like this.
fn hyphenated(text: &str) -> String {
    let words = text.split(|character: char| !character.is_ascii_alphanumeric());
    let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
    words.join("-").to_ascii_lowercase()
}

fn describe(reason: &TerminalEndReason) -> String {
    match reason {
        TerminalEndReason::Exited { code } => format!("it exited with code {code}"),
        TerminalEndReason::Signaled { signal } => format!("signal {signal} ended it"),
        TerminalEndReason::SpawnFailed { message } => message.clone(),
        TerminalEndReason::HolderLost => "its Terminal was lost".to_owned(),
        TerminalEndReason::StoppedByUser => "its Terminal was stopped by user".to_owned(),
        _ => "its Terminal was closed".to_owned(),
    }
}

fn invalid_workspace(message: impl Into<String>) -> RequestError {
    RequestError {
        code: ErrorCode::InvalidWorkspace,
        message: message.into(),
        details: None,
    }
}

/// The refusal of a request that needs a Worktree which there isn't, for this `reason`.
pub fn worktree_failed(reason: String) -> RequestError {
    RequestError {
        code: ErrorCode::WorktreeFailed,
        message: format!("Stead couldn't make the Worktree: {reason}"),
        details: None,
    }
}

/// What the supervisor is told.
enum Event {
    /// Something may be due.
    Changed,
    /// Steady is stopping.
    Stop,
}

/// Where the commits say that a Worktree may have something due.
#[derive(Clone)]
pub struct Notifier(Sender<Event>);

impl Notifier {
    /// Has the supervisor look. It never blocks.
    pub fn changed(&self) {
        // It fails only when Steady is stopping, and the next one looks when it starts.
        let _ = self.0.send(Event::Changed);
    }
}

/// The [`Notifier`]'s other end, for [`Supervisor::start`].
pub struct Notifications(Receiver<Event>);

/// A notifier, which the database needs before the supervisor can have the database.
pub fn notifier() -> (Notifier, Notifications) {
    let (events, inbox) = mpsc::channel();
    (Notifier(events), Notifications(inbox))
}

/// Sets up Worktrees and names their branches, until it is dropped. A setup command goes on
/// running in its Terminal for the next Steady.
pub struct Supervisor {
    notifier: Notifier,
    thread: Option<JoinHandle<()>>,
}

impl Supervisor {
    /// Goes on with what the last Steady left due, and does what `notifications` say from now on.
    pub fn start(
        worktrees: Arc<Worktrees>,
        terminals: Arc<Terminals>,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        notifier.changed();
        let work = Work {
            worktrees,
            terminals,
        };
        let thread = thread::Builder::new()
            .name("steady-worktrees".to_owned())
            .spawn(move || work.run(&notifications.0))?;
        Ok(Self {
            notifier: notifier.clone(),
            thread: Some(thread),
        })
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.notifier.0.send(Event::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The supervisor's thread.
struct Work {
    worktrees: Arc<Worktrees>,
    terminals: Arc<Terminals>,
}

impl Work {
    fn run(&self, inbox: &Receiver<Event>) {
        while let Ok(Event::Changed) = inbox.recv() {
            if let Err(error) = self.look() {
                tracing::error!(%error, "cannot see to the Worktrees");
            }
            let (looking, looked) = &self.worktrees.looked;
            drop(looking.lock().unwrap_or_else(PoisonError::into_inner));
            looked.notify_all();
        }
    }

    /// Does everything that is due.
    fn look(&self) -> rusqlite::Result<()> {
        let database = &self.worktrees.context.database;
        for worktree in database.read(db_worktrees::all)? {
            if self.worktrees.requests().is_stopping() {
                return Ok(());
            }
            if worktree.stage == Stage::Removing {
                // Recover a Worktree deletion interrupted by a restart, once no deleted Thread's
                // holder is still running.
                let pending_holders = !database
                    .read(crate::database::holders::deleted_threads)?
                    .is_empty();
                if !pending_holders {
                    cleanup::remove_marked(&self.worktrees, worktree.id)?;
                }
                continue;
            }
            if worktree.stage == Stage::BringingBack {
                self.worktrees.go_on_bringing_back(&worktree);
                // The commit that ends it has the supervisor look again.
                continue;
            }
            if worktree.stage == Stage::SetupDue {
                self.set_up(&worktree)?;
            }
            if worktree.stage == Stage::SettingUp {
                self.check_setup(&worktree)?;
            }
            if !worktree.is_named && !matches!(worktree.stage, Stage::Making | Stage::Removing) {
                self.name_branch(&worktree)?;
            }
        }
        Ok(())
    }

    /// Starts the setup command.
    fn set_up(&self, worktree: &StoredWorktree) -> rusqlite::Result<()> {
        let context = &self.worktrees.context;
        let settings = context.profiles.settings.current();
        let Some(command) = setup_command(&settings, &worktree.repo) else {
            return self.settle(worktree, Ok(()));
        };
        if !is_there(worktree) {
            let brought_back = {
                let _holding_off = context.upgrader.hold_off();
                self.worktrees.bring_back(None, Path::new(&worktree.path))
            };
            return match brought_back {
                // Its setup is due again, which has the supervisor look again.
                Ok(()) => Ok(()),
                Err(_) if self.worktrees.requests().is_stopping() => Ok(()),
                Err(reason) => self.settle(worktree, Err(reason)),
            };
        }
        let (project, thread_id) = context.database.read(|connection| {
            let project = db_projects::by_path(connection, &worktree.repo)?;
            // Only an open, unarchived Thread has setup Tabs.
            let thread_id = match (&project, &worktree.setup_thread_id) {
                (Some(project), Some(thread_id))
                    if db_threads::metadata(connection, thread_id)?
                        .is_some_and(|meta| meta.archived_at.is_none()) =>
                {
                    open_items::thread_layout(connection, &project.id, thread_id)?
                        .map(|_| thread_id.clone())
                }
                _ => None,
            };
            Ok((project, thread_id))
        })?;
        let Some(project) = project else {
            let reason = "its Project was removed".to_owned();
            return self.settle(worktree, Err(reason));
        };
        let mut spawned = self.terminals.spawn_worktree_setup(SpawnWorktreeSetup {
            project_id: project.id.clone(),
            thread_id: thread_id.clone(),
            worktree_id: Some(worktree.id),
            cwd: PathBuf::from(&worktree.path),
            command: command.clone(),
            on_exit: TerminalOnExit::Keep,
            tab_name: Some(SETUP_TAB.to_owned()),
            size: None,
            on_ended: None,
        });
        // If `setup_thread_id` was archived or deleted concurrently while spawning, retry without
        // attaching to a Thread (only while the Worktree is still in `SetupDue`) so a shared
        // Worktree does not spuriously fail setup or leak a duplicate setup Terminal.
        let thread_unavailable = matches!(
            &spawned,
            Err(err)
                if err.code == ErrorCode::UnknownThread
                    || (err.code == ErrorCode::TerminalSpawnFailed
                        && err.message == ARCHIVED_THREAD_REFUSAL)
        );
        if thread_unavailable
            && thread_id.is_some()
            && context.database.read(|connection| {
                Ok(db_worktrees::get(connection, worktree.id)?
                    .is_some_and(|wt| wt.stage == Stage::SetupDue))
            })?
        {
            spawned = self.terminals.spawn_worktree_setup(SpawnWorktreeSetup {
                project_id: project.id,
                thread_id: None,
                worktree_id: Some(worktree.id),
                cwd: PathBuf::from(&worktree.path),
                command,
                on_exit: TerminalOnExit::Keep,
                tab_name: Some(SETUP_TAB.to_owned()),
                size: None,
                on_ended: None,
            });
        }
        match spawned {
            Ok(_) => Ok(()),
            Err(error) => self.settle(worktree, Err(error.message)),
        }
    }

    /// Goes on once the setup command has ended.
    fn check_setup(&self, worktree: &StoredWorktree) -> rusqlite::Result<()> {
        let Some(terminal_id) = &worktree.setup_terminal_id else {
            return Ok(());
        };
        let database = &self.worktrees.context.database;
        let terminal = database.read(|connection| db_terminals::get(connection, terminal_id))?;
        let result = match terminal.map(|terminal| terminal.state) {
            Some(TerminalState::Ended {
                reason: TerminalEndReason::Exited { code: 0 },
            }) => Ok(()),
            Some(TerminalState::Ended { reason }) => Err(describe(&reason)),
            Some(_) => return Ok(()),
            None => Err("its Terminal was closed".to_owned()),
        };
        self.settle(worktree, result)
    }

    /// Records how the setup went, and has the Threads go on or wait for the user.
    fn settle(
        &self,
        worktree: &StoredWorktree,
        result: Result<(), String>,
    ) -> rusqlite::Result<()> {
        let context = &self.worktrees.context;
        let (now, profiles) = ((context.clock)(), context.profiles.current());
        let (id, stage) = (worktree.id, worktree.stage);
        let terminal_id = worktree.setup_terminal_id.clone();
        context.database.write(move |tx| {
            // Its directory can have gone meanwhile, and have been made again. Then this is about
            // the setup of the one before.
            let is_current = db_worktrees::get(tx, id)?.is_some_and(|current| {
                (current.stage, current.setup_terminal_id) == (stage, terminal_id)
            });
            if !is_current {
                return Ok(());
            }
            let Err(reason) = result else {
                return set_stage(tx, id, Stage::Ready, &profiles, now);
            };
            let text = format!("The Worktree's setup command failed: {reason}");
            for thread_id in db_worktrees::threads_in(tx, id)? {
                threads::add_notice(tx, &thread_id, NoticeLevel::Error, &text, now)?;
            }
            set_stage(tx, id, Stage::SetupFailed, &profiles, now)
        })
    }

    /// Renames the branch after the title of the Worktree's Thread, once that has one. The
    /// directory keeps its name, because programs run in it.
    fn name_branch(&self, worktree: &StoredWorktree) -> rusqlite::Result<()> {
        let context = &self.worktrees.context;
        let title = context
            .database
            .read(|connection| db_worktrees::title(connection, worktree.id))?;
        let Some(slug) = title.as_deref().and_then(slug) else {
            return Ok(());
        };
        let settings = context.profiles.settings.current();
        let settings = settings.for_project::<sections::Worktree>(&worktree.repo);
        let old = &worktree.branch;
        let branch = {
            let _holding_off = context.upgrader.hold_off();
            self.worktrees.with_git(&worktree.repo, |git| {
                let Head::Branch(current) = git.head_at(Path::new(&worktree.path))? else {
                    return None;
                };
                // The agent chose another one, or others know it by this name.
                if current != *old || git.is_pushed(old) {
                    return Some(current);
                }
                let new = (0..NAME_ATTEMPTS)
                    .filter_map(|_| branch_name(&settings.branch_prefix, Some(&slug)))
                    .find(|name| !git.has_branch(name))?;
                git.rename_branch(old, &new)
                    .inspect_err(|reason| {
                        tracing::warn!(branch = old, reason, "cannot rename a Worktree's branch");
                    })
                    .ok()
                    .map(|()| new)
            })
        };
        let (Some(branch), id) = (branch, worktree.id) else {
            return Ok(());
        };
        context
            .database
            .write(move |tx| db_worktrees::set_branch(tx, id, &branch, true))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;
    use crate::lock::InstanceLock;
    use crate::settings::files::SettingsFiles;
    use crate::settings::watch::Watcher as SettingsWatcher;

    #[test]
    fn an_unused_worktree_is_not_discarded_during_an_upgrade() {
        let dir = std::env::temp_dir().join(format!("sr-discard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo")).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let (repo, path) = (dir.join("repo"), dir.join("worktree"));
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=Stead",
                    "-c",
                    "user.email=test@stead.example",
                ])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init"]);
        git(&["commit", "--allow-empty", "-m", "init"]);
        git(&["worktree", "add", "-b", "unused", path.to_str().unwrap()]);

        let now = || Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
        let database = Database::open(
            &dir.join("db.sqlite"),
            &dir.join("progress"),
            crate::database::MIGRATIONS,
            now(),
            |_| (),
        )
        .unwrap();
        let database = Arc::new(database);
        let (stored_repo, stored_path) = (
            repo.to_str().unwrap().to_owned(),
            path.to_str().unwrap().to_owned(),
        );
        database
            .write(move |tx| db_worktrees::insert(tx, &stored_repo, &stored_path, "unused", false))
            .unwrap();
        let settings = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.toml"),
            crate::settings::registry(),
        ));
        let watcher = SettingsWatcher::start(Arc::clone(&settings), |_| ()).unwrap();
        let lock = InstanceLock::acquire(&dir.join("lock")).unwrap();
        let upgrader = Arc::new(Upgrader::new(lock));
        let context = Context {
            database: Arc::clone(&database),
            clock: Arc::new(now),
            paths: Paths::resolve(|_| Some(dir.clone().into()), 1000, &dir).unwrap(),
            profiles: ProfileSource {
                settings: watcher.settings().clone(),
                files: settings,
                variables: Arc::new(|_| None),
            },
            upgrader: Arc::clone(&upgrader),
            requests: Arc::default(),
        };

        upgrader
            .assert_waits_for_an_upgrade(|| Worktrees::new(context).map(drop))
            .unwrap();

        assert!(!path.exists());
        assert_eq!(database.read(db_worktrees::all).unwrap().len(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_slug_is_words_of_plain_letters_and_digits() {
        for (text, expected) in [
            ("Fix the login page!", Some("fix-the-login-page")),
            ("feature/ABC-12", Some("feature-abc-12")),
            ("  -- ", None),
            ("修复登录", None),
            (
                "A title that goes on and on until nobody wants to read it",
                Some("a-title-that-goes-on-and-on-until-nobody"),
            ),
            (
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            ),
        ] {
            assert_eq!(slug(text).as_deref(), expected, "{text}");
        }
    }

    #[test]
    fn a_prefix_can_have_slashes_around_it_or_be_blank() {
        for (prefix, expected) in [
            ("stead", "stead/fix-"),
            ("/me/x/", "me/x/fix-"),
            (" ", "fix-"),
        ] {
            let name = branch_name(prefix, Some("fix")).unwrap();
            assert!(name.starts_with(expected), "{name}");
            assert_eq!(name.len(), expected.len() + 4);
        }
    }

    #[test]
    fn bring_back_waits_for_cleaning_guard_and_refuses_removing_stage() {
        let dir = std::env::temp_dir().join(format!("sr-cleaning-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo")).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let (repo, path) = (dir.join("repo"), dir.join("worktree"));
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=Stead",
                    "-c",
                    "user.email=test@stead.example",
                ])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init"]);
        git(&["commit", "--allow-empty", "-m", "init"]);
        git(&["worktree", "add", "-b", "feat", path.to_str().unwrap()]);

        let now = || Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
        let database = Arc::new(
            Database::open(
                &dir.join("db.sqlite"),
                &dir.join("progress"),
                crate::database::MIGRATIONS,
                now(),
                |_| (),
            )
            .unwrap(),
        );
        let (stored_repo, stored_path) = (
            repo.to_str().unwrap().to_owned(),
            path.to_str().unwrap().to_owned(),
        );
        let wt_id = database
            .write(move |tx| {
                let id = db_worktrees::insert(tx, &stored_repo, &stored_path, "feat", true)?;
                db_worktrees::set_stage(tx, id, Stage::Ready)?;
                Ok(id)
            })
            .unwrap();
        let settings = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.toml"),
            crate::settings::registry(),
        ));
        let watcher = SettingsWatcher::start(Arc::clone(&settings), |_| ()).unwrap();
        let lock = InstanceLock::acquire(&dir.join("lock")).unwrap();
        let upgrader = Arc::new(Upgrader::new(lock));
        let worktrees = Arc::new(
            Worktrees::new(Context {
                database: Arc::clone(&database),
                clock: Arc::new(now),
                paths: Paths::resolve(|_| Some(dir.clone().into()), 1000, &dir).unwrap(),
                profiles: ProfileSource {
                    settings: watcher.settings().clone(),
                    files: settings,
                    variables: Arc::new(|_| None),
                },
                upgrader,
                requests: Arc::default(),
            })
            .unwrap(),
        );

        // Hold `bringing_back` + `mark_cleaning(wt_id)` and verify `bring_back` does NOT bypass
        // via its lock-free fast path even though the directory is on disk and `Stage::Ready`.
        let bringing_back = worktrees.bringing_back.lock().unwrap();
        let cleaning = worktrees.mark_cleaning(wt_id);
        let (done_tx, done_rx) = mpsc::channel();
        let worker_worktrees = Arc::clone(&worktrees);
        let worker_path = path.clone();
        let worker = thread::spawn(move || {
            let result = worker_worktrees.bring_back(None, &worker_path);
            let _ = done_tx.send(result);
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "bring_back must wait on bringing_back while cleaning_worktree is set"
        );
        drop(cleaning);
        drop(bringing_back);
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(())
        );
        worker.join().unwrap();

        // Once marked `Stage::Removing`, `bring_back` refuses immediately.
        database
            .write(move |tx| db_worktrees::mark_removing(tx, wt_id))
            .unwrap();
        let err = worktrees.bring_back(None, &path).unwrap_err();
        assert!(err.contains("is being removed"), "{err}");

        fs::remove_dir_all(&dir).unwrap();
    }
}
