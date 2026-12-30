//! Seam 4 git tests for Worktrees on real temp repositories, through `stead-client` against a real
//! Steady: where a new Thread works, fetching its base ref, naming and renaming its branch, making
//! a missing Worktree again, and the setup command.

mod common;
#[path = "common/github.rs"]
mod github;

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::claude::{FakeClaude, Follower, outcomes, says, shape};
use common::{Home, outcome, wait_for, write_script};
use github::{FakeGitHub, TOKEN};
use stead_client::Client;
use stead_daemon::database::links::{self, BranchNews, LinkedBy, News};
use stead_daemon::database::{
    WriteTx, holders as db_holders, open_items, terminals as db_terminals, threads as db_threads,
    worktrees as db_worktrees,
};
use stead_daemon::forge::{Item, LinkKind, PullRequest, Reference, Repository};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_daemon::worktrees::{CreateError, NewWorktree};
use stead_fake_harness::Scenario;
use stead_protocol::Timestamp;
use stead_protocol::git_status::PullRequestState;
use stead_protocol::layout::TabKind;
use stead_protocol::request::{
    ErrorCode, Outcome, RequestBody, RequestError, ResponseBody, WithdrawalOutcome,
    WorktreeKeepReason,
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

    #[track_caller]
    fn start(&self) -> RunningSteady {
        self.home.start(Options {
            requests: Arc::new(SteadyRequests),
            ..self.home.options()
        })
    }

    /// Starts Steady with the Project, and a client.
    #[track_caller]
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

    #[track_caller]
    fn create(&self, client: &Client, workspace: Option<WorkspaceStrategy>) -> Thread {
        created(self.try_create(client, &self.repo, None, workspace))
    }

    #[track_caller]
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
#[track_caller]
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

const SETUP_RESTART_WATCHDOG_INTERVAL: Duration = Duration::from_secs(30);

fn read_diagnostic_file(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) if bytes.is_empty() => "<empty>".to_owned(),
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim_end().to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "<absent>".to_owned(),
        Err(error) => format!("<unreadable: {error}>"),
    }
}

fn describe_path_presence(path: &Path) -> String {
    match path.try_exists() {
        Ok(true) => "present".to_owned(),
        Ok(false) => "absent".to_owned(),
        Err(error) => format!("unknown ({error})"),
    }
}

fn list_diagnostic_dir(dir: &Path) -> String {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return "<absent>".to_owned(),
        Err(error) => return format!("<unreadable: {error}>"),
    };
    let mut names: Vec<String> = entries
        .map(|entry| match entry {
            Ok(entry) => entry.file_name().to_string_lossy().into_owned(),
            Err(error) => format!("<entry error: {error}>"),
        })
        .collect();
    names.sort();
    if names.is_empty() {
        "<empty>".to_owned()
    } else {
        names.join(", ")
    }
}

#[derive(Clone)]
struct SetupRestartPaths {
    go: PathBuf,
    setup_log: PathBuf,
    steady_socket: PathBuf,
    steady_lock: PathBuf,
    holder_sockets: PathBuf,
    holder_spools: PathBuf,
    fake_launches: PathBuf,
}

struct SetupRestartState {
    started_at: Instant,
    phase: &'static str,
    phase_entered_at: Instant,
    paths: Option<SetupRestartPaths>,
    dumped_on_panic: bool,
    done: bool,
}

impl SetupRestartState {
    fn snapshot(&self) -> SetupRestartSnapshot {
        let now = Instant::now();
        SetupRestartSnapshot {
            elapsed: now.saturating_duration_since(self.started_at),
            phase: self.phase,
            in_phase: now.saturating_duration_since(self.phase_entered_at),
            paths: self.paths.clone(),
        }
    }
}

struct SetupRestartSnapshot {
    elapsed: Duration,
    phase: &'static str,
    in_phase: Duration,
    paths: Option<SetupRestartPaths>,
}

impl SetupRestartSnapshot {
    fn print(&self, trigger: &str) {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "setup-restart diagnostic ({trigger}, +{:.3}s): phase={} (in phase for {:.3}s)",
            self.elapsed.as_secs_f64(),
            self.phase,
            self.in_phase.as_secs_f64(),
        );
        if let Some(paths) = &self.paths {
            let _ = writeln!(
                out,
                "  go {}: {}",
                paths.go.display(),
                describe_path_presence(&paths.go),
            );
            let _ = writeln!(
                out,
                "  steady socket {}: {}",
                paths.steady_socket.display(),
                describe_path_presence(&paths.steady_socket),
            );
            let _ = writeln!(
                out,
                "  steady lock {}: {}",
                paths.steady_lock.display(),
                describe_path_presence(&paths.steady_lock),
            );
            let _ = writeln!(
                out,
                "  holder sockets {}: {}",
                paths.holder_sockets.display(),
                list_diagnostic_dir(&paths.holder_sockets),
            );
            let _ = writeln!(
                out,
                "  holder spools {}: {}",
                paths.holder_spools.display(),
                list_diagnostic_dir(&paths.holder_spools),
            );
            let _ = writeln!(
                out,
                "  setup log {}:\n{}",
                paths.setup_log.display(),
                read_diagnostic_file(&paths.setup_log),
            );
            let _ = writeln!(
                out,
                "  fake claude launches {}:\n{}",
                paths.fake_launches.display(),
                read_diagnostic_file(&paths.fake_launches),
            );
        }
        eprint!("{out}");
    }
}

struct SetupRestartShared {
    state: Mutex<SetupRestartState>,
    wake: Condvar,
}

fn dump_setup_restart_on_panic(shared: &SetupRestartShared) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.dumped_on_panic {
        return;
    }
    state.dumped_on_panic = true;
    let snapshot = state.snapshot();
    drop(state);
    snapshot.print("panic");
}

struct SetupRestartPanicSnapshot {
    shared: Arc<SetupRestartShared>,
}

impl Drop for SetupRestartPanicSnapshot {
    fn drop(&mut self) {
        if thread::panicking() {
            dump_setup_restart_on_panic(&self.shared);
        }
    }
}

struct SetupRestartDiagnostics {
    shared: Arc<SetupRestartShared>,
    watchdog: Option<thread::JoinHandle<()>>,
}

impl SetupRestartDiagnostics {
    fn start(interval: Duration) -> Self {
        let now = Instant::now();
        let shared = Arc::new(SetupRestartShared {
            state: Mutex::new(SetupRestartState {
                started_at: now,
                phase: "init",
                phase_entered_at: now,
                paths: None,
                dumped_on_panic: false,
                done: false,
            }),
            wake: Condvar::new(),
        });
        let watchdog_shared = Arc::clone(&shared);
        let watchdog = thread::Builder::new()
            .name("setup-restart-watchdog".to_owned())
            .spawn(move || {
                let mut state = watchdog_shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut next_report = Instant::now() + interval;
                while !state.done {
                    let wait = next_report.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        let snapshot = state.snapshot();
                        drop(state);
                        snapshot.print("watchdog");
                        next_report = Instant::now() + interval;
                        state = watchdog_shared
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        continue;
                    }
                    let (guard, _) = watchdog_shared
                        .wake
                        .wait_timeout(state, wait)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state = guard;
                }
            })
            .expect("spawn setup-restart watchdog thread");
        Self {
            shared,
            watchdog: Some(watchdog),
        }
    }

    fn attach(&self, world: &World, go: PathBuf, setup_log: PathBuf) {
        let paths = world.home.paths();
        let root = world.home.root();
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.paths = Some(SetupRestartPaths {
            go,
            setup_log,
            steady_socket: paths.socket(),
            steady_lock: paths.lock(),
            holder_sockets: root.join("h"),
            holder_spools: root.join("state/holders"),
            fake_launches: root.join("fake/launches"),
        });
    }

    fn snapshot_on_panic(&self) -> SetupRestartPanicSnapshot {
        SetupRestartPanicSnapshot {
            shared: Arc::clone(&self.shared),
        }
    }

    fn enter(&self, phase: &'static str) {
        let now = Instant::now();
        let elapsed = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.phase = phase;
            state.phase_entered_at = now;
            now.saturating_duration_since(state.started_at)
        };
        eprintln!(
            "setup-restart diagnostic: +{:.3}s enter phase={phase}",
            elapsed.as_secs_f64()
        );
    }
}

impl Drop for SetupRestartDiagnostics {
    fn drop(&mut self) {
        if thread::panicking() {
            dump_setup_restart_on_panic(&self.shared);
        }
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.done = true;
            self.shared.wake.notify_all();
        }
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
    }
}

#[test]
fn a_setup_command_goes_on_while_steady_restarts() {
    let diagnostics = SetupRestartDiagnostics::start(SETUP_RESTART_WATCHDOG_INTERVAL);
    diagnostics.enter("world_new");
    let world = World::new();
    let go = world.worktrees().join("go");
    let setup_log = world.worktrees().join("setup.log");
    diagnostics.attach(&world, go.clone(), setup_log);
    let _panic_snapshot = diagnostics.snapshot_on_panic();

    diagnostics.enter("configure_and_install");
    world.configure(&with_setup(
        "printf \"setup start pid=%s\\n\" \"$$\" >> ../setup.log; \
         until [ -e ../go ]; do sleep 0.02; done; \
         printf \"setup exit pid=%s\\n\" \"$$\" >> ../setup.log",
    ));
    FakeClaude::install(&world.home, &Scenario::claude().with_turn(says("done")));

    diagnostics.enter("start_with_project");
    let (steady, client) = world.start_with_project();

    diagnostics.enter("create");
    let thread = world.create(&client, new_worktree(None, None));

    diagnostics.enter("follow");
    let follower = Follower::follow(client, thread.id.clone());

    diagnostics.enter("send");
    follower.send("Go");

    diagnostics.enter("wait_for_setup_tab");
    let tabs = wait_for("the setup Tab", || {
        Some(setup_tabs(&steady, &thread)).filter(|tabs| !tabs.is_empty())
    });

    diagnostics.enter("stop_with: drop follower");
    let thread_id = follower.thread_id.clone();
    drop(follower);
    diagnostics.enter("stop_with: drop steady");
    drop(steady);

    diagnostics.enter("write_go");
    // It ends while no Steady runs.
    fs::write(&go, "").unwrap();

    diagnostics.enter("restart: start steady");
    let steady = world.start();

    diagnostics.enter("restart: connect");
    let client = world.home.connect().0;

    diagnostics.enter("restart: follow");
    let follower = Follower::follow(client, thread_id);

    diagnostics.enter("wait_for_turns");
    let items = follower.wait_for_turns(1);

    diagnostics.enter("assert");
    assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
    assert_eq!(setup_tabs(&steady, &thread), tabs);

    diagnostics.enter("teardown: drop follower");
    drop(follower);
    diagnostics.enter("teardown: drop steady");
    drop(steady);
    drop(_panic_snapshot);
    diagnostics.enter("teardown: drop world");
    drop(world);
    diagnostics.enter("done");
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

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const HOUR: Duration = Duration::from_secs(60 * 60);
const GITHUB_REPO: &str = "soodoh/stead";

struct PruneOutcome {
    dry_run: bool,
    removed: Vec<stead_protocol::request::PrunedWorktree>,
    kept: Vec<stead_protocol::request::KeptWorktree>,
    pruned_pull_refs: Vec<stead_protocol::request::PrunedPullRef>,
}

fn prune(client: &Client, dry_run: bool) -> PruneOutcome {
    let request = client.request(RequestBody::WorktreePrune { dry_run });
    match outcome(client, request) {
        Outcome::Result(ResponseBody::WorktreePruned {
            dry_run,
            removed,
            kept,
            pruned_pull_refs,
        }) => PruneOutcome {
            dry_run,
            removed,
            kept,
            pruned_pull_refs,
        },
        other => panic!("expected WorktreePruned, got {other:?}"),
    }
}

fn archive_thread_via_client(client: &Client, thread_id: &ThreadId) {
    let request = client.request(RequestBody::ThreadArchive {
        thread_id: thread_id.clone(),
    });
    assert_eq!(
        outcome(client, request),
        Outcome::Result(ResponseBody::ThreadArchived)
    );
}

fn has_local_branch(repo: &Path, name: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ])
        .status()
        .unwrap()
        .success()
}

