//! Tests of the forge through `stead-client`, against a real Steady and a fake GitHub HTTP server:
//! finding pull requests by branch, linking by hand, ownership, ETags, how often Steady asks, and
//! the hook that has a Thread archived. The forge interface is also asked directly, against what
//! GitHub was recorded to answer.

mod common;
#[path = "common/github.rs"]
mod github;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use common::{Home, outcome, wait_for, write_script};
use github::{FakeGitHub, TOKEN, recording};
use serde_json::json;
use stead_client::Client;
use stead_daemon::database::WriteTx;
use stead_daemon::database::links::{self, LinkedBy};
use stead_daemon::database::{environment_index, threads as db_threads};
use stead_daemon::forge::github::GitHub;
use stead_daemon::forge::{
    Forge, ForgeError, Issue, PullRequest, Readiness, Reference, Repository,
};
use stead_daemon::serve::{self, Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_daemon::upgrade::Upgrader;
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::forge::{
    IssueCard, IssueState, Mergeability, PullRequestCard, ReviewDecision, THREAD_LINKS_RECORD_KIND,
    ThreadLinksRecord,
};
use stead_protocol::git_status::{
    GIT_STATUS_RECORD_KIND, GitStatusRecord, PullRequestBadge, PullRequestState,
};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    ErrorCode, Outcome, RequestBody, RequestError, ResponseBody, ViewedObject,
};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{Thread, ThreadState, WorkspaceStrategy};
use stead_protocol::thread_log::ThreadId;

const REPO: &str = "soodoh/stead";
const MINUTE: Duration = Duration::from_secs(60);
/// The tests' clock starts at 22:13:20 on this day.
const LATER: &str = "2023-11-14T22:30:00Z";

/// A home with a Project whose `origin` is on GitHub, and that GitHub.
struct World {
    home: Home,
    github: FakeGitHub,
    repo: PathBuf,
    root: PathBuf,
}

impl World {
    /// One where `gh` is logged in.
    fn new() -> Self {
        let world = Self::without_login();
        world.log_in();
        world
    }

    fn without_login() -> Self {
        let home = Home::new();
        let root = home.claude().parent().unwrap().canonicalize().unwrap();
        let repo = root.join("code/stead");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let origin = root.join("origin.git");
        git(
            &root,
            &["clone", "-q", "--bare", utf8(&repo), utf8(&origin)],
        );
        // What git fetches from never leaves this machine.
        let instead = format!("url.{}.insteadOf", utf8(&origin));
        git(
            &repo,
            &["config", &instead, "git@github.com:Soodoh/Stead.git"],
        );
        git(
            &repo,
            &["remote", "add", "origin", "git@github.com:Soodoh/Stead.git"],
        );
        Self {
            home,
            github: FakeGitHub::start(),
            repo,
            root,
        }
    }

    fn log_in(&self) {
        let script = format!(r#"[ "$*" = "auth token --hostname github.com" ] && echo {TOKEN}"#);
        write_script(&self.root.join("gh"), &script);
    }

    fn configure(&self, text: &str) {
        let config = self.home.paths().config;
        fs::create_dir_all(&config).unwrap();
        let text = text.replace("{repo}", utf8(&self.repo));
        fs::write(config.join("steady.toml"), text).unwrap();
    }

    fn start(&self) -> Running<'_> {
        self.start_with(self.home.options())
    }

    fn start_with(&self, options: Options) -> Running<'_> {
        let steady = self.home.start(Options {
            requests: Arc::new(SteadyRequests),
            github_api: self.github.url.clone(),
            ..options
        });
        let (client, _) = self.home.connect();
        let index = client.subscribe_environment_index();
        Running {
            world: self,
            steady,
            client,
            index,
        }
    }

    /// Starts Steady with the Project.
    fn start_with_project(&self) -> Running<'_> {
        let running = self.start();
        running.add_project();
        running
    }

    /// How many times GitHub was asked for something other than the marker's issue.
    fn asked(&self) -> usize {
        let requests = self.github.requests();
        let others = requests.iter().filter(|it| !it.path.ends_with("/9999"));
        others.count()
    }
}

/// A Steady that runs, and a client that is subscribed to its Environment index.
struct Running<'a> {
    world: &'a World,
    steady: RunningSteady,
    client: Client,
    index: SubscriptionId,
}

