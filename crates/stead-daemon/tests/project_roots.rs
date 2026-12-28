//! Project roots: Seam 4 tests on real temp directory trees and Seam 1 tests through
//! `stead-client` against a real Steady.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use common::{Home, next_event, outcome, wait_for};
use notify::event::{AccessKind, CreateKind, Flag};
use notify::{
    Config, ErrorKind, Event, EventHandler, EventKind, PathOp, RecursiveMode, UpdatePathsError,
    Watcher, WatcherKind,
};
use stead_client::{Client, ClientEvent};
use stead_daemon::database::{Database, MIGRATIONS, projects as db_projects};
use stead_daemon::lock::InstanceLock;
use stead_daemon::profile::ProfileSource;
use stead_daemon::projects::Monitor;
use stead_daemon::projects::roots::{MAX_DEPTH, scan_root};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_daemon::settings;
use stead_daemon::settings::files::SettingsFiles;
use stead_daemon::settings::watch::Watcher as SettingsWatcher;
use stead_daemon::upgrade::Upgrader;
use stead_protocol::Timestamp;
use stead_protocol::environment_index::{IndexChange, IndexRecords};
use stead_protocol::project::{PROJECT_RECORD_KIND, Project};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::thread::Thread;

/// A scratch directory of real git repositories that cleans up on drop.
struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "sr-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        Self { root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn mkdir(&self, rel: &str) -> PathBuf {
        let dir = self.path(rel);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn init_repo(&self, rel: &str) -> PathBuf {
        let dir = self.path(rel);
        fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init"]);
        run_git(&dir, &["config", "user.email", "test@stead.example"]);
        run_git(&dir, &["config", "user.name", "Stead Test"]);
        fs::write(dir.join("README.md"), "# test\n").unwrap();
        run_git(&dir, &["add", "README.md"]);
        run_git(&dir, &["commit", "-m", "init"]);
        fs::canonicalize(&dir).unwrap()
    }

    fn add_worktree(&self, repo: &Path, rel: &str, branch: &str) -> PathBuf {
        let dir = self.path(rel);
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        run_git(
            repo,
            &["worktree", "add", "-b", branch, dir.to_str().unwrap()],
        );
        fs::canonicalize(&dir).unwrap()
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn scan_root_enforces_depth_bounds_and_caps_at_three() {
    let tree = TempTree::new();
    let root = tree.mkdir("root");
    let d1 = tree.init_repo("root/d1");
    let d2 = tree.init_repo("root/g1/d2");
    let d3 = tree.init_repo("root/g1/g2/d3");
    let _d4 = tree.init_repo("root/g1/g2/g3/d4");

    assert_eq!(MAX_DEPTH, 3);
    assert_eq!(scan_root(&root, 1, &[]).repos, vec![d1.clone()]);
    assert_eq!(scan_root(&root, 2, &[]).repos, vec![d1.clone(), d2.clone()]);
    assert_eq!(
        scan_root(&root, 3, &[]).repos,
        vec![d1.clone(), d2.clone(), d3.clone()]
    );
    // Depths beyond 3 are capped at 3; depth 0 defaults/clamps to 1.
    assert_eq!(scan_root(&root, 5, &[]).repos, vec![d1.clone(), d2, d3]);
    assert_eq!(scan_root(&root, 0, &[]).repos, vec![d1]);
}

#[test]
fn scan_root_skips_git_files_dot_dirs_nested_repos_and_symlinks() {
    let tree = TempTree::new();
    let root = tree.mkdir("root");
    let outside = tree.init_repo("outside-repo");

    // Regular git repo (with a nested repo inside it that must NOT be discovered).
    let main_repo = tree.init_repo("root/main");
    let _nested = tree.init_repo("root/main/nested");

    // Linked worktree (`.git` file), plus a nested repo inside it that must NOT be discovered.
    let wt = tree.add_worktree(&outside, "root/linked-wt", "wt-branch");
    assert!(wt.join(".git").is_file());
    let _nested_in_wt = tree.init_repo("root/linked-wt/subrepo");

    // Standalone `.git` file (as a submodule has).
    let sub_like = tree.mkdir("root/submodule-like");
    fs::write(sub_like.join(".git"), "gitdir: /nowhere\n").unwrap();

    // Dot-directories: directly a repo and holding a repo inside.
    let _dot_repo = tree.init_repo("root/.hidden-repo");
    let _inside_dot = tree.init_repo("root/.hidden/inside");

    // Symlink to a repo outside the root.
    symlink(&outside, root.join("symlinked-repo")).unwrap();

    // Plain non-repo directory (must be watched, not reported as a repo).
    let plain = tree.mkdir("root/plain");

    let scan = scan_root(&root, 3, &[]);
    assert_eq!(scan.repos, vec![main_repo.clone()]);
    assert_eq!(scan.watch_dirs, BTreeSet::from([root.clone(), plain]));
    assert!(!scan.watch_dirs.contains(&main_repo));
    assert!(!scan.watch_dirs.contains(&wt));
}

#[test]
fn scan_root_applies_relative_path_and_glob_excludes() {
    let tree = TempTree::new();
    let root = tree.mkdir("root");
    let kept_top = tree.init_repo("root/kept");
    let _excluded_top = tree.init_repo("root/old");
    let _excluded_under_top = tree.init_repo("root/old-dir/nested");
    let _excluded_glob_prefix = tree.init_repo("root/tmp-scratch");
    let _excluded_vendor = tree.init_repo("root/acme/vendor");
    let kept_acme = tree.init_repo("root/acme/app");
    let _excluded_exact_nested = tree.init_repo("root/acme/skip-me");
    let _excluded_deep = tree.init_repo("root/a/b/scratch");
    let _excluded_shallow_deepglob = tree.init_repo("root/scratch");
    let kept_deep = tree.init_repo("root/a/b/real");

    let excludes: Vec<String> = [
        "old",
        "old-dir/",
        "tmp-*",
        "*/vendor",
        "acme/skip-me",
        "**/scratch",
        "[unclosed-glob",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let scan = scan_root(&root, 3, &excludes);
    assert_eq!(scan.repos, vec![kept_deep, kept_acme, kept_top]);
    assert!(!scan.watch_dirs.contains(&root.join("old-dir")));
    assert!(!scan.watch_dirs.contains(&root.join("acme/vendor")));
}

/// A silent `notify::Watcher` that records watch/unwatch calls and delivers only events
/// explicitly injected by the test.
struct RecordingWatcher {
    watched: Arc<Mutex<Vec<PathBuf>>>,
    unwatched: Arc<Mutex<Vec<PathBuf>>>,
}

impl Watcher for RecordingWatcher {
    fn new<F: EventHandler>(_event_handler: F, _config: Config) -> notify::Result<Self> {
        unreachable!("constructed directly in tests")
    }

    fn watch(&mut self, path: &Path, _recursive_mode: RecursiveMode) -> notify::Result<()> {
        self.watched.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.unwatched.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }

    fn kind() -> WatcherKind {
        WatcherKind::NullWatcher
    }
}

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn write_settings(home: &Home, text: &str) {
    let path = home.paths().settings();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text).unwrap();
    fs::rename(&tmp, &path).unwrap();
}

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let id = client.request(body);
    match outcome(client, id) {
        Outcome::Result(body) => body,
        Outcome::Error(error) => panic!("unexpected error: {error:?}"),
    }
}

fn error(client: &Client, body: RequestBody) -> RequestError {
    let id = client.request(body);
    match outcome(client, id) {
        Outcome::Error(error) => error,
        Outcome::Result(body) => panic!("expected error, got {body:?}"),
    }
}

fn list_projects(client: &Client) -> Vec<Project> {
    let ResponseBody::ProjectList { projects } = result(client, RequestBody::ProjectList) else {
        panic!("expected ProjectList");
    };
    projects
}