fn has_ref(repo: &Path, ref_name: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["show-ref", "--verify", "--quiet", ref_name])
        .status()
        .unwrap()
        .success()
}

/// Initializes a repository backed by a local bare `origin.git` aliased as
/// `git@github.com:Soodoh/Stead.git` so `git` stays local while Steady queries `FakeGitHub`.
fn init_github_repo(root: &Path, name: &str, origin_name: &str) -> (PathBuf, PathBuf) {
    let repo = root.join(name);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    commit(&repo, "first");
    let origin = root.join(origin_name);
    git(root, &["clone", "-q", "--bare", utf8(&repo), utf8(&origin)]);
    let remote_url = format!("git@github.com:{GITHUB_REPO}.git");
    let instead = format!("url.{}.insteadOf", utf8(&origin));
    git(&repo, &["config", &instead, &remote_url]);
    git(&repo, &["remote", "add", "origin", &remote_url]);
    git(&repo, &["fetch", "-q", "origin"]);
    (repo, origin)
}

fn install_gh_token(root: &Path) {
    let script = format!(r#"[ "$*" = "auth token --hostname github.com" ] && echo {TOKEN}"#);
    write_script(&root.join("gh"), &script);
}

fn github_ref(number: u64) -> Reference {
    Reference {
        repository: Repository::from_remote(&format!("github.com/{GITHUB_REPO}")).unwrap(),
        kind: LinkKind::PullRequest,
        number,
    }
}

fn seed_pr_link(
    steady: &RunningSteady,
    thread_id: &ThreadId,
    number: u64,
    by: LinkedBy,
    item: Option<Item>,
    is_on_branch: bool,
    now: Timestamp,
) {
    let tid = thread_id.clone();
    let reference = github_ref(number);
    steady
        .database()
        .write(move |tx: &mut WriteTx<'_>| {
            if is_on_branch {
                // Record branch-detected link (not explicitly linked) by setting `is_on_branch`.
                let branch = db_worktrees::of_thread(tx, &tid)?
                    .map(|wt| wt.branch)
                    .unwrap_or_else(|| "main".to_owned());
                let status_record = stead_protocol::environment_index::IndexRecord {
                    kind: stead_protocol::git_status::GIT_STATUS_RECORD_KIND.to_owned(),
                    key: tid.as_str().to_owned(),
                    value: serde_json::to_value(stead_protocol::git_status::GitStatusRecord {
                        branch: Some(branch.clone()),
                        ..Default::default()
                    })
                    .unwrap(),
                };
                stead_daemon::database::environment_index::upsert(tx, &status_record, now)?
                    .unwrap();
                links::record(
                    tx,
                    &tid,
                    News {
                        branch: Some(BranchNews {
                            name: Some(branch),
                            pull_requests: vec![reference.clone()],
                        }),
                        items: item.map(|it| (reference, it)).into_iter().collect(),
                    },
                    false,
                    now,
                )?;
                let recorded = links::of_thread(tx, &tid)?;
                assert!(
                    recorded.iter().any(|l| l.is_on_branch && !l.is_linked),
                    "expected branch-detected link: {recorded:?}"
                );
                Ok(())
            } else {
                links::link(tx, &tid, &reference, by, now)?;
                if let Some(item) = item {
                    links::record(
                        tx,
                        &tid,
                        News {
                            branch: None,
                            items: vec![(reference, item)],
                        },
                        false,
                        now,
                    )?;
                }
                Ok(())
            }
        })
        .unwrap();
}

fn make_pr_item(
    number: u64,
    state: PullRequestState,
    closed_at: Option<Timestamp>,
    head_branch: Option<&str>,
    head_sha: Option<&str>,
) -> Item {
    Item::PullRequest(PullRequest {
        number,
        url: format!("https://github.com/{GITHUB_REPO}/pull/{number}"),
        title: format!("PR #{number}"),
        state,
        closed_at,
        head_branch: head_branch.map(str::to_owned),
        head_sha: head_sha.map(str::to_owned),
        readiness: None,
    })
}

fn install_bg_claude(home: &Home, clear_flag: &Path) {
    let script = format!(
        r#"while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    case "$line" in
        *'"subtype":"initialize"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","capabilities":["stop_task","background_tasks"],"commands":[],"models":[]}}}}}}\n' "$id";;
        *'"subtype":"get_settings"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}}}}}\n' "$id";;
        *'"type":"control_request"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{}}}}}}\n' "$id";;
        *'"Start bg"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-bg","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-bg","message":{{"role":"user","content":[{{"type":"text","text":"Start bg"}}]}}}}\n' "$uuid"
            printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"bg-1","task_type":"local_bash","description":"long build"}}]}}\n'
            printf '{{"type":"assistant","uuid":"a1","session_id":"s-bg","message":{{"id":"m1","role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Started"}}],"stop_reason":"end_turn"}}}}\n'
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-bg","result":"Started"}}\n'
            (
                while [ ! -f "{flag}" ]; do sleep 0.02; done
                printf '{{"type":"system","subtype":"background_tasks_changed","tasks":[]}}\n'
            ) &
            ;;
    esac
done"#,
        flag = clear_flag.display()
    );
    home.install(&script);
}

