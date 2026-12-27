//! Keeps every Thread's links up to date with the forge.
//!
//! It looks for the pull requests of a Thread's branch, and at everything the Thread is linked to:
//!
//! - every [`ACTIVE_INTERVAL`] while the Thread is active or in a View;
//! - every [`IDLE_INTERVAL`] otherwise;
//! - never once the Thread is archived and its pull requests have closed.
//!
//! A Thread that gets another branch or another link doesn't wait for that. Intervals go by
//! Steady's clock, and nothing about them outlives Steady: it looks at every Thread when it starts.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use stead_protocol::Timestamp;
use stead_protocol::thread_log::ThreadId;

use super::github::GitHub;
use super::{Forge, ForgeError, Item, LinkKind, Reference, Repository};
use crate::connections::Clock;
use crate::database::Database;
use crate::database::links::{self, BranchNews, News, Target};
use crate::profile::Variables;
use crate::projects::git;
use crate::settings::sections::Archive;
use crate::settings::watch::LiveSettings;
use crate::upgrade::Upgrader;
use crate::view_activity::ViewActivityTracker;

/// How often it looks at a Thread that is active or in a View.
pub const ACTIVE_INTERVAL: Duration = Duration::from_secs(60);

/// How often it looks at any other Thread.
pub const IDLE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// How long a closed pull request is still found by its branch.
const RECENT: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// How long an answer does for other Threads too, such as those in one checkout.
const SHARED: Duration = Duration::from_secs(10);

/// How often it reads the clock, which can be set while it waits.
const TICK: Duration = Duration::from_secs(1);

/// Tells the [`Monitor`] what may be news to it.
#[derive(Clone)]
pub struct Notifier(Sender<()>);

impl Notifier {
    /// The Environment index changed, which has the Threads' states, branches and links. It never
    /// blocks.
    pub fn index_changed(&self) {
        let _ = self.0.send(());
    }
}

/// What the [`Notifier`] tells. The [`Monitor`] takes it.
pub struct Notifications(Receiver<()>);

/// A [`Notifier`], and what it tells.
pub fn notifier() -> (Notifier, Notifications) {
    let (sender, receiver) = mpsc::channel();
    (Notifier(sender), Notifications(receiver))
}

/// What the [`Monitor`] reaches Steady through.
pub struct Context {
    /// The database.
    pub database: Arc<Database>,
    /// Tells the time.
    pub clock: Clock,
    /// The settings that apply.
    pub settings: LiveSettings,
    /// Steady's environment, for the login.
    pub variables: Variables,
    /// Tells which Threads are in a View.
    pub view_activity: Arc<ViewActivityTracker>,
    /// Held off while another program starts.
    pub upgrader: Arc<Upgrader>,
    /// The base URL of GitHub's API.
    pub github_api: String,
}