fn list_threads(client: &Client) -> Vec<Thread> {
    let ResponseBody::ThreadList { threads } = result(client, RequestBody::ThreadList) else {
        panic!("expected ThreadList");
    };
    threads
}

fn create_thread(client: &Client, cwd: &Path) -> Thread {
    let ResponseBody::ThreadCreated { thread } = result(
        client,
        RequestBody::ThreadCreate {
            cwd: cwd.to_str().unwrap().to_owned(),
            title: None,
            options: Default::default(),
            workspace: None,
        },
    ) else {
        panic!("expected ThreadCreated");
    };
    *thread
}

fn subscribe_index(client: &Client) -> IndexRecords {
    client.subscribe_environment_index();
    loop {
        if let ClientEvent::EnvironmentIndexSnapshot { records, .. } = next_event(client) {
            return records;
        }
    }
}

fn next_project_change(client: &Client) -> IndexChange {
    loop {
        if let ClientEvent::EnvironmentIndexChange { change, .. } = next_event(client) {
            let is_project = match &change {
                IndexChange::Upsert { record } => record.kind == PROJECT_RECORD_KIND,
                IndexChange::Delete { kind, .. } => kind == PROJECT_RECORD_KIND,
            };
            if is_project {
                return change;
            }
        }
    }
}

struct MonitorHarness {
    _monitor: Monitor,
    inject_tx: mpsc::Sender<notify::Result<Event>>,
    _settings_watcher: SettingsWatcher,
    database: Arc<Database>,
    home: Home,
}

fn start_monitor_with_watcher<W: Watcher + Send + 'static>(
    settings_text: &str,
    watcher: W,
) -> MonitorHarness {
    let home = Home::new();
    let paths = home.paths();
    paths.prepare().unwrap();
    write_settings(&home, settings_text);

    let database = Arc::new(
        Database::open(
            &paths.database(),
            &paths.progress_note(),
            MIGRATIONS,
            Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
            |_| (),
        )
        .unwrap(),
    );
    let settings_files = Arc::new(SettingsFiles::new(
        paths.settings(),
        paths.secrets(),
        settings::registry(),
    ));
    let settings_watcher = SettingsWatcher::start(Arc::clone(&settings_files), |_| ()).unwrap();
    let profiles = ProfileSource {
        settings: settings_watcher.settings().clone(),
        files: Arc::clone(&settings_files),
        variables: home.variables(),
    };
    let clock = home.options().clock;
    let lock = InstanceLock::acquire(&paths.lock()).unwrap();
    let (inject_tx, inject_rx) = mpsc::channel::<notify::Result<Event>>();

    let monitor = Monitor::start_with_watcher(
        Arc::clone(&database),
        clock,
        profiles,
        settings_watcher.reloader(),
        Arc::default(),
        Arc::new(Upgrader::new(lock)),
        move |mut handler| {
            thread::spawn(move || {
                while let Ok(event) = inject_rx.recv() {
                    handler(event);
                }
            });
            Ok(watcher)
        },
    )
    .unwrap();

    MonitorHarness {
        _monitor: monitor,
        inject_tx,
        _settings_watcher: settings_watcher,
        database,
        home,
    }
}

/// Harness wrapping a [`Monitor`] backed by [`RecordingWatcher`] for deterministic event injection.
struct RecordingMonitor {
    _monitor: Monitor,
    inject_tx: mpsc::Sender<notify::Result<Event>>,
    _settings_watcher: SettingsWatcher,
    database: Arc<Database>,
    watched: Arc<Mutex<Vec<PathBuf>>>,
    unwatched: Arc<Mutex<Vec<PathBuf>>>,
    _home: Home,
}

fn start_recording_monitor(settings_text: &str) -> RecordingMonitor {
    let watched = Arc::new(Mutex::new(Vec::new()));
    let unwatched = Arc::new(Mutex::new(Vec::new()));
    let harness = start_monitor_with_watcher(
        settings_text,
        RecordingWatcher {
            watched: Arc::clone(&watched),
            unwatched: Arc::clone(&unwatched),
        },
    );

    RecordingMonitor {
        _monitor: harness._monitor,
        inject_tx: harness.inject_tx,
        _settings_watcher: harness._settings_watcher,
        database: harness.database,
        watched,
        unwatched,
        _home: harness.home,
    }
}

#[test]
fn watch_overflow_and_errors_trigger_full_rescan_and_rebuild_watches() {
    let tree = TempTree::new();
    let root = tree.mkdir("root");
    let initial = tree.init_repo("root/initial");
    let plain = tree.mkdir("root/plain");

    let harness = start_recording_monitor(&format!(
        "[[projects.roots]]\npath = {:?}\ndepth = 2\n",
        root
    ));
    let database = &harness.database;
    let watched = &harness.watched;
    let unwatched = &harness.unwatched;
    let inject_tx = &harness.inject_tx;

    // Initial synchronous scan discovered `initial` and watched `root` + `plain`, not `initial`.
    let initial_projects = database.read(db_projects::all).unwrap();
    assert_eq!(initial_projects.len(), 1);
    assert_eq!(initial_projects[0].path, initial.to_str().unwrap());
    assert!(initial_projects[0].found_by_root);
    {
        let initial_watches = watched.lock().unwrap();
        assert!(initial_watches.contains(&root));
        assert!(initial_watches.contains(&plain));
        assert!(!initial_watches.contains(&initial));
    }

    // Create a repo silently (NullWatcher emits no events): not discovered yet.
    let after_overflow = tree.init_repo("root/after-overflow");
    thread::sleep(Duration::from_millis(150));
    assert_eq!(database.read(db_projects::all).unwrap().len(), 1);

    // Inject `Flag::Rescan` (overflow): triggers full rescan and rebuilds watches.
    let watches_before_overflow = watched.lock().unwrap().len();
    inject_tx
        .send(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)))
        .unwrap();
    wait_for("overflow rescan to discover new repo", || {
        let all = database.read(db_projects::all).unwrap();
        all.iter()
            .find(|p| p.path == after_overflow.to_str().unwrap())
            .cloned()
    });
    assert!(
        watched.lock().unwrap().len() > watches_before_overflow,
        "overflow rescan should rebuild watches"
    );
    assert!(!unwatched.lock().unwrap().is_empty());

    // Create another repo silently and inject a watch error: triggers full rescan too.
    let after_error = tree.init_repo("root/plain/after-error");
    thread::sleep(Duration::from_millis(150));
    assert!(
        database
            .read(|c| db_projects::by_path(c, after_error.to_str().unwrap()))
            .unwrap()
            .is_none()
    );
    inject_tx
        .send(Err(notify::Error::generic("simulated watch failure")))
        .unwrap();
    let found = wait_for("watch error rescan to discover nested repo", || {
        database
            .read(|c| db_projects::by_path(c, after_error.to_str().unwrap()))
            .unwrap()
    });
    assert!(found.found_by_root);

    // Pure access events are ignored, while a burst of create events triggers a debounced rescan.
    let debounced_repo = tree.init_repo("root/debounced");
    inject_tx
        .send(Ok(Event::new(EventKind::Access(AccessKind::Read))))
        .unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(
        database
            .read(|c| db_projects::by_path(c, debounced_repo.to_str().unwrap()))
            .unwrap()
            .is_none()
    );
    for _ in 0..10 {
        inject_tx
            .send(Ok(Event::new(EventKind::Create(CreateKind::Folder))))
            .unwrap();
    }
    let debounced = wait_for("debounced watch burst to discover repo", || {
        database
            .read(|c| db_projects::by_path(c, debounced_repo.to_str().unwrap()))
            .unwrap()
    });
    assert!(debounced.found_by_root);
}