impl Running<'_> {
    fn ask(&self, body: RequestBody) -> Outcome {
        outcome(&self.client, self.client.request(body))
    }

    fn add_project(&self) -> ProjectId {
        let path = utf8(&self.world.repo).to_owned();
        match self.ask(RequestBody::ProjectAdd { path, title: None }) {
            Outcome::Result(ResponseBody::ProjectAdded { project }) => project.id,
            other => panic!("the Project wasn't added: {other:?}"),
        }
    }

    fn create(&self, workspace: WorkspaceStrategy) -> Thread {
        let request = RequestBody::ThreadCreate {
            cwd: utf8(&self.world.repo).to_owned(),
            title: None,
            options: None,
            workspace: Some(Box::new(workspace)),
        };
        match self.ask(request) {
            Outcome::Result(ResponseBody::ThreadCreated { thread }) => *thread,
            other => panic!("the Thread wasn't created: {other:?}"),
        }
    }

    /// Creates a Thread in a Worktree of its own, on a branch of that name, with a View of it.
    fn create_on(&self, branch: &str) -> Thread {
        let thread = self.create(WorkspaceStrategy::NewWorktree {
            base: None,
            branch: None,
        });
        git(Path::new(&thread.cwd), &["checkout", "-q", "-b", branch]);
        // Steady notices sooner that the branch is another one.
        self.view(&thread);
        thread
    }

    fn create_in_checkout(&self) -> Thread {
        self.create(WorkspaceStrategy::Checkout)
    }

    fn link(&self, thread: &Thread, url: &str) -> Outcome {
        self.ask(RequestBody::ThreadLink {
            thread_id: thread.id.clone(),
            url: url.to_owned(),
        })
    }

    /// Links something to a Thread as the owner does.
    fn link_by_hand(&self, thread: &Thread, url: &str) {
        let linked = self.link(thread, url);
        assert_eq!(linked, Outcome::Result(ResponseBody::ThreadLinked));
    }

    /// Links a pull request to a Thread as an agent's tool does.
    fn link_by_agent(&self, thread: &Thread, number: u64) {
        let reference = Reference::parse(&url(number)).unwrap();
        let thread_id = thread.id.clone();
        let link = move |tx: &mut WriteTx<'_>| {
            links::link(tx, &thread_id, &reference, LinkedBy::Agent, now_is_start())
        };
        self.steady.database().write(link).unwrap();
    }

    fn view(&self, thread: &Thread) {
        self.ask(RequestBody::ViewActivity {
            object: viewed(thread),
            focused: true,
            last_input: now_is_start(),
        });
    }

    fn record<T: serde::de::DeserializeOwned>(&self, kind: &str, thread: &Thread) -> Option<T> {
        let (_, records) = self.client.environment_index(self.index)?;
        let value = records.get(kind, thread.id.as_str())?.clone();
        Some(serde_json::from_value(value).unwrap())
    }

    /// The card of a pull request, once it is as `wanted`.
    fn card(
        &self,
        thread: &Thread,
        number: u64,
        wanted: impl Fn(&PullRequestCard) -> bool,
    ) -> PullRequestCard {
        wait_for(&format!("the card of #{number}"), || {
            let links: ThreadLinksRecord = self.record(THREAD_LINKS_RECORD_KIND, thread)?;
            let mut cards = links.pull_requests.into_iter();
            cards.find(|card| card.number == number && wanted(card))
        })
    }

    fn card_in(&self, thread: &Thread, number: u64, state: PullRequestState) -> PullRequestCard {
        self.card(thread, number, |card| card.state == Some(state))
    }

    fn badge(&self, thread: &Thread) -> Option<PullRequestBadge> {
        let status: GitStatusRecord = self.record(GIT_STATUS_RECORD_KIND, thread)?;
        status.pull_request
    }

    /// Waits until Steady knows that the Thread is on a branch.
    fn on_branch(&self, thread: &Thread, branch: &str) {
        wait_for("the branch", || {
            let status: GitStatusRecord = self.record(GIT_STATUS_RECORD_KIND, thread)?;
            (status.branch.as_deref() == Some(branch)).then_some(())
        });
    }

    /// When the Thread's last open owned pull request closed, if it is to be archived for that.
    fn to_archive(&self, thread: &Thread) -> Option<Timestamp> {
        let database = self.steady.database();
        database
            .read(|connection| links::pull_requests_closed_at(connection, &thread.id))
            .unwrap()
    }

    fn set_archived(&self, thread: &Thread) {
        let thread_id = thread.id.clone();
        let archive = move |tx: &mut WriteTx<'_>| {
            db_threads::set_archived_at(tx, &thread_id, Some(now_is_start()))
        };
        self.steady.database().write(archive).unwrap();
    }

    fn set_state(&self, thread: &Thread, state: ThreadState) {
        let thread_id = thread.id.clone();
        let set = move |tx: &mut WriteTx<'_>| db_threads::set_state(tx, &thread_id, state);
        self.steady.database().write(set).unwrap();
    }

    /// Makes a Thread that Steady looks at every minute, to tell when it has looked. The Threads that
    /// the test is about are made first: of those that are due at once, Steady looks at the oldest
    /// first, so it is done with them when it comes to this one.
    fn add_marker(&self) -> Thread {
        let marker = self.create_in_checkout();
        self.world.github.set_issue(REPO, 9999, "marker", "open");
        self.link_by_hand(&marker, "https://github.com/soodoh/stead/issues/9999");
        self.view(&marker);
        wait_for("the first look at the marker", || {
            (!self.marks().is_empty()).then_some(())
        });
        marker
    }

    fn marks(&self) -> Vec<u16> {
        self.world
            .github
            .answers_to("/repos/soodoh/stead/issues/9999")
    }

    /// Has Steady read its clock now rather than within a second, as any change to the Environment
    /// index does.
    fn wake(&self) {
        let value = json!(self.marks().len());
        let change = move |tx: &mut WriteTx<'_>| {
            let record = IndexRecord {
                kind: "test_clock".to_owned(),
                key: "now".to_owned(),
                value,
            };
            environment_index::upsert(tx, &record, now_is_start())
        };
        self.steady.database().write(change).unwrap().unwrap();
    }

    /// Lets `minutes` pass, one after the other, and Steady look at whatever is due in each. The
    /// one at the end is only there so that every look before it is over.
    fn pass(&self, minutes: usize) {
        for _ in 0..=minutes {
            let before = self.marks().len();
            self.world.home.advance_clock(MINUTE);
            self.wake();
            wait_for("the next look at the marker", || {
                (self.marks().len() > before).then_some(())
            });
        }
    }
}

