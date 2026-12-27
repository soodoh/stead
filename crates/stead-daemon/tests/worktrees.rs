//! Seam 4 git tests for Worktrees on real temp repositories, through `stead-client` against a real
//! Steady: where a new Thread works, fetching its base ref, naming and renaming its branch, making
//! a missing Worktree again, and the setup command.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use common::claude::{FakeClaude, Follower, outcomes, says, shape};
use common::{Home, outcome, wait_for};
use stead_client::Client;
use stead_daemon::database::{open_items, terminals as db_terminals, threads as db_threads};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_daemon::worktrees::{CreateError, NewWorktree};
use stead_fake_harness::Scenario;
use stead_protocol::layout::TabKind;
use stead_protocol::request::{
    ErrorCode, Outcome, RequestBody, RequestError, ResponseBody, WithdrawalOutcome,
};
use stead_protocol::terminal::{TerminalId, TerminalOpen, TerminalOpenPlacement};
use stead_protocol::thread::{Thread, ThreadState, WorkspaceStrategy};
use stead_protocol::thread_log::{ItemKind, NoticeLevel, ThreadId, TurnOutcome};

/// A home with a Project whose repository is a clone of a bare `origin`.
struct World {
    home: Home,
    /// The Project's repository.
    repo: PathBuf,
    root: PathBuf,
}

impl World {
    fn new() -> Self {
        let home = Home::new();
        let root = home.claude().parent().unwrap().canonicalize().unwrap();
        let repo = root.join("code/stead");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "first");
        let origin = root.join("origin.git");
        git(
            &root,
            &["clone", "-q", "--bare", utf8(&repo), utf8(&origin)],
        );
        git(&repo, &["remote", "add", "origin", utf8(&origin)]);
        git(&repo, &["fetch", "-q", "origin"]);
        Self { home, repo, root }
    }

    /// Makes `text` the `steady.toml` of the next Steady, where `{repo}` is the Project's path.
    fn configure(&self, text: &str) {
        let config = self.home.paths().config;
        fs::create_dir_all(&config).unwrap();
        let text = text.replace("{repo}", utf8(&self.repo));
        fs::write(config.join("steady.toml"), text).unwrap();
    }

    fn start(&self) -> RunningSteady {
        self.home.start(Options {
            requests: Arc::new(SteadyRequests),
            ..self.home.options()
        })
    }

    /// Starts Steady with the Project, and a client.
    fn start_with_project(&self) -> (RunningSteady, Client) {
        let steady = self.start();
        let (client, _) = self.home.connect();
        let path = utf8(&self.repo).to_owned();
        let added = client.request(RequestBody::ProjectAdd { path, title: None });
        assert!(matches!(
            outcome(&client, added),
            Outcome::Result(ResponseBody::ProjectAdded { .. })
        ));
        (steady, client)
    }

    /// Commits to `branch` of `origin` from another clone, and returns the commit.
    fn push_from_elsewhere(&self, branch: &str) -> String {
        let clone = self.root.join("elsewhere");
        let origin = self.root.join("origin.git");
        if !clone.exists() {
            git(&self.root, &["clone", "-q", utf8(&origin), utf8(&clone)]);
        }
        git(&clone, &["checkout", "-q", "-B", branch]);
        let commit = commit(&clone, "from elsewhere");
        git(&clone, &["push", "-q", "origin", branch]);
        commit
    }

    /// Makes fetching from `origin` fail.
    fn cut_off(&self) {
        let nowhere = self.root.join("nowhere.git");
        git(&self.repo, &["remote", "set-url", "origin", utf8(&nowhere)]);
    }

    fn create(&self, client: &Client, workspace: Option<WorkspaceStrategy>) -> Thread {
        created(self.try_create(client, &self.repo, None, workspace))
    }

    fn try_create(
        &self,
        client: &Client,
        cwd: &Path,
        title: Option<&str>,
        workspace: Option<WorkspaceStrategy>,
    ) -> Outcome {
        let request = client.request(RequestBody::ThreadCreate {
            cwd: utf8(cwd).to_owned(),
            title: title.map(str::to_owned),
            options: None,
            workspace: workspace.map(Box::new),
        });
        outcome(client, request)
    }

    /// Where Worktrees of the Project go by default.
    fn worktrees(&self) -> PathBuf {
        self.root.join("data/worktrees/stead")
    }

    /// Has every checkout from now on stop part way for as long as the file that this returns is
    /// there.
    fn slow_down_checkouts(&self) -> PathBuf {
        let gate = self.root.join("slow");
        fs::write(self.repo.join(".gitattributes"), "slow.txt filter=slow\n").unwrap();
        fs::write(self.repo.join("slow.txt"), "slow\n").unwrap();
        fs::write(self.repo.join("z-last.txt"), "last\n").unwrap();
        git(&self.repo, &["add", "."]);
        commit(&self.repo, "slow to check out");
        git(&self.repo, &["push", "-q", "origin", "main"]);
        let filter = format!("cat; while [ -e '{}' ]; do sleep 0.02; done", utf8(&gate));
        git(&self.repo, &["config", "filter.slow.smudge", &filter]);
        fs::write(&gate, "").unwrap();
        gate
    }

    /// The git worktrees that the repository has, without its own checkout.
    fn linked(&self) -> usize {
        let list = git(&self.repo, &["worktree", "list", "--porcelain"]);
        let entries = list.lines().filter(|line| line.starts_with("worktree "));
        entries.count() - 1
    }
}