#[test]
fn startup_and_settings_reload_discover_roots_link_threads_and_apply_overrides() {
    let tree = TempTree::new();
    let home = Home::new();
    let user_home = home.variables()("HOME").unwrap();
    let tilde_root = PathBuf::from(&user_home).join("code");
    fs::create_dir_all(&tilde_root).unwrap();
    let tilde_root = fs::canonicalize(&tilde_root).unwrap();

    // Create a git repo inside `~/code` and another inside a second root added later on reload.
    let app = tilde_root.join("app");
    fs::create_dir_all(&app).unwrap();
    run_git(&app, &["init"]);
    run_git(&app, &["config", "user.email", "test@stead.example"]);
    run_git(&app, &["config", "user.name", "Stead Test"]);
    run_git(
        &app,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/soodoh/app.git",
        ],
    );
    fs::write(app.join("README.md"), "hi\n").unwrap();
    run_git(&app, &["add", "README.md"]);
    run_git(&app, &["commit", "-m", "init"]);
    let app = fs::canonicalize(&app).unwrap();

    // Start Steady WITHOUT roots first so we can create an unlinked Thread in `app`.
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let pre_thread = create_thread(&client, &app);
    assert_eq!(pre_thread.project_id, None);
    drop((client, steady));

    // Configure `~/code` root and a per-Project override before restarting Steady.
    write_settings(
        &home,
        &format!(
            "[[projects.roots]]\npath = \"~/code\"\n\n[projects.{:?}.threads]\ndefault_access = \"auto_accept_edits\"\n",
            app.to_str().unwrap()
        ),
    );

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();

    // Startup scan discovered `app` immediately with `found_by_root: true` and linked the Thread.
    let projects = list_projects(&client);
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].path, app.to_str().unwrap());
    assert!(projects[0].found_by_root);
    assert!(!projects[0].missing);
    assert_eq!(
        projects[0].remote_url.as_deref(),
        Some("github.com/soodoh/app")
    );
    let threads = list_threads(&client);
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].project_id.as_ref(), Some(&projects[0].id));

    // The per-Project override for the discovered repo is active on new Threads.
    let new_thread = create_thread(&client, &app);
    assert_eq!(new_thread.project_id.as_ref(), Some(&projects[0].id));
    assert_eq!(
        new_thread.access_level,
        stead_protocol::thread::AccessLevel::AutoAcceptEdits
    );

    // Settings reload: add a second root on disk with depth 1 and an exclude, then raise depth
    // and clear the exclude on another reload to verify both trigger rescans.
    let extra_root = tree.mkdir("extra");
    let extra_excluded = tree.init_repo("extra/skip");
    let extra_repo = tree.init_repo("extra/team/service");
    write_settings(
        &home,
        &format!(
            "[[projects.roots]]\npath = \"~/code\"\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\nexclude = [\"skip\"]\n",
            extra_root
        ),
    );
    // Neither excluded `skip` nor depth-2 `team/service` is discovered yet; adding a depth-1 repo
    // verifies the reload took effect.
    let extra_top = tree.init_repo("extra/top");
    wait_for(
        "settings reload to discover top-level repo in second root",
        || {
            list_projects(&client)
                .into_iter()
                .find(|p| p.path == extra_top.to_str().unwrap())
        },
    );
    let current_paths: BTreeSet<String> =
        list_projects(&client).into_iter().map(|p| p.path).collect();
    assert!(!current_paths.contains(extra_excluded.to_str().unwrap()));
    assert!(!current_paths.contains(extra_repo.to_str().unwrap()));

    write_settings(
        &home,
        &format!(
            "[[projects.roots]]\npath = \"~/code\"\n\n[[projects.roots]]\npath = {:?}\ndepth = 2\n",
            extra_root
        ),
    );
    wait_for(
        "settings reload to discover deeper and un-excluded repos",
        || {
            let projects = list_projects(&client);
            let has_deep = projects
                .iter()
                .any(|p| p.path == extra_repo.to_str().unwrap() && p.found_by_root);
            let has_unexcluded = projects
                .iter()
                .any(|p| p.path == extra_excluded.to_str().unwrap() && p.found_by_root);
            (has_deep && has_unexcluded).then_some(())
        },
    );
}

#[test]
fn notify_watches_detect_live_creation_nested_dirs_git_init_and_vanishing() {
    let tree = TempTree::new();
    let root = tree.mkdir("watched");
    let existing_plain = tree.mkdir("watched/preexisting");

    let home = Home::new();
    write_settings(
        &home,
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 3\n", root),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    let snapshot = subscribe_index(&viewer);
    assert!(snapshot.is_empty());

    // 1. Live creation at depth 1.
    let live_d1 = tree.init_repo("watched/live-one");
    let IndexChange::Upsert { record } = next_project_change(&viewer) else {
        panic!("expected upsert for live-one");
    };
    let proj_d1: Project = serde_json::from_value(record.value).unwrap();
    assert_eq!(proj_d1.path, live_d1.to_str().unwrap());
    assert!(proj_d1.found_by_root);
    assert!(!proj_d1.missing);

    // 2. Live creation of intermediate directories and a repo at depth 3.
    let live_d3 = tree.init_repo("watched/org/team/deep-service");
    let proj_d3 = wait_for("depth-3 repo to be discovered live", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.path == live_d3.to_str().unwrap())
    });
    assert!(proj_d3.found_by_root);

    // 2b. Creating an intermediate directory first, waiting for watches to settle, then creating a
    // repo inside it later at depth 3.
    let _later_parent = tree.mkdir("watched/org2/team2");
    thread::sleep(Duration::from_millis(250));
    let later_d3 = tree.init_repo("watched/org2/team2/later-service");
    let proj_later = wait_for("later depth-3 repo to be discovered live", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.path == later_d3.to_str().unwrap())
    });
    assert!(proj_later.found_by_root);

    // 3. Running `git init` inside a pre-existing non-repo directory.
    run_git(&existing_plain, &["init"]);
    let proj_init = wait_for("git init in preexisting dir to be discovered live", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.path == existing_plain.to_str().unwrap())
    });
    assert!(proj_init.found_by_root);

    // 4. Vanishing and reappearing root-found repo transitions missing <-> present, keeping Threads.
    let thread = create_thread(&client, &live_d1);
    assert_eq!(thread.project_id.as_ref(), Some(&proj_d1.id));

    let parked = tree.path("parked-live-one");
    fs::rename(&live_d1, &parked).unwrap();
    let missing = wait_for("vanished repo to become missing", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.id == proj_d1.id && p.missing)
    });
    assert!(missing.missing);
    assert_eq!(list_threads(&client), std::slice::from_ref(&thread));

    fs::rename(&parked, &live_d1).unwrap();
    let returned = wait_for("reappearing repo to become present", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.id == proj_d1.id && !p.missing)
    });
    assert!(!returned.missing);
    assert_eq!(list_threads(&client), [thread]);
}