fn viewed(thread: &Thread) -> ViewedObject {
    ViewedObject::Thread {
        thread_id: thread.id.clone(),
    }
}

fn url(number: u64) -> String {
    format!("https://github.com/{REPO}/pull/{number}")
}

fn now_is_start() -> Timestamp {
    at("2023-11-14T22:13:20.000Z")
}

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

fn utf8(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "git {args:?}: {error}");
}

#[test]
fn a_pull_request_is_found_by_the_branch_of_a_worktree_and_followed_with_etags() {
    let world = World::new();
    let steady = world.start_with_project();
    world.github.open(REPO, 57, "Soodoh:feat/forge");
    world.github.set_readiness(
        57,
        "CONFLICTING",
        json!("CHANGES_REQUESTED"),
        json!([
            { "__typename": "CheckRun", "name": "Lint", "conclusion": "FAILURE" },
            { "__typename": "CheckRun", "name": "Lint", "conclusion": "FAILURE" },
            { "__typename": "CheckRun", "name": "Test", "conclusion": "SUCCESS" },
            { "__typename": "CheckRun", "name": "Slow", "conclusion": null },
            { "__typename": "StatusContext", "context": "deploy", "state": "ERROR" },
        ]),
    );
    // Neither is from the branch of that name in this repository.
    world.github.open(REPO, 58, "stranger:feat/forge");
    world.github.open("other/repo", 59, "soodoh:feat/forge");

    let thread = steady.create_on("feat/forge");
    let card = steady.card_in(&thread, 57, PullRequestState::Open);
    assert_eq!(
        card,
        PullRequestCard {
            url: url(57),
            repository: REPO.to_owned(),
            number: 57,
            owned: true,
            title: Some("feat: number 57".to_owned()),
            state: Some(PullRequestState::Open),
            failing_checks: vec!["Lint".to_owned(), "deploy".to_owned()],
            review_decision: Some(ReviewDecision::ChangesRequested),
            mergeability: Some(Mergeability::Conflicting),
        }
    );
    let links: ThreadLinksRecord = steady.record(THREAD_LINKS_RECORD_KIND, &thread).unwrap();
    assert_eq!(links.pull_requests.len(), 1);
    let badge = |state| Some(PullRequestBadge { number: 57, state });
    assert_eq!(steady.badge(&thread), badge(PullRequestState::Open));
    let asked = world.github.requests();
    let wanted = format!("Bearer {TOKEN}");
    assert!(
        asked
            .iter()
            .all(|it| it.authorization.as_ref() == Some(&wanted))
    );

    // Asked again, GitHub says only that nothing changed, and nothing does.
    steady.add_marker();
    steady.pass(1);
    let answers = world.github.answers_to("/repos/soodoh/stead/pulls/57");
    assert_eq!(answers[0], 200);
    assert!(answers.len() > 1 && answers[1..].iter().all(|status| *status == 304));
    assert_eq!(steady.card(&thread, 57, |_| true), card);

    // Then it is a draft that is ready, and at last merged.
    world.github.change(REPO, 57, json!({ "draft": true }));
    world
        .github
        .set_readiness(57, "MERGEABLE", json!("APPROVED"), json!([]));
    steady.pass(1);
    let card = steady.card_in(&thread, 57, PullRequestState::Draft);
    assert_eq!(card.review_decision, Some(ReviewDecision::Approved));
    assert_eq!(card.mergeability, Some(Mergeability::Mergeable));
    assert_eq!(card.failing_checks, Vec::<String>::new());
    assert_eq!(steady.badge(&thread), badge(PullRequestState::Draft));
    assert_eq!(steady.to_archive(&thread), None);

    steady.set_state(&thread, ThreadState::Working);
    world.github.merge(REPO, 57, LATER);
    steady.pass(1);
    let card = steady.card_in(&thread, 57, PullRequestState::Merged);
    assert_eq!((card.review_decision, card.mergeability), (None, None));
    assert_eq!(steady.badge(&thread), badge(PullRequestState::Merged));
    assert_eq!(
        steady.to_archive(&thread),
        Some(at("2023-11-14T22:30:00.000Z"))
    );
}