fn created(outcome: Outcome) -> Thread {
    match outcome {
        Outcome::Result(ResponseBody::ThreadCreated { thread }) => *thread,
        other => panic!("not a new Thread: {other:?}"),
    }
}

fn refused(outcome: Outcome) -> RequestError {
    match outcome {
        Outcome::Error(error) => error,
        other => panic!("not refused: {other:?}"),
    }
}

fn utf8(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@stead.example",
        ])
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?} failed: {stderr}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn head(dir: &str) -> String {
    git(Path::new(dir), &["rev-parse", "HEAD"])
}

fn branch(dir: &str) -> String {
    git(Path::new(dir), &["branch", "--show-current"])
}

fn new_worktree(base: Option<&str>, branch: Option<&str>) -> Option<WorkspaceStrategy> {
    Some(WorkspaceStrategy::NewWorktree {
        base: base.map(str::to_owned),
        branch: branch.map(str::to_owned),
    })
}

/// Checks that `name` is `start` and then `digits` hexadecimal digits.
#[track_caller]
fn assert_hex_after(name: &str, start: &str, digits: usize) {
    let rest = name.strip_prefix(start);
    assert!(
        rest.is_some_and(
            |rest| rest.len() == digits && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
        ),
        "{name} isn't {start} and {digits} hexadecimal digits"
    );
}

/// The notices in a Thread's log.
fn notices(follower: &Follower) -> Vec<(NoticeLevel, String)> {
    let items = follower.items().into_iter();
    items
        .filter_map(|item| match item.kind {
            ItemKind::Notice { level, text } => Some((level, text)),
            _ => None,
        })
        .collect()
}

/// Has the Project's setup command be `command`.
fn with_setup(command: &str) -> String {
    format!("[projects.\"{{repo}}\".worktree]\nsetup_command = '{command}'\n")
}

fn wait_for_state(follower: &Follower, state: ThreadState) {
    wait_for(&format!("{state:?}"), || {
        (follower.state() == state).then_some(())
    });
}

/// The setup Terminals that have a Tab of the Thread, in order.
fn setup_tabs(steady: &RunningSteady, thread: &Thread) -> Vec<TerminalId> {
    let project_id = thread.project_id.clone().unwrap();
    let read = |connection: &_| open_items::thread_layout(connection, &project_id, &thread.id);
    let layout = steady.database().read(read).unwrap().unwrap();
    let tabs = layout.tabs.iter().filter(
        |tab| matches!(&tab.kind, TabKind::Terminal { name: Some(name), .. } if name == "setup"),
    );
    let one = |tab: &stead_protocol::layout::Tab| match &tab.kind {
        TabKind::Terminal { root, .. } => match root {
            stead_protocol::layout::LayoutNode::Pane(pane) => pane.pane.clone(),
            other => panic!("the setup Tab is split: {other:?}"),
        },
        other => panic!("not a terminal Tab: {other:?}"),
    };
    tabs.map(one).collect()
}

fn setup_request(client: &Client, body: fn(ThreadId) -> RequestBody, id: &ThreadId) -> Outcome {
    outcome(client, client.request(body(id.clone())))
}

fn retry(thread_id: ThreadId) -> RequestBody {
    RequestBody::ThreadSetupRetry { thread_id }
}

fn continue_anyway(thread_id: ThreadId) -> RequestBody {
    RequestBody::ThreadSetupContinue { thread_id }
}

fn open_terminal(client: &Client, thread_id: &ThreadId) -> Outcome {
    let request = client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
        thread_id: Some(thread_id.clone()),
        command: Some("pwd > where; exec sleep 60".to_owned()),
        placement: Some(TerminalOpenPlacement::ConversationPane),
        ..TerminalOpen::default()
    })));
    outcome(client, request)
}

/// Says that a Harness gave the Thread a title, as the ingest transaction does.
fn give_title(steady: &RunningSteady, thread_id: &ThreadId, title: &'static str) {
    let thread_id = thread_id.clone();
    let database = steady.database();
    let changed =
        database.write(move |tx| db_threads::set_title_from_harness(tx, &thread_id, title));
    assert!(changed.unwrap());
}

#[test]
fn a_new_worktree_starts_from_the_base_that_origin_has_now() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    let newest = world.push_from_elsewhere("main");
    assert_ne!(head(utf8(&world.repo)), newest);

    let workspace = new_worktree(Some("main"), Some("Fix the Login page!"));
    let thread = world.create(&client, workspace);

    let name = branch(&thread.cwd);
    assert_hex_after(&name, "stead/fix-the-login-page-", 4);
    let directory = name.replace('/', "-");
    assert_eq!(Path::new(&thread.cwd), world.worktrees().join(directory));
    assert_eq!(head(&thread.cwd), newest);
    assert!(thread.project_id.is_some());
    assert_eq!(thread.state, ThreadState::Idle);
    // The new branch isn't one of origin's.
    let refs = format!("refs/heads/{name}");
    let args = ["for-each-ref", "--format=%(upstream)", &refs];
    assert_eq!(git(&world.repo, &args), "");
    let follower = Follower::follow(client, thread.id);
    assert_eq!(notices(&follower), []);
}