#[test]
fn worktree_prune_dry_run_reports_dirty_unpushed_active_and_eligible_without_deleting() {
    let world = World::new();
    // Keep active Threads from being auto-archived when advancing the clock by 8 days.
    world.configure("[archive]\nafter_days = 0\n");
    let origin = world.root.join("origin.git");
    let (steady, client) = world.start_with_project();

    // An external git worktree that Steady didn't create must never be listed or removed.
    let external = world.root.join("external-wt");
    git(
        &world.repo,
        &["worktree", "add", "-b", "external", utf8(&external)],
    );

    // 1. Archived 8 days, pushed to origin, unmerged -> removed, local branch kept, remote kept.
    let archived_pushed = world.create(&client, new_worktree(None, Some("archived-pushed")));
    let archived_pushed_branch = branch(&archived_pushed.cwd);
    commit(Path::new(&archived_pushed.cwd), "pushed work");
    git(
        Path::new(&archived_pushed.cwd),
        &["push", "-q", "-u", "origin", &archived_pushed_branch],
    );
    archive_thread_via_client(&client, &archived_pushed.id);

    // 2. Archived 8 days, merged into origin/main -> removed, local branch deleted, remote kept.
    let archived_merged = world.create(&client, new_worktree(None, Some("archived-merged")));
    let archived_merged_branch = branch(&archived_merged.cwd);
    let merged_sha = commit(Path::new(&archived_merged.cwd), "merged work");
    git(
        Path::new(&archived_merged.cwd),
        &["push", "-q", "-u", "origin", &archived_merged_branch],
    );
    git(&origin, &["update-ref", "refs/heads/main", &merged_sha]);
    git(&world.repo, &["fetch", "-q", "origin"]);
    archive_thread_via_client(&client, &archived_merged.id);

    // 3. Archived 8 days, pushed, but dirty (untracked, staged, and modified tracked) -> kept.
    let dirty = world.create(&client, new_worktree(None, Some("dirty")));
    let dirty_branch = branch(&dirty.cwd);
    fs::write(Path::new(&dirty.cwd).join("tracked.txt"), "v1\n").unwrap();
    git(Path::new(&dirty.cwd), &["add", "tracked.txt"]);
    commit(Path::new(&dirty.cwd), "pushed before dirty");
    git(
        Path::new(&dirty.cwd),
        &["push", "-q", "-u", "origin", &dirty_branch],
    );
    fs::write(Path::new(&dirty.cwd).join("scratch.txt"), "unsaved\n").unwrap();
    archive_thread_via_client(&client, &dirty.id);

    let dirty_staged = world.create(&client, new_worktree(None, Some("dirty-staged")));
    let dirty_staged_branch = branch(&dirty_staged.cwd);
    commit(Path::new(&dirty_staged.cwd), "base for staged");
    git(
        Path::new(&dirty_staged.cwd),
        &["push", "-q", "-u", "origin", &dirty_staged_branch],
    );
    fs::write(Path::new(&dirty_staged.cwd).join("staged.txt"), "staged\n").unwrap();
    git(Path::new(&dirty_staged.cwd), &["add", "staged.txt"]);
    archive_thread_via_client(&client, &dirty_staged.id);

    let dirty_modified = world.create(&client, new_worktree(None, Some("dirty-modified")));
    let dirty_modified_branch = branch(&dirty_modified.cwd);
    fs::write(Path::new(&dirty_modified.cwd).join("mod.txt"), "v1\n").unwrap();
    git(Path::new(&dirty_modified.cwd), &["add", "mod.txt"]);
    commit(Path::new(&dirty_modified.cwd), "base for mod");
    git(
        Path::new(&dirty_modified.cwd),
        &["push", "-q", "-u", "origin", &dirty_modified_branch],
    );
    fs::write(Path::new(&dirty_modified.cwd).join("mod.txt"), "v2\n").unwrap();
    archive_thread_via_client(&client, &dirty_modified.id);

    // 4. Archived 8 days, clean, but unpushed commit (no upstream) -> kept (unpushed_commits).
    let unpushed_no_upstream = world.create(&client, new_worktree(None, Some("unpushed-local")));
    commit(Path::new(&unpushed_no_upstream.cwd), "local only");
    archive_thread_via_client(&client, &unpushed_no_upstream.id);

    // 5. Archived 8 days, clean, pushed once then 1 more local commit ahead -> kept (unpushed_commits).
    let unpushed_ahead = world.create(&client, new_worktree(None, Some("unpushed-ahead")));
    let unpushed_ahead_branch = branch(&unpushed_ahead.cwd);
    commit(Path::new(&unpushed_ahead.cwd), "pushed first");
    git(
        Path::new(&unpushed_ahead.cwd),
        &["push", "-q", "-u", "origin", &unpushed_ahead_branch],
    );
    commit(Path::new(&unpushed_ahead.cwd), "second unpushed");
    archive_thread_via_client(&client, &unpushed_ahead.id);

    // 6. Workflow Worktree with 0 Threads -> kept (no_threads).
    let workflow_wt = steady
        .worktrees()
        .create(&NewWorktree {
            repo: utf8(&world.repo).to_owned(),
            branch: Some("workflow-wt".to_owned()),
            fetch: Some(false),
            ..NewWorktree::default()
        })
        .unwrap();

    // 7. Active (unarchived) Thread, clean and pushed -> kept (active_threads).
    let active = world.create(&client, new_worktree(None, Some("active")));
    let active_branch = branch(&active.cwd);
    commit(Path::new(&active.cwd), "active work");
    git(
        Path::new(&active.cwd),
        &["push", "-q", "-u", "origin", &active_branch],
    );

    // Advance 5 days, then archive #8 so it has been archived for only 3 days after +3 more days.
    world.home.advance_clock(5 * DAY);
    let recent = world.create(&client, new_worktree(None, Some("recent")));
    let recent_branch = branch(&recent.cwd);
    commit(Path::new(&recent.cwd), "recent work");
    git(
        Path::new(&recent.cwd),
        &["push", "-q", "-u", "origin", &recent_branch],
    );
    archive_thread_via_client(&client, &recent.id);
    world.home.advance_clock(3 * DAY);

    // Dry run must report everything accurately without deleting anything on disk or in git.
    let dry = prune(&client, true);
    assert!(dry.dry_run);
    assert_eq!(dry.removed.len(), 2, "{:#?}", dry.removed);
    let dry_pushed = dry
        .removed
        .iter()
        .find(|wt| wt.path == archived_pushed.cwd)
        .expect("archived_pushed eligible");
    assert_eq!(
        dry_pushed.branch.as_deref(),
        Some(archived_pushed_branch.as_str())
    );
    assert!(!dry_pushed.branch_deleted);

    let dry_merged = dry
        .removed
        .iter()
        .find(|wt| wt.path == archived_merged.cwd)
        .expect("archived_merged eligible");
    assert_eq!(
        dry_merged.branch.as_deref(),
        Some(archived_merged_branch.as_str())
    );
    assert!(dry_merged.branch_deleted);

    let reason_of = |path: &str| {
        let kept = dry
            .kept
            .iter()
            .find(|wt| wt.path == path)
            .unwrap_or_else(|| panic!("{path} missing from kept: {:#?}", dry.kept));
        assert!(!kept.detail.is_empty());
        kept.reason
    };
    assert_eq!(
        reason_of(&dirty.cwd),
        WorktreeKeepReason::UncommittedChanges
    );
    assert_eq!(
        reason_of(&dirty_staged.cwd),
        WorktreeKeepReason::UncommittedChanges
    );
    assert_eq!(
        reason_of(&dirty_modified.cwd),
        WorktreeKeepReason::UncommittedChanges
    );
    assert_eq!(
        reason_of(&unpushed_no_upstream.cwd),
        WorktreeKeepReason::UnpushedCommits
    );
    assert_eq!(
        reason_of(&unpushed_ahead.cwd),
        WorktreeKeepReason::UnpushedCommits
    );
    assert_eq!(reason_of(&workflow_wt.path), WorktreeKeepReason::NoThreads);
    assert_eq!(reason_of(&active.cwd), WorktreeKeepReason::ActiveThreads);
    assert_eq!(reason_of(&recent.cwd), WorktreeKeepReason::ArchivedRecently);
    assert!(!dry.kept.iter().any(|wt| wt.path == utf8(&external)));
    assert!(!dry.removed.iter().any(|wt| wt.path == utf8(&external)));

    // Dry run must leave every directory and branch untouched.
    assert!(Path::new(&archived_pushed.cwd).is_dir());
    assert!(Path::new(&archived_merged.cwd).is_dir());
    assert!(has_local_branch(&world.repo, &archived_merged_branch));

    // Real prune removes only the two eligible Worktrees.
    let real = prune(&client, false);
    assert!(!real.dry_run);
    assert_eq!(real.removed.len(), 2, "{:#?}", real.removed);
    assert!(!Path::new(&archived_pushed.cwd).exists());
    assert!(!Path::new(&archived_merged.cwd).exists());

    // Local branch deleted ONLY when merged; remote branches NEVER deleted.
    assert!(has_local_branch(&world.repo, &archived_pushed_branch));
    assert!(!has_local_branch(&world.repo, &archived_merged_branch));
    assert!(has_ref(
        &origin,
        &format!("refs/heads/{archived_pushed_branch}")
    ));
    assert!(has_ref(
        &origin,
        &format!("refs/heads/{archived_merged_branch}")
    ));

    // Every kept Worktree and the external non-Steady worktree remain intact.
    for kept_path in [
        dirty.cwd.as_str(),
        dirty_staged.cwd.as_str(),
        dirty_modified.cwd.as_str(),
        unpushed_no_upstream.cwd.as_str(),
        unpushed_ahead.cwd.as_str(),
        workflow_wt.path.as_str(),
        active.cwd.as_str(),
        recent.cwd.as_str(),
        utf8(&external),
    ] {
        assert!(Path::new(kept_path).is_dir(), "{kept_path} should stay");
    }

    // Subsequent dry run no longer lists either already-removed Worktree (even though
    // `archived_pushed` keeps its row for `bring_back`).
    let after_prune_dry = prune(&client, true);
    assert!(
        after_prune_dry.removed.is_empty(),
        "{:#?}",
        after_prune_dry.removed
    );
    assert!(
        !after_prune_dry
            .kept
            .iter()
            .any(|wt| wt.path == archived_pushed.cwd)
    );
    assert!(
        !after_prune_dry
            .kept
            .iter()
            .any(|wt| wt.path == archived_merged.cwd)
    );

    // Reviving the archived unmerged Thread recreates its Worktree from its kept local branch.
    assert_eq!(
        outcome(
            &client,
            client.request(RequestBody::ThreadUnarchive {
                thread_id: archived_pushed.id.clone(),
            })
        ),
        Outcome::Result(ResponseBody::ThreadUnarchived)
    );
    let Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) =
        open_terminal(&client, &archived_pushed.id)
    else {
        panic!("expected TerminalOpened");
    };
    assert_eq!(branch(&archived_pushed.cwd), archived_pushed_branch);

    // While the Terminal command is running, `worktree_prune` keeps it as `thread_busy`.
    let busy_dry = prune(&client, true);
    assert!(
        busy_dry
            .kept
            .iter()
            .any(|wt| wt.path == archived_pushed.cwd && wt.reason == WorktreeKeepReason::ThreadBusy),
        "{:#?}",
        busy_dry.kept
    );

    // Closing the Terminal and removing the untracked `where` file leaves it kept as `active_threads`.
    assert_eq!(
        outcome(
            &client,
            client.request(RequestBody::TerminalClose { terminal_id })
        ),
        Outcome::Result(ResponseBody::TerminalClosed)
    );
    let _ = fs::remove_file(Path::new(&archived_pushed.cwd).join("where"));
    let active_dry = prune(&client, true);
    assert!(
        active_dry
            .kept
            .iter()
            .any(|wt| wt.path == archived_pushed.cwd
                && wt.reason == WorktreeKeepReason::ActiveThreads),
        "{:#?}",
        active_dry.kept
    );
}

#[test]
fn owned_pr_closed_and_merged_cleanup_respects_ownership_context_and_branch_handling() {
    let home = Home::new();
    let root = home.claude().parent().unwrap().canonicalize().unwrap();
    let (repo, origin) = init_github_repo(&root, "code/stead", "origin.git");
    install_gh_token(&root);
    let github = FakeGitHub::start();
    let steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        github_api: github.url.clone(),
        ..home.options()
    });
    let (client, _) = home.connect();
    let add = client.request(RequestBody::ProjectAdd {
        path: utf8(&repo).to_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(&client, add),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));

    let create_wt = |label: &str| {
        let req = client.request(RequestBody::ThreadCreate {
            cwd: utf8(&repo).to_owned(),
            title: None,
            options: None,
            workspace: new_worktree(None, Some(label)).map(Box::new),
        });
        created(outcome(&client, req))
    };
    let now = home.now();

    // 1. Context-only merged PR (linked by agent) does NOT trigger Worktree removal.
    let context_only = create_wt("context-only");
    let context_branch = branch(&context_only.cwd);
    let c1 = commit(Path::new(&context_only.cwd), "ctx");
    git(
        Path::new(&context_only.cwd),
        &["push", "-q", "-u", "origin", &context_branch],
    );
    seed_pr_link(
        &steady,
        &context_only.id,
        10,
        LinkedBy::Agent,
        Some(make_pr_item(
            10,
            PullRequestState::Merged,
            Some(now),
            Some(&context_branch),
            Some(&c1),
        )),
        false,
        now,
    );

    // 2. Owned merged PR + open context PR -> context PR does NOT block removal!
    //    Also simulate squash-merge + deleted & pruned remote branch so ONLY `pr.head_sha` proves
    //    the commit was on the PR.
    let squash = create_wt("squash-merged");
    let squash_branch = branch(&squash.cwd);
    let c2 = commit(Path::new(&squash.cwd), "squash work");
    git(
        Path::new(&squash.cwd),
        &["push", "-q", "-u", "origin", &squash_branch],
    );
    // Delete the remote branch on origin and prune locally (commit is NOT in origin/main).
    git(&origin, &["branch", "-D", &squash_branch]);
    git(&repo, &["fetch", "-q", "--prune", "origin"]);
    assert!(!has_ref(
        &repo,
        &format!("refs/remotes/origin/{squash_branch}")
    ));
    seed_pr_link(
        &steady,
        &squash.id,
        11,
        LinkedBy::Owner,
        Some(make_pr_item(
            11,
            PullRequestState::Merged,
            Some(now),
            Some(&squash_branch),
            Some(&c2),
        )),
        false,
        now,
    );
    seed_pr_link(
        &steady,
        &squash.id,
        12,
        LinkedBy::Agent,
        Some(make_pr_item(12, PullRequestState::Open, None, None, None)),
        false,
        now,
    );

    // 3. Owned PR closed WITHOUT merging -> Worktree removed, local branch KEPT, remote KEPT.
    let closed = create_wt("closed-unmerged");
    let closed_branch = branch(&closed.cwd);
    let c3 = commit(Path::new(&closed.cwd), "closed work");
    git(
        Path::new(&closed.cwd),
        &["push", "-q", "-u", "origin", &closed_branch],
    );
    seed_pr_link(
        &steady,
        &closed.id,
        13,
        LinkedBy::Owner,
        Some(make_pr_item(
            13,
            PullRequestState::Closed,
            Some(now),
            Some(&closed_branch),
            Some(&c3),
        )),
        false,
        now,
    );

    // 4. Multiple owned PRs: one Merged, one Open -> kept (open_pull_request).
    let two_prs = create_wt("two-prs");
    let two_branch = branch(&two_prs.cwd);
    let c4 = commit(Path::new(&two_prs.cwd), "two prs");
    git(
        Path::new(&two_prs.cwd),
        &["push", "-q", "-u", "origin", &two_branch],
    );
    seed_pr_link(
        &steady,
        &two_prs.id,
        14,
        LinkedBy::Owner,
        Some(make_pr_item(
            14,
            PullRequestState::Merged,
            Some(now),
            Some(&two_branch),
            Some(&c4),
        )),
        false,
        now,
    );
    seed_pr_link(
        &steady,
        &two_prs.id,
        15,
        LinkedBy::Owner,
        Some(make_pr_item(15, PullRequestState::Open, None, None, None)),
        false,
        now,
    );

    // 5. Owned PR whose state is Unknown (`None`) or `Item::Missing` -> kept (open_pull_request).
    let unknown_pr = create_wt("unknown-pr");
    let unknown_branch = branch(&unknown_pr.cwd);
    commit(Path::new(&unknown_pr.cwd), "unknown pr");
    git(
        Path::new(&unknown_pr.cwd),
        &["push", "-q", "-u", "origin", &unknown_branch],
    );
    seed_pr_link(
        &steady,
        &unknown_pr.id,
        16,
        LinkedBy::Owner,
        None,
        false,
        now,
    );

    let missing_pr = create_wt("missing-pr");
    let missing_branch = branch(&missing_pr.cwd);
    commit(Path::new(&missing_pr.cwd), "missing pr");
    git(
        Path::new(&missing_pr.cwd),
        &["push", "-q", "-u", "origin", &missing_branch],
    );
    seed_pr_link(
        &steady,
        &missing_pr.id,
        17,
        LinkedBy::Owner,
        Some(Item::Missing),
        false,
        now,
    );

    // 6. Owned PR merged, THEN user added a local unpushed commit -> kept (unpushed_commits).
    let extra_commit = create_wt("extra-after-merge");
    let extra_branch = branch(&extra_commit.cwd);
    let c6 = commit(Path::new(&extra_commit.cwd), "merged commit");
    git(
        Path::new(&extra_commit.cwd),
        &["push", "-q", "-u", "origin", &extra_branch],
    );
    commit(Path::new(&extra_commit.cwd), "new unpushed commit");
    seed_pr_link(
        &steady,
        &extra_commit.id,
        18,
        LinkedBy::Owner,
        Some(make_pr_item(
            18,
            PullRequestState::Merged,
            Some(now),
            Some(&extra_branch),
            Some(&c6),
        )),
        false,
        now,
    );

    // 7. Branch-detected PR merged on earlier branch, then Worktree moved to another pushed branch
    //    -> NOT removed by the earlier branch's PR (kept: active_threads).
    let moved = create_wt("moved-branch");
    let old_branch = branch(&moved.cwd);
    let c7 = commit(Path::new(&moved.cwd), "old branch work");
    git(
        Path::new(&moved.cwd),
        &["push", "-q", "-u", "origin", &old_branch],
    );
    seed_pr_link(
        &steady,
        &moved.id,
        19,
        LinkedBy::Owner,
        Some(make_pr_item(
            19,
            PullRequestState::Merged,
            Some(now),
            Some(&old_branch),
            Some(&c7),
        )),
        true,
        now,
    );
    git(
        Path::new(&moved.cwd),
        &["checkout", "-q", "-b", "next-feature"],
    );
    commit(Path::new(&moved.cwd), "next feature work");
    git(
        Path::new(&moved.cwd),
        &["push", "-q", "-u", "origin", "next-feature"],
    );

    let res = prune(&client, false);
    let removed_paths: Vec<&str> = res.removed.iter().map(|wt| wt.path.as_str()).collect();
    assert_eq!(removed_paths.len(), 2, "{:#?}", res.removed);
    assert!(removed_paths.contains(&squash.cwd.as_str()));
    assert!(removed_paths.contains(&closed.cwd.as_str()));

    // Squash-merged branch deleted; closed-without-merge local & remote branches kept.
    assert!(!Path::new(&squash.cwd).exists());
    assert!(!has_local_branch(&repo, &squash_branch));
    assert!(!Path::new(&closed.cwd).exists());
    assert!(has_local_branch(&repo, &closed_branch));
    assert!(has_ref(&origin, &format!("refs/heads/{closed_branch}")));

    let kept_reason = |path: &str| {
        res.kept
            .iter()
            .find(|wt| wt.path == path)
            .unwrap_or_else(|| panic!("{path} not kept: {:#?}", res.kept))
            .reason
    };
    assert_eq!(
        kept_reason(&context_only.cwd),
        WorktreeKeepReason::ActiveThreads
    );
    assert_eq!(
        kept_reason(&two_prs.cwd),
        WorktreeKeepReason::OpenPullRequest
    );
    assert_eq!(
        kept_reason(&unknown_pr.cwd),
        WorktreeKeepReason::OpenPullRequest
    );
    assert_eq!(
        kept_reason(&missing_pr.cwd),
        WorktreeKeepReason::OpenPullRequest
    );
    assert_eq!(
        kept_reason(&extra_commit.cwd),
        WorktreeKeepReason::UnpushedCommits
    );
    assert_eq!(kept_reason(&moved.cwd), WorktreeKeepReason::ActiveThreads);

    // Once the second owned PR on `two_prs` also closes, `two_prs` is removed on the next prune.
    seed_pr_link(
        &steady,
        &two_prs.id,
        15,
        LinkedBy::Owner,
        Some(make_pr_item(
            15,
            PullRequestState::Closed,
            Some(now),
            None,
            None,
        )),
        false,
        now,
    );
    let res2 = prune(&client, false);
    assert!(res2.removed.iter().any(|wt| wt.path == two_prs.cwd));
    assert!(!Path::new(&two_prs.cwd).exists());
}