#[test]
fn removing_or_deleting_root_found_project_excludes_it_and_prevents_rediscovery() {
    let tree = TempTree::new();
    let root = tree.mkdir("root");
    let removable = tree.init_repo("root/removable");
    let nested_deletable = tree.init_repo("root/org/deletable");
    let manual_repo = tree.init_repo("manual-outside");

    let home = Home::new();
    let initial_toml = format!(
        "# Keep this comment\n[[projects.roots]]\npath = {:?}\ndepth = 2\nexclude = [\"preexisting\"] # keep\n",
        root
    );
    write_settings(&home, &initial_toml);

    let steady = home.start(options(&home));
    let (client, _) = home.connect();

    let projects = list_projects(&client);
    assert_eq!(projects.len(), 2);
    let removable_proj = projects
        .iter()
        .find(|p| p.path == removable.to_str().unwrap())
        .unwrap()
        .clone();
    let deletable_proj = projects
        .iter()
        .find(|p| p.path == nested_deletable.to_str().unwrap())
        .unwrap()
        .clone();
    assert!(removable_proj.found_by_root);
    assert!(deletable_proj.found_by_root);

    // Add a Thread to `removable`: refused `project_remove` without `force` must NOT edit steady.toml.
    let thread = create_thread(&client, &removable);
    assert_eq!(thread.project_id.as_ref(), Some(&removable_proj.id));
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectRemove {
                project_id: removable_proj.id.clone(),
                force: false,
            },
        )
        .code,
        ErrorCode::ProjectHasThreads
    );
    assert_eq!(
        fs::read_to_string(home.paths().settings()).unwrap(),
        initial_toml
    );

    // Forced remove appends `"removable"` to `exclude` via CAS while preserving comments.
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: removable_proj.id.clone(),
                force: true,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    let after_remove = fs::read_to_string(home.paths().settings()).unwrap();
    assert!(
        after_remove.contains("# Keep this comment"),
        "{after_remove}"
    );
    assert!(
        after_remove.contains("exclude = [\"preexisting\", \"removable\"] # keep"),
        "{after_remove}"
    );

    // Unconfirmed `project_delete` must NOT edit steady.toml.
    let del_thread = create_thread(&client, &nested_deletable);
    assert_eq!(del_thread.project_id.as_ref(), Some(&deletable_proj.id));
    assert_eq!(
        error(
            &client,
            RequestBody::ProjectDelete {
                project_id: deletable_proj.id.clone(),
                confirm: false,
            },
        )
        .code,
        ErrorCode::ConfirmationRequired
    );
    assert_eq!(
        fs::read_to_string(home.paths().settings()).unwrap(),
        after_remove
    );

    // Confirmed delete deletes Threads AND appends `"org/deletable"` to `exclude`.
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectDelete {
                project_id: deletable_proj.id.clone(),
                confirm: true,
            },
        ),
        ResponseBody::ProjectDeleted { deleted_threads: 1 }
    );
    let after_delete = fs::read_to_string(home.paths().settings()).unwrap();
    assert!(
        after_delete
            .contains("exclude = [\"preexisting\", \"removable\", \"org/deletable\"] # keep"),
        "{after_delete}"
    );
    assert_eq!(list_projects(&client), []);

    // Trigger a live watch event in `root` (creating a sibling repo) and restart Steady:
    // excluded repos must NOT be rediscovered, while the new sibling IS discovered.
    let sibling = tree.init_repo("root/sibling");
    wait_for("sibling to be discovered", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.path == sibling.to_str().unwrap())
    });
    assert_eq!(list_projects(&client).len(), 1);

    drop((client, steady));
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let after_restart = list_projects(&client);
    assert_eq!(after_restart.len(), 1);
    assert_eq!(after_restart[0].path, sibling.to_str().unwrap());

    // Manually added Project (`found_by_root: false`) does NOT edit `steady.toml` on remove.
    let ResponseBody::ProjectAdded { project: manual } = result(
        &client,
        RequestBody::ProjectAdd {
            path: manual_repo.to_str().unwrap().to_owned(),
            title: None,
        },
    ) else {
        panic!("expected ProjectAdded");
    };
    assert!(!manual.found_by_root);
    let before_manual_remove = fs::read_to_string(home.paths().settings()).unwrap();
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: manual.id,
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    assert_eq!(
        fs::read_to_string(home.paths().settings()).unwrap(),
        before_manual_remove
    );
}

#[test]
fn removing_project_under_overlapping_roots_excludes_it_in_every_matching_root() {
    let tree = TempTree::new();
    let outer = tree.mkdir("outer");
    let inner = tree.mkdir("outer/org");
    let shared = tree.init_repo("outer/org/shared");

    let home = Home::new();
    write_settings(
        &home,
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 2\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            outer, inner
        ),
    );
    let steady = home.start(options(&home));
    let (client, _) = home.connect();

    let projects = list_projects(&client);
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].path, shared.to_str().unwrap());

    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: projects[0].id.clone(),
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    let text = fs::read_to_string(home.paths().settings()).unwrap();
    assert!(text.contains("exclude = [\"org/shared\"]"), "{text}");
    assert!(text.contains("exclude = [\"shared\"]"), "{text}");

    // Restarting Steady must not re-add `shared` from either root.
    drop((client, steady));
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    assert_eq!(list_projects(&client), []);
}

#[test]
fn replacing_a_watched_directory_within_debounce_keeps_live_detection_working() {
    let tree = TempTree::new();
    let root = tree.mkdir("watched");
    let group = tree.mkdir("watched/group");

    let home = Home::new();
    write_settings(
        &home,
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 2\n", root),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();

    // Remove and immediately recreate `watched/group` within the debounce window, so inotify
    // invalidates the old watch while the path name remains identical.
    fs::remove_dir_all(&group).unwrap();
    fs::create_dir(&group).unwrap();
    // Wait for debounce to re-sync watches on the replacement inode.
    thread::sleep(Duration::from_millis(250));

    let after_replace = tree.init_repo("watched/group/after-replace");
    let found = wait_for("repo inside replaced watched dir to be discovered", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.path == after_replace.to_str().unwrap())
    });
    assert!(found.found_by_root);
}