#[test]
fn a_failed_fetch_falls_back_to_what_origin_was_last_known_to_have() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    let known = git(&world.repo, &["rev-parse", "origin/main"]);
    commit(&world.repo, "never pushed");
    world.cut_off();

    let thread = world.create(&client, new_worktree(Some("main"), None));
    assert_eq!(head(&thread.cwd), known);
    let follower = Follower::follow(client, thread.id);
    follower.wait_until("the notice", |items| !items.is_empty());
    let [(NoticeLevel::Warning, text)] = &notices(&follower)[..] else {
        panic!("not one warning: {:?}", notices(&follower));
    };
    assert!(text.contains("couldn't fetch `main`"), "{text}");
    assert!(text.contains("nowhere.git"), "{text}");
}

#[test]
fn a_base_that_origin_never_had_makes_no_worktree() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    git(&world.repo, &["branch", "local-only"]);
    for base in ["local-only", "no-such-branch", "--bad ref"] {
        let workspace = new_worktree(Some(base), None);
        let error = refused(world.try_create(&client, &world.repo, None, workspace));
        assert_eq!(error.code, ErrorCode::WorktreeFailed, "{base}");
        assert!(error.message.contains(base), "{}", error.message);
    }
    assert_eq!(world.linked(), 0);
    let request = client.request(RequestBody::ThreadList);
    let list = outcome(&client, request);
    let none = ResponseBody::ThreadList { threads: vec![] };
    assert_eq!(list, Outcome::Result(none));
}

#[test]
fn without_fetching_a_worktree_starts_from_the_local_base() {
    let world = World::new();
    world.configure("[worktree]\nfetch_base = false\n");
    let (_steady, client) = world.start_with_project();
    let on_origin = git(&world.repo, &["rev-parse", "origin/main"]);
    let local = commit(&world.repo, "never pushed");
    world.push_from_elsewhere("main");
    for (base, expected) in [("main", &local), ("origin/main", &on_origin)] {
        let thread = world.create(&client, new_worktree(Some(base), None));
        assert_eq!(&head(&thread.cwd), expected, "{base}");
    }
}

#[test]
fn a_tag_a_commit_or_a_repository_without_an_origin_has_nothing_to_fetch() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    let first = head(utf8(&world.repo));
    git(&world.repo, &["tag", "v1"]);
    let second = commit(&world.repo, "second");
    world.cut_off();
    for (base, expected) in [("v1", &first), (&*second, &second)] {
        let thread = world.create(&client, new_worktree(Some(base), None));
        assert_eq!(&head(&thread.cwd), expected, "{base}");
    }

    git(&world.repo, &["remote", "remove", "origin"]);
    let thread = world.create(&client, new_worktree(None, None));
    assert_eq!(head(&thread.cwd), second);
    let follower = Follower::follow(client, thread.id);
    assert_eq!(notices(&follower), []);
}

#[test]
fn the_default_base_is_the_default_branch_of_origin() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    // Nothing on this clone says which branch that is.
    git(&world.repo, &["checkout", "-q", "-b", "a-feature"]);
    let newest = world.push_from_elsewhere("main");
    let thread = world.create(&client, new_worktree(None, None));
    assert_eq!(head(&thread.cwd), newest);
}

#[test]
fn an_unnamed_branch_is_renamed_once_its_thread_has_a_title() {
    let world = World::new();
    let (steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let unnamed = branch(&thread.cwd);
    assert_hex_after(&unnamed, "stead/", 8);
    assert!(thread.cwd.ends_with(&unnamed.replace('/', "-")));

    give_title(&steady, &thread.id, "Mend the build");
    let renamed = wait_for("the new name", || {
        Some(branch(&thread.cwd)).filter(|name| *name != unnamed)
    });
    assert_hex_after(&renamed, "stead/mend-the-build-", 4);
    let follower = Follower::follow(client, thread.id.clone());
    assert_eq!(follower.thread().cwd, thread.cwd);

    // It is renamed once. A second Worktree shows that the first was looked at again.
    give_title(&steady, &thread.id, "Something else");
    let other = world.create(&follower.client, new_worktree(None, None));
    give_title(&steady, &other.id, "Another one");
    wait_for("the other new name", || {
        branch(&other.cwd).contains("another-one").then_some(())
    });
    assert_eq!(branch(&thread.cwd), renamed);
}

#[test]
fn a_branch_that_others_know_or_the_agent_chose_keeps_its_name() {
    let world = World::new();
    let (steady, client) = world.start_with_project();
    let pushed = world.create(&client, new_worktree(None, None));
    let pushed_name = branch(&pushed.cwd);
    let args = ["push", "-q", "-u", "origin", &pushed_name];
    git(Path::new(&pushed.cwd), &args);
    let chosen = world.create(&client, new_worktree(None, None));
    git(Path::new(&chosen.cwd), &["checkout", "-q", "-b", "mine"]);
    let last = world.create(&client, new_worktree(None, None));

    give_title(&steady, &pushed.id, "Pushed");
    give_title(&steady, &chosen.id, "Chosen");
    give_title(&steady, &last.id, "Last");
    wait_for("the last one's name", || {
        branch(&last.cwd).contains("last").then_some(())
    });
    assert_eq!(branch(&pushed.cwd), pushed_name);
    assert_eq!(branch(&chosen.cwd), "mine");
}

#[test]
fn a_thread_with_a_title_gives_its_branch_that_name_at_once() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    let workspace = new_worktree(None, None);
    let outcome = world.try_create(&client, &world.repo, Some("Tidy up"), workspace);
    assert_hex_after(&branch(&created(outcome).cwd), "stead/tidy-up-", 4);
}