#[test]
fn pr_checkout_worktrees_for_same_repo_and_fork_branches_are_swept_safely() {
    let home = Home::new();
    let root = home.claude().parent().unwrap().canonicalize().unwrap();
    let (repo, origin) = init_github_repo(&root, "code/stead", "origin.git");
    install_gh_token(&root);
    let github = FakeGitHub::start();
    let steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        github_api: github.url.clone(),
        ..home.options()
    });
    let (client, _) = home.connect();
    let add = client.request(RequestBody::ProjectAdd {
        path: utf8(&repo).to_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(&client, add),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));

    let create_wt = |label: &str| {
        let req = client.request(RequestBody::ThreadCreate {
            cwd: utf8(&repo).to_owned(),
            title: None,
            options: None,
            workspace: new_worktree(None, Some(label)).map(Box::new),
        });
        created(outcome(&client, req))
    };
    let now = home.now();

    // 1. Same-repo PR checkout Worktree tracking `origin/<head>`.
    let same_repo = create_wt("same-repo");
    git(
        Path::new(&same_repo.cwd),
        &["checkout", "-q", "-b", "feat/same-pr"],
    );
    let same_sha = commit(Path::new(&same_repo.cwd), "same repo pr");
    git(
        Path::new(&same_repo.cwd),
        &["push", "-q", "-u", "origin", "feat/same-pr"],
    );
    seed_pr_link(
        &steady,
        &same_repo.id,
        20,
        LinkedBy::Owner,
        Some(make_pr_item(
            20,
            PullRequestState::Open,
            None,
            Some("feat/same-pr"),
            Some(&same_sha),
        )),
        false,
        now,
    );

    // 2. Fork PR checkout Worktree on local `pr/21` with NO upstream, commit only on PR.
    let fork_merged = create_wt("fork-merged");
    git(
        Path::new(&fork_merged.cwd),
        &["checkout", "-q", "-b", "pr/21"],
    );
    let fork21_sha = commit(Path::new(&fork_merged.cwd), "fork pr 21");
    // No upstream and no `origin/pr/21`; commit is only on the PR (`head_sha`).
    assert!(!has_ref(&repo, "refs/remotes/origin/pr/21"));
    seed_pr_link(
        &steady,
        &fork_merged.id,
        21,
        LinkedBy::Owner,
        Some(make_pr_item(
            21,
            PullRequestState::Open,
            None,
            Some("contributor-branch"),
            Some(&fork21_sha),
        )),
        false,
        now,
    );

    // 3. Fork PR checkout Worktree on `pr/22` with an extra unpushed local commit.
    let fork_unpushed = create_wt("fork-unpushed");
    git(
        Path::new(&fork_unpushed.cwd),
        &["checkout", "-q", "-b", "pr/22"],
    );
    let fork22_sha = commit(Path::new(&fork_unpushed.cwd), "fork pr 22");
    commit(Path::new(&fork_unpushed.cwd), "local unpushed tweak");
    seed_pr_link(
        &steady,
        &fork_unpushed.id,
        22,
        LinkedBy::Owner,
        Some(make_pr_item(
            22,
            PullRequestState::Merged,
            Some(now),
            Some("fork-22"),
            Some(&fork22_sha),
        )),
        false,
        now,
    );

    // 4. Fork PR checkout Worktree on `pr/23` closed without merging.
    let fork_closed = create_wt("fork-closed");
    git(
        Path::new(&fork_closed.cwd),
        &["checkout", "-q", "-b", "pr/23"],
    );
    let fork23_sha = commit(Path::new(&fork_closed.cwd), "fork pr 23");
    seed_pr_link(
        &steady,
        &fork_closed.id,
        23,
        LinkedBy::Owner,
        Some(make_pr_item(
            23,
            PullRequestState::Closed,
            Some(now),
            Some("fork-23"),
            Some(&fork23_sha),
        )),
        false,
        now,
    );

    // While PRs #20 and #21 are open, both report `open_pull_request` (not `unpushed_commits`),
    // while `pr/22` reports `unpushed_commits` and `pr/23` is eligible with local branch kept.
    let dry = prune(&client, true);
    assert_eq!(dry.removed.len(), 1, "{:#?}", dry.removed);
    assert_eq!(dry.removed[0].path, fork_closed.cwd);
    assert_eq!(dry.removed[0].branch.as_deref(), Some("pr/23"));
    assert!(!dry.removed[0].branch_deleted);
    let reason = |path: &str| dry.kept.iter().find(|wt| wt.path == path).unwrap().reason;
    assert_eq!(reason(&same_repo.cwd), WorktreeKeepReason::OpenPullRequest);
    assert_eq!(
        reason(&fork_merged.cwd),
        WorktreeKeepReason::OpenPullRequest
    );
    assert_eq!(
        reason(&fork_unpushed.cwd),
        WorktreeKeepReason::UnpushedCommits
    );

    // Now merge PR #20 and PR #21.
    seed_pr_link(
        &steady,
        &same_repo.id,
        20,
        LinkedBy::Owner,
        Some(make_pr_item(
            20,
            PullRequestState::Merged,
            Some(now),
            Some("feat/same-pr"),
            Some(&same_sha),
        )),
        false,
        now,
    );
    seed_pr_link(
        &steady,
        &fork_merged.id,
        21,
        LinkedBy::Owner,
        Some(make_pr_item(
            21,
            PullRequestState::Merged,
            Some(now),
            Some("contributor-branch"),
            Some(&fork21_sha),
        )),
        false,
        now,
    );

    let real = prune(&client, false);
    assert_eq!(real.removed.len(), 3, "{:#?}", real.removed);
    assert!(!Path::new(&same_repo.cwd).exists());
    assert!(!Path::new(&fork_merged.cwd).exists());
    assert!(!Path::new(&fork_closed.cwd).exists());
    assert!(Path::new(&fork_unpushed.cwd).is_dir());

    // Merged local branches deleted; unmerged `pr/23` kept; remote `origin/feat/same-pr` NEVER deleted.
    assert!(!has_local_branch(&repo, "feat/same-pr"));
    assert!(!has_local_branch(&repo, "pr/21"));
    assert!(has_local_branch(&repo, "pr/23"));
    assert!(has_ref(&origin, "refs/heads/feat/same-pr"));
}