#[test]
fn a_link_by_hand_needs_no_login_and_is_looked_up_once_there_is_one() {
    let world = World::without_login();
    let steady = world.start_with_project();
    let thread = steady.create_in_checkout();
    world.github.open(REPO, 7, "stranger:fix");
    world.github.set_issue(REPO, 198, "GitHub forge", "open");

    for (url, code) in [
        ("https://github.com/soodoh/stead", ErrorCode::InvalidLink),
        ("not a url", ErrorCode::InvalidLink),
    ] {
        let Outcome::Error(RequestError { code: refused, .. }) = steady.link(&thread, url) else {
            panic!("{url} was linked");
        };
        assert_eq!(refused, code);
    }
    let nobody = RequestBody::ThreadLink {
        thread_id: ThreadId::new("nobody"),
        url: url(7),
    };
    let Outcome::Error(error) = steady.ask(nobody) else {
        panic!("it was linked to no Thread");
    };
    assert_eq!(error.code, ErrorCode::UnknownThread);

    steady.link_by_hand(&thread, "https://github.com/Soodoh/Stead/pull/7/files");
    steady.link_by_hand(&thread, "https://github.com/soodoh/stead/issues/198");
    // The same again is no other link.
    steady.link_by_hand(&thread, &url(7));
    let links = wait_for("both links", || {
        let links: ThreadLinksRecord = steady.record(THREAD_LINKS_RECORD_KIND, &thread)?;
        (links.issues.len() == 1).then_some(links)
    });
    let unknown = PullRequestCard {
        url: url(7),
        repository: REPO.to_owned(),
        number: 7,
        owned: true,
        title: None,
        state: None,
        failing_checks: Vec::new(),
        review_decision: None,
        mergeability: None,
    };
    assert_eq!(links.pull_requests, [unknown]);
    assert_eq!(links.issues[0].title, None);
    assert_eq!(world.asked(), 0);

    world.log_in();
    steady.view(&thread);
    world.home.advance_clock(MINUTE);
    let card = steady.card_in(&thread, 7, PullRequestState::Open);
    assert!(card.owned);
    let links = wait_for("the issue's title", || {
        let links: ThreadLinksRecord = steady.record(THREAD_LINKS_RECORD_KIND, &thread)?;
        links.issues[0].title.is_some().then_some(links)
    });
    assert_eq!(
        links.issues,
        [IssueCard {
            url: "https://github.com/soodoh/stead/issues/198".to_owned(),
            repository: REPO.to_owned(),
            number: 198,
            title: Some("GitHub forge".to_owned()),
            state: Some(IssueState::Open),
        }]
    );

    // The login is written nowhere.
    drop(steady);
    let state = world.home.paths().database();
    for file in fs::read_dir(state.parent().unwrap()).unwrap() {
        let bytes = fs::read(file.unwrap().path()).unwrap_or_default();
        let token = TOKEN.as_bytes();
        assert!(!bytes.windows(token.len()).any(|window| window == token));
    }
}

#[test]
fn only_active_or_viewed_threads_are_looked_at_every_minute() {
    let world = World::new();
    let steady = world.start_with_project();
    let path = |number: u64| format!("/repos/soodoh/stead/pulls/{number}");
    let looks = |number| world.github.answers_to(&path(number)).len();
    let mut threads = Vec::new();
    // An idle Thread, an archived one whose pull request is open, and one whose is closed.
    for number in [1, 2, 3] {
        world.github.open(REPO, number, "stranger:fix");
        let thread = steady.create_in_checkout();
        steady.link_by_hand(&thread, &url(number));
        steady.card_in(&thread, number, PullRequestState::Open);
        threads.push(thread);
    }
    let marker = steady.add_marker();
    world.github.merge(REPO, 3, LATER);
    steady.pass(15);
    steady.card_in(&threads[2], 3, PullRequestState::Merged);
    assert_eq!([looks(1), looks(2), looks(3)], [2, 2, 2]);
    steady.set_archived(&threads[1]);
    steady.set_archived(&threads[2]);

    steady.pass(15);
    assert_eq!([looks(1), looks(2), looks(3)], [3, 3, 2]);

    // A View of the idle one is served at once, as the last look at it is over a minute old. Then it
    // is served every minute until it closes.
    steady.pass(1);
    let before = looks(1);
    steady.view(&threads[0]);
    wait_for("the look for the View", || {
        (looks(1) > before).then_some(())
    });
    let before = looks(1);
    steady.pass(3);
    assert!((3..=4).contains(&(looks(1) - before)));
    steady.ask(RequestBody::ViewClose {
        object: viewed(&threads[0]),
    });
    // A look that was under way is over after this.
    steady.pass(0);
    let before = looks(1);
    steady.pass(5);
    assert_eq!(looks(1), before);

    // A Turn has it looked at every minute, and once more when the Turn has ended.
    steady.set_state(&threads[0], ThreadState::Working);
    steady.pass(3);
    assert!(looks(1) >= before + 3);
    steady.set_state(&threads[0], ThreadState::Idle);
    steady.pass(1);
    let before = looks(1);
    steady.pass(5);
    assert_eq!(looks(1), before);

    // Nothing is asked for a Thread that is gone.
    let marker_id = marker.id.clone();
    let delete = move |tx: &mut WriteTx<'_>| db_threads::delete(tx, &marker_id, now_is_start());
    assert!(steady.steady.database().write(delete).unwrap());
    wait_for("the end of the marker's record", || {
        let links: Option<ThreadLinksRecord> = steady.record(THREAD_LINKS_RECORD_KIND, &marker);
        links.is_none().then_some(())
    });
}