#[test]
fn the_settings_say_where_worktrees_go_and_what_their_branches_start_with() {
    let world = World::new();
    let elsewhere = world.root.join("trees");
    world.configure(&format!(
        "[worktree]\ndir = \"{}\"\n[projects.\"{{repo}}\".worktree]\nbranch_prefix = \"me/x\"\n",
        elsewhere.display()
    ));
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, Some("fix")));
    assert_hex_after(&branch(&thread.cwd), "me/x/fix-", 4);
    let parent = Path::new(&thread.cwd).parent();
    assert_eq!(parent, Some(&*elsewhere.join("stead")));
}

#[test]
fn a_thread_works_where_the_settings_or_the_request_say() {
    let world = World::new();
    world.configure("[threads]\ndefault_workspace = \"worktree\"\n");
    let (_steady, client) = world.start_with_project();
    let sub = world.repo.join("sub");
    fs::create_dir(&sub).unwrap();

    let by_default = world.create(&client, None);
    assert!(Path::new(&by_default.cwd).starts_with(world.worktrees()));
    let worktree = PathBuf::from(&by_default.cwd);
    // Whoever is in a Worktree already stays there.
    for (cwd, workspace, expected) in [
        (&worktree, None, &worktree),
        (&worktree, Some(WorkspaceStrategy::Checkout), &world.repo),
        (&sub, Some(WorkspaceStrategy::Checkout), &sub),
        (
            &world.repo,
            Some(WorkspaceStrategy::ExistingWorktree {
                path: by_default.cwd.clone(),
            }),
            &worktree,
        ),
    ] {
        let thread = created(world.try_create(&client, cwd, None, workspace.clone()));
        assert_eq!(Path::new(&thread.cwd), expected, "{workspace:?}");
        assert_eq!(thread.project_id, by_default.project_id);
    }
    assert_eq!(world.linked(), 1);

    // Outside any Project there are no Worktrees.
    let outside = world.root.join("outside");
    fs::create_dir(&outside).unwrap();
    let thread = created(world.try_create(&client, &outside, None, None));
    assert_eq!(Path::new(&thread.cwd), outside);
}

#[test]
fn a_project_can_have_its_threads_work_somewhere_else_than_the_rest() {
    let world = World::new();
    world.configure(
        "[threads]\ndefault_workspace = \"worktree\"\n\
         [projects.\"{repo}\".threads]\ndefault_workspace = \"checkout\"\n",
    );
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, None);
    assert_eq!(Path::new(&thread.cwd), world.repo);
}

#[test]
fn a_workspace_that_a_thread_cannot_have_is_refused() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    let outside = world.root.join("outside");
    fs::create_dir(&outside).unwrap();
    let existing = |path: &Path| {
        let path = utf8(path).to_owned();
        Some(WorkspaceStrategy::ExistingWorktree { path })
    };
    for (cwd, workspace) in [
        (&outside, new_worktree(None, None)),
        (&world.repo, existing(&outside)),
        (&world.repo, existing(&world.repo)),
        (&world.repo, existing(&world.root.join("gone"))),
        (&world.repo, existing(Path::new("relative"))),
    ] {
        let error = refused(world.try_create(&client, cwd, None, workspace.clone()));
        assert_eq!(error.code, ErrorCode::InvalidWorkspace, "{workspace:?}");
    }
    // What is wrong with the rest of the request is found before anything is made.
    let workspace = new_worktree(None, None);
    let error = refused(world.try_create(&client, &world.repo, Some(" "), workspace));
    assert_eq!(error.code, ErrorCode::InvalidTitle);
    assert_eq!(world.linked(), 0);
}

#[test]
fn a_missing_worktree_is_made_again_before_a_turn() {
    let world = World::new();
    let scenario = Scenario::claude().with_turn(says("one"));
    let claude = FakeClaude::install(&world.home, &scenario);
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let work = commit(Path::new(&thread.cwd), "work");
    let name = branch(&thread.cwd);

    // Before any process, and while one runs in the directory that goes.
    let follower = Follower::follow(client, thread.id.clone());
    for turn in 1..=2 {
        fs::remove_dir_all(&thread.cwd).unwrap();
        follower.send("Go on");
        let items = follower.wait_for_turns(turn);
        assert_eq!(
            outcomes(&items),
            vec![TurnOutcome::Completed; turn],
            "{:#?}",
            shape(&items)
        );
        assert_eq!(branch(&thread.cwd), name);
        assert_eq!(head(&thread.cwd), work);
        assert_eq!(claude.launches().len(), turn);
        assert_eq!(claude.env("PWD").as_deref(), Some(&*thread.cwd));
    }
}