#[test]
fn incomplete_git_dir_inside_ancestor_repo_retries_until_git_init_finishes() {
    let tree = TempTree::new();
    // Ancestor git repository (like a dotfiles repo at `~`) enclosing a Project root.
    let _ancestor = tree.init_repo("ancestor");
    let root = tree.mkdir("ancestor/code");

    let home = Home::new();
    write_settings(
        &home,
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 1\n", root),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    assert_eq!(list_projects(&client), []);

    // Create `pending/.git` after startup so the unready retry window is not consumed during boot;
    // `git rev-parse` walks up to `ancestor` until `git init` writes HEAD.
    let pending = tree.mkdir("ancestor/code/pending");
    fs::create_dir(pending.join(".git")).unwrap();
    thread::sleep(Duration::from_millis(200));

    // Neither `ancestor` nor incomplete `pending` should be registered yet.
    assert_eq!(list_projects(&client), []);

    // Now finish `git init` inside `pending`: the unready retry discovers `pending` itself.
    run_git(&pending, &["init"]);
    let found = wait_for(
        "pending repo to be discovered once git init finishes",
        || {
            list_projects(&client)
                .into_iter()
                .find(|p| p.path == pending.to_str().unwrap())
        },
    );
    assert!(found.found_by_root);
    assert_eq!(list_projects(&client).len(), 1);
}

#[test]
fn continuous_watch_event_burst_flushes_at_max_debounce_without_starving() {
    let tree = TempTree::new();
    let root = tree.mkdir("root");
    let harness = start_recording_monitor(&format!(
        "[[projects.roots]]\npath = {:?}\ndepth = 1\n",
        root
    ));

    // Create a repo silently, then continuously flood non-access watch events faster than the
    // 100 ms trailing debounce; MAX_WATCH_DEBOUNCE (500 ms) must still flush and discover it.
    let created = tree.init_repo("root/during-flood");
    let flooding = Arc::new(AtomicBool::new(true));
    let keep_flooding = Arc::clone(&flooding);
    let inject_tx = harness.inject_tx.clone();
    let flooder = thread::spawn(move || {
        while keep_flooding.load(Ordering::Relaxed) {
            if inject_tx
                .send(Ok(Event::new(EventKind::Create(CreateKind::Folder))))
                .is_err()
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    });

    let found = wait_for("repo discovered despite continuous watch burst", || {
        harness
            .database
            .read(|c| db_projects::by_path(c, created.to_str().unwrap()))
            .unwrap()
    });
    flooding.store(false, Ordering::Relaxed);
    let _ = flooder.join();
    assert!(found.found_by_root);
}

#[test]
fn project_clone_into_watched_root_preserves_title_and_avoids_discovery_race() {
    let tree = TempTree::new();
    let origin = tree.init_repo("origin-repo");
    let root = tree.mkdir("code");

    let home = Home::new();
    write_settings(
        &home,
        &format!(
            "[project]\nclone_dir = {:?}\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            root, root
        ),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();

    // Clone into the watched root via `project.clone_dir` (`destination: None`) and via an
    // explicit destination, both with custom titles: root discovery must skip active clone targets
    // so `project_clone` succeeds, preserves `title`, and marks `found_by_root: false`.
    let ResponseBody::ProjectCloned { project: via_dir } = result(
        &client,
        RequestBody::ProjectClone {
            source: format!("file://{}", origin.display()),
            destination: None,
            title: Some("Via Clone Dir".to_owned()),
        },
    ) else {
        panic!("expected ProjectCloned");
    };
    assert_eq!(via_dir.path, root.join("origin-repo").to_str().unwrap());
    assert_eq!(via_dir.title.as_deref(), Some("Via Clone Dir"));
    assert!(!via_dir.found_by_root);

    let dest = root.join("cloned-app");
    let ResponseBody::ProjectCloned { project } = result(
        &client,
        RequestBody::ProjectClone {
            source: format!("file://{}", origin.display()),
            destination: Some(dest.to_str().unwrap().to_owned()),
            title: Some("My Cloned App".to_owned()),
        },
    ) else {
        panic!("expected ProjectCloned");
    };
    assert_eq!(project.path, dest.to_str().unwrap());
    assert_eq!(project.title.as_deref(), Some("My Cloned App"));
    assert!(!project.found_by_root);

    // Wait past the watch debounce window and verify discovery did not overwrite or duplicate them.
    thread::sleep(Duration::from_millis(250));
    let projects = list_projects(&client);
    assert_eq!(projects, [via_dir, project]);
}

#[test]
fn removing_missing_project_under_deleted_symlinked_root_still_excludes_it() {
    let tree = TempTree::new();

    // Case 1: root lives under a symlinked parent (like `/tmp` -> `/private/tmp` on macOS).
    let real_parent = tree.mkdir("real-parent");
    let link_parent = tree.path("link-parent");
    symlink(&real_parent, &link_parent).unwrap();
    let real_root_a = tree.mkdir("real-parent/code");
    let repo_a = tree.init_repo("real-parent/code/app-a");
    let configured_root_a = link_parent.join("code");

    // Case 2: root path itself is a symlink whose target directory is later deleted/unmounted.
    let real_root_b = tree.mkdir("volume/code");
    let repo_b = tree.init_repo("volume/code/app-b");
    let link_root_b = tree.path("code-link");
    symlink(&real_root_b, &link_root_b).unwrap();

    let home = Home::new();
    write_settings(
        &home,
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 1\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            configured_root_a, link_root_b
        ),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();

    let projects = list_projects(&client);
    assert_eq!(projects.len(), 2);
    let proj_a = projects
        .iter()
        .find(|p| p.path == repo_a.to_str().unwrap())
        .unwrap()
        .clone();
    let proj_b = projects
        .iter()
        .find(|p| p.path == repo_b.to_str().unwrap())
        .unwrap()
        .clone();

    // Delete both target root trees so both Projects become `missing: true` and `link_root_b`
    // becomes a dangling symlink.
    fs::remove_dir_all(&real_root_a).unwrap();
    fs::remove_dir_all(&real_root_b).unwrap();
    wait_for("both Projects to become missing", || {
        let all = list_projects(&client);
        (all.len() == 2 && all.iter().all(|p| p.missing)).then_some(())
    });

    // Removing both missing Projects must still resolve the symlinked roots and append excludes.
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: proj_a.id,
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: proj_b.id,
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    let text = fs::read_to_string(home.paths().settings()).unwrap();
    assert!(text.contains("exclude = [\"app-a\"]"), "{text}");
    assert!(text.contains("exclude = [\"app-b\"]"), "{text}");

    // Recreate both roots and repos: neither excluded repo should be rediscovered, while a new
    // sibling under the recreated root IS discovered.
    let _recreated_a = tree.init_repo("real-parent/code/app-a");
    let _recreated_b = tree.init_repo("volume/code/app-b");
    let fresh = tree.init_repo("real-parent/code/fresh");
    wait_for("fresh repo under recreated root to be discovered", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.path == fresh.to_str().unwrap())
    });
    let final_projects = list_projects(&client);
    assert_eq!(final_projects.len(), 1);
    assert_eq!(final_projects[0].path, fresh.to_str().unwrap());
}

#[test]
fn removing_project_under_symlink_dotdot_root_excludes_it_while_present_and_missing() {
    let tree = TempTree::new();

    // Configured root uses `..` after a symlink: `/home/user/sub-link/../code` -> `/real/a/code`.
    let real_sub = tree.mkdir("real/a/sub");
    let real_code = tree.mkdir("real/a/code");
    let repo_present = tree.init_repo("real/a/code/app-present");
    let repo_missing = tree.init_repo("real/a/code/app-missing");
    let home_user = tree.mkdir("home/user");
    let sub_link = home_user.join("sub-link");
    symlink(&real_sub, &sub_link).unwrap();
    let configured_root = sub_link.join("../code");

    let home = Home::new();
    write_settings(
        &home,
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            configured_root
        ),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();

    let projects = list_projects(&client);
    assert_eq!(projects.len(), 2);
    let present = projects
        .iter()
        .find(|p| p.path == repo_present.to_str().unwrap())
        .unwrap()
        .clone();
    let missing = projects
        .iter()
        .find(|p| p.path == repo_missing.to_str().unwrap())
        .unwrap()
        .clone();

    // Removing while the root still exists must expand `sub-link` before `..` and write exclude.
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: present.id,
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    let text = fs::read_to_string(home.paths().settings()).unwrap();
    assert!(text.contains("exclude = [\"app-present\"]"), "{text}");

    // Removing after `/real/a/code` is deleted must still resolve `<symlink>/..` and append exclude.
    fs::remove_dir_all(&real_code).unwrap();
    wait_for("remaining Project to become missing", || {
        let all = list_projects(&client);
        (all.len() == 1 && all[0].id == missing.id && all[0].missing).then_some(())
    });
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: missing.id,
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    let text = fs::read_to_string(home.paths().settings()).unwrap();
    assert!(
        text.contains("exclude = [\"app-present\", \"app-missing\"]"),
        "{text}"
    );

    // Recreate the root with both excluded repos and a fresh sibling: only `fresh` is discovered.
    let _recreated_present = tree.init_repo("real/a/code/app-present");
    let _recreated_missing = tree.init_repo("real/a/code/app-missing");
    let fresh = tree.init_repo("real/a/code/fresh");
    wait_for("fresh repo under recreated <symlink>/.. root", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.path == fresh.to_str().unwrap())
    });
    let final_projects = list_projects(&client);
    assert_eq!(final_projects.len(), 1);
    assert_eq!(final_projects[0].path, fresh.to_str().unwrap());
}