#[test]
fn a_context_link_never_archives_a_thread_until_the_owner_links_it_by_hand() {
    let world = World::new();
    let steady = world.start_with_project();
    let (left_alone, taken_over) = (steady.create_in_checkout(), steady.create_in_checkout());
    let both = [&left_alone, &taken_over];
    steady.add_marker();
    world.github.open(REPO, 1, "stranger:fix");
    world.github.open(REPO, 2, "stranger:other");
    for thread in both {
        steady.link_by_agent(thread, 1);
        steady.link_by_agent(thread, 2);
        steady.view(thread);
        let card = steady.card_in(thread, 1, PullRequestState::Open);
        assert!(!card.owned);
        // It isn't what the Thread is about, so it is no badge either.
        assert_eq!(steady.badge(thread), None);
    }
    steady.link_by_hand(&taken_over, &url(1));
    assert!(steady.card(&taken_over, 1, |card| card.owned).owned);
    // Keep the Thread working so the auto-archive monitor leaves the pending close hook to inspect.
    steady.set_state(&taken_over, ThreadState::Working);

    // #2 is open all along. It is only context, so it doesn't hold #1 back.
    world.github.merge(REPO, 1, LATER);
    steady.pass(1);
    for thread in both {
        steady.card_in(thread, 1, PullRequestState::Merged);
        steady.card_in(thread, 2, PullRequestState::Open);
    }
    assert_eq!(steady.to_archive(&left_alone), None);
    assert_eq!(
        steady.to_archive(&taken_over),
        Some(at("2023-11-14T22:30:00.000Z"))
    );
}

#[test]
fn a_thread_is_archived_only_for_the_last_open_pull_request_that_it_owns() {
    let world = World::new();
    let steady = world.start_with_project();
    world.github.open(REPO, 1, "soodoh:feat/one");
    world.github.open(REPO, 2, "stranger:two");
    let thread = steady.create_on("feat/one");
    steady.set_state(&thread, ThreadState::Working);
    steady.add_marker();
    steady.card_in(&thread, 1, PullRequestState::Open);
    steady.link_by_hand(&thread, &url(2));
    steady.card_in(&thread, 2, PullRequestState::Open);

    world.github.merge(REPO, 1, "2023-11-14T22:20:00Z");
    steady.pass(1);
    steady.card_in(&thread, 1, PullRequestState::Merged);
    assert_eq!(steady.to_archive(&thread), None);

    // One that isn't there can't be open, so it holds nothing back.
    steady.link_by_hand(&thread, &url(404));
    // Closing without merging counts too.
    let closed = json!({ "state": "closed", "closed_at": LATER });
    world.github.change(REPO, 2, closed);
    steady.pass(1);
    steady.card_in(&thread, 2, PullRequestState::Closed);
    let closed_at = Some(at("2023-11-14T22:30:00.000Z"));
    assert_eq!(steady.to_archive(&thread), closed_at);

    // Another one that the owner links takes that back, until it closes too.
    world.github.open(REPO, 3, "stranger:three");
    steady.link_by_hand(&thread, &url(3));
    assert_eq!(steady.to_archive(&thread), None);
    steady.card_in(&thread, 3, PullRequestState::Open);
    world.github.merge(REPO, 3, LATER);
    steady.pass(1);
    steady.card_in(&thread, 3, PullRequestState::Merged);
    assert_eq!(steady.to_archive(&thread), closed_at);

    // One that had merged before the owner linked it, or that isn't there, only does so until it is
    // clear that it isn't open.
    world.github.open(REPO, 5, "stranger:five");
    world.github.merge(REPO, 5, "2023-11-14T22:00:00Z");
    for number in [5, 405] {
        steady.link_by_hand(&thread, &url(number));
        wait_for("the archive that was due already", || {
            (steady.to_archive(&thread) == closed_at).then_some(())
        });
    }

    // Opening one again takes it back too.
    let reopened = json!({ "state": "open", "closed_at": null });
    world.github.change(REPO, 2, reopened);
    steady.pass(1);
    steady.card_in(&thread, 2, PullRequestState::Open);
    assert_eq!(steady.to_archive(&thread), None);

    // Once the Thread has been archived for it, the same merge never comes up again.
    world.github.merge(REPO, 2, "2023-11-14T22:40:00Z");
    steady.pass(1);
    assert!(steady.to_archive(&thread).is_some());
    steady.set_archived(&thread);
    let thread_id = thread.id.clone();
    let unarchive = move |tx: &mut WriteTx<'_>| db_threads::set_archived_at(tx, &thread_id, None);
    steady.steady.database().write(unarchive).unwrap();
    steady.pass(1);
    assert_eq!(steady.to_archive(&thread), None);
}