#[test]
fn a_missing_worktree_is_made_again_on_the_branch_it_was_on() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    git(Path::new(&thread.cwd), &["checkout", "-q", "-b", "mine"]);
    let work = commit(Path::new(&thread.cwd), "work");
    fs::remove_dir_all(&thread.cwd).unwrap();

    let opened = open_terminal(&client, &thread.id);
    let Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) = opened else {
        panic!("no Terminal: {opened:?}");
    };
    assert_eq!(branch(&thread.cwd), "mine");
    assert_eq!(head(&thread.cwd), work);
    let said = Path::new(&thread.cwd).join("where");
    wait_for("the Terminal's directory", || {
        let text = fs::read_to_string(&said).ok()?;
        (text.trim() == thread.cwd).then_some(())
    });
    let closed = client.request(RequestBody::TerminalClose { terminal_id });
    assert_eq!(
        outcome(&client, closed),
        Outcome::Result(ResponseBody::TerminalClosed)
    );
}

#[test]
fn a_worktree_whose_branch_is_gone_stays_missing_and_the_user_hears_why() {
    let world = World::new();
    let claude = FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("never")));
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let name = branch(&thread.cwd);
    fs::remove_dir_all(&thread.cwd).unwrap();
    git(&world.repo, &["worktree", "prune"]);
    git(&world.repo, &["branch", "-q", "-D", &name]);

    let error = refused(open_terminal(&client, &thread.id));
    assert_eq!(error.code, ErrorCode::WorktreeFailed);
    let follower = Follower::follow(client, thread.id);
    follower.send("Go on");
    let items = follower.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Failed]);
    let [(NoticeLevel::Error, text)] = &notices(&follower)[..] else {
        panic!("not one error: {:#?}", shape(&items));
    };
    assert!(text.contains(&name), "{text}");
    assert!(claude.launches().is_empty());
}

#[test]
fn the_first_turn_waits_for_the_setup_command() {
    let world = World::new();
    world.configure(&with_setup(
        "until [ -e ../go ]; do sleep 0.02; done; echo \"$STEAD_THREAD\" > ready",
    ));
    let claude = FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let follower = Follower::follow(client, thread.id.clone());
    follower.send("Go");
    let tabs = wait_for("the setup Tab", || {
        Some(setup_tabs(&steady, &thread)).filter(|tabs| !tabs.is_empty())
    });
    assert_eq!(tabs.len(), 1);
    assert_eq!(follower.state(), ThreadState::Working);
    // Long enough for a Harness to have started.
    thread::sleep(Duration::from_millis(300));
    assert!(claude.launches().is_empty());

    fs::write(world.worktrees().join("go"), "").unwrap();
    let items = follower.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
    let ready = fs::read_to_string(Path::new(&thread.cwd).join("ready")).unwrap();
    assert_eq!(ready.trim(), thread.id.as_str());
    // The Tab stays, with what the command said.
    assert_eq!(setup_tabs(&steady, &thread), tabs);
}

#[test]
fn a_failed_setup_waits_for_a_retry_that_succeeds() {
    let world = World::new();
    world.configure(&with_setup("test -e ../mended || exit 3"));
    let claude = FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let follower = Follower::follow(client, thread.id.clone());
    wait_for_state(&follower, ThreadState::SetupFailed);
    follower.wait_until("the notice", |items| !items.is_empty());
    let [(NoticeLevel::Error, text)] = &notices(&follower)[..] else {
        panic!("not one error: {:?}", notices(&follower));
    };
    assert!(text.contains("code 3"), "{text}");
    // A message waits too.
    follower.send("Go");
    assert_eq!(follower.state(), ThreadState::SetupFailed);

    let retried = Outcome::Result(ResponseBody::ThreadSetupRetried);
    assert_eq!(setup_request(&follower.client, retry, &thread.id), retried);
    follower.wait_until("the second notice", |_| notices(&follower).len() == 2);
    wait_for_state(&follower, ThreadState::SetupFailed);
    assert!(claude.launches().is_empty());

    fs::write(world.worktrees().join("mended"), "").unwrap();
    assert_eq!(setup_request(&follower.client, retry, &thread.id), retried);
    assert_eq!(
        outcomes(&follower.wait_for_turns(1)),
        [TurnOutcome::Completed]
    );
    assert_eq!(setup_tabs(&steady, &thread).len(), 3);
    for request in [retry, continue_anyway] {
        let error = refused(setup_request(&follower.client, request, &thread.id));
        assert_eq!(error.code, ErrorCode::SetupNotFailed);
    }
}

#[test]
fn a_thread_can_go_on_without_its_setup() {
    let world = World::new();
    world.configure(&with_setup("exit 1"));
    let claude = FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let follower = Follower::follow(client, thread.id.clone());
    follower.send("Go");
    wait_for_state(&follower, ThreadState::SetupFailed);
    // Another Thread there waits for the user as well.
    let path = thread.cwd.clone();
    let workspace = Some(WorkspaceStrategy::ExistingWorktree { path });
    let second = world.create(&follower.client, workspace);
    assert_eq!(second.state, ThreadState::SetupFailed);
    assert!(claude.launches().is_empty());

    assert_eq!(
        setup_request(&follower.client, continue_anyway, &thread.id),
        Outcome::Result(ResponseBody::ThreadSetupContinued)
    );
    assert_eq!(
        outcomes(&follower.wait_for_turns(1)),
        [TurnOutcome::Completed]
    );
    let second = Follower::follow(follower.client, second.id);
    assert_eq!(second.state(), ThreadState::Idle);
}