/// The thread that keeps the links up to date. Dropping it ends it, after the request that it is
/// waiting for.
pub struct Monitor {
    wake: Sender<()>,
    is_stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Starts it.
    pub fn start(
        context: Context,
        notifier: &Notifier,
        notifications: Notifications,
    ) -> io::Result<Self> {
        let views = notifier.0.clone();
        context.view_activity.on_change(move || {
            let _ = views.send(());
        });
        let is_stopping = Arc::new(AtomicBool::new(false));
        let github = GitHub::new(
            &context.github_api,
            Arc::clone(&context.clock),
            Arc::clone(&context.variables),
            Arc::clone(&context.upgrader),
            Arc::clone(&is_stopping),
        );
        let mut state = State {
            forge: Box::new(github),
            is_stopping: Arc::clone(&is_stopping),
            looks: BTreeMap::new(),
            branches: Shared::default(),
            items: Shared::default(),
            had_login: true,
            context,
        };
        let thread = thread::Builder::new()
            .name("steady-forge".to_owned())
            .spawn(move || state.run(&notifications.0))?;
        Ok(Self {
            wake: notifier.0.clone(),
            is_stopping,
            thread: Some(thread),
        })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.is_stopping.store(true, Ordering::SeqCst);
        let _ = self.wake.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The last look at a Thread.
struct Look {
    at: Timestamp,
    branch: Option<String>,
    newest_link: i64,
    /// Whether the Thread has been active since. Its last Turn may have opened a pull request.
    was_active: bool,
}

struct State {
    context: Context,
    forge: Box<dyn Forge>,
    is_stopping: Arc<AtomicBool>,
    looks: BTreeMap<ThreadId, Look>,
    /// The pull requests from each branch: its repository, the owner of its head, and its name.
    branches: Shared<(Repository, String, String), Vec<Reference>>,
    items: Shared<Reference, Item>,
    /// Whether there was a login the last time, to say only once that there is none.
    had_login: bool,
}

impl State {
    fn run(&mut self, inbox: &Receiver<()>) {
        loop {
            let from = (self.context.clock)();
            let next = self.look_at_due();
            // The next look is due, unless something changes first.
            loop {
                if self.is_stopping.load(Ordering::SeqCst) {
                    return;
                }
                match inbox.recv_timeout(TICK) {
                    Ok(()) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let now = (self.context.clock)();
                if now < from || next.is_some_and(|next| next <= now) {
                    break;
                }
            }
            // One look takes in everything that has changed.
            while inbox.try_recv().is_ok() {}
        }
    }

    /// Looks at every Thread that is due, and returns when the next one is.
    fn look_at_due(&mut self) -> Option<Timestamp> {
        loop {
            // Read before the Threads, so that a look is never dated later than what it saw of
            // them. A Turn that ends meanwhile would otherwise get its last look dated too late.
            let now = (self.context.clock)();
            let targets = match self.context.database.read(links::targets) {
                Ok(targets) => targets,
                Err(error) => {
                    tracing::error!(%error, "cannot read which Threads have links");
                    return None;
                }
            };
            let viewed = self.context.view_activity.viewed_threads();
            let ids: BTreeSet<_> = targets.iter().map(|target| &target.thread_id).collect();
            self.looks.retain(|thread_id, _| ids.contains(thread_id));
            let mut dues = Vec::new();
            for target in &targets {
                let is_watched = target.is_active || viewed.contains(&target.thread_id);
                if let Some(due) = self.due(target, is_watched, now) {
                    dues.push((due, is_watched, target));
                }
            }
            // Of those that are due since the same time, such as all of them at the start, what
            // somebody waits for goes first. Nothing goes before what is due for longer, or slow
            // answers could keep the idle Threads waiting for good.
            let next = dues
                .iter()
                .min_by_key(|(due, is_watched, _)| (*due, Reverse(*is_watched)));
            match next {
                Some((due, _, target))
                    if *due <= now && !self.is_stopping.load(Ordering::SeqCst) =>
                {
                    self.look_at(target, now);
                }
                Some((due, ..)) => return Some(*due),
                None => return None,
            }
        }
    }

    /// When to look at `target`, if at all.
    fn due(&mut self, target: &Target, is_watched: bool, now: Timestamp) -> Option<Timestamp> {
        if target.is_over {
            return None;
        }
        let Some(look) = self.looks.get_mut(&target.thread_id) else {
            return Some(now);
        };
        look.was_active |= target.is_active;
        // The clock can have been set back.
        if look.branch != target.branch || look.newest_link < target.newest_link || now < look.at {
            return Some(now);
        }
        let interval = if is_watched || look.was_active {
            ACTIVE_INTERVAL
        } else {
            IDLE_INTERVAL
        };
        Some(after(look.at, interval))
    }

    fn look_at(&mut self, target: &Target, now: Timestamp) {
        let look = Look {
            at: now,
            branch: target.branch.clone(),
            newest_link: target.newest_link,
            was_active: target.is_active,
        };
        self.looks.insert(target.thread_id.clone(), look);
        let thread_id = target.thread_id.clone();
        let links = self
            .context
            .database
            .read(|connection| links::of_thread(connection, &thread_id));
        let linked = match links {
            Ok(links) => links.into_iter().map(|link| link.reference),
            Err(error) => {
                tracing::error!(%thread_id, %error, "cannot read a Thread's links");
                return;
            }
        };
        let branch = self.branch_news(target, now);
        let found = branch
            .iter()
            .flat_map(|branch| branch.pull_requests.clone());
        let references: BTreeSet<Reference> = linked.chain(found).collect();
        let items = references.into_iter().filter_map(|reference| {
            let item = self.item(&reference, now)?;
            Some((reference, item))
        });
        let news = News {
            items: items.collect(),
            branch,
        };
        let settings = self.context.settings.current();
        let archive: &Archive = match &target.project_path {
            Some(path) => settings.for_project(path),
            None => settings.get(),
        };
        let archives_on_close = archive.on_pr_close;
        let now = (self.context.clock)();
        let recorded = self
            .context
            .database
            .write(move |tx| links::record(tx, &thread_id, news, archives_on_close, now));
        if let Err(error) = recorded {
            tracing::error!(thread_id = %target.thread_id, %error, "cannot record a Thread's links");
        }
    }

    /// The pull requests from the branch that `target` is on, unless the forge doesn't say.
    fn branch_news(&mut self, target: &Target, now: Timestamp) -> Option<BranchNews> {
        let mut news = BranchNews {
            name: target.branch.clone(),
            pull_requests: Vec::new(),
        };
        let Some(branch) = &target.branch else {
            return Some(news);
        };
        let upgrader = Some(&*self.context.upgrader);
        let remotes = git::branch_remotes(Path::new(&target.cwd), branch, upgrader)
            .inspect_err(|error| tracing::debug!(cwd = target.cwd, %error, "cannot read remotes"))
            .ok()?;
        let on_github = |url: &String| Repository::from_remote(url);
        let Some(base) = remotes.base.as_ref().and_then(on_github) else {
            return Some(news);
        };
        let heads = remotes.heads.iter().filter_map(on_github);
        let owners: BTreeSet<String> = heads.map(|head| head.owner().to_owned()).collect();
        for owner in owners {
            let forge = &self.forge;
            let key = (base.clone(), owner, branch.clone());
            let found = self.branches.get(key, now, |(base, owner, branch)| {
                let found = forge.pull_requests_from(base, owner, branch)?;
                // A branch that got its name again has old pull requests that aren't its own.
                let mut kept: Vec<_> = found.iter().filter(|it| it.is_open()).collect();
                if kept.is_empty() {
                    let is_recent = |at: Timestamp| after(at, RECENT) > now;
                    kept.extend(
                        found
                            .iter()
                            .filter(|it| it.closed_at.is_some_and(is_recent))
                            .max_by_key(|it| it.closed_at),
                    );
                }
                let kept = kept.into_iter().map(|it| Reference {
                    repository: base.clone(),
                    kind: LinkKind::PullRequest,
                    number: it.number,
                });
                Ok(kept.collect())
            });
            news.pull_requests.extend(self.heard(found)?);
        }
        Some(news)
    }

    /// What `reference` leads to, unless the forge doesn't say.
    fn item(&mut self, reference: &Reference, now: Timestamp) -> Option<Item> {
        let forge = &self.forge;
        let item = self.items.get(reference.clone(), now, |reference| {
            let Reference {
                repository,
                kind,
                number,
            } = reference;
            let item = match kind {
                LinkKind::PullRequest => forge
                    .pull_request(repository, *number)
                    .map(Item::PullRequest),
                LinkKind::Issue => forge.issue(repository, *number).map(Item::Issue),
            };
            match item {
                Err(error) if error.is_missing() => Ok(Item::Missing),
                item => item,
            }
        });
        self.heard(item)
    }

    /// What the forge answered. Without an answer, everything stays as it is until the next look.
    fn heard<T>(&mut self, answer: Result<T, ForgeError>) -> Option<T> {
        match answer {
            Ok(answer) => {
                self.had_login = true;
                Some(answer)
            }
            Err(error @ ForgeError::NoLogin) => {
                if self.had_login {
                    tracing::warn!(%error, "pull requests and issues aren't followed");
                }
                self.had_login = false;
                None
            }
            Err(error) => {
                tracing::debug!(%error, "the forge didn't answer");
                None
            }
        }
    }
}

/// The time that is `interval` after `at`.
fn after(at: Timestamp, interval: Duration) -> Timestamp {
    let interval = i64::try_from(interval.as_millis()).expect("an interval is short");
    Timestamp::from_unix_millis(at.unix_millis() + interval).unwrap_or(at)
}

/// Answers that do for a [moment](SHARED), for each Thread that asks the same.
struct Shared<K, V>(HashMap<K, (Timestamp, Result<V, ForgeError>)>);

impl<K, V> Default for Shared<K, V> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Eq + Hash, V: Clone> Shared<K, V> {
    fn get(
        &mut self,
        key: K,
        now: Timestamp,
        ask: impl FnOnce(&K) -> Result<V, ForgeError>,
    ) -> Result<V, ForgeError> {
        self.0
            .retain(|_, (at, _)| *at <= now && now < after(*at, SHARED));
        if let Some((_, answer)) = self.0.get(&key) {
            return answer.clone();
        }
        let answer = ask(&key);
        self.0.insert(key, (now, answer.clone()));
        answer
    }
}