#[test]
fn threads_in_one_project_checkout_share_its_pull_request_as_context() {
    let world = World::new();
    git(&world.repo, &["checkout", "-q", "-b", "feat/shared"]);
    world.github.open(REPO, 5, "soodoh:feat/shared");
    let steady = world.start_with_project();
    let threads = [steady.create_in_checkout(), steady.create_in_checkout()];
    for thread in &threads {
        assert!(!steady.card_in(thread, 5, PullRequestState::Open).owned);
        let badge = steady.badge(thread).unwrap();
        assert_eq!((badge.number, badge.state), (5, PullRequestState::Open));
        steady.view(thread);
    }
    // The answer for one of them did for the other.
    assert_eq!(world.github.answers_to("/repos/soodoh/stead/pulls"), [200]);

    steady.add_marker();
    world.github.merge(REPO, 5, LATER);
    steady.pass(1);
    for thread in &threads {
        steady.card_in(thread, 5, PullRequestState::Merged);
        assert_eq!(steady.to_archive(thread), None);
    }

    // On another branch, it is nothing to them any more.
    git(&world.repo, &["checkout", "-q", "main"]);
    for thread in &threads {
        wait_for("the end of the links", || {
            let links: Option<ThreadLinksRecord> = steady.record(THREAD_LINKS_RECORD_KIND, thread);
            (links.is_none() && steady.badge(thread).is_none()).then_some(())
        });
    }
}

#[test]
fn a_worktree_that_moves_on_to_another_branch_still_owns_its_pull_request() {
    let world = World::new();
    let steady = world.start_with_project();
    world.github.open(REPO, 1, "soodoh:feat/one");
    world.github.open(REPO, 2, "soodoh:feat/two");
    let thread = steady.create_on("feat/one");
    steady.add_marker();
    steady.card_in(&thread, 1, PullRequestState::Open);
    git(
        Path::new(&thread.cwd),
        &["checkout", "-q", "-b", "feat/two"],
    );
    steady.card_in(&thread, 2, PullRequestState::Open);
    assert_eq!(steady.badge(&thread).unwrap().number, 2);
    assert!(steady.card(&thread, 1, |_| true).owned);

    world.github.merge(REPO, 2, LATER);
    steady.pass(1);
    steady.card_in(&thread, 2, PullRequestState::Merged);
    assert_eq!(steady.to_archive(&thread), None);
}

#[test]
fn a_close_from_before_the_thread_owned_the_pull_request_never_archives_it() {
    let world = World::new();
    let steady = world.start_with_project();
    let thread = steady.create_on("feat/mine");
    let linked = steady.create_in_checkout();
    steady.add_marker();
    steady.on_branch(&thread, "feat/mine");
    world.github.open(REPO, 1, "soodoh:develop");
    steady.link_by_agent(&linked, 1);
    steady.card_in(&linked, 1, PullRequestState::Open);

    // As far as Steady knows, this one is still open when the owner links it.
    world.github.open(REPO, 3, "stranger:three");
    steady.link_by_agent(&linked, 3);
    steady.card_in(&linked, 3, PullRequestState::Open);
    world.github.merge(REPO, 3, "2023-11-14T22:00:00Z");
    steady.link_by_hand(&linked, &url(3));

    // This one merges after the Threads were created, but before they have it as their own.
    world.github.merge(REPO, 1, "2023-11-14T22:20:00Z");
    world.home.advance_clock(20 * MINUTE);
    steady.link_by_hand(&linked, &url(1));
    git(Path::new(&thread.cwd), &["checkout", "-q", "-b", "develop"]);
    for (thread, number) in [(&thread, 1), (&linked, 1), (&linked, 3)] {
        assert!(
            steady
                .card_in(thread, number, PullRequestState::Merged)
                .owned
        );
    }
    for thread in [&thread, &linked] {
        assert_eq!(steady.to_archive(thread), None);
    }

    // Its own branch still counts, even when Steady never saw the pull request open.
    git(Path::new(&thread.cwd), &["checkout", "-q", "feat/mine"]);
    steady.on_branch(&thread, "feat/mine");
    steady.set_state(&thread, ThreadState::Working);
    world.github.open(REPO, 2, "soodoh:feat/mine");
    world.github.merge(REPO, 2, "2023-11-14T23:00:00Z");
    steady.pass(1);
    steady.card_in(&thread, 2, PullRequestState::Merged);
    let closed_at = Some(at("2023-11-14T23:00:00.000Z"));
    assert_eq!(steady.to_archive(&thread), closed_at);
}