#[test]
fn background_work_blocks_cleanup_and_reports_exact_reason() {
    let world = World::new();
    let clear_flag = world.root.join("clear-bg");
    install_bg_claude(&world.home, &clear_flag);
    let (steady, client) = world.start_with_project();

    // Thread with running Background work and a merged owned PR.
    let bg_thread = world.create(&client, new_worktree(None, Some("bg-work")));
    let bg_branch = branch(&bg_thread.cwd);
    let bg_sha = commit(Path::new(&bg_thread.cwd), "bg work");
    git(
        Path::new(&bg_thread.cwd),
        &["push", "-q", "-u", "origin", &bg_branch],
    );
    let follower = Follower::follow(client, bg_thread.id.clone());
    follower.send("Start bg");
    let items = follower.wait_for_turns(1);
    assert_eq!(outcomes(&items), [TurnOutcome::Completed]);
    wait_for("thread idle with background work", || {
        (follower.state() == ThreadState::Idle).then_some(())
    });
    let now = world.home.now();
    seed_pr_link(
        &steady,
        &bg_thread.id,
        30,
        LinkedBy::Owner,
        Some(make_pr_item(
            30,
            PullRequestState::Merged,
            Some(now),
            Some(&bg_branch),
            Some(&bg_sha),
        )),
        false,
        now,
    );

    // Second Worktree whose Thread has `NotReported` background work and a merged owned PR:
    // `NotReported` counts as none, so it IS removed.
    let not_reported = world.create(&follower.client, new_worktree(None, Some("no-bg")));
    let nr_branch = branch(&not_reported.cwd);
    let nr_sha = commit(Path::new(&not_reported.cwd), "nr work");
    git(
        Path::new(&not_reported.cwd),
        &["push", "-q", "-u", "origin", &nr_branch],
    );
    seed_pr_link(
        &steady,
        &not_reported.id,
        31,
        LinkedBy::Owner,
        Some(make_pr_item(
            31,
            PullRequestState::Merged,
            Some(now),
            Some(&nr_branch),
            Some(&nr_sha),
        )),
        false,
        now,
    );

    // Dry run reports `background_work` for `bg_thread`'s Worktree and eligible for `not_reported`.
    let dry = prune(&follower.client, true);
    let kept = dry
        .kept
        .iter()
        .find(|wt| wt.path == bg_thread.cwd)
        .expect("bg worktree kept");
    assert_eq!(kept.reason, WorktreeKeepReason::BackgroundWork);
    assert!(dry.removed.iter().any(|wt| wt.path == not_reported.cwd));

    // Real prune removes `not_reported` and keeps `bg_thread`'s Worktree.
    let real = prune(&follower.client, false);
    assert!(Path::new(&bg_thread.cwd).is_dir());
    assert!(!Path::new(&not_reported.cwd).exists());
    assert!(
        real.kept
            .iter()
            .any(|wt| wt.path == bg_thread.cwd && wt.reason == WorktreeKeepReason::BackgroundWork)
    );

    // Once Background work finishes, the next prune removes `bg_thread`'s Worktree.
    fs::write(&clear_flag, "").unwrap();
    wait_for("background work cleared", || {
        let cleared = steady
            .database()
            .read(|c| {
                let mapping = stead_daemon::database::harness_sessions::mapping(c, &bg_thread.id)?;
                Ok(!mapping.has_background_work())
            })
            .unwrap();
        cleared.then_some(())
    });
    let after = prune(&follower.client, false);
    assert!(after.removed.iter().any(|wt| wt.path == bg_thread.cwd));
    assert!(!Path::new(&bg_thread.cwd).exists());
}

#[test]
fn hourly_sweep_respects_worktree_cleanup_setting_and_prunes_pull_refs() {
    let home = Home::new();
    let root = home.claude().parent().unwrap().canonicalize().unwrap();
    let (repo_a, _origin_a) = init_github_repo(&root, "code/repo-a", "origin-a.git");
    let (repo_b, _origin_b) = init_github_repo(&root, "code/repo-b", "origin-b.git");
    install_gh_token(&root);
    let github = FakeGitHub::start();

    // Global `worktree.cleanup = true`, `cleanup_after_days = 7`; disabled for `repo_b`.
    home.configure(&format!(
        "[worktree]\ncleanup = true\ncleanup_after_days = 7\n\
         [projects.\"{}\".worktree]\ncleanup = false\n",
        utf8(&repo_b)
    ));

    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        github_api: github.url.clone(),
        worktree_cleanup_tick: Duration::from_millis(50),
        archive_tick: Duration::from_millis(50),
        ..home.options()
    });
    let (client, _) = home.connect();
    for repo in [&repo_a, &repo_b] {
        let add = client.request(RequestBody::ProjectAdd {
            path: utf8(repo).to_owned(),
            title: None,
        });
        assert!(matches!(
            outcome(&client, add),
            Outcome::Result(ResponseBody::ProjectAdded { .. })
        ));
    }

    let create_in = |repo: &Path, label: &str| {
        let req = client.request(RequestBody::ThreadCreate {
            cwd: utf8(repo).to_owned(),
            title: None,
            options: None,
            workspace: new_worktree(None, Some(label)).map(Box::new),
        });
        created(outcome(&client, req))
    };

    // Archived pushed Worktree in repo_a (cleanup enabled) and repo_b (cleanup disabled).
    let wt_a = create_in(&repo_a, "sweep-a");
    let branch_a = branch(&wt_a.cwd);
    commit(Path::new(&wt_a.cwd), "a");
    git(
        Path::new(&wt_a.cwd),
        &["push", "-q", "-u", "origin", &branch_a],
    );
    archive_thread_via_client(&client, &wt_a.id);

    let wt_b = create_in(&repo_b, "sweep-b");
    let branch_b = branch(&wt_b.cwd);
    commit(Path::new(&wt_b.cwd), "b");
    git(
        Path::new(&wt_b.cwd),
        &["push", "-q", "-u", "origin", &branch_b],
    );
    archive_thread_via_client(&client, &wt_b.id);

    // Seed hidden `refs/stead/pulls/<n>` refs in repo_a and repo_b (with NO Threads linked to them).
    // Test clock starts at 2023-11-14T22:13:20Z; after +8 days it is 2023-11-22T22:13:20Z.
    let head_a = head(utf8(&repo_a));
    let head_b = head(utf8(&repo_b));
    for n in [100, 101, 102, 103] {
        git(
            &repo_a,
            &["update-ref", &format!("refs/stead/pulls/{n}"), &head_a],
        );
    }
    git(&repo_b, &["update-ref", "refs/stead/pulls/104", &head_b]);

    github.open(GITHUB_REPO, 100, "soodoh:open-pr");
    github.open(GITHUB_REPO, 101, "soodoh:recent-close");
    github.close(GITHUB_REPO, 101, "2023-11-17T00:00:00Z"); // closed ~5.9 days ago after +8d
    github.open(GITHUB_REPO, 102, "soodoh:old-close");
    github.close(GITHUB_REPO, 102, "2023-11-14T00:00:00Z"); // closed > 8 days ago after +8d
    github.open(GITHUB_REPO, 103, "soodoh:old-merge");
    github.merge(GITHUB_REPO, 103, "2023-11-14T00:00:00Z"); // merged > 8 days ago after +8d
    github.open(GITHUB_REPO, 104, "soodoh:disabled-repo-old-close");
    github.close(GITHUB_REPO, 104, "2023-11-14T00:00:00Z");

    // Advance 30 minutes: hourly sweep has not fired yet.
    home.advance_clock(HOUR / 2);
    thread::sleep(Duration::from_millis(150));
    assert!(Path::new(&wt_a.cwd).is_dir());
    assert!(has_ref(&repo_a, "refs/stead/pulls/102"));

    // Advance 8 days (past 1h sweep interval and past 7-day thresholds).
    home.advance_clock(8 * DAY);
    wait_for(
        "hourly sweep cleans repo_a worktree and stale pull refs",
        || {
            let wt_a_gone = !Path::new(&wt_a.cwd).exists();
            let ref_102_gone = !has_ref(&repo_a, "refs/stead/pulls/102");
            let ref_103_gone = !has_ref(&repo_a, "refs/stead/pulls/103");
            (wt_a_gone && ref_102_gone && ref_103_gone).then_some(())
        },
    );

    // Open and recently-closed PR head refs in repo_a stay.
    assert!(has_ref(&repo_a, "refs/stead/pulls/100"));
    assert!(has_ref(&repo_a, "refs/stead/pulls/101"));

    // Repo B has `worktree.cleanup = false`, so the hourly sweep left both its Worktree and its
    // stale PR head ref untouched.
    assert!(Path::new(&wt_b.cwd).is_dir());
    assert!(has_ref(&repo_b, "refs/stead/pulls/104"));

    // On-demand `worktree_prune` dry-run previews Repo B's eligible Worktree and PR head ref.
    let dry = prune(&client, true);
    assert!(dry.removed.iter().any(|wt| wt.path == wt_b.cwd));
    assert!(
        dry.pruned_pull_refs
            .iter()
            .any(|pr| pr.repo == utf8(&repo_b)
                && pr.ref_name == "refs/stead/pulls/104"
                && pr.number == 104)
    );
    assert!(Path::new(&wt_b.cwd).is_dir());
    assert!(has_ref(&repo_b, "refs/stead/pulls/104"));

    // Real `worktree_prune` removes Repo B's eligible Worktree and PR head ref.
    let real = prune(&client, false);
    assert!(real.removed.iter().any(|wt| wt.path == wt_b.cwd));
    assert!(
        real.pruned_pull_refs
            .iter()
            .any(|pr| pr.ref_name == "refs/stead/pulls/104")
    );
    assert!(!Path::new(&wt_b.cwd).exists());
    assert!(!has_ref(&repo_b, "refs/stead/pulls/104"));
}