#[test]
fn messages_that_a_setup_holds_back_can_be_withdrawn_and_stopped() {
    let world = World::new();
    world.configure(&with_setup("exit 1"));
    let claude = FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let follower = Follower::follow(client, thread.id.clone());
    let first = follower.send("First");
    let second = follower.client.request(RequestBody::ThreadSend {
        thread_id: thread.id.clone(),
        text: "Second".to_owned(),
        follow_up: None,
    });
    let Outcome::Result(ResponseBody::ThreadSent {
        item_id: second,
        queued: true,
    }) = outcome(&follower.client, second)
    else {
        panic!("the second message wasn't queued");
    };
    wait_for_state(&follower, ThreadState::SetupFailed);

    // No Harness has the first one, and the second one takes its place.
    let withdraw = follower.client.request(RequestBody::ThreadMessageWithdraw {
        thread_id: thread.id.clone(),
        item_id: first,
    });
    let withdrawn = ResponseBody::ThreadMessageWithdrawn {
        outcome: WithdrawalOutcome::Withdrawn,
    };
    assert_eq!(
        outcome(&follower.client, withdraw),
        Outcome::Result(withdrawn)
    );
    follower.wait_until("the second message", |items| {
        items.iter().any(|item| item.id == second)
    });

    // A Stop takes that one back, so nothing runs once the Thread goes on without its setup.
    let stop = follower.client.request(RequestBody::ThreadStop {
        thread_id: thread.id.clone(),
    });
    assert_eq!(
        outcome(&follower.client, stop),
        Outcome::Result(ResponseBody::ThreadStopRequested)
    );
    assert_eq!(follower.state(), ThreadState::SetupFailed);
    setup_request(&follower.client, continue_anyway, &thread.id);
    wait_for_state(&follower, ThreadState::Idle);
    assert!(claude.launches().is_empty());

    // The next message does, and then the one that was taken back.
    claude.script(
        &Scenario::claude()
            .with_turn(says("one"))
            .with_turn(says("two")),
    );
    follower.send("Third");
    let items = follower.wait_for_turns(2);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed; 2]);
    let said = shape(&items);
    let sent = said.iter().filter(|it| it.starts_with("user: "));
    assert_eq!(
        sent.collect::<Vec<_>>(),
        ["user: First", "user: Second", "user: Third", "user: Second"]
    );
}