#[test]
fn removing_missing_project_under_dangling_relative_and_dotdot_target_symlinks_excludes_it() {
    let tree = TempTree::new();
    let home_user = tree.mkdir("home/user");

    // Case A: dangling relative `../code` symlink under a symlinked parent.
    let volume_links = tree.mkdir("Volumes/Work/links");
    let volume_code = tree.mkdir("Volumes/Work/code");
    let repo_rel = tree.init_repo("Volumes/Work/code/app-rel");
    let links_alias = home_user.join("links");
    symlink(&volume_links, &links_alias).unwrap();
    symlink("../code", volume_links.join("code-link")).unwrap();
    let configured_rel = links_alias.join("code-link");

    // Case B: dangling symlink whose target itself contains `<symlink>/..`.
    let real_sub = tree.mkdir("real/a/sub");
    let real_code = tree.mkdir("real/a/code");
    let repo_target = tree.init_repo("real/a/code/app-target");
    let sub_link = home_user.join("sub-link");
    symlink(&real_sub, &sub_link).unwrap();
    let code_link = home_user.join("code-link");
    symlink(sub_link.join("../code"), &code_link).unwrap();

    let home = Home::new();
    write_settings(
        &home,
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 1\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            configured_rel, code_link
        ),
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();

    let projects = list_projects(&client);
    assert_eq!(projects.len(), 2);
    let proj_rel = projects
        .iter()
        .find(|p| p.path == repo_rel.to_str().unwrap())
        .unwrap()
        .clone();
    let proj_target = projects
        .iter()
        .find(|p| p.path == repo_target.to_str().unwrap())
        .unwrap()
        .clone();

    // Delete both target roots so both Projects become missing and both root symlinks dangle.
    fs::remove_dir_all(&volume_code).unwrap();
    fs::remove_dir_all(&real_code).unwrap();
    wait_for("both Projects to become missing", || {
        let all = list_projects(&client);
        (all.len() == 2 && all.iter().all(|p| p.missing)).then_some(())
    });

    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: proj_rel.id,
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    assert_eq!(
        result(
            &client,
            RequestBody::ProjectRemove {
                project_id: proj_target.id,
                force: false,
            },
        ),
        ResponseBody::ProjectRemoved
    );
    let text = fs::read_to_string(home.paths().settings()).unwrap();
    assert!(text.contains("exclude = [\"app-rel\"]"), "{text}");
    assert!(text.contains("exclude = [\"app-target\"]"), "{text}");

    // Recreate both target roots: excluded repos stay excluded while a new sibling is discovered.
    let _recreated_rel = tree.init_repo("Volumes/Work/code/app-rel");
    let _recreated_target = tree.init_repo("real/a/code/app-target");
    let fresh = tree.init_repo("Volumes/Work/code/fresh");
    wait_for("fresh repo under remounted relative-symlink root", || {
        list_projects(&client)
            .into_iter()
            .find(|p| p.path == fresh.to_str().unwrap())
    });
    let final_projects = list_projects(&client);
    assert_eq!(final_projects.len(), 1);
    assert_eq!(final_projects[0].path, fresh.to_str().unwrap());
}

/// A `notify::Watcher` enforcing a process-wide watch budget like macOS FSEvents under `notify` 9
/// (returning `ErrorKind::MaxFilesWatch` once `limit` live paths are active) and recording every
/// `update_paths` call.
struct BudgetWatcher {
    limit: Arc<AtomicUsize>,
    active: Arc<Mutex<BTreeSet<PathBuf>>>,
    watch_calls: Arc<Mutex<Vec<(PathBuf, RecursiveMode)>>>,
    update_count: Arc<AtomicUsize>,
}

impl Watcher for BudgetWatcher {
    fn new<F: EventHandler>(_event_handler: F, _config: Config) -> notify::Result<Self> {
        unreachable!("constructed directly in tests")
    }

    fn watch(&mut self, _path: &Path, _recursive_mode: RecursiveMode) -> notify::Result<()> {
        unreachable!("Monitor uses update_paths")
    }

    fn unwatch(&mut self, _path: &Path) -> notify::Result<()> {
        unreachable!("Monitor uses update_paths")
    }

    fn update_paths(&mut self, ops: Vec<PathOp>) -> Result<(), UpdatePathsError> {
        self.update_count.fetch_add(1, Ordering::SeqCst);
        let mut active = self.active.lock().unwrap();
        let mut watch_calls = self.watch_calls.lock().unwrap();
        let mut iter = ops.into_iter();
        while let Some(op) = iter.next() {
            match &op {
                PathOp::Unwatch(path) => {
                    active.remove(path);
                }
                PathOp::Watch(path, config) => {
                    let limit = self.limit.load(Ordering::SeqCst);
                    if !active.contains(path) && active.len() >= limit {
                        let remaining = iter.collect();
                        let err =
                            notify::Error::new(ErrorKind::MaxFilesWatch).add_path(path.clone());
                        return Err(UpdatePathsError::new(err, Some(op), remaining));
                    }
                    active.insert(path.clone());
                    watch_calls.push((path.clone(), config.recursive_mode()));
                }
                _ => unreachable!("unexpected PathOp variant"),
            }
        }
        Ok(())
    }

    fn kind() -> WatcherKind {
        WatcherKind::NullWatcher
    }
}

struct BudgetMonitor {
    _monitor: Monitor,
    inject_tx: mpsc::Sender<notify::Result<Event>>,
    _settings_watcher: SettingsWatcher,
    database: Arc<Database>,
    limit: Arc<AtomicUsize>,
    active: Arc<Mutex<BTreeSet<PathBuf>>>,
    watch_calls: Arc<Mutex<Vec<(PathBuf, RecursiveMode)>>>,
    update_count: Arc<AtomicUsize>,
    home: Home,
}

fn start_budget_monitor(settings_text: &str, initial_limit: usize) -> BudgetMonitor {
    let limit = Arc::new(AtomicUsize::new(initial_limit));
    let active = Arc::new(Mutex::new(BTreeSet::new()));
    let watch_calls = Arc::new(Mutex::new(Vec::new()));
    let update_count = Arc::new(AtomicUsize::new(0));
    let harness = start_monitor_with_watcher(
        settings_text,
        BudgetWatcher {
            limit: Arc::clone(&limit),
            active: Arc::clone(&active),
            watch_calls: Arc::clone(&watch_calls),
            update_count: Arc::clone(&update_count),
        },
    );

    BudgetMonitor {
        _monitor: harness._monitor,
        inject_tx: harness.inject_tx,
        _settings_watcher: harness._settings_watcher,
        database: harness.database,
        limit,
        active,
        watch_calls,
        update_count,
        home: harness.home,
    }
}

#[test]
fn watch_budget_prioritizes_roots_and_shallower_dirs_without_watching_repos() {
    let tree = TempTree::new();
    let root_a = tree.mkdir("aaa");
    let root_z = tree.mkdir("zzz");
    let repo_in_a = tree.init_repo("aaa/repo");
    let mut depth1_dirs = Vec::new();
    for i in 0..21 {
        depth1_dirs.push(tree.mkdir(&format!("aaa/s{i:02}")));
    }
    let deep_in_s00 = tree.mkdir("aaa/s00/deep");
    let overlapping_root = depth1_dirs[20].clone();

    let harness = start_budget_monitor(
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 3\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            root_a, root_z, overlapping_root
        ),
        21,
    );

    let active = harness.active.lock().unwrap().clone();
    assert_eq!(active.len(), 21);
    assert!(active.contains(&root_a), "root_a must be watched");
    assert!(
        active.contains(&root_z),
        "root_z must be watched ahead of subdirs"
    );
    assert!(
        active.contains(&overlapping_root),
        "overlapping configured root must be prioritized at depth 0"
    );
    assert!(
        !active.contains(&deep_in_s00),
        "depth-2 dir must wait behind depth-1 dirs"
    );
    assert!(!active.contains(&repo_in_a), "git repo must not be watched");
    for dir in &depth1_dirs[..18] {
        assert!(
            active.contains(dir),
            "expected depth-1 dir watched: {}",
            dir.display()
        );
    }
    for dir in &depth1_dirs[18..20] {
        assert!(
            !active.contains(dir),
            "expected later depth-1 dir deferred: {}",
            dir.display()
        );
    }

    let calls = harness.watch_calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .all(|(_, mode)| *mode == RecursiveMode::NonRecursive),
        "all Project root watches must remain non-recursive"
    );
    let first_three: BTreeSet<PathBuf> = calls.iter().take(3).map(|(p, _)| p.clone()).collect();
    assert_eq!(
        first_three,
        BTreeSet::from([root_a, root_z, overlapping_root])
    );

    let projects = harness.database.read(db_projects::all).unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].path, repo_in_a.to_str().unwrap());
}