#[test]
fn multi_thread_worktree_and_thread_delete_optional_worktree_removal() {
    let world = World::new();
    // Keep active T2 from being auto-archived when advancing the clock by 8 days.
    world.configure("[archive]\nafter_days = 0\n");
    let origin = world.root.join("origin.git");
    let (steady, client) = world.start_with_project();

    // Shared Worktree with two Threads T1 and T2.
    let t1 = world.create(&client, new_worktree(None, Some("shared")));
    let shared_branch = branch(&t1.cwd);
    commit(Path::new(&t1.cwd), "shared commit");
    git(
        Path::new(&t1.cwd),
        &["push", "-q", "-u", "origin", &shared_branch],
    );
    let t2 = world.create(
        &client,
        Some(WorkspaceStrategy::ExistingWorktree {
            path: t1.cwd.clone(),
        }),
    );
    assert_eq!(t2.cwd, t1.cwd);

    // Archiving only T1 for 8 days does NOT remove the shared Worktree while T2 is active.
    archive_thread_via_client(&client, &t1.id);
    world.home.advance_clock(8 * DAY);
    let dry = prune(&client, true);
    assert!(
        dry.kept
            .iter()
            .any(|wt| wt.path == t1.cwd && wt.reason == WorktreeKeepReason::ActiveThreads)
    );

    // Deleting T1 with `remove_worktree: true` does NOT remove the Worktree because T2 still uses it.
    assert_eq!(
        outcome(
            &client,
            client.request(RequestBody::ThreadDelete {
                thread_id: t1.id.clone(),
                remove_worktree: true,
            })
        ),
        Outcome::Result(ResponseBody::ThreadDeleted)
    );
    thread::sleep(Duration::from_millis(150));
    assert!(Path::new(&t1.cwd).is_dir());

    // Archiving T2 and waiting 3 days (< 7) keeps the Worktree (`archived_recently`).
    archive_thread_via_client(&client, &t2.id);
    world.home.advance_clock(3 * DAY);
    let dry2 = prune(&client, true);
    assert!(
        dry2.kept
            .iter()
            .any(|wt| wt.path == t1.cwd && wt.reason == WorktreeKeepReason::ArchivedRecently)
    );

    // Deleting T2 with `remove_worktree: false` leaves the Worktree on disk.
    assert_eq!(
        outcome(
            &client,
            client.request(RequestBody::ThreadDelete {
                thread_id: t2.id.clone(),
                remove_worktree: false,
            })
        ),
        Outcome::Result(ResponseBody::ThreadDeleted)
    );
    thread::sleep(Duration::from_millis(150));
    assert!(Path::new(&t1.cwd).is_dir());

    // Sole Thread on an UNMERGED branch deleted with `remove_worktree: true`:
    // directory and DB row are removed, local unmerged branch is KEPT, remote branch untouched.
    let solo_unmerged = world.create(&client, new_worktree(None, Some("solo-unmerged")));
    let solo_unmerged_branch = branch(&solo_unmerged.cwd);
    commit(Path::new(&solo_unmerged.cwd), "unmerged solo commit");
    git(
        Path::new(&solo_unmerged.cwd),
        &["push", "-q", "-u", "origin", &solo_unmerged_branch],
    );
    let solo_unmerged_wt = steady
        .database()
        .read(|c| db_worktrees::of_thread(c, &solo_unmerged.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome(
            &client,
            client.request(RequestBody::ThreadDelete {
                thread_id: solo_unmerged.id.clone(),
                remove_worktree: true,
            })
        ),
        Outcome::Result(ResponseBody::ThreadDeleted)
    );
    wait_for("solo unmerged worktree removed on ThreadDelete", || {
        let gone_in_db = steady
            .database()
            .read(|c| db_worktrees::get(c, solo_unmerged_wt.id))
            .unwrap()
            .is_none();
        (gone_in_db && !Path::new(&solo_unmerged.cwd).exists()).then_some(())
    });
    assert!(has_local_branch(&world.repo, &solo_unmerged_branch));
    assert!(has_ref(
        &origin,
        &format!("refs/heads/{solo_unmerged_branch}")
    ));

    // Sole Thread on a MERGED branch deleted with `remove_worktree: true`:
    // directory, DB row, AND local merged branch are removed, remote branch untouched.
    let solo_merged = world.create(&client, new_worktree(None, Some("solo-merged")));
    let solo_merged_branch = branch(&solo_merged.cwd);
    let merged_sha = commit(Path::new(&solo_merged.cwd), "merged solo commit");
    git(
        Path::new(&solo_merged.cwd),
        &["push", "-q", "-u", "origin", &solo_merged_branch],
    );
    git(&origin, &["update-ref", "refs/heads/main", &merged_sha]);
    git(&world.repo, &["fetch", "-q", "origin"]);
    let solo_merged_wt = steady
        .database()
        .read(|c| db_worktrees::of_thread(c, &solo_merged.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome(
            &client,
            client.request(RequestBody::ThreadDelete {
                thread_id: solo_merged.id.clone(),
                remove_worktree: true,
            })
        ),
        Outcome::Result(ResponseBody::ThreadDeleted)
    );
    wait_for(
        "solo merged worktree and local branch removed on ThreadDelete",
        || {
            let gone_in_db = steady
                .database()
                .read(|c| db_worktrees::get(c, solo_merged_wt.id))
                .unwrap()
                .is_none();
            (gone_in_db
                && !Path::new(&solo_merged.cwd).exists()
                && !has_local_branch(&world.repo, &solo_merged_branch))
            .then_some(())
        },
    );
    assert!(has_ref(
        &origin,
        &format!("refs/heads/{solo_merged_branch}")
    ));
}

#[test]
fn hourly_sweep_fires_after_one_hour_and_honors_global_cleanup_disabled_and_custom_days() {
    // Part 1: global `worktree.cleanup = false` suppresses hourly sweeps even after 10 days.
    let world_off = World::new();
    world_off.configure("[worktree]\ncleanup = false\n");
    let _steady_off = world_off.home.start(Options {
        requests: Arc::new(SteadyRequests),
        worktree_cleanup_tick: Duration::from_millis(50),
        ..world_off.home.options()
    });
    let (client_off, _) = world_off.home.connect();
    let add = client_off.request(RequestBody::ProjectAdd {
        path: utf8(&world_off.repo).to_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(&client_off, add),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));
    let wt_off = world_off.create(&client_off, new_worktree(None, Some("disabled")));
    let wt_off_branch = branch(&wt_off.cwd);
    commit(Path::new(&wt_off.cwd), "off");
    git(
        Path::new(&wt_off.cwd),
        &["push", "-q", "-u", "origin", &wt_off_branch],
    );
    archive_thread_via_client(&client_off, &wt_off.id);
    world_off.home.advance_clock(10 * DAY);
    thread::sleep(Duration::from_millis(200));
    assert!(Path::new(&wt_off.cwd).is_dir());

    // Part 2: custom `cleanup_after_days = 2` removes after 2 days + 1 hour sweep.
    let world_on = World::new();
    world_on.configure("[worktree]\ncleanup_after_days = 2\n");
    let _steady_on = world_on.home.start(Options {
        requests: Arc::new(SteadyRequests),
        worktree_cleanup_tick: Duration::from_millis(50),
        ..world_on.home.options()
    });
    let (client_on, _) = world_on.home.connect();
    let add = client_on.request(RequestBody::ProjectAdd {
        path: utf8(&world_on.repo).to_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(&client_on, add),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));
    let wt_on = world_on.create(&client_on, new_worktree(None, Some("custom-days")));
    let wt_on_branch = branch(&wt_on.cwd);
    commit(Path::new(&wt_on.cwd), "on");
    git(
        Path::new(&wt_on.cwd),
        &["push", "-q", "-u", "origin", &wt_on_branch],
    );
    archive_thread_via_client(&client_on, &wt_on.id);

    // After 1 day + 1 hour, hourly sweep runs but keeps it (< 2 days).
    world_on.home.advance_clock(DAY + HOUR);
    thread::sleep(Duration::from_millis(200));
    assert!(Path::new(&wt_on.cwd).is_dir());

    // After another day (total 2d + 1h), the next hourly sweep removes it.
    world_on.home.advance_clock(DAY + HOUR);
    wait_for("custom cleanup_after_days worktree removed", || {
        (!Path::new(&wt_on.cwd).exists()).then_some(())
    });
}

#[test]
fn worktree_cleanup_protects_unmerged_branches_on_detached_head_diverged_pr_and_cross_repo_links() {
    let world = World::new();
    world.configure("[archive]\nafter_days = 0\n");
    // Add a GitHub `upstream` remote matching `GITHUB_REPO` so cross-repo PR matching is active.
    let upstream_url = format!("https://github.com/{GITHUB_REPO}.git");
    git(&world.repo, &["remote", "add", "upstream", &upstream_url]);
    let steady = world.home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..world.home.options()
    });
    let (client, _) = world.home.connect();
    let add = client.request(RequestBody::ProjectAdd {
        path: utf8(&world.repo).to_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(&client, add),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));
    let now = world.home.now();

    // 1. Detached HEAD at a merged commit (`origin/main`) while `worktree.branch` has an unmerged
    // commit: `ThreadDelete { remove_worktree: true }` removes the Worktree but MUST NOT delete
    // the unmerged `worktree.branch`.
    let detached = world.create(&client, new_worktree(None, Some("detached-unmerged")));
    let detached_branch = branch(&detached.cwd);
    commit(Path::new(&detached.cwd), "unmerged branch commit");
    git(
        Path::new(&detached.cwd),
        &["checkout", "-q", "--detach", "origin/main"],
    );
    let detached_wt = steady
        .database()
        .read(|c| db_worktrees::of_thread(c, &detached.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome(
            &client,
            client.request(RequestBody::ThreadDelete {
                thread_id: detached.id.clone(),
                remove_worktree: true,
            })
        ),
        Outcome::Result(ResponseBody::ThreadDeleted)
    );
    wait_for("detached worktree removed on ThreadDelete", || {
        let gone_in_db = steady
            .database()
            .read(|c| db_worktrees::get(c, detached_wt.id))
            .unwrap()
            .is_none();
        (gone_in_db && !Path::new(&detached.cwd).exists()).then_some(())
    });
    assert!(
        has_local_branch(&world.repo, &detached_branch),
        "unmerged worktree.branch must survive detached-HEAD ThreadDelete"
    );

    // 2. Hand-linked merged PR from ANOTHER repo (`other/repo#99`) and hand-linked merged PR from
    // ANOTHER branch in the same repo (`acme/app#98`): neither removes an active Worktree or
    // deletes its unmerged branch.
    let cross_repo = world.create(&client, new_worktree(None, Some("cross-repo-pr")));
    let cross_repo_branch = branch(&cross_repo.cwd);
    let cross_repo_sha = commit(Path::new(&cross_repo.cwd), "active worktree commit");
    git(
        Path::new(&cross_repo.cwd),
        &["push", "-q", "-u", "origin", &cross_repo_branch],
    );
    {
        let tid = cross_repo.id.clone();
        let other_repo_ref = Reference {
            repository: Repository::from_remote("github.com/other/repo").unwrap(),
            kind: LinkKind::PullRequest,
            number: 99,
        };
        let other_repo_pr = Item::PullRequest(PullRequest {
            number: 99,
            url: "https://github.com/other/repo/pull/99".to_owned(),
            title: "Other repo PR".to_owned(),
            state: PullRequestState::Merged,
            closed_at: Some(now),
            head_branch: Some(cross_repo_branch.clone()),
            head_sha: Some(cross_repo_sha.clone()),
            readiness: None,
        });
        steady
            .database()
            .write(move |tx: &mut WriteTx<'_>| {
                links::link(tx, &tid, &other_repo_ref, LinkedBy::Owner, now)?;
                links::record(
                    tx,
                    &tid,
                    News {
                        branch: None,
                        items: vec![(other_repo_ref, other_repo_pr)],
                    },
                    false,
                    now,
                )
            })
            .unwrap();
    }
    seed_pr_link(
        &steady,
        &cross_repo.id,
        98,
        LinkedBy::Owner,
        Some(make_pr_item(
            98,
            PullRequestState::Merged,
            Some(now),
            Some("unrelated-branch"),
            Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
        )),
        false,
        now,
    );

    // 3. Amended/rebased & force-pushed branch after linked PR #50 merged: PR #50's old SHA is
    // not an ancestor/equal of HEAD, so active Worktree is kept AND archiving it keeps the branch.
    let rebased = world.create(&client, new_worktree(None, Some("rebased-after-merge")));
    let rebased_branch = branch(&rebased.cwd);
    let old_sha = commit(Path::new(&rebased.cwd), "original merged commit");
    git(
        Path::new(&rebased.cwd),
        &["push", "-q", "-u", "origin", &rebased_branch],
    );
    git(
        Path::new(&rebased.cwd),
        &[
            "commit",
            "-q",
            "--amend",
            "--allow-empty",
            "-m",
            "amended unmerged commit",
        ],
    );
    git(
        Path::new(&rebased.cwd),
        &["push", "-q", "--force", "origin", &rebased_branch],
    );
    seed_pr_link(
        &steady,
        &rebased.id,
        50,
        LinkedBy::Owner,
        Some(make_pr_item(
            50,
            PullRequestState::Merged,
            Some(now),
            Some(&rebased_branch),
            Some(&old_sha),
        )),
        false,
        now,
    );

    // 4. Two owned PRs on the same branch: PR #51 merged `first_sha`, then user pushed `second_sha`
    // in PR #52 which closed UNMERGED. Worktree IS removed (all owned PRs closed, #52 covers HEAD),
    // but the local branch MUST be kept because `second_sha` is unmerged.
    let two_prs = world.create(&client, new_worktree(None, Some("two-prs-unmerged")));
    let two_prs_branch = branch(&two_prs.cwd);
    let first_sha = commit(Path::new(&two_prs.cwd), "first merged commit");
    let second_sha = commit(Path::new(&two_prs.cwd), "second unmerged commit");
    git(
        Path::new(&two_prs.cwd),
        &["push", "-q", "-u", "origin", &two_prs_branch],
    );
    seed_pr_link(
        &steady,
        &two_prs.id,
        51,
        LinkedBy::Owner,
        Some(make_pr_item(
            51,
            PullRequestState::Merged,
            Some(now),
            Some(&two_prs_branch),
            Some(&first_sha),
        )),
        false,
        now,
    );
    seed_pr_link(
        &steady,
        &two_prs.id,
        52,
        LinkedBy::Owner,
        Some(make_pr_item(
            52,
            PullRequestState::Closed,
            Some(now),
            Some(&two_prs_branch),
            Some(&second_sha),
        )),
        false,
        now,
    );

    let Outcome::Result(ResponseBody::WorktreePruned { removed, kept, .. }) = outcome(
        &client,
        client.request(RequestBody::WorktreePrune { dry_run: false }),
    ) else {
        panic!("expected WorktreePruned");
    };

    assert_eq!(
        kept.iter()
            .find(|entry| entry.path == cross_repo.cwd)
            .map(|entry| entry.reason),
        Some(WorktreeKeepReason::ActiveThreads)
    );
    assert_eq!(
        kept.iter()
            .find(|entry| entry.path == rebased.cwd)
            .map(|entry| entry.reason),
        Some(WorktreeKeepReason::ActiveThreads)
    );
    assert!(Path::new(&cross_repo.cwd).is_dir());
    assert!(Path::new(&rebased.cwd).is_dir());
    assert!(has_local_branch(&world.repo, &cross_repo_branch));
    assert!(has_local_branch(&world.repo, &rebased_branch));

    let two_prs_removed = removed
        .iter()
        .find(|entry| entry.path == two_prs.cwd)
        .expect("two-PR Worktree should be removed once both PRs closed");
    assert!(!two_prs_removed.branch_deleted);
    assert!(!Path::new(&two_prs.cwd).exists());
    assert!(
        has_local_branch(&world.repo, &two_prs_branch),
        "unmerged second commit on branch must keep local branch"
    );

    // Even after archiving `rebased` past 7 days, pruning removes its directory but MUST keep its
    // unmerged amended local branch.
    archive_thread_via_client(&client, &rebased.id);
    world.home.advance_clock(8 * DAY);
    let Outcome::Result(ResponseBody::WorktreePruned { removed, .. }) = outcome(
        &client,
        client.request(RequestBody::WorktreePrune { dry_run: false }),
    ) else {
        panic!("expected WorktreePruned");
    };
    let rebased_removed = removed
        .iter()
        .find(|entry| entry.path == rebased.cwd)
        .expect("archived rebased Worktree should be removed after 7 days");
    assert!(!rebased_removed.branch_deleted);
    assert!(has_local_branch(&world.repo, &rebased_branch));
}