#[test]
fn a_close_that_steady_missed_counts_unless_it_was_before_the_thread() {
    let world = World::new();
    let steady = world.start_with_project();
    world.github.open(REPO, 1, "soodoh:feat/one");
    let thread = steady.create_on("feat/one");
    steady.set_state(&thread, ThreadState::Working);
    steady.card_in(&thread, 1, PullRequestState::Open);
    drop(steady);

    // One merges while no Steady runs. One has opened and merged by the time it is first seen. The
    // last merged before its Thread was created.
    world.github.merge(REPO, 1, LATER);
    world.github.open(REPO, 2, "soodoh:feat/two");
    world.github.merge(REPO, 2, LATER);
    world.github.open(REPO, 3, "soodoh:feat/three");
    world.github.merge(REPO, 3, "2023-11-14T22:00:00Z");
    // This one is too old for its branch to be the same.
    world.github.open(REPO, 4, "soodoh:feat/four");
    world.github.merge(REPO, 4, "2023-10-14T22:00:00Z");
    let steady = world.start();
    let closed_at = Some(at("2023-11-14T22:30:00.000Z"));
    steady.card_in(&thread, 1, PullRequestState::Merged);
    assert_eq!(steady.to_archive(&thread), closed_at);
    let second = steady.create_on("feat/two");
    steady.card_in(&second, 2, PullRequestState::Merged);
    // Read archived and pending-close state in one snapshot so the auto-archive monitor cannot
    // archive `second` between the two checks.
    let (second_archived, second_to_archive) = steady
        .steady
        .database()
        .read(|c| {
            Ok((
                db_threads::is_archived(c, &second.id)?,
                links::pull_requests_closed_at(c, &second.id)?,
            ))
        })
        .unwrap();
    assert!(second_archived || second_to_archive == closed_at);
    let third = steady.create_on("feat/three");
    assert!(steady.card_in(&third, 3, PullRequestState::Merged).owned);
    assert_eq!(steady.to_archive(&third), None);
    let fourth = steady.create_on("feat/four");
    let asked = |head: &str| {
        let requests = world.github.requests();
        requests.iter().any(|it| it.head.as_deref() == Some(head))
    };
    wait_for("the look for the last branch", || {
        asked("soodoh:feat/four").then_some(())
    });
    steady.add_marker();
    let links: Option<ThreadLinksRecord> = steady.record(THREAD_LINKS_RECORD_KIND, &fourth);
    assert_eq!(links, None);
}

#[test]
fn a_project_can_turn_archiving_on_close_off() {
    let world = World::new();
    world.configure("[projects.\"{repo}\".archive]\non_pr_close = false\n");
    let steady = world.start_with_project();
    world.github.open(REPO, 1, "soodoh:feat/one");
    let thread = steady.create_on("feat/one");
    steady.add_marker();
    steady.card_in(&thread, 1, PullRequestState::Open);
    world.github.merge(REPO, 1, LATER);
    steady.pass(1);
    steady.card_in(&thread, 1, PullRequestState::Merged);
    assert_eq!(steady.to_archive(&thread), None);
}

#[test]
fn a_pull_request_from_a_fork_is_found_in_the_upstream_repository() {
    let world = World::new();
    let upstream = "https://github.com/up/stead.git";
    git(&world.repo, &["remote", "add", "upstream", upstream]);
    world.github.open("up/stead", 12, "soodoh:feat/fork");
    let steady = world.start_with_project();
    let thread = steady.create_on("feat/fork");
    let card = steady.card_in(&thread, 12, PullRequestState::Open);
    assert_eq!(card.repository, "up/stead");
    assert!(card.owned);
}

#[test]
fn a_checkout_of_a_forks_pull_request_is_found_with_the_token_in_the_environment() {
    let world = World::without_login();
    world.github.open(REPO, 21, "stranger:fix/typo");
    let variables = world.home.variables();
    let steady = world.start_with(Options {
        variables: Arc::new(move |name| match name {
            "GH_TOKEN" => Some(TOKEN.into()),
            _ => variables(name),
        }),
        ..world.home.options()
    });
    steady.add_project();
    let thread = steady.create(WorkspaceStrategy::NewWorktree {
        base: None,
        branch: None,
    });
    // As `gh pr checkout` leaves it.
    let worktree = Path::new(&thread.cwd);
    let fork = "https://github.com/stranger/stead.git";
    git(worktree, &["config", "branch.fix/typo.remote", fork]);
    git(worktree, &["checkout", "-q", "-b", "fix/typo"]);
    assert!(steady.card_in(&thread, 21, PullRequestState::Open).owned);
}

#[test]
fn nothing_is_asked_while_the_rate_limit_lasts() {
    let world = World::new();
    let steady = world.start_with_project();
    world.github.open(REPO, 7, "stranger:fix");
    let thread = steady.create_in_checkout();
    steady.view(&thread);
    world.github.limit(Some("Retry-After: 600"));
    steady.link_by_hand(&thread, &url(7));
    let asked = || world.github.requests().len();
    wait_for("the refusal", || (asked() > 0).then_some(()));
    let refused = asked();
    world.github.limit(None);
    world.home.advance_clock(3 * MINUTE);
    // Longer than Steady takes to notice that a look is due.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(asked(), refused);
    world.home.advance_clock(10 * MINUTE);
    steady.card_in(&thread, 7, PullRequestState::Open);
}