#[test]
fn saturated_watch_budget_stops_monitor_interval_rescan_loop() {
    let tree = TempTree::new();
    let root_a = tree.mkdir("aaa");
    let root_b = tree.mkdir("bbb");
    let root_c = tree.mkdir("ccc");
    let roots_toml = format!(
        "[[projects.roots]]\npath = {:?}\ndepth = 1\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
        root_a, root_b, root_c
    );

    // Case 1: configured roots themselves exceed the watch budget (2 slots for 3 roots).
    let partial = start_budget_monitor(&roots_toml, 2);
    assert_eq!(
        *partial.active.lock().unwrap(),
        BTreeSet::from([root_a.clone(), root_b.clone()])
    );
    let updates_after_start = partial.update_count.load(Ordering::SeqCst);
    assert_eq!(
        updates_after_start, 1,
        "startup sync must not immediately retry after hitting MaxFilesWatch"
    );
    // Non-removing WatchEvent while saturated must not re-attempt doomed watch additions.
    partial
        .inject_tx
        .send(Ok(Event::new(EventKind::Create(CreateKind::Folder))))
        .unwrap();
    // Wait past two 1s MONITOR_INTERVAL ticks (and the 100 ms debounce window).
    thread::sleep(Duration::from_millis(2400));
    assert_eq!(
        partial.update_count.load(Ordering::SeqCst),
        updates_after_start,
        "monitor loop must not loop update_paths when configured roots exceed the budget"
    );

    // Case 2: another watcher consumes the entire process budget (0 slots available).
    let zero_budget = start_budget_monitor(&roots_toml, 0);
    assert!(zero_budget.active.lock().unwrap().is_empty());
    let zero_updates_after_start = zero_budget.update_count.load(Ordering::SeqCst);
    assert_eq!(zero_updates_after_start, 1);
    thread::sleep(Duration::from_millis(2400));
    assert_eq!(
        zero_budget.update_count.load(Ordering::SeqCst),
        zero_updates_after_start,
        "monitor loop must not loop update_paths when zero budget is available"
    );
}

#[test]
fn saturated_watch_budget_retries_on_settings_change_rescan_watch_removal_and_new_root() {
    let tree = TempTree::new();
    let root_a = tree.mkdir("aaa");
    let sub0 = tree.mkdir("aaa/s00");
    let sub1 = tree.mkdir("aaa/s01");
    let sub2 = tree.mkdir("aaa/s02");
    let root_z = tree.mkdir("zzz");
    let absent_root = tree.path("mounted-later");

    // 1. Start saturated with 3 slots: `aaa` + `s00` + `s01` (leaving `s02` deferred).
    let harness = start_budget_monitor(
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 2\n", root_a),
        3,
    );
    assert_eq!(
        *harness.active.lock().unwrap(),
        BTreeSet::from([root_a.clone(), sub0.clone(), sub1.clone()])
    );

    // 2. SettingsChanged adds `zzz` (depth 0) and `mounted-later` (does not exist yet):
    //    rebuilding while saturated lets `zzz` displace `s01`.
    write_settings(
        &harness.home,
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 2\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            root_a, root_z, absent_root
        ),
    );
    wait_for(
        "settings change while saturated to prioritize new root zzz",
        || {
            let active = harness.active.lock().unwrap();
            (active.contains(&root_a) && active.contains(&root_z) && active.contains(&sub0))
                .then_some(())
        },
    );
    assert_eq!(
        *harness.active.lock().unwrap(),
        BTreeSet::from([root_a.clone(), root_z.clone(), sub0.clone()])
    );

    // 3. Previously absent root appears on disk while saturated: reconcile detects it once and
    //    prioritizes it ahead of `s00`.
    fs::create_dir_all(&absent_root).unwrap();
    let absent_root = fs::canonicalize(&absent_root).unwrap();
    wait_for("newly appearing root to displace subdir", || {
        let active = harness.active.lock().unwrap();
        (active.contains(&root_a) && active.contains(&root_z) && active.contains(&absent_root))
            .then_some(())
    });

    // 4. Removing a watched root on disk frees a slot via WatchEvent so `s00` is promoted.
    fs::remove_dir_all(&absent_root).unwrap();
    harness
        .inject_tx
        .send(Ok(Event::new(EventKind::Remove(
            notify::event::RemoveKind::Folder,
        ))))
        .unwrap();
    wait_for("watch removal to free budget for s00", || {
        let active = harness.active.lock().unwrap();
        (active.contains(&root_a) && active.contains(&root_z) && active.contains(&sub0))
            .then_some(())
    });

    // 5. External budget increases and RescanRequired retries, watching all remaining dirs.
    harness.limit.store(10, Ordering::SeqCst);
    harness
        .inject_tx
        .send(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)))
        .unwrap();
    wait_for("rescan after budget increase to watch all dirs", || {
        let active = harness.active.lock().unwrap();
        (active.len() == 5
            && active.contains(&root_a)
            && active.contains(&root_z)
            && active.contains(&sub0)
            && active.contains(&sub1)
            && active.contains(&sub2))
        .then_some(())
    });
}

#[test]
fn new_root_added_after_full_non_saturated_sync_displaces_subdir() {
    let tree = TempTree::new();
    let root_a = tree.mkdir("aaa");
    let sub0 = tree.mkdir("aaa/s00");
    let sub1 = tree.mkdir("aaa/s01");
    let root_z = tree.mkdir("zzz");

    // Startup fills all 3 slots with ZERO errors (not saturated).
    let harness = start_budget_monitor(
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 2\n", root_a),
        3,
    );
    assert_eq!(
        *harness.active.lock().unwrap(),
        BTreeSet::from([root_a.clone(), sub0.clone(), sub1.clone()])
    );
    assert_eq!(harness.update_count.load(Ordering::SeqCst), 1);

    // Adding `zzz` via SettingsChanged must displace a subdir instead of leaving `zzz` starved.
    write_settings(
        &harness.home,
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 2\n\n[[projects.roots]]\npath = {:?}\ndepth = 1\n",
            root_a, root_z
        ),
    );
    wait_for("new root zzz to displace a subdir after full sync", || {
        let active = harness.active.lock().unwrap();
        (active.contains(&root_a) && active.contains(&root_z) && active.contains(&sub0))
            .then_some(())
    });
    assert_eq!(
        *harness.active.lock().unwrap(),
        BTreeSet::from([root_a, root_z, sub0])
    );
}

#[test]
fn saturated_new_shallow_dir_displaces_deeper_watch_and_bounds_retries() {
    let tree = TempTree::new();
    let root_a = tree.mkdir("aaa");
    let sub0 = tree.mkdir("aaa/s00");
    let deep0 = tree.mkdir("aaa/s00/x");
    let sub1 = tree.mkdir("aaa/s01");
    let _deep1 = tree.mkdir("aaa/s01/y");

    // Budget 4: startup watches `aaa`, `s00`, `s01`, `s00/x`, defers `s01/y`, and saturates.
    let harness = start_budget_monitor(
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 2\n", root_a),
        4,
    );
    assert_eq!(
        *harness.active.lock().unwrap(),
        BTreeSet::from([root_a.clone(), sub0.clone(), sub1.clone(), deep0.clone()])
    );
    assert_eq!(harness.update_count.load(Ordering::SeqCst), 1);

    // Creating a depth-1 directory while saturated must displace depth-2 `s00/x`.
    let new_shallow = tree.mkdir("aaa/new");
    harness
        .inject_tx
        .send(Ok(Event::new(EventKind::Create(CreateKind::Folder))))
        .unwrap();
    wait_for(
        "new depth-1 dir to displace depth-2 watch while saturated",
        || {
            let active = harness.active.lock().unwrap();
            active.contains(&new_shallow).then_some(())
        },
    );
    assert_eq!(
        *harness.active.lock().unwrap(),
        BTreeSet::from([
            root_a.clone(),
            new_shallow.clone(),
            sub0.clone(),
            sub1.clone(),
        ])
    );
    assert!(
        harness
            .watch_calls
            .lock()
            .unwrap()
            .iter()
            .all(|(_, mode)| *mode == RecursiveMode::NonRecursive)
    );

    // Another Create event with no new shallower dir (and a new depth-2 dir) must not call
    // `update_paths` again.
    let updates_after_displace = harness.update_count.load(Ordering::SeqCst);
    let _new_deep = tree.mkdir("aaa/s00/z");
    harness
        .inject_tx
        .send(Ok(Event::new(EventKind::Create(CreateKind::Folder))))
        .unwrap();
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        harness.update_count.load(Ordering::SeqCst),
        updates_after_displace,
        "doomed Create event while saturated must not call update_paths"
    );
}