#[test]
fn thread_delete_worktree_removal_recovers_after_holder_exit_and_during_bringing_back() {
    let world = World::new();
    let steady = world.home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..world.home.options()
    });
    let (client, _) = world.home.connect();
    let add = client.request(RequestBody::ProjectAdd {
        path: utf8(&world.repo).to_owned(),
        title: None,
    });
    assert!(matches!(
        outcome(&client, add),
        Outcome::Result(ResponseBody::ProjectAdded { .. })
    ));

    // Part A: Deleting a Thread while its Worktree is in `Stage::BringingBack` marks it
    // `Stage::Removing` and removes it instead of leaving it orphaned as `no_threads`.
    let bringing_back = world.create(&client, new_worktree(None, Some("bringing-back-del")));
    let bringing_back_wt = steady
        .database()
        .read(|c| db_worktrees::of_thread(c, &bringing_back.id))
        .unwrap()
        .unwrap();
    fs::remove_dir_all(&bringing_back.cwd).unwrap();
    steady
        .database()
        .write({
            let wt_id = bringing_back_wt.id;
            move |tx| {
                tx.execute(
                    "UPDATE worktrees SET stage = '\"bringing_back\"' WHERE id = ?1",
                    [wt_id],
                )?;
                Ok(())
            }
        })
        .unwrap();
    assert_eq!(
        outcome(
            &client,
            client.request(RequestBody::ThreadDelete {
                thread_id: bringing_back.id.clone(),
                remove_worktree: true,
            })
        ),
        Outcome::Result(ResponseBody::ThreadDeleted)
    );
    wait_for("BringingBack worktree removed after ThreadDelete", || {
        steady
            .database()
            .read(|c| db_worktrees::get(c, bringing_back_wt.id))
            .unwrap()
            .is_none()
            .then_some(())
    });

    // Part B: Restart recovery with a `Stage::Removing` Worktree AND a deleted Thread's holder row
    // still in SQLite: once `Harnesses::recover` ends and deletes the holder, `holders::delete`
    // wakes `Worktrees::Supervisor` so `Stage::Removing` completes instead of stalling forever.
    let recovering = world.create(&client, new_worktree(None, Some("recover-removing")));
    let recovering_wt = steady
        .database()
        .read(|c| db_worktrees::of_thread(c, &recovering.id))
        .unwrap()
        .unwrap();
    let now = world.home.now();
    drop(client);
    drop(steady);

    let db = stead_daemon::database::Database::open(
        &world.home.paths().database(),
        &world.home.paths().progress_note(),
        stead_daemon::database::MIGRATIONS,
        now,
        |_| {},
    )
    .unwrap();
    let holder_id =
        stead_holder::paths::HolderId::new("deleted-thread-holder-1".to_owned()).unwrap();
    let holder_paths = stead_holder::paths::HolderPaths::new(
        world.home.paths().runtime.join("missing-holder.sock"),
        world.home.paths().runtime.join("missing-holder.spool"),
    );
    db.write({
        let tid = recovering.id.clone();
        let holder = db_holders::Holder {
            id: holder_id,
            kind: db_holders::HolderKind::Pipe,
            owner: db_holders::HolderOwner::Thread(tid.clone()),
            paths: holder_paths,
            pid: None,
            protocol_version: None,
            state: db_holders::HolderState::Running,
            cursor: stead_holder::spool::Seq::default(),
        };
        move |tx| {
            db_holders::insert(tx, &holder)?;
            db_threads::delete_with_options(tx, &tid, true, now)?;
            Ok(())
        }
    })
    .unwrap();
    assert_eq!(
        db.read(|c| db_worktrees::get(c, recovering_wt.id))
            .unwrap()
            .unwrap()
            .stage,
        db_worktrees::Stage::Removing
    );
    drop(db);

    let restarted = world.home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..world.home.options()
    });
    wait_for(
        "Stage::Removing recovered after deleted Thread holder ended",
        || {
            let no_holders = restarted
                .database()
                .read(db_holders::deleted_threads)
                .unwrap()
                .is_empty();
            let gone_in_db = restarted
                .database()
                .read(|c| db_worktrees::get(c, recovering_wt.id))
                .unwrap()
                .is_none();
            (no_holders && gone_in_db && !Path::new(&recovering.cwd).exists()).then_some(())
        },
    );
}

#[test]
fn worktree_removing_stage_refuses_thread_create_and_terminal_open_or_restart() {
    let world = World::new();
    let (steady, client) = world.start_with_project();
    let project_id = steady
        .database()
        .read(|c| {
            stead_daemon::database::projects::by_path(c, utf8(&world.repo)).map(|p| p.unwrap().id)
        })
        .unwrap();

    let checkout_thread = world.create(&client, Some(WorkspaceStrategy::Checkout));
    let wt_thread = world.create(&client, new_worktree(None, Some("removing-guard")));
    let wt = steady
        .database()
        .read(|c| db_worktrees::of_thread(c, &wt_thread.id))
        .unwrap()
        .unwrap();

    // Open a non-ephemeral Terminal (owned by the checkout Thread, with explicit cwd in the
    // Worktree) that exits immediately, so we can test `TerminalRestart` once the Worktree enters
    // `Stage::Removing`.
    let Outcome::Result(ResponseBody::TerminalOpened {
        terminal_id: ended_terminal_id,
    }) = outcome(
        &client,
        client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
            project_id: Some(project_id.clone()),
            thread_id: Some(checkout_thread.id.clone()),
            cwd: Some(wt_thread.cwd.clone()),
            command: Some("true".to_owned()),
            ephemeral: false,
            on_exit: stead_protocol::terminal::TerminalOnExit::Keep,
            placement: Some(TerminalOpenPlacement::NewTab {
                position: stead_protocol::terminal::NewTabPosition::End,
            }),
            input_file: None,
        }))),
    )
    else {
        panic!("expected TerminalOpened");
    };
    wait_for("project terminal exited", || {
        let state = steady
            .database()
            .read(|c| db_terminals::get(c, &ended_terminal_id))
            .unwrap()
            .map(|t| t.state);
        matches!(
            state,
            Some(stead_protocol::terminal::TerminalState::Ended { .. })
        )
        .then_some(())
    });

    // Simulate the window after `ThreadDelete { remove_worktree: true }` marks `Stage::Removing`
    // while `Harnesses::end_deleted` is still stopping holders and the directory is still on disk.
    steady
        .database()
        .write({
            let wt_id = wt.id;
            move |tx| db_worktrees::mark_removing(tx, wt_id)
        })
        .unwrap();
    let threads_before = steady.database().read(db_threads::all).unwrap().len();

    // 1. `ThreadCreate` via `ExistingWorktree` is refused with `WorktreeFailed`.
    let existing_err = outcome(
        &client,
        client.request(RequestBody::ThreadCreate {
            cwd: utf8(&world.repo).to_owned(),
            title: None,
            options: None,
            workspace: Some(Box::new(WorkspaceStrategy::ExistingWorktree {
                path: wt_thread.cwd.clone(),
            })),
        }),
    );
    assert!(
        matches!(
            existing_err,
            Outcome::Error(RequestError {
                code: ErrorCode::WorktreeFailed,
                ..
            })
        ),
        "expected WorktreeFailed for ExistingWorktree on Stage::Removing, got {existing_err:?}"
    );

    // 2. `ThreadCreate` with `workspace: None` and `cwd` inside the removing Worktree is refused.
    let implicit_err = outcome(
        &client,
        client.request(RequestBody::ThreadCreate {
            cwd: wt_thread.cwd.clone(),
            title: None,
            options: None,
            workspace: None,
        }),
    );
    assert!(
        matches!(
            implicit_err,
            Outcome::Error(RequestError {
                code: ErrorCode::WorktreeFailed,
                ..
            })
        ),
        "expected WorktreeFailed for workspace: None on Stage::Removing, got {implicit_err:?}"
    );
    assert_eq!(
        steady.database().read(db_threads::all).unwrap().len(),
        threads_before,
        "no Thread row may be created inside a Stage::Removing Worktree"
    );

    // 3. `TerminalOpen` inside the removing Worktree (both ephemeral Project-level and
    // non-ephemeral from another Thread) is refused.
    let open_ephemeral_err = outcome(
        &client,
        client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
            project_id: Some(project_id.clone()),
            thread_id: None,
            cwd: Some(wt_thread.cwd.clone()),
            command: Some("true".to_owned()),
            ephemeral: true,
            on_exit: stead_protocol::terminal::TerminalOnExit::Keep,
            placement: None,
            input_file: None,
        }))),
    );
    assert!(
        matches!(
            open_ephemeral_err,
            Outcome::Error(RequestError {
                code: ErrorCode::WorktreeFailed,
                ..
            })
        ),
        "expected WorktreeFailed for ephemeral TerminalOpen on Stage::Removing, got {open_ephemeral_err:?}"
    );
    let open_err = outcome(
        &client,
        client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
            project_id: Some(project_id),
            thread_id: Some(checkout_thread.id),
            cwd: Some(wt_thread.cwd.clone()),
            command: Some("true".to_owned()),
            ephemeral: false,
            on_exit: stead_protocol::terminal::TerminalOnExit::Keep,
            placement: Some(TerminalOpenPlacement::NewTab {
                position: stead_protocol::terminal::NewTabPosition::End,
            }),
            input_file: None,
        }))),
    );
    assert!(
        matches!(
            open_err,
            Outcome::Error(RequestError {
                code: ErrorCode::WorktreeFailed,
                ..
            })
        ),
        "expected WorktreeFailed for TerminalOpen on Stage::Removing, got {open_err:?}"
    );

    // 4. `TerminalRestart` for a Terminal whose `launch_cwd` is in the removing Worktree is refused.
    let restart_err = outcome(
        &client,
        client.request(RequestBody::TerminalRestart {
            terminal_id: ended_terminal_id,
        }),
    );
    assert!(
        matches!(
            restart_err,
            Outcome::Error(RequestError {
                code: ErrorCode::WorktreeFailed,
                ..
            })
        ),
        "expected WorktreeFailed for TerminalRestart on Stage::Removing, got {restart_err:?}"
    );

    // 5. Non-canonical symlink `cwd` pointing into the `Stage::Removing` Worktree is also refused
    // for both `ThreadCreate` and `TerminalOpen`.
    let symlink_wt = world.root.join("removing-wt-link");
    std::os::unix::fs::symlink(&wt_thread.cwd, &symlink_wt).unwrap();
    let symlink_thread_err = outcome(
        &client,
        client.request(RequestBody::ThreadCreate {
            cwd: utf8(&symlink_wt).to_owned(),
            title: None,
            options: None,
            workspace: None,
        }),
    );
    assert!(
        matches!(
            symlink_thread_err,
            Outcome::Error(RequestError {
                code: ErrorCode::WorktreeFailed,
                ..
            })
        ),
        "expected WorktreeFailed for symlink ThreadCreate on Stage::Removing, got {symlink_thread_err:?}"
    );
    let symlink_term_err = outcome(
        &client,
        client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
            project_id: None,
            thread_id: None,
            cwd: Some(utf8(&symlink_wt).to_owned()),
            command: Some("true".to_owned()),
            ephemeral: true,
            on_exit: stead_protocol::terminal::TerminalOnExit::Keep,
            placement: None,
            input_file: None,
        }))),
    );
    assert!(
        matches!(
            symlink_term_err,
            Outcome::Error(RequestError {
                code: ErrorCode::WorktreeFailed,
                ..
            })
        ),
        "expected WorktreeFailed for symlink TerminalOpen on Stage::Removing, got {symlink_term_err:?}"
    );
}