#[test]
fn closing_the_setup_terminal_fails_the_setup() {
    let world = World::new();
    world.configure(&with_setup("exec sleep 60"));
    let (steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let tabs = wait_for("the setup Tab", || {
        Some(setup_tabs(&steady, &thread)).filter(|tabs| !tabs.is_empty())
    });
    steady.terminals().close(&tabs[0]).unwrap();
    let follower = Follower::follow(client, thread.id);
    wait_for_state(&follower, ThreadState::SetupFailed);
}

#[test]
fn a_setup_command_goes_on_while_steady_restarts() {
    let world = World::new();
    world.configure(&with_setup("until [ -e ../go ]; do sleep 0.02; done"));
    FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let follower = Follower::follow(client, thread.id.clone());
    follower.send("Go");
    let tabs = wait_for("the setup Tab", || {
        Some(setup_tabs(&steady, &thread)).filter(|tabs| !tabs.is_empty())
    });
    let thread_id = follower.stop_with(steady);
    // It ends while no Steady runs.
    fs::write(world.worktrees().join("go"), "").unwrap();

    let steady = world.start();
    let follower = Follower::follow(world.home.connect().0, thread_id);
    assert_eq!(
        outcomes(&follower.wait_for_turns(1)),
        [TurnOutcome::Completed]
    );
    assert_eq!(setup_tabs(&steady, &thread), tabs);
}

#[test]
fn a_worktree_that_is_made_again_is_set_up_again() {
    let world = World::new();
    world.configure(&with_setup("touch installed"));
    FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let installed = Path::new(&thread.cwd).join("installed");
    wait_for("the setup", || installed.exists().then_some(()));
    // The command can be done before its Tab is there.
    let first = wait_for("the setup Tab", || {
        Some(setup_tabs(&steady, &thread)).filter(|tabs| !tabs.is_empty())
    });
    wait_for("its end", || {
        let read = |connection: &_| db_terminals::get(connection, &first[0]);
        let terminal = steady.database().read(read).unwrap().unwrap();
        (terminal.state != stead_protocol::terminal::TerminalState::Running).then_some(())
    });
    fs::remove_dir_all(&thread.cwd).unwrap();

    let follower = Follower::follow(client, thread.id.clone());
    follower.send("Go");
    assert_eq!(
        outcomes(&follower.wait_for_turns(1)),
        [TurnOutcome::Completed]
    );
    assert!(installed.exists());
    assert_eq!(setup_tabs(&steady, &thread).len(), 2);
}

#[test]
fn a_workflow_gets_its_worktree_once_that_is_set_up() {
    let world = World::new();
    world.configure(&with_setup("sleep 0.1; touch installed"));
    let (steady, client) = world.start_with_project();
    let new = NewWorktree {
        repo: utf8(&world.repo).to_owned(),
        branch: Some("from a workflow".to_owned()),
        fetch: Some(false),
        ..NewWorktree::default()
    };
    let made = steady.worktrees().create(&new).unwrap();
    assert!(Path::new(&made.path).join("installed").exists());
    assert_eq!(branch(&made.path), made.branch);
    assert_hex_after(&made.branch, "stead/from-a-workflow-", 4);
    // A Thread can use it from then on.
    let path = made.path.clone();
    let workspace = Some(WorkspaceStrategy::ExistingWorktree { path });
    assert_eq!(world.create(&client, workspace).cwd, made.path);
}

#[test]
fn a_workflow_gets_an_error_when_the_setup_fails() {
    let world = World::new();
    world.configure(&with_setup("exit 7"));
    let (steady, _client) = world.start_with_project();
    let new = NewWorktree {
        repo: utf8(&world.repo).to_owned(),
        ..NewWorktree::default()
    };
    match steady.worktrees().create(&new) {
        Err(CreateError::SetupFailed { path, reason }) => {
            assert!(Path::new(&path).is_dir());
            assert!(reason.contains("code 7"), "{reason}");
        }
        other => panic!("the setup didn't fail: {other:?}"),
    }
    let base = Some("no-such-branch".to_owned());
    let error = steady.worktrees().create(&NewWorktree { base, ..new });
    assert!(matches!(error, Err(CreateError::Refused(_))), "{error:?}");
}

#[test]
fn a_repeated_request_makes_one_worktree() {
    let world = World::new();
    let (steady, client) = world.start_with_project();
    drop(client);
    let online = Arc::new(AtomicBool::new(true));
    let (client, _) = world.home.connect_while(Arc::clone(&online));
    // Steady stops while git makes the Worktree.
    let slow = world.slow_down_checkouts();
    let request = client.request(RequestBody::ThreadCreate {
        cwd: utf8(&world.repo).to_owned(),
        title: None,
        options: None,
        workspace: new_worktree(None, None).map(Box::new),
    });
    wait_for("git to start", || (world.linked() == 1).then_some(()));
    let half_made = git(&world.repo, &["branch", "--list", "stead/*"]);
    online.store(false, Ordering::SeqCst);
    // Every connection drops with the Steady that had them, and the next one is asked again.
    drop(steady);
    fs::remove_file(slow).unwrap();
    let _steady = world.start();
    online.store(true, Ordering::SeqCst);
    let thread = created(outcome(&client, request));
    assert_eq!(world.linked(), 1);
    assert_eq!(git(Path::new(&thread.cwd), &["status", "--porcelain"]), "");
    let branches = git(&world.repo, &["branch", "--list", "stead/*"]);
    assert_eq!(branches.lines().count(), 1, "{branches}");
    assert_ne!(branches, half_made);
}

#[test]
fn nobody_works_in_a_worktree_that_is_only_half_there() {
    let world = World::new();
    let slow = world.slow_down_checkouts();
    fs::remove_file(&slow).unwrap();
    let claude = FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    fs::remove_dir_all(&thread.cwd).unwrap();
    fs::write(&slow, "").unwrap();

    // The message has git make it again, and Steady stops part way.
    let follower = Follower::follow(client, thread.id.clone());
    follower.send("Go");
    let half = Path::new(&thread.cwd);
    wait_for("half a Worktree", || half.is_dir().then_some(()));
    thread::sleep(Duration::from_millis(300));
    assert!(claude.launches().is_empty());
    let thread_id = follower.stop_with(steady);
    assert!(claude.launches().is_empty());

    // The next one finishes it, and the message is still there.
    fs::remove_file(&slow).unwrap();
    let _steady = world.start();
    let follower = Follower::follow(world.home.connect().0, thread_id);
    let items = follower.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
    assert_eq!(notices(&follower), []);
    assert_eq!(git(half, &["status", "--porcelain"]), "");
    assert!(half.join("z-last.txt").exists());
}

#[test]
fn a_missing_worktree_without_a_branch_keeps_its_commits() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    git(Path::new(&thread.cwd), &["checkout", "-q", "--detach"]);
    let work = commit(Path::new(&thread.cwd), "on no branch");
    fs::remove_dir_all(&thread.cwd).unwrap();
    let opened = open_terminal(&client, &thread.id);
    assert!(matches!(opened, Outcome::Result(_)), "{opened:?}");
    assert_eq!(head(&thread.cwd), work);
    assert_eq!(branch(&thread.cwd), "");
}

#[test]
fn a_try_that_fails_still_knows_what_a_missing_worktree_was_on() {
    let world = World::new();
    let (_steady, client) = world.start_with_project();
    let broken = world.root.join("broken");
    let hook = world.repo.join(".git/hooks/post-checkout");
    for change in [
        &["checkout", "-q", "--detach"][..],
        &["checkout", "-q", "-b", "mine"],
    ] {
        let thread = world.create(&client, new_worktree(None, None));
        git(Path::new(&thread.cwd), change);
        let work = commit(Path::new(&thread.cwd), "work");
        let name = branch(&thread.cwd);
        fs::remove_dir_all(&thread.cwd).unwrap();

        fs::write(&broken, "").unwrap();
        common::write_script(&hook, &format!("test ! -e '{}'", utf8(&broken)));
        for _ in 0..2 {
            let error = refused(open_terminal(&client, &thread.id));
            assert_eq!(error.code, ErrorCode::WorktreeFailed, "{change:?}");
            assert!(!Path::new(&thread.cwd).exists());
        }
        fs::remove_file(&broken).unwrap();
        let opened = open_terminal(&client, &thread.id);
        assert!(matches!(opened, Outcome::Result(_)), "{opened:?}");
        assert_eq!(head(&thread.cwd), work, "{change:?}");
        assert_eq!(branch(&thread.cwd), name);
        fs::remove_file(&hook).unwrap();
    }
}