#[test]
fn settings_change_without_new_root_clears_watch_limit_saturation() {
    let tree = TempTree::new();
    let root_a = tree.mkdir("aaa");
    let sub0 = tree.mkdir("aaa/s00");
    let sub1 = tree.mkdir("aaa/s01");
    let sub2 = tree.mkdir("aaa/s02");

    // Start saturated with 3 slots: `aaa`, `s00`, `s01` active; `s02` deferred.
    let harness = start_budget_monitor(
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 2\n", root_a),
        3,
    );
    assert_eq!(
        *harness.active.lock().unwrap(),
        BTreeSet::from([root_a.clone(), sub0.clone(), sub1.clone()])
    );

    // Raise budget externally and edit only `exclude` (no new root, no watch removal):
    // SettingsChanged alone must clear saturation and watch deferred `s02`.
    harness.limit.store(10, Ordering::SeqCst);
    write_settings(
        &harness.home,
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 2\nexclude = [\"nonexistent\"]\n",
            root_a
        ),
    );
    wait_for(
        "exclude-only settings change to clear saturation and watch deferred subdir",
        || {
            let active = harness.active.lock().unwrap();
            active.contains(&sub2).then_some(())
        },
    );
    assert_eq!(
        *harness.active.lock().unwrap(),
        BTreeSet::from([root_a, sub0, sub1, sub2])
    );
}

/// A `notify::Watcher` that rejects watches for any path in `denied` with a non-`MaxFilesWatch`
/// permission-denied error, recording every `update_paths` call and active watch set.
struct DenyingWatcher {
    denied: Arc<Mutex<BTreeSet<PathBuf>>>,
    active: Arc<Mutex<BTreeSet<PathBuf>>>,
    update_count: Arc<AtomicUsize>,
}

impl Watcher for DenyingWatcher {
    fn new<F: EventHandler>(_event_handler: F, _config: Config) -> notify::Result<Self> {
        unreachable!("constructed directly in tests")
    }

    fn watch(&mut self, _path: &Path, _recursive_mode: RecursiveMode) -> notify::Result<()> {
        unreachable!("Monitor uses update_paths")
    }

    fn unwatch(&mut self, _path: &Path) -> notify::Result<()> {
        unreachable!("Monitor uses update_paths")
    }

    fn update_paths(&mut self, ops: Vec<PathOp>) -> Result<(), UpdatePathsError> {
        self.update_count.fetch_add(1, Ordering::SeqCst);
        let denied = self.denied.lock().unwrap();
        let mut active = self.active.lock().unwrap();
        let mut iter = ops.into_iter();
        while let Some(op) = iter.next() {
            match &op {
                PathOp::Unwatch(path) => {
                    active.remove(path);
                }
                PathOp::Watch(path, _) => {
                    if denied.contains(path) {
                        let remaining = iter.collect();
                        let err = notify::Error::io(std::io::Error::from(
                            std::io::ErrorKind::PermissionDenied,
                        ))
                        .add_path(path.clone());
                        return Err(UpdatePathsError::new(err, Some(op), remaining));
                    }
                    active.insert(path.clone());
                }
                _ => unreachable!("unexpected PathOp variant"),
            }
        }
        Ok(())
    }

    fn kind() -> WatcherKind {
        WatcherKind::NullWatcher
    }
}

#[test]
fn non_limit_unwatchable_root_stops_monitor_interval_rescan_loop() {
    let tree = TempTree::new();
    let locked = tree.mkdir("locked");
    let denied = Arc::new(Mutex::new(BTreeSet::from([locked.clone()])));
    let active = Arc::new(Mutex::new(BTreeSet::new()));
    let update_count = Arc::new(AtomicUsize::new(0));
    let harness = start_monitor_with_watcher(
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 1\n", locked),
        DenyingWatcher {
            denied,
            active: Arc::clone(&active),
            update_count: Arc::clone(&update_count),
        },
    );

    assert!(active.lock().unwrap().is_empty());
    let updates_after_start = update_count.load(Ordering::SeqCst);
    assert_eq!(updates_after_start, 1);

    // Non-removing WatchEvent while suppressed must not retry the failing root.
    harness
        .inject_tx
        .send(Ok(Event::new(EventKind::Create(CreateKind::Folder))))
        .unwrap();
    // Wait past two 1s MONITOR_INTERVAL ticks (and the 100 ms debounce window).
    thread::sleep(Duration::from_millis(2400));
    assert_eq!(
        update_count.load(Ordering::SeqCst),
        updates_after_start,
        "monitor loop must not loop update_paths when a root fails with a non-limit error"
    );
}

#[test]
fn non_limit_unwatchable_root_retries_on_settings_rescan_replacement_and_chmod() {
    use std::os::unix::fs::PermissionsExt;

    let tree = TempTree::new();
    let locked = tree.mkdir("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    let denied = Arc::new(Mutex::new(BTreeSet::from([locked.clone()])));
    let active = Arc::new(Mutex::new(BTreeSet::new()));
    let update_count = Arc::new(AtomicUsize::new(0));
    let harness = start_monitor_with_watcher(
        &format!("[[projects.roots]]\npath = {:?}\ndepth = 1\n", locked),
        DenyingWatcher {
            denied: Arc::clone(&denied),
            active: Arc::clone(&active),
            update_count: Arc::clone(&update_count),
        },
    );

    let after_start = update_count.load(Ordering::SeqCst);
    assert_eq!(after_start, 1);

    // 1. SettingsChanged retries once even while still denied.
    write_settings(
        &harness.home,
        &format!(
            "[[projects.roots]]\npath = {:?}\ndepth = 1\nexclude = [\"nonexistent\"]\n",
            locked
        ),
    );
    wait_for("SettingsChanged to retry unwatchable root", || {
        (update_count.load(Ordering::SeqCst) > after_start).then_some(())
    });
    let after_settings = update_count.load(Ordering::SeqCst);
    assert_eq!(after_settings, after_start + 1);

    // 2. RescanRequired retries once even while still denied.
    harness
        .inject_tx
        .send(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)))
        .unwrap();
    wait_for("RescanRequired to retry unwatchable root", || {
        (update_count.load(Ordering::SeqCst) > after_settings).then_some(())
    });
    let after_rescan = update_count.load(Ordering::SeqCst);
    assert_eq!(after_rescan, after_settings + 1);

    // 3. Replacing the directory (keeping the old directory parked so the new inode differs)
    //    retries once on the next MONITOR_INTERVAL tick while still denied.
    let parked = tree.path("locked-old");
    fs::rename(&locked, &parked).unwrap();
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    wait_for("replaced root directory to trigger retry", || {
        (update_count.load(Ordering::SeqCst) > after_rescan).then_some(())
    });
    let after_replace = update_count.load(Ordering::SeqCst);
    assert_eq!(after_replace, after_rescan + 1);
    thread::sleep(Duration::from_millis(1300));
    assert_eq!(
        update_count.load(Ordering::SeqCst),
        after_replace,
        "replaced root that still fails must stay suppressed past MONITOR_INTERVAL"
    );

    // 4. Changing permissions in place (`chmod`) and allowing the watch triggers retry on the
    //    next MONITOR_INTERVAL tick, installs the watch, and discovers a repo inside the root.
    let repo = tree.init_repo("locked/recovered");
    denied.lock().unwrap().remove(&locked);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    wait_for("chmod on failed root to trigger retry and watch", || {
        active.lock().unwrap().contains(&locked).then_some(())
    });
    wait_for("recovered root scan to discover repository", || {
        harness
            .database
            .read(|c| db_projects::by_path(c, repo.to_str().unwrap()))
            .unwrap()
    });
}