#[test]
fn worktree_cleanup_recomputes_setup_failed_state_fails_closed_on_head_error_and_checks_upstream_default()
 {
    // Part A: `SetupFailed` Thread archived past `cleanup_after_days` whose merged Worktree is
    // removed must transition out of `ThreadState::SetupFailed` in SQLite and Environment index.
    let world_setup = World::new();
    world_setup.configure(&format!(
        "[archive]\nafter_days = 0\n\
         [projects.\"{}\".worktree]\nsetup_command = \"exit 1\"\n",
        utf8(&world_setup.repo)
    ));
    let (steady_setup, client_setup) = world_setup.start_with_project();
    let failed_thread = world_setup.create(&client_setup, new_worktree(None, Some("setup-fail")));
    let failed_wt = steady_setup
        .database()
        .read(|c| db_worktrees::of_thread(c, &failed_thread.id))
        .unwrap()
        .unwrap();
    wait_for("worktree setup fails and thread enters SetupFailed", || {
        let wt_failed = steady_setup
            .database()
            .read(|c| db_worktrees::get(c, failed_wt.id))
            .unwrap()
            .is_some_and(|w| w.stage == db_worktrees::Stage::SetupFailed);
        let thread_failed = steady_setup
            .database()
            .read(|c| db_threads::state(c, &failed_thread.id))
            .unwrap()
            == Some(ThreadState::SetupFailed);
        (wt_failed && thread_failed).then_some(())
    });
    archive_thread_via_client(&client_setup, &failed_thread.id);
    world_setup.home.advance_clock(8 * DAY);

    let pruned = prune(&client_setup, false);
    let removed_entry = pruned
        .removed
        .iter()
        .find(|entry| entry.path == failed_thread.cwd)
        .expect("archived SetupFailed Worktree at origin/main should be removed");
    assert!(removed_entry.branch_deleted);
    assert!(
        steady_setup
            .database()
            .read(|c| db_worktrees::get(c, failed_wt.id))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        steady_setup
            .database()
            .read(|c| db_threads::state(c, &failed_thread.id))
            .unwrap(),
        Some(ThreadState::Idle),
        "detached Thread must not remain stuck in SetupFailed in SQLite"
    );
    let indexed_state: ThreadState = steady_setup
        .database()
        .read(|c| {
            let record = stead_daemon::database::environment_index::get(
                c,
                stead_protocol::thread::THREAD_RECORD_KIND,
                failed_thread.id.as_str(),
            )?
            .expect("thread index record exists");
            Ok(serde_json::from_value(record["state"].clone()).unwrap())
        })
        .unwrap();
    assert_eq!(
        indexed_state,
        ThreadState::Idle,
        "detached Thread must not remain stuck in SetupFailed in Environment index"
    );

    // Part B + C + D on a clean repo with an `upstream` remote (without `upstream/HEAD` symref).
    let world = World::new();
    world.configure("[archive]\nafter_days = 0\n");
    let upstream = world.root.join("upstream.git");
    git(
        &world.root,
        &["clone", "-q", "--bare", utf8(&world.repo), utf8(&upstream)],
    );
    git(&world.repo, &["remote", "add", "upstream", utf8(&upstream)]);
    // Git 2.48+ creates `refs/remotes/upstream/HEAD` automatically on fetch unless disabled.
    git(
        &world.repo,
        &["config", "remote.upstream.followRemoteHEAD", "never"],
    );
    git(&world.repo, &["fetch", "-q", "upstream"]);
    git(
        &world.repo,
        &[
            "update-ref",
            "--no-deref",
            "-d",
            "refs/remotes/upstream/HEAD",
        ],
    );
    let (steady, client) = world.start_with_project();
    let project_id = steady
        .database()
        .read(|c| {
            stead_daemon::database::projects::by_path(c, utf8(&world.repo)).map(|p| p.unwrap().id)
        })
        .unwrap();

    // Part B: Corrupt `.git` gitdir on an archived Worktree with unpushed commit must fail closed
    // (`InspectionFailed`), never skipping `has_unpushed_commits` and removing it.
    let broken = world.create(&client, new_worktree(None, Some("corrupt-head")));
    let broken_branch = branch(&broken.cwd);
    commit(
        Path::new(&broken.cwd),
        "unpushed commit on corrupt worktree",
    );
    archive_thread_via_client(&client, &broken.id);
    fs::write(
        Path::new(&broken.cwd).join(".git"),
        "gitdir: /nonexistent/broken/worktree/gitdir\n",
    )
    .unwrap();

    // Part C: Local branch merged into `upstream/main` (ahead of `origin/main`, no `upstream/HEAD`)
    // is recognized as merged and its local branch is deleted on cleanup.
    let upstream_merged = world.create(&client, new_worktree(None, Some("upstream-merged")));
    let upstream_branch = branch(&upstream_merged.cwd);
    commit(Path::new(&upstream_merged.cwd), "merged into upstream");
    git(
        Path::new(&upstream_merged.cwd),
        &["push", "-q", "-u", "origin", &upstream_branch],
    );
    git(
        Path::new(&upstream_merged.cwd),
        &[
            "push",
            "-q",
            "upstream",
            &format!("{upstream_branch}:refs/heads/main"),
        ],
    );
    git(&world.repo, &["fetch", "-q", "upstream"]);
    git(
        &world.repo,
        &[
            "update-ref",
            "--no-deref",
            "-d",
            "refs/remotes/upstream/HEAD",
        ],
    );
    assert!(
        !has_ref(&world.repo, "refs/remotes/upstream/HEAD"),
        "upstream/HEAD should be absent to exercise fallback"
    );
    archive_thread_via_client(&client, &upstream_merged.id);

    // Part D: Running command Terminal owned by another Thread with a symlink cwd pointing into an
    // archived Worktree blocks cleanup (proving `path_has_running_program` handles symlinks too).
    let checkout_owner = world.create(&client, Some(WorkspaceStrategy::Checkout));
    let proj_term_wt = world.create(&client, new_worktree(None, Some("proj-term-busy")));
    let proj_term_branch = branch(&proj_term_wt.cwd);
    commit(Path::new(&proj_term_wt.cwd), "pushed commit");
    git(
        Path::new(&proj_term_wt.cwd),
        &["push", "-q", "-u", "origin", &proj_term_branch],
    );
    archive_thread_via_client(&client, &proj_term_wt.id);
    let proj_term_symlink = world.root.join("proj-term-wt-link");
    std::os::unix::fs::symlink(&proj_term_wt.cwd, &proj_term_symlink).unwrap();
    let Outcome::Result(ResponseBody::TerminalOpened {
        terminal_id: running_proj_term,
    }) = outcome(
        &client,
        client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
            project_id: Some(project_id),
            thread_id: Some(checkout_owner.id),
            cwd: Some(utf8(&proj_term_symlink).to_owned()),
            command: Some("exec sleep 60".to_owned()),
            ephemeral: false,
            on_exit: stead_protocol::terminal::TerminalOnExit::Keep,
            placement: Some(TerminalOpenPlacement::NewTab {
                position: stead_protocol::terminal::NewTabPosition::End,
            }),
            input_file: None,
        }))),
    )
    else {
        panic!("expected TerminalOpened");
    };

    world.home.advance_clock(8 * DAY);

    let result = prune(&client, false);
    assert_eq!(
        result
            .kept
            .iter()
            .find(|entry| entry.path == broken.cwd)
            .map(|entry| entry.reason),
        Some(WorktreeKeepReason::InspectionFailed),
        "corrupt git HEAD must fail closed with InspectionFailed"
    );
    assert!(Path::new(&broken.cwd).is_dir());
    assert!(has_local_branch(&world.repo, &broken_branch));

    let upstream_removed = result
        .removed
        .iter()
        .find(|entry| entry.path == upstream_merged.cwd)
        .expect("upstream-merged Worktree should be removed");
    assert!(
        upstream_removed.branch_deleted,
        "branch merged into upstream/main should delete local branch"
    );
    assert!(!has_local_branch(&world.repo, &upstream_branch));

    assert_eq!(
        result
            .kept
            .iter()
            .find(|entry| entry.path == proj_term_wt.cwd)
            .map(|entry| entry.reason),
        Some(WorktreeKeepReason::ThreadBusy),
        "Project-level running command Terminal in Worktree must block cleanup"
    );
    assert!(Path::new(&proj_term_wt.cwd).is_dir());

    // Clean up running sleep terminal so test teardown is fast.
    let _ = outcome(
        &client,
        client.request(RequestBody::TerminalClose {
            terminal_id: running_proj_term,
        }),
    );
}