#[test]
fn what_a_stopped_removal_left_never_passes_for_a_worktree() {
    let world = World::new();
    let claude = FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let path = Path::new(&thread.cwd);
    let work = commit(path, "work");
    drop(client);
    drop(steady);
    // Steady was stopped while git removed the half that an earlier one had made. Git removes the
    // link to the repository before most files.
    fs::remove_file(path.join(".git")).unwrap();
    fs::write(path.join("left"), "").unwrap();
    let database = rusqlite::Connection::open(world.home.paths().database()).unwrap();
    let update = "UPDATE worktrees SET stage = '\"bringing_back\"'";
    assert_eq!(database.execute(update, []).unwrap(), 1);
    drop(database);

    let _steady = world.start();
    let follower = Follower::follow(world.home.connect().0, thread.id.clone());
    follower.send("Go");
    let items = follower.wait_for_turns(1);
    assert_eq!(
        outcomes(&items),
        [TurnOutcome::Completed],
        "{:#?}",
        shape(&items)
    );
    assert_eq!(head(&thread.cwd), work);
    assert_eq!(git(path, &["status", "--porcelain"]), "");
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn files_in_the_place_of_a_worktree_stay_and_the_user_hears_of_them() {
    let world = World::new();
    let claude = FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let path = Path::new(&thread.cwd);
    let follower = Follower::follow(client, thread.id.clone());
    follower.send("One");
    follower.wait_for_turns(1);

    // A tool writes to the path of the Worktree after that has gone.
    fs::remove_dir_all(path).unwrap();
    fs::create_dir(path).unwrap();
    let cache = path.join("cache");
    fs::write(&cache, "mine").unwrap();
    let error = refused(open_terminal(&follower.client, &thread.id));
    assert_eq!(error.code, ErrorCode::WorktreeFailed);
    follower.send("Two");
    let items = follower.wait_for_turns(2);
    let failed = [TurnOutcome::Completed, TurnOutcome::Failed];
    assert_eq!(outcomes(&items), failed, "{:#?}", shape(&items));
    let [(NoticeLevel::Error, text)] = &notices(&follower)[..] else {
        panic!("not one error: {:#?}", shape(&items));
    };
    assert!(text.contains(&thread.cwd), "{text}");
    assert_eq!(fs::read_to_string(&cache).unwrap(), "mine");
    assert_eq!(claude.launches().len(), 1);

    // An empty directory is in nobody's way.
    fs::remove_file(&cache).unwrap();
    follower.send("Three");
    let items = follower.wait_for_turns(3);
    assert_eq!(outcomes(&items)[2], TurnOutcome::Completed);
    assert_eq!(git(path, &["status", "--porcelain"]), "");
}

#[test]
fn a_retry_makes_a_missing_worktree_again() {
    let world = World::new();
    world.configure(&with_setup("test -e ../mended"));
    FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));
    let (_steady, client) = world.start_with_project();
    let thread = world.create(&client, new_worktree(None, None));
    let follower = Follower::follow(client, thread.id.clone());
    wait_for_state(&follower, ThreadState::SetupFailed);
    fs::remove_dir_all(&thread.cwd).unwrap();
    fs::write(world.worktrees().join("mended"), "").unwrap();
    setup_request(&follower.client, retry, &thread.id);
    follower.send("Go");
    assert_eq!(
        outcomes(&follower.wait_for_turns(1)),
        [TurnOutcome::Completed]
    );
    assert_eq!(git(Path::new(&thread.cwd), &["status", "--porcelain"]), "");
}

#[test]
fn each_way_to_write_a_base_starts_from_what_it_names() {
    let world = World::new();
    git(&world.repo, &["remote", "set-head", "origin", "main"]);
    let (_steady, client) = world.start_with_project();
    git(&world.repo, &["checkout", "-q", "-b", "feat"]);
    let checked_out = commit(&world.repo, "on feat");
    let newest = world.push_from_elsewhere("main");
    for (base, expected) in [
        ("HEAD", &checked_out),
        ("@", &checked_out),
        ("origin/HEAD", &newest),
        ("refs/remotes/origin/HEAD", &newest),
        ("remotes/origin/HEAD", &newest),
        ("origin", &newest),
        ("main", &newest),
        ("heads/main", &newest),
        ("refs/heads/main", &newest),
        ("origin/main", &newest),
        ("remotes/origin/main", &newest),
        ("refs/remotes/origin/main", &newest),
    ] {
        // Each has to fetch by itself.
        let known = "refs/remotes/origin/main";
        git(&world.repo, &["update-ref", known, "feat~1"]);
        let thread = world.create(&client, new_worktree(Some(base), None));
        assert_eq!(&head(&thread.cwd), expected, "{base}");
        let log = Follower::follow(world.home.connect().0, thread.id);
        wait_for("the log", || {
            log.client.thread_log(log.subscription()).map(drop)
        });
        assert_eq!(notices(&log), [], "{base}");
    }
    let workspace = new_worktree(Some("refs/heads/HEAD"), None);
    let error = refused(world.try_create(&client, &world.repo, None, workspace));
    assert_eq!(error.code, ErrorCode::WorktreeFailed);
}