/// The forge interface alone, on a fake GitHub, with its login from `GH_TOKEN`.
fn forge_on(github: &FakeGitHub, home: &Home) -> GitHub {
    let lock = serve::acquire(&home.paths()).unwrap();
    GitHub::new(
        &github.url,
        home.options().clock,
        Arc::new(|name| (name == "GH_TOKEN").then(|| TOKEN.into())),
        Arc::new(Upgrader::new(lock)),
        Arc::new(AtomicBool::new(false)),
    )
}

fn repository() -> Repository {
    Repository::from_remote(&format!("github.com/{REPO}")).unwrap()
}

#[test]
fn recorded_answers_are_read_through_the_forge_interface_and_reused_by_etag() {
    let (github, home) = (FakeGitHub::start(), Home::new());
    let pull_request = &format!("/repos/{REPO}/pulls/782");
    let issue = &format!("/repos/{REPO}/issues/198");
    github.answer("GET", pull_request, recording("pull_request"));
    github.answer("GET", issue, recording("issue"));
    github.answer_graphql(
        "reviewDecision",
        json!({ "number": 782 }),
        recording("readiness"),
    );
    let forge = forge_on(&github, &home);

    let recorded_pull_request = PullRequest {
        number: 782,
        url: "https://github.com/soodoh/stead/pull/782".to_owned(),
        title: "fix(daemon): hold off upgrades while projects and worktrees spawn git".to_owned(),
        state: PullRequestState::Open,
        closed_at: None,
        head_branch: Some("t3/issue-690-pre-existing-git-subprocess-spawns-in-a221b4".to_owned()),
        head_sha: Some("c4e20048c98173b28f420b9239a3d73c9a023c45".to_owned()),
        readiness: Some(Readiness {
            failing_checks: Vec::new(),
            review_decision: None,
            mergeability: Mergeability::Mergeable,
        }),
    };
    let recorded_issue = Issue {
        number: 198,
        url: "https://github.com/soodoh/stead/issues/198".to_owned(),
        title: "GitHub forge interface, ETag polling, branch and manual links, PR card and \
                auto-archive hook"
            .to_owned(),
        state: IssueState::Closed,
    };
    for _ in 0..2 {
        assert_eq!(
            forge.pull_request(&repository(), 782).as_ref(),
            Ok(&recorded_pull_request)
        );
        assert_eq!(
            forge.issue(&repository(), 198).as_ref(),
            Ok(&recorded_issue)
        );
    }
    // Neither had changed the second time.
    assert_eq!(github.answers_to(pull_request), [200, 304]);
    assert_eq!(github.answers_to(issue), [200, 304]);

    // One that has changed is sent again.
    let mut renamed = recording("issue");
    renamed["title"] = json!("renamed");
    github.answer("GET", issue, renamed);
    assert_eq!(forge.issue(&repository(), 198).unwrap().title, "renamed");
    assert_eq!(github.answers_to(issue), [200, 304, 200]);

    // GraphQL is asked with a `POST`, and that writes nothing.
    assert_eq!(github.writes(), []);
}

#[test]
fn a_rate_limit_refusal_is_the_forge_interfaces_rate_limit_error() {
    let (github, home) = (FakeGitHub::start(), Home::new());
    github.limit(Some("Retry-After: 600"));
    let forge = forge_on(&github, &home);
    let until = at("2023-11-14T22:23:20.000Z");
    assert_eq!(
        forge.issue(&repository(), 198),
        Err(ForgeError::RateLimited { until })
    );
}

#[test]
fn the_writes_that_github_receives_are_recorded() {
    let github = FakeGitHub::start();
    let comments = &format!("/repos/{REPO}/issues/198/comments");
    let mutation = "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) \
                    { clientMutationId } }";
    let comment = json!({ "body": "Looks good." });
    let ready = json!({ "query": mutation, "variables": { "id": "PR_782" } });
    let marked = json!({ "data": { "markPullRequestReadyForReview": {} } });
    github.answer("POST", comments, json!({ "id": 1 }));
    github.answer_graphql("markPullRequestReadyForReview", json!({}), marked.clone());

    let send = |path: &str, body: &serde_json::Value| {
        let mut response = ureq::post(format!("{}{path}", github.url))
            .header("authorization", format!("Bearer {TOKEN}"))
            .send(body.to_string())
            .unwrap();
        let text = response.body_mut().read_to_string().unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };
    assert_eq!(send(comments, &comment), json!({ "id": 1 }));
    assert_eq!(send("/graphql", &ready), marked);

    assert_eq!(
        github.writes(),
        [
            ("POST".to_owned(), comments.to_owned(), comment),
            ("POST".to_owned(), "graphql".to_owned(), ready),
        ]
    );
}

#[test]
fn steady_asks_github_itself_by_default() {
    assert_eq!(Options::default().github_api, "https://api.github.com");
}
