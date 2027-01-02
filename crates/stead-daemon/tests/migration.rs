//! Seam 1 tests of `migration_run`: a real Steady on a user home with the Harnesses' own session
//! files and a synthetic T3 store, driven through `stead-client`.

mod common;
#[path = "common/github.rs"]
mod github;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::claude::{FakeClaude, Follower, session_after, turns};
use common::diagnostics::WaitForNoProcess;
use common::index;
use common::pi::{FakePi, pi_scenario};
use common::{Home, end_holder, outcome, wait_for, write_script};
use github::{FakeGitHub, TOKEN};
use rusqlite::Connection;
use serde_json::{Value, json};
use stead_client::Client;
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_protocol::forge::{PullRequestCard, THREAD_LINKS_RECORD_KIND, ThreadLinksRecord};
use stead_protocol::migration::{MigrationReport, MigrationSource, T3OverlayReport};
use stead_protocol::project::Project;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody, RewindMode};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{Thread, ThreadParent};
use stead_protocol::thread_log::{Item, ItemKind, ItemStatus, Origin};

const FIRST: &str = "11111111-1111-4111-8111-111111111111";
const SECOND: &str = "22222222-2222-4222-8222-222222222222";
const THIRD: &str = "33333333-3333-4333-8333-333333333333";
const FOURTH: &str = "44444444-4444-4444-8444-444444444444";

/// Keeps the Threads of these old sessions from being archived for being old.
const NO_AUTO_ARCHIVE: &str = "[archive]\nafter_days = 0\n";

/// A user's home, with a Steady on it.
struct World {
    home: Home,
    root: PathBuf,
}

impl World {
    fn new() -> Self {
        let home = Home::new();
        let root = home.root().canonicalize().unwrap();
        fs::create_dir_all(root.join("user")).unwrap();
        home.configure(NO_AUTO_ARCHIVE);
        Self { home, root }
    }

    /// A path in the user's home directory.
    fn user(&self, path: &str) -> PathBuf {
        self.root.join("user").join(path)
    }

    /// A git repository, by its name.
    fn repo(&self, name: &str) -> PathBuf {
        let repo = self.root.join("code").join(name);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        repo
    }

    /// Writes a Claude session that ran in `cwd`, in Claude's own home.
    fn claude(&self, session: &str, cwd: &Path, records: &[Value]) -> PathBuf {
        claude_in(&self.user(".claude"), session, cwd, records)
    }

    fn t3(&self) -> T3Store {
        T3Store::new(&self.user(".t3/userdata"))
    }

    fn start(&self) -> Running<'_> {
        self.start_with(self.home.options())
    }

    fn start_with(&self, options: Options) -> Running<'_> {
        let steady = self.home.start(Options {
            requests: Arc::new(SteadyRequests),
            ..options
        });
        let (client, _) = self.home.connect();
        let index = client.subscribe_environment_index();
        Running {
            world: self,
            _steady: steady,
            client,
            index,
        }
    }
}

struct Running<'a> {
    world: &'a World,
    _steady: RunningSteady,
    client: Client,
    index: SubscriptionId,
}

impl Running<'_> {
    #[track_caller]
    fn ask(&self, body: RequestBody) -> Outcome {
        outcome(&self.client, self.client.request(body))
    }

    #[track_caller]
    fn run(&self, harnesses: &[&str], t3_overlay: bool, dry_run: bool) -> MigrationReport {
        let request = RequestBody::MigrationRun {
            harnesses: harnesses.iter().map(|id| (*id).to_owned()).collect(),
            t3_overlay,
            dry_run,
        };
        match self.ask(request) {
            Outcome::Result(ResponseBody::MigrationRan {
                dry_run: was_dry,
                report,
            }) => {
                assert_eq!(was_dry, dry_run);
                report
            }
            other => panic!("the Migration failed: {other:?}"),
        }
    }

    /// Migrates Claude's sessions with T3's metadata, and returns the report on Claude's own home.
    #[track_caller]
    fn migrate(&self) -> MigrationSource {
        source(&self.run(&["claude"], true, false), "claude").clone()
    }

    fn threads(&self) -> Vec<Thread> {
        match self.ask(RequestBody::ThreadList) {
            Outcome::Result(ResponseBody::ThreadList { threads }) => threads,
            other => panic!("no list: {other:?}"),
        }
    }

    #[track_caller]
    fn only_thread(&self) -> Thread {
        let mut threads = self.threads();
        assert_eq!(threads.len(), 1, "{threads:#?}");
        threads.remove(0)
    }

    #[track_caller]
    fn titled(&self, title: &str) -> Thread {
        let threads = self.threads();
        let is_it = |thread: &&Thread| thread.title.as_deref() == Some(title);
        let mut found = threads.iter().filter(is_it);
        let thread = found.next();
        assert!(found.next().is_none(), "two Threads titled {title:?}");
        let thread = thread.unwrap_or_else(|| panic!("no Thread {title:?} in {threads:#?}"));
        thread.clone()
    }

    fn projects(&self) -> Vec<Project> {
        match self.ask(RequestBody::ProjectList) {
            Outcome::Result(ResponseBody::ProjectList { projects }) => projects,
            other => panic!("no list: {other:?}"),
        }
    }

    #[track_caller]
    fn project_of(&self, thread: &Thread) -> Project {
        let id = thread.project_id.as_ref().expect("it is in a Project");
        let mut projects = self.projects().into_iter();
        projects.find(|project| project.id == *id).unwrap()
    }

    /// A Thread's whole log. Each call reads it afresh.
    fn items(&self, thread: &Thread) -> Vec<Item> {
        let follower = Follower::follow(self.world.home.connect().0, thread.id.clone());
        follower.wait_until("the Thread log", |items| !items.is_empty())
    }

    /// What was said in a Thread, and the marks between its sessions.
    fn outline(&self, thread: &Thread) -> Vec<String> {
        outline(&self.items(thread))
    }

    /// The Environment index's record of a Thread, once it has one like that.
    #[track_caller]
    fn record(&self, thread: &Thread, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        index::wait_for_thread_record(&self.client, self.index, &thread.id, what, |record| {
            wanted(record).then(|| record.clone())
        })
    }

    fn cards(&self, thread: &Thread) -> Option<Vec<PullRequestCard>> {
        let (_, records) = self.client.environment_index(self.index)?;
        let value = records.get(THREAD_LINKS_RECORD_KIND, thread.id.as_str())?;
        let record: ThreadLinksRecord = serde_json::from_value(value.clone()).unwrap();
        Some(record.pull_requests)
    }
}

/// The report on the first home of a Harness.
#[track_caller]
fn source<'a>(report: &'a MigrationReport, harness: &str) -> &'a MigrationSource {
    let mut sources = report.sources.iter().filter(|it| it.harness == harness);
    sources
        .next()
        .unwrap_or_else(|| panic!("no {harness} in {report:#?}"))
}

fn outline(items: &[Item]) -> Vec<String> {
    let mut lines = Vec::new();
    for item in items {
        let scope = if item.scope.is_some() { "  " } else { "" };
        let line = match &item.kind {
            ItemKind::UserMessage { text, .. } => format!("user: {text}"),
            ItemKind::AssistantMessage { text } => format!("agent: {text}"),
            ItemKind::SubagentStarted { description, .. } => format!("subagent: {description}"),
            ItemKind::FreshSession => "fresh session".to_owned(),
            ItemKind::Handoff { .. } => "handoff".to_owned(),
            ItemKind::ForkOrigin { .. } => "fork".to_owned(),
            _ => continue,
        };
        lines.push(format!("{scope}{line}"));
    }
    lines
}

fn git(dir: &Path, args: &[&str]) {
    let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(identity)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

// Claude's files.

fn at(second: u32) -> String {
    format!("2026-12-01T10:{:02}:{:02}.000Z", second / 60, second % 60)
}

fn record(kind: &str, uuid: &str, second: u32, message: Value) -> Value {
    json!({
        "type": kind,
        "uuid": uuid,
        "timestamp": at(second),
        "isSidechain": false,
        "version": "2.1.348",
        "message": message,
    })
}

fn user(uuid: &str, second: u32, text: &str) -> Value {
    record(
        "user",
        uuid,
        second,
        json!({"role": "user", "content": text}),
    )
}

fn assistant(uuid: &str, second: u32, stop: &str, block: Value) -> Value {
    let message = json!({
        "id": format!("msg-{uuid}"),
        "role": "assistant",
        "model": "claude-sonnet-4-6",
        "content": [block],
        "stop_reason": stop,
    });
    record("assistant", uuid, second, message)
}

fn says(uuid: &str, second: u32, text: &str) -> Value {
    assistant(
        uuid,
        second,
        "end_turn",
        json!({"type": "text", "text": text}),
    )
}

/// The title that the user gave a session.
fn title(text: &str) -> Value {
    json!({"type": "custom-title", "customTitle": text})
}

/// One prompt and its answer, whose ids start with `id`.
fn turn(id: &str, second: u32, prompt: &str, answer: &str) -> Vec<Value> {
    vec![
        user(&format!("{id}-u"), second, prompt),
        says(&format!("{id}-a"), second + 1, answer),
    ]
}

fn write_lines(path: &Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(path, text).unwrap();
    age(path);
}

fn append_lines(path: &Path, lines: &[Value]) {
    let mut file = File::options().append(true).open(path).unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
    drop(file);
    age(path);
}

/// Makes a file look as if its program has only just written to it.
fn touch(path: &Path) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now()).unwrap();
}

/// `records` as Claude stores them for one session: each after the one before.
fn chained(session: &str, cwd: &Path, records: &[Value]) -> Vec<Value> {
    let mut parent = Value::Null;
    let of_session = records.iter().cloned().map(|mut record| {
        record["sessionId"] = json!(session);
        if record["uuid"].is_string() {
            record["cwd"] = json!(cwd);
            record["parentUuid"] = std::mem::replace(&mut parent, record["uuid"].clone());
        }
        record
    });
    of_session.collect()
}

fn claude_in(home: &Path, session: &str, cwd: &Path, records: &[Value]) -> PathBuf {
    let path = home.join("projects/-work").join(format!("{session}.jsonl"));
    write_lines(&path, &chained(session, cwd, records));
    path
}

/// Adds `records` to a session's transcript, after the record `last`.
fn go_on(transcript: &Path, session: &str, cwd: &Path, last: &str, records: &[Value]) {
    let mut records = chained(session, cwd, records);
    records[0]["parentUuid"] = json!(last);
    append_lines(transcript, &records);
}

/// The records for a call that ran the Subagent `agent` to its end.
fn runs_subagent(id: &str, second: u32, agent: &str) -> Vec<Value> {
    let call = format!("toolu_{id}");
    let input = json!({"description": "Look around", "prompt": "Look", "subagent_type": "Explore"});
    let block = json!({"type": "tool_use", "id": call, "name": "Agent", "input": input});
    let result = json!({
        "role": "user",
        "content": [{"type": "tool_result", "tool_use_id": call, "content": "Done"}],
    });
    let mut result = record("user", &format!("{id}-r"), second + 1, result);
    result["toolUseResult"] = json!({"status": "completed", "agentId": agent});
    vec![
        assistant(&format!("{id}-t"), second, "tool_use", block),
        result,
    ]
}

/// Writes the transcript of a Subagent that `call` started in `session`.
fn claude_subagent(home: &Path, session: &str, agent: &str, call: &str, records: &[Value]) {
    let dir = home.join("projects/-work").join(session).join("subagents");
    let mut records = chained(session, Path::new("/work"), records);
    for record in &mut records {
        record["isSidechain"] = json!(true);
        record["agentId"] = json!(agent);
    }
    write_lines(&dir.join(format!("agent-{agent}.jsonl")), &records);
    let meta = json!({"toolUseId": call, "agentType": "Explore", "description": "Look around"});
    fs::write(
        dir.join(format!("agent-{agent}.meta.json")),
        meta.to_string(),
    )
    .unwrap();
}

/// Copies a directory, whose files then look as if nothing has written to them for hours.
fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::write(&target, fs::read(entry.path()).unwrap()).unwrap();
            age(&target);
        }
    }
}

fn age(path: &Path) {
    let file = File::options().write(true).open(path).unwrap();
    let long_ago = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    file.set_modified(long_ago).unwrap();
}

fn pinned(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../stead-harness/fixtures")
        .join(path)
}

// T3's store.

/// A store with the synthetic schema of `fixtures/t3`, and only the rows that a test adds.
struct T3Store {
    userdata: PathBuf,
    database: Connection,
}

impl T3Store {
    fn new(userdata: &Path) -> Self {
        fs::create_dir_all(userdata).unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/t3");
        let script = fs::read_to_string(fixtures.join("schema-164.sql")).unwrap();
        let database = Connection::open(userdata.join("statev2.sqlite")).unwrap();
        database.execute_batch(&script).unwrap();
        database
            .execute_batch(
                "DELETE FROM projection_projects;
                 DELETE FROM workflow_runs;
                 DELETE FROM orchestration_v2_projection_threads;
                 DELETE FROM orchestration_v2_projection_provider_threads;",
            )
            .unwrap();
        Self {
            userdata: userdata.to_owned(),
            database,
        }
    }

    fn settings(&self, settings: &Value) -> &Self {
        fs::write(self.userdata.join("settings.json"), settings.to_string()).unwrap();
        self
    }

    fn project(&self, id: &str, title: &str, root: &Path) -> &Self {
        self.database
            .execute(
                "INSERT INTO projection_projects VALUES (?1, ?2, ?3)",
                [id, title, root.to_str().unwrap()],
            )
            .unwrap();
        self
    }

    /// Adds a thread that is in the Project `acme`, or in none that T3 still has.
    fn thread(&self, id: &str, title: &str, payload: Value) -> &Self {
        let count: u32 = self
            .database
            .query_row(
                "SELECT count(*) FROM orchestration_v2_projection_threads",
                [],
                |row| row.get(0),
            )
            .unwrap();
        self.database
            .execute(
                "INSERT INTO orchestration_v2_projection_threads
                 VALUES (?1, 'acme', ?2, ?3, NULL, NULL, ?4)",
                [id, title, &at(count), &payload.to_string()],
            )
            .unwrap();
        self
    }

    /// Adds the next native session of a thread.
    fn session(&self, thread: &str, driver: &str, native_id: &str) -> &Self {
        self.session_in(thread, driver, driver, native_id)
    }

    /// Adds the next native session of a thread, under an explicit provider instance id.
    fn session_in(&self, thread: &str, driver: &str, instance: &str, native_id: &str) -> &Self {
        self.database
            .execute(
                "INSERT INTO orchestration_v2_projection_provider_threads
                 SELECT ?1 || '-' || ?4, ?1, ?2, ?3, count(*) + 1,
                     json_object('createdAt', '2026-12-01T10:00:00.000Z',
                         'nativeThreadRef', json_object('nativeId', ?4))
                 FROM orchestration_v2_projection_provider_threads WHERE thread_id = ?1",
                [thread, driver, instance, native_id],
            )
            .unwrap();
        self
    }

    fn update(&self, sql: &str) {
        self.database.execute_batch(sql).unwrap();
    }
}

// The tests.

#[test]
fn a_session_becomes_a_thread_once_and_a_later_run_only_adds_what_is_new() {
    let world = World::new();
    let repo = world.repo("web");
    let mut records = turn("one", 0, "Fix the login", "Fixed.");
    records.push(title("Login"));
    let transcript = world.claude(FIRST, &repo, &records);
    let steady = world.start();

    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (1, 0));
    let thread = steady.only_thread();
    assert_eq!(thread.title.as_deref(), Some("Login"));
    assert_eq!(thread.cwd, repo.to_str().unwrap());
    assert_eq!(thread.profile, "claude");
    let project = steady.project_of(&thread);
    assert_eq!(project.path, repo.to_str().unwrap());
    assert!(!project.missing && !project.found_by_root);
    let items = steady.items(&thread);
    assert_eq!(outline(&items), ["user: Fix the login", "agent: Fixed."]);
    assert!(items.iter().all(|item| item.origin == Origin::Migrated));
    // None of it is news, and it is as old as it is.
    let record = steady.record(&thread, "a record of its log", |record| {
        record["head_seq"] != 0
    });
    assert_eq!(record["read_seq"], record["head_seq"]);
    assert_eq!(record["updated_at"], at(1));
    assert_eq!(record["state"], json!("idle"));

    let again = steady.migrate();
    assert_eq!((again.new_threads, again.records_appended), (0, 0));
    assert_eq!(steady.items(&thread), items);

    go_on(
        &transcript,
        FIRST,
        &repo,
        "one-a",
        &turn("two", 60, "And the logout", "Also."),
    );
    let grown = steady.migrate();
    assert_eq!(grown.new_threads, 0);
    // The Turn's start and end, and the two messages.
    assert_eq!(grown.records_appended, 4);
    assert_eq!(
        steady.outline(&steady.only_thread()),
        [
            "user: Fix the login",
            "agent: Fixed.",
            "user: And the logout",
            "agent: Also."
        ]
    );
    let settled = steady.migrate();
    assert_eq!((settled.new_threads, settled.records_appended), (0, 0));
}

#[test]
fn subagents_are_nested_where_they_started_and_grow_with_a_later_run() {
    let world = World::new();
    let home = world.user(".claude");
    let mut records = vec![user("one-u", 0, "Look at it")];
    records.extend(runs_subagent("look", 1, "abc"));
    records.push(says("one-a", 5, "It is fine."));
    let transcript = world.claude(FIRST, Path::new("/work"), &records);
    let looked = turn("sub", 2, "Look", "I see it.");
    claude_subagent(&home, FIRST, "abc", "toolu_look", &looked);
    let steady = world.start();

    let report = steady.migrate();
    assert_eq!((report.new_threads, &report.skipped), (1, &Vec::new()));
    let thread = steady.only_thread();
    assert_eq!(
        steady.outline(&thread),
        [
            "user: Look at it",
            "subagent: Look around",
            "  user: Look",
            "  agent: I see it.",
            "agent: It is fine."
        ]
    );
    let items = steady.items(&thread);
    let started = items.iter().find_map(|item| match &item.kind {
        ItemKind::SubagentStarted {
            subagent_id,
            status,
            ..
        } => Some((subagent_id, *status)),
        _ => None,
    });
    let (subagent, status) = started.unwrap();
    assert_eq!(status, ItemStatus::Completed);
    let scopes: Vec<_> = items
        .iter()
        .filter_map(|item| item.scope.as_ref())
        .collect();
    assert_eq!(scopes, [subagent, subagent]);

    let mut again = vec![user("two-u", 60, "And the rest")];
    again.extend(runs_subagent("rest", 61, "def"));
    again.push(says("two-a", 65, "Fine too."));
    go_on(&transcript, FIRST, Path::new("/work"), "one-a", &again);
    let looked = turn("rest", 62, "Look there", "And that.");
    claude_subagent(&home, FIRST, "def", "toolu_rest", &looked);
    steady.migrate();
    let outline = steady.outline(&thread);
    assert_eq!(
        outline[5..],
        [
            "user: And the rest",
            "subagent: Look around",
            "  user: Look there",
            "  agent: And that.",
            "agent: Fine too."
        ]
    );
    let settled = steady.migrate();
    assert_eq!((settled.new_threads, settled.records_appended), (0, 0));
}

/// Puts what each Harness was recorded to keep in the home of `world`'s user.
fn install_pinned(world: &World) {
    copy(
        &pinned("claude-sessions/2.1.353/home"),
        &world.user(".claude"),
    );
    copy(&pinned("codex/0.180.0/session"), &world.user(".codex"));
    copy(&pinned("copilot/1.0.129"), &world.user(".copilot"));
    copy(&pinned("gemini/0.74.1/session"), &world.user(".gemini"));
    install_agy(&world.user(".gemini/antigravity-cli"));
    let pi = world.user(".pi/agent");
    copy(&pinned("pi/1.10.0/reader/home"), &pi);
    // pi names a Fork's parent by its path, which was recorded in another home.
    for entry in fs::read_dir(pi.join("sessions/--work--")).unwrap() {
        let path = entry.unwrap().path();
        let text = fs::read_to_string(&path).unwrap();
        let moved = text.replace("/home/user/.pi/agent", pi.to_str().unwrap());
        fs::write(&path, moved).unwrap();
        age(&path);
    }
    load_opencode(&world.user(".local/share/opencode"));
}

/// Puts what agy was recorded to keep in its data directory `dir`.
fn install_agy(dir: &Path) {
    copy(&pinned("agy/1.6.1/home"), dir);
    let conversations = fs::read_dir(dir.join("conversations")).unwrap();
    let scripts = conversations.map(|entry| entry.unwrap().path());
    let index = dir.join("conversation_summaries.sql");
    for script in scripts.chain([index]).collect::<Vec<_>>() {
        let path = script.with_extension("db");
        let database = Connection::open(&path).unwrap();
        let script = fs::read_to_string(script).unwrap();
        database.execute_batch(&script).unwrap();
        drop(database);
        age(&path);
    }
}

/// Makes the database that opencode was recorded to have after a session.
fn load_opencode(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let database = Connection::open(dir.join("opencode.db")).unwrap();
    // The rows of one table come before those of the tables they refer to.
    let before = "PRAGMA foreign_keys = OFF; PRAGMA synchronous = OFF;";
    database.execute_batch(before).unwrap();
    let recorded = fs::read_to_string(pinned("opencode/2.6.7/session.jsonl")).unwrap();
    for line in recorded.lines() {
        let record: serde_json::Map<String, Value> = serde_json::from_str(line).unwrap();
        let (table, value) = record.into_iter().next().unwrap();
        if table == "schema" {
            database.execute_batch(value.as_str().unwrap()).unwrap();
            continue;
        }
        let row = value.as_object().unwrap();
        let names: Vec<String> = row.keys().map(|name| format!("`{name}`")).collect();
        let marks = vec!["?"; row.len()].join(", ");
        let values = row.values().map(|value| match value {
            Value::Null => rusqlite::types::Value::Null,
            Value::Number(number) => match number.as_i64() {
                Some(number) => rusqlite::types::Value::Integer(number),
                None => rusqlite::types::Value::Real(number.as_f64().unwrap()),
            },
            Value::String(text) => rusqlite::types::Value::Text(text.clone()),
            other => rusqlite::types::Value::Text(other.to_string()),
        });
        let insert = format!(
            "INSERT INTO `{table}` ({}) VALUES ({marks})",
            names.join(", ")
        );
        database
            .execute(&insert, rusqlite::params_from_iter(values))
            .unwrap();
    }
}

#[test]
fn every_harness_is_read_from_its_own_files_and_nothing_twice() {
    let world = World::new();
    install_pinned(&world);
    let steady = world.start();

    let report = steady.run(&[], true, false);
    assert_eq!(report.overlay, T3OverlayReport::NotFound);
    let harnesses: Vec<&str> = report
        .sources
        .iter()
        .map(|it| it.harness.as_str())
        .collect();
    assert_eq!(
        harnesses,
        [
            "claude", "pi", "agy", "codex", "gemini", "opencode", "copilot"
        ]
    );
    let threads = steady.threads();
    for source in &report.sources {
        assert_eq!(source.failed, None, "{source:#?}");
        assert!(source.new_threads > 0, "{source:#?}");
        let of_harness = threads.iter().filter(|it| it.profile == source.harness);
        assert_eq!(of_harness.count() as u64, source.new_threads, "{source:#?}");
    }
    // agy keeps a conversation it has no transcript of.
    assert!(!source(&report, "agy").flagged.is_empty());
    let logs: Vec<Vec<Item>> = threads.iter().map(|thread| steady.items(thread)).collect();
    for items in &logs {
        assert!(items.iter().all(|item| item.origin == Origin::Migrated));
    }
    // Codex, opencode and pi were each recorded with a Fork. So was Copilot, but nothing was said in
    // that one yet.
    assert_eq!(source(&report, "copilot").empty, 1);
    let forks = |profile: &str| {
        let of_profile = threads.iter().filter(|it| it.profile == profile);
        let is_fork =
            |it: &&Thread| matches!(it.parent.as_deref(), Some(ThreadParent::Fork { .. }));
        of_profile.filter(is_fork).count()
    };
    for harness in ["codex", "opencode", "pi"] {
        assert!(forks(harness) > 0, "{harness} has no Fork: {threads:#?}");
    }

    let again = steady.run(&[], true, false);
    for source in &again.sources {
        assert_eq!(
            (source.new_threads, source.records_appended),
            (0, 0),
            "{source:#?}"
        );
    }
    let now: Vec<Vec<Item>> = threads.iter().map(|thread| steady.items(thread)).collect();
    assert_eq!(now, logs);
}

#[test]
fn only_the_harnesses_asked_for_are_read_and_an_unknown_one_is_refused() {
    let world = World::new();
    install_pinned(&world);
    let steady = world.start();
    let report = steady.run(&["codex"], false, false);
    assert_eq!(report.sources.len(), 1);
    assert!(steady.threads().iter().all(|it| it.profile == "codex"));

    let refused = steady.ask(RequestBody::MigrationRun {
        harnesses: vec!["claude".to_owned(), "grok".to_owned()],
        t3_overlay: false,
        dry_run: false,
    });
    let Outcome::Error(error) = refused else {
        panic!("not refused: {refused:?}");
    };
    assert_eq!(error.code, ErrorCode::UnknownHarness);
    assert!(error.message.contains("`grok`"), "{}", error.message);
}

#[test]
fn a_dry_run_reports_the_same_and_writes_nothing() {
    let world = World::new();
    install_pinned(&world);
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    world.claude(SECOND, &repo, &turn("two", 9, "Go on", "Yes."));
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo)
        .thread("a", "Both", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "claudeAgent", SECOND)
        .thread("b", "Gone", json!({}))
        .session("b", "claudeAgent", THIRD);
    let steady = world.start();
    let config = world.home.paths().config.join("steady.toml");
    let settings = fs::read(&config).unwrap();

    let dry = steady.run(&[], true, true);
    assert_eq!(steady.threads(), []);
    assert_eq!(steady.projects(), []);
    assert_eq!(fs::read(&config).unwrap(), settings);

    let real = steady.run(&[], true, false);
    assert_eq!(dry, real);
    assert!(!steady.threads().is_empty());
    assert_eq!(steady.run(&[], true, true), steady.run(&[], true, false));
}

#[test]
fn reports_session_and_new_project_counts_in_dry_and_real_runs() {
    let world = World::new();
    let repo_a = world.repo("alpha");
    let repo_b = world.repo("beta");
    let missing = world.root.join("gone");
    world.claude(FIRST, &repo_a, &turn("one", 0, "One", "Hi."));
    // Second session in the same repo must not double-count the Project.
    world.claude(SECOND, &repo_a, &turn("two", 10, "Two", "Hi."));
    world.claude(THIRD, &repo_b, &turn("three", 20, "Three", "Hi."));
    world.claude(FOURTH, &missing, &turn("four", 30, "Four", "Hi."));
    let steady = world.start();

    let dry = steady.run(&["claude"], false, true);
    let dry_claude = source(&dry, "claude");
    assert_eq!(dry_claude.sessions, 4);
    assert_eq!(dry_claude.new_threads, 4);
    assert_eq!(dry_claude.new_projects, 3); // alpha, beta, Migrated (missing)
    assert_eq!(steady.projects(), []);

    let real = steady.run(&["claude"], false, false);
    assert_eq!(dry, real);
    assert_eq!(steady.projects().len(), 3);

    // Re-running finds the same 4 sessions, with 0 new Threads and 0 new Projects.
    let again = steady.run(&["claude"], false, true);
    let again_claude = source(&again, "claude");
    assert_eq!(again_claude.sessions, 4);
    assert_eq!(again_claude.new_threads, 0);
    assert_eq!(again_claude.new_projects, 0);
}

#[test]
fn nothing_more_is_added_once_steady_has_run_a_turn() {
    let world = World::new();
    let claude = FakeClaude::install(&world.home, &turns(&["From Stead."]));
    let transcript = world.claude(FIRST, Path::new("/"), &turn("one", 0, "Hi", "Hello."));
    let steady = world.start();
    steady.migrate();
    let thread = steady.only_thread();

    let follower = Follower::follow(world.home.connect().0, thread.id.clone());
    follower.send("Go on");
    follower.wait_for_text("From Stead.");
    // It went on in the session that was there.
    let launches = claude.launches();
    assert_eq!(
        session_after(&launches[0].1, "--resume").as_deref(),
        Some(FIRST)
    );
    follower.wait_for_turns(2);

    let more = turn("two", 60, "Elsewhere", "Yes.");
    go_on(&transcript, FIRST, Path::new("/"), "one-a", &more);
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (0, 0));
    // Whatever is said there now is an external write, like in any other Thread.
    let items = steady.items(&thread);
    let migrated = items.iter().filter(|item| item.origin == Origin::Migrated);
    let migrated: Vec<Item> = migrated.cloned().collect();
    assert_eq!(outline(&migrated), ["user: Hi", "agent: Hello."]);
}

#[test]
fn a_session_that_steady_started_is_never_brought_in() {
    let world = World::new();
    let claude = FakeClaude::install(&world.home, &turns(&["From Stead."]));
    let steady = world.start();
    let follower = Follower::of_a_new_thread(&world.home);
    follower.send("Hi");
    follower.wait_for_turns(1);
    let launches = claude.launches();
    let session = session_after(&launches[0].1, "--session-id").unwrap();
    world.claude(
        &session,
        Path::new("/"),
        &turn("one", 0, "Hi", "From Stead."),
    );

    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (0, 0));
    assert_eq!(steady.threads().len(), 1);
}

#[test]
fn a_session_in_two_homes_and_in_t3_counts_once() {
    let world = World::new();
    let repo = world.repo("web");
    let other = world.user("claude-work");
    let settings = format!(
        "{NO_AUTO_ARCHIVE}[profiles.work]\nharness = \"claude\"\nhome = \"{}\"\n",
        other.display()
    );
    world.home.configure(&settings);
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    // This copy went on, so it is the one to read.
    let mut records = turn("one", 0, "Hi", "Hello.");
    records.extend(turn("two", 60, "More", "Sure."));
    claude_in(&other, FIRST, &repo, &records);
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "Greeting", json!({}))
        .session("a", "claudeAgent", FIRST);
    let steady = world.start();

    let report = steady.run(&["claude"], true, false);
    let [own, work] = &report.sources[..] else {
        panic!("not two homes: {report:#?}");
    };
    assert_eq!(
        (own.profile.as_str(), work.profile.as_str()),
        ("claude", "work")
    );
    assert_eq!((own.new_threads, work.new_threads), (0, 1));
    // Once for the second home, and once for T3.
    assert_eq!(
        (own.duplicates_collapsed, work.duplicates_collapsed),
        (0, 2)
    );
    let thread = steady.only_thread();
    assert_eq!(thread.profile, "work");
    assert_eq!(steady.outline(&thread).len(), 4);
}

#[test]
fn a_t3_thread_is_one_thread_with_what_t3_knew_about_it() {
    let world = World::new();
    let repo = world.repo("web");
    let worktree = world.root.join("t3-worktrees/login");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "login",
            worktree.to_str().unwrap(),
        ],
    );
    let mut first = turn("one", 0, "Add a login", "Added.");
    first.push(title("What Claude calls it"));
    world.claude(FIRST, &worktree, &first);
    let second = world.claude(SECOND, &worktree, &turn("two", 60, "Again", "Again."));
    let t3 = world.t3();
    t3.project("acme", "Acme Web", &repo)
        .thread(
            "a",
            "Login page",
            json!({"worktreePath": worktree, "branch": "login", "pinnedAt": at(0)}),
        )
        .session("a", "claudeAgent", FIRST)
        .session("a", "claudeAgent", SECOND)
        .thread("b", "Done", json!({"settledOverride": "settled"}));
    let steady = world.start();

    let report = steady.migrate();
    assert_eq!(report.new_threads, 1);
    let thread = steady.only_thread();
    assert_eq!(thread.title.as_deref(), Some("Login page"));
    assert_eq!(thread.cwd, worktree.to_str().unwrap());
    let project = steady.project_of(&thread);
    assert_eq!(project.title.as_deref(), Some("Acme Web"));
    assert_eq!(project.path, repo.to_str().unwrap());
    steady.record(&thread, "a pinned record", |record| {
        record["pinned"] == json!(true)
    });
    let items = steady.items(&thread);
    assert_eq!(
        outline(&items),
        [
            "user: Add a login",
            "agent: Added.",
            "fresh session",
            "user: Again",
            "agent: Again."
        ]
    );
    let indexes: Vec<u32> = items.iter().map(|item| item.session_index).collect();
    assert!(
        indexes.is_sorted() && indexes.last() == Some(&1),
        "{indexes:?}"
    );

    // What T3 says now, and the user has changed since, is no business of a later run.
    let renamed = steady.ask(RequestBody::ThreadRename {
        thread_id: thread.id.clone(),
        title: Some("Mine".to_owned()),
    });
    assert_eq!(renamed, Outcome::Result(ResponseBody::ThreadRenamed));
    let unpinned = steady.ask(RequestBody::ThreadUnpin {
        thread_id: thread.id.clone(),
    });
    assert_eq!(unpinned, Outcome::Result(ResponseBody::ThreadUnpinned));
    t3.update(
        "UPDATE orchestration_v2_projection_threads
         SET title = 'Theirs', archived_at = '2026-12-02T00:00:00.000Z' WHERE thread_id = 'a'",
    );
    t3.session("a", "claudeAgent", THIRD);
    go_on(
        &second,
        SECOND,
        &worktree,
        "two-a",
        &turn("three", 90, "More", "More."),
    );
    world.claude(THIRD, &worktree, &turn("four", 120, "Last", "Last."));
    let report = steady.migrate();
    assert_eq!(report.new_threads, 0);
    assert!(report.records_appended > 0);
    let thread = steady.only_thread();
    assert_eq!(thread.title.as_deref(), Some("Mine"));
    let record = steady.record(&thread, "an unpinned record", |record| {
        record["pinned"] == json!(false)
    });
    assert_eq!(record["archived"], json!(false));
    assert_eq!(
        steady.outline(&thread)[3..],
        [
            "user: Again",
            "agent: Again.",
            "user: More",
            "agent: More.",
            "fresh session",
            "user: Last",
            "agent: Last."
        ]
    );
    let settled = steady.migrate();
    assert_eq!((settled.new_threads, settled.records_appended), (0, 0));
}

#[test]
fn a_t3_thread_that_moved_to_another_harness_has_a_handoff_between_its_sessions() {
    let world = World::new();
    install_pinned(&world);
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    let codex = "00000000-0000-4000-8000-000000000001";
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "Both", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "codex", codex);
    let steady = world.start();
    steady.run(&["claude", "codex"], true, false);

    let thread = steady.titled("Both");
    assert_eq!(thread.profile, "codex");
    let outline = steady.outline(&thread);
    assert_eq!(outline[..3], ["user: Hi", "agent: Hello.", "handoff"]);
    assert!(outline.len() > 3);
}

#[test]
fn a_thread_that_t3_was_done_with_comes_in_archived() {
    let world = World::new();
    let repo = world.repo("web");
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo);
    t3.update(
        "INSERT INTO workflow_runs VALUES ('ended', '2026-12-02T00:00:00.000Z'), ('live', NULL)",
    );
    let threads = [
        (
            FIRST,
            "Settled",
            json!({"settledOverride": "settled"}),
            true,
        ),
        (
            SECOND,
            "Ended Run",
            json!({"workflowRun": {"runId": "ended"}}),
            true,
        ),
        (
            THIRD,
            "Live Run",
            json!({"workflowRun": {"runId": "live"}}),
            false,
        ),
    ];
    for (session, title, payload, _) in &threads {
        world.claude(session, &repo, &turn(session, 0, "Hi", "Hello."));
        t3.thread(title, title, payload.clone())
            .session(title, "claudeAgent", session);
    }
    let steady = world.start();
    steady.migrate();
    for (_, title, _, archived) in threads {
        let thread = steady.titled(title);
        let record = steady.record(&thread, "its record", |_| true);
        assert_eq!(record["archived"], json!(archived), "{title}");
        // There is no trace of the Run.
        assert_eq!(thread.parent, None);
    }
}

#[test]
fn a_t3_subagent_thread_is_nested_and_never_a_thread() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Delegate it", "Done."));
    let child = world.claude(SECOND, &repo, &turn("two", 10, "Do it", "I did."));
    let below = world.claude(THIRD, &repo, &turn("three", 20, "Help", "I helped."));
    let lineage = |parent: &str| {
        json!({"lineage": {"parentThreadId": parent, "relationshipToParent": "subagent"},
            "forkedFrom": {"type": "node", "nodeId": "n"}})
    };
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "The parent", json!({}))
        .session("a", "claudeAgent", FIRST)
        .thread("b", "The child", lineage("a"))
        .session("b", "claudeAgent", SECOND)
        .thread("c", "The helper", lineage("b"))
        .session("c", "claudeAgent", THIRD)
        // Its Harness kept this one inside the parent's session.
        .thread("d", "Native", lineage("a"));
    let steady = world.start();
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (1, 0));
    assert_eq!(
        (&report.skipped, &report.missing_content),
        (&vec![], &vec![])
    );
    let thread = steady.only_thread();
    assert_eq!(thread.title.as_deref(), Some("The parent"));
    let items = steady.items(&thread);
    assert_eq!(
        outline(&items),
        [
            "user: Delegate it",
            "agent: Done.",
            "subagent: The child",
            "  user: Do it",
            "  agent: I did.",
            "  subagent: The helper",
            "  user: Help",
            "  agent: I helped."
        ]
    );
    let ids: BTreeMap<&str, _> = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::SubagentStarted {
                subagent_id,
                description,
                status,
                ..
            } => {
                assert_eq!(*status, ItemStatus::Completed);
                Some((description.as_str(), (subagent_id, item.scope.as_ref())))
            }
            _ => None,
        })
        .collect();
    assert_eq!(ids["The child"].1, None);
    assert_eq!(ids["The helper"].1, Some(ids["The child"].0));

    go_on(
        &child,
        SECOND,
        &repo,
        "two-a",
        &turn("more", 90, "And this", "Yes."),
    );
    go_on(
        &below,
        THIRD,
        &repo,
        "three-a",
        &turn("last", 95, "And that", "Sure."),
    );
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (0, 4));
    let items = steady.items(&thread);
    assert_eq!(
        outline(&items)[8..],
        [
            "  user: And this",
            "  agent: Yes.",
            "  user: And that",
            "  agent: Sure."
        ]
    );
    let settled = steady.migrate();
    assert_eq!((settled.new_threads, settled.records_appended), (0, 0));
    assert_eq!(steady.threads().len(), 1);
}

/// The records of a session that `/branch` made of `parent`, with `own` after them.
fn branched(parent: &str, copied: &[Value], own: &[Value]) -> Vec<Value> {
    let mut records = copied.to_vec();
    for record in &mut records {
        record["forkedFrom"] = json!({"sessionId": parent, "messageUuid": record["uuid"]});
    }
    records.extend_from_slice(own);
    records
}

#[test]
fn a_fork_starts_at_its_fork_point_with_only_its_own_items() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let mut parent = first.clone();
    parent.extend(turn("two", 60, "This way", "Left."));
    world.claude(FIRST, &repo, &parent);
    let own = turn("three", 120, "That way", "Right.");
    world.claude(SECOND, &repo, &branched(FIRST, &first, &own));
    // A fork of the Fork, at an item that this has from its own parent.
    let own = turn("four", 180, "Another way", "Up.");
    world.claude(THIRD, &repo, &branched(SECOND, &first, &own));
    let steady = world.start();
    assert_eq!(steady.migrate().new_threads, 3);

    let threads = steady.threads();
    let [parent, fork, fork_of_fork] = &threads[..] else {
        panic!("not three Threads: {threads:#?}");
    };
    assert_eq!(steady.outline(parent).len(), 4);
    assert_eq!(
        steady.outline(fork),
        ["fork", "user: That way", "agent: Right."]
    );
    assert_eq!(
        steady.outline(fork_of_fork),
        ["fork", "user: Another way", "agent: Up."]
    );
    let items = steady.items(parent);
    let is_answer = |item: &&Item| matches!(&item.kind, ItemKind::AssistantMessage { text } if text == "Hello.");
    let answer = items.iter().find(is_answer).unwrap();
    for fork in [fork, fork_of_fork] {
        let Some(ThreadParent::Fork { thread_id, item_id }) = fork.parent.as_deref() else {
            panic!("not a Fork: {fork:#?}");
        };
        assert_eq!(*thread_id, parent.id);
        let at = items.iter().find(|item| item.id == *item_id).unwrap();
        // The answer's record is also the end of the Turn.
        assert_eq!(at.anchor, answer.anchor);
    }
    let settled = steady.migrate();
    assert_eq!((settled.new_threads, settled.records_appended), (0, 0));
}

#[test]
fn a_fork_that_only_t3_knows_is_found_by_the_ids_it_kept() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let mut parent = first.clone();
    parent.extend(turn("two", 60, "This way", "Left."));
    world.claude(FIRST, &repo, &parent);
    // `--fork-session` copies the records as they are, and says nothing.
    let mut fork = first.clone();
    fork.extend(turn("three", 120, "That way", "Right."));
    world.claude(SECOND, &repo, &fork);
    // This one has nothing that tells where it left its parent.
    world.claude(THIRD, &repo, &turn("four", 180, "Hi", "Hello."));
    let from = json!({"forkedFrom": {"type": "run", "threadId": "a", "runId": "r"}});
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "Parent", json!({}))
        .session("a", "claudeAgent", FIRST)
        .thread("b", "Fork", from.clone())
        .session("b", "claudeAgent", SECOND)
        .thread("c", "Unknown point", from)
        .session("c", "claudeAgent", THIRD);
    let steady = world.start();
    assert_eq!(steady.migrate().new_threads, 3);

    let fork = steady.titled("Fork");
    let parent = steady.titled("Parent");
    let Some(ThreadParent::Fork { thread_id, .. }) = fork.parent.as_deref() else {
        panic!("not a Fork: {fork:#?}");
    };
    assert_eq!(*thread_id, parent.id);
    assert_eq!(
        steady.outline(&fork),
        ["fork", "user: That way", "agent: Right."]
    );
    // Nobody compares what was said.
    let unknown = steady.titled("Unknown point");
    assert_eq!(unknown.parent, None);
    assert_eq!(steady.outline(&unknown), ["user: Hi", "agent: Hello."]);
}

#[test]
fn a_t3_thread_whose_files_are_gone_is_reported_and_not_made() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "Here", json!({}))
        .session("a", "claudeAgent", FIRST)
        .thread("b", "Swept away", json!({}))
        .session("b", "claudeAgent", SECOND)
        .thread("c", "Never started", json!({}));
    let steady = world.start();
    let report = steady.migrate();
    assert_eq!(report.new_threads, 1);
    let missing: Vec<(&str, &str)> = report
        .missing_content
        .iter()
        .map(|it| (it.thread_id.as_str(), it.title.as_str()))
        .collect();
    assert_eq!(missing, [("b", "Swept away")]);
    assert_eq!(steady.only_thread().title.as_deref(), Some("Here"));
}

#[test]
fn without_a_t3_store_it_can_read_the_files_are_migrated_alone() {
    let world = World::new();
    let repo = world.repo("web");
    let mut records = turn("one", 0, "Hi", "Hello.");
    records.push(title("Claude's title"));
    world.claude(FIRST, &repo, &records);
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo)
        .thread("a", "T3's title", json!({}))
        .session("a", "claudeAgent", FIRST);
    t3.update("INSERT INTO effect_sql_migrations VALUES (100000, 'FromTheFuture')");
    let steady = world.start();

    let off = steady.run(&["claude"], false, true);
    assert!(matches!(off.overlay, T3OverlayReport::Skipped { .. }));
    let report = steady.run(&["claude"], true, false);
    let T3OverlayReport::Skipped { reason } = &report.overlay else {
        panic!("not skipped: {:?}", report.overlay);
    };
    assert!(reason.contains("schema version 100000"), "{reason}");
    assert_eq!(source(&report, "claude").new_threads, 1);
    let thread = steady.only_thread();
    assert_eq!(thread.title.as_deref(), Some("Claude's title"));
}

#[test]
fn sessions_whose_directory_is_gone_share_one_missing_project() {
    let world = World::new();
    let plain = world.root.join("plain");
    fs::create_dir_all(&plain).unwrap();
    world.claude(
        FIRST,
        Path::new("/gone/one"),
        &turn("one", 0, "First", "Yes."),
    );
    world.claude(
        SECOND,
        Path::new("/gone/two"),
        &turn("two", 60, "Second", "Yes."),
    );
    world.claude(THIRD, &plain, &turn("three", 120, "Third", "Yes."));
    let steady = world.start();
    steady.migrate();

    let projects = steady.projects();
    assert_eq!(projects.len(), 1, "{projects:#?}");
    assert_eq!(projects[0].title.as_deref(), Some("Migrated (missing)"));
    assert!(projects[0].missing);
    // A session without a title is called after its first message.
    let cwd_of = |title: &str| {
        let thread = steady.titled(title);
        let project = thread.project_id.map(|id| id == projects[0].id);
        (thread.cwd, project)
    };
    assert_eq!(cwd_of("First"), ("/gone/one".to_owned(), Some(true)));
    assert_eq!(cwd_of("Second"), ("/gone/two".to_owned(), Some(true)));
    // This one is only in no repository.
    assert_eq!(cwd_of("Third"), (plain.to_str().unwrap().to_owned(), None));
}

#[test]
fn a_session_that_is_being_written_waits_for_a_later_run() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    let busy = world.claude(SECOND, &repo, &[user("two-u", 60, "Still at it")]);
    touch(&busy);
    let last = world.claude(THIRD, &repo, &turn("three", 90, "Later", "Later."));
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "All", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "claudeAgent", SECOND)
        .session("a", "claudeAgent", THIRD);
    let steady = world.start();
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.being_written), (1, 1));
    // The one after it waits too, so that they stay in order.
    let thread = steady.only_thread();
    assert_eq!(steady.outline(&thread), ["user: Hi", "agent: Hello."]);

    // Its process died in the middle of the Turn.
    age(&busy);
    touch(&last);
    age(&last);
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.being_written), (0, 0));
    assert_eq!(
        steady.outline(&thread)[2..],
        [
            "fresh session",
            "user: Still at it",
            "fresh session",
            "user: Later",
            "agent: Later."
        ]
    );
    let record = steady.record(&thread, "its record", |_| true);
    assert_eq!(record["state"], json!("idle"));
}

#[test]
fn a_fork_waits_for_the_session_it_was_forked_from() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let parent = world.claude(FIRST, &repo, &first);
    touch(&parent);
    let own = turn("two", 60, "That way", "Right.");
    world.claude(SECOND, &repo, &branched(FIRST, &first, &own));
    let steady = world.start();
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.being_written), (0, 1));
    let skipped: Vec<&str> = report
        .skipped
        .iter()
        .map(|it| it.session_id.as_str())
        .collect();
    assert_eq!(skipped, [SECOND]);

    age(&parent);
    let report = steady.migrate();
    assert_eq!((report.new_threads, &report.skipped), (2, &vec![]));
    let forks = steady.threads();
    assert_eq!(forks.iter().filter(|it| it.parent.is_some()).count(), 1);
}

#[test]
fn what_the_user_took_back_since_does_not_stop_a_later_run() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let mut records = first.clone();
    records.extend(turn("two", 60, "Wrong", "Oh."));
    let transcript = world.claude(FIRST, &repo, &records);
    let steady = world.start();
    steady.migrate();
    let thread = steady.only_thread();

    // The file is written anew without them.
    write_lines(&transcript, &chained(FIRST, &repo, &first));
    go_on(
        &transcript,
        FIRST,
        &repo,
        "one-a",
        &turn("three", 90, "Right", "Yes."),
    );
    let report = steady.migrate();
    assert_eq!((report.new_threads, &report.skipped), (0, &vec![]));
    assert_eq!(steady.outline(&thread)[4..], ["user: Right", "agent: Yes."]);
    assert_eq!(steady.migrate().records_appended, 0);
}

#[test]
fn an_agy_home_of_t3s_gets_a_profile_that_goes_on_in_its_sessions() {
    let world = World::new();
    // T3's own agy instance has a home named after the SHA-256 of `antigravity`.
    let agy_home = ".t3/userdata/providers/antigravity/\
         ac0a3dfd6dddb20962cecff6ee5fe65e19d3923be20e52c5ab52ff877f7e4c32";
    let home = world.user(agy_home);
    install_agy(&home.join("antigravity-acp"));
    world.t3().settings(&json!({}));
    let steady = world.start();

    let dry = steady.run(&["agy"], true, true);
    let report = steady.run(&["agy"], true, false);
    assert_eq!(dry, report);
    let of_t3 = report
        .sources
        .iter()
        .find(|source| source.profile == "t3-antigravity")
        .unwrap_or_else(|| panic!("no profile for T3's home: {report:#?}"));
    assert!(of_t3.new_threads > 0);
    assert!(!of_t3.flagged.is_empty());
    let threads = steady.threads();
    assert!(threads.iter().all(|it| it.profile == "t3-antigravity"));
    let settings = fs::read_to_string(world.home.paths().config.join("steady.toml")).unwrap();
    let settings: toml_edit::DocumentMut = settings.parse().unwrap();
    let profile = &settings["profiles"]["t3-antigravity"];
    assert_eq!(profile["harness"].as_str(), Some("agy"));
    let recorded = Path::new(profile["home"].as_str().unwrap());
    assert_eq!(recorded, world.home.root().join("user").join(agy_home));
    assert_eq!(recorded.canonicalize().unwrap(), home);
    let args = profile["args"].as_array().unwrap().iter();
    let args: Vec<_> = args.map(|arg| arg.as_str().unwrap()).collect();
    assert_eq!(args, ["--app-data-dir", "antigravity-acp"]);

    // Now the profile and T3 both have the home, and it is still one.
    let again = steady.run(&["agy"], true, false);
    assert_eq!(again.sources.len(), 2);
    for source in &again.sources {
        assert_eq!((source.new_threads, source.records_appended), (0, 0));
    }
}

#[test]
fn a_migrated_thread_owns_only_the_pull_request_of_its_own_worktree() {
    const REPO: &str = "soodoh/stead";
    let world = World::new();
    let github = FakeGitHub::start();
    let login = format!(r#"[ "$*" = "auth token --hostname github.com" ] && echo {TOKEN}"#);
    write_script(&world.root.join("gh"), &login);
    let repo = world.repo("stead");
    let origin = world.root.join("origin.git");
    let path = |path: &Path| path.to_str().unwrap().to_owned();
    git(
        &world.root,
        &["clone", "-q", "--bare", &path(&repo), &path(&origin)],
    );
    let instead = format!("url.{}.insteadOf", path(&origin));
    let url = "git@github.com:Soodoh/Stead.git";
    git(&repo, &["config", &instead, url]);
    git(&repo, &["remote", "add", "origin", url]);
    let worktree = |name: &str| {
        let dir = world.root.join("t3-worktrees").join(name);
        git(&repo, &["worktree", "add", "-q", "-b", name, &path(&dir)]);
        dir
    };
    let (own, closed) = (worktree("own"), worktree("closed"));
    let bystander = worktree("bystander");
    github.open(REPO, 1, "soodoh:own");
    github.open(REPO, 2, "soodoh:elsewhere");
    // The tests' clock starts after this.
    github.open(REPO, 3, "soodoh:closed");
    github.merge(REPO, 3, "2023-11-14T10:00:00Z");
    github.open(REPO, 4, "soodoh:bystander");

    let link = |number: u32| {
        json!({"host": "github.com", "repository": REPO, "number": number,
            "url": format!("https://github.com/{REPO}/pull/{number}")})
    };
    let t3 = world.t3();
    t3.project("acme", "Stead", &repo)
        .thread(
            "own",
            "Own",
            json!({"worktreePath": own, "branch": "own", "pullRequests": [link(1), link(2)]}),
        )
        .session("own", "claudeAgent", FIRST)
        .thread(
            "closed",
            "Closed",
            json!({"worktreePath": closed, "branch": "closed", "pullRequests": [link(3)]}),
        )
        .session("closed", "claudeAgent", SECOND);
    world.claude(FIRST, &own, &turn("one", 0, "Hi", "Hello."));
    world.claude(SECOND, &closed, &turn("two", 60, "Hi", "Hello."));
    // T3 doesn't know this one, so the worktree isn't its own.
    world.claude(THIRD, &bystander, &turn("three", 90, "Look here", "Yes."));
    let steady = world.start_with(Options {
        github_api: github.url.clone(),
        ..world.home.options()
    });
    steady.migrate();

    let cards = |title: &str, count: usize| {
        let thread = steady.titled(title);
        wait_for(&format!("the pull requests of {title}"), || {
            let cards = steady.cards(&thread)?;
            let is_known = |card: &PullRequestCard| card.state.is_some();
            (cards.len() == count && cards.iter().all(is_known)).then_some(cards)
        })
    };
    let owned = |title: &str, count: usize| -> Vec<(u64, bool)> {
        let cards = cards(title, count);
        cards.iter().map(|card| (card.number, card.owned)).collect()
    };
    wait_for("the pull request of the Worktree's branch", || {
        (owned("Own", 2) == [(1, true), (2, false)]).then_some(())
    });
    // T3's link is context until the owner makes it again.
    let own = steady.titled("Own");
    let linked = steady.ask(RequestBody::ThreadLink {
        thread_id: own.id.clone(),
        url: format!("https://github.com/{REPO}/pull/2"),
    });
    assert_eq!(linked, Outcome::Result(ResponseBody::ThreadLinked));
    assert_eq!(owned("Own", 2), [(1, true), (2, true)]);
    assert_eq!(owned("Look here", 1), [(4, false)]);

    // It merged before Steady had the Thread, so that is no reason to archive it.
    wait_for("the merged pull request to be owned", || {
        (owned("Closed", 1) == [(3, true)]).then_some(())
    });
    let closed = steady.titled("Closed");
    assert_eq!(
        steady.record(&closed, "its record", |_| true)["archived"],
        json!(false)
    );
}

#[test]
fn a_fork_waits_for_a_parent_that_waits_itself() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let root = world.claude(FIRST, &repo, &first);
    touch(&root);
    let middle = branched(FIRST, &first, &turn("two", 60, "That way", "Right."));
    world.claude(SECOND, &repo, &middle);
    let last = branched(SECOND, &middle, &turn("three", 120, "Further", "Sure."));
    world.claude(THIRD, &repo, &last);
    let steady = world.start();
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.skipped.len()), (0, 2));

    age(&root);
    assert_eq!(steady.migrate().new_threads, 3);
    let threads = steady.threads();
    let outlines: Vec<_> = threads.iter().map(|it| steady.outline(it)).collect();
    assert_eq!(outlines[1], ["fork", "user: That way", "agent: Right."]);
    assert_eq!(outlines[2], ["fork", "user: Further", "agent: Sure."]);
}

#[test]
fn a_fork_is_one_even_if_its_parents_file_has_gone_since() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let parent = world.claude(FIRST, &repo, &first);
    let steady = world.start();
    steady.migrate();
    fs::remove_file(parent).unwrap();
    let own = turn("two", 60, "That way", "Right.");
    world.claude(SECOND, &repo, &branched(FIRST, &first, &own));
    assert_eq!(steady.migrate().new_threads, 1);
    let threads = steady.threads();
    assert_eq!(
        steady.outline(&threads[1]),
        ["fork", "user: That way", "agent: Right."]
    );
}

#[test]
fn a_t3_thread_whose_first_session_waits_is_made_whole_later() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let parent = world.claude(FIRST, &repo, &first);
    touch(&parent);
    let own = turn("two", 60, "That way", "Right.");
    world.claude(SECOND, &repo, &branched(FIRST, &first, &own));
    world.claude(THIRD, &repo, &turn("three", 120, "Later", "Later."));
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "Both", json!({}))
        .session("a", "claudeAgent", SECOND)
        .session("a", "claudeAgent", THIRD);
    let steady = world.start();
    assert_eq!(steady.migrate().new_threads, 0);

    age(&parent);
    assert_eq!(steady.migrate().new_threads, 2);
    assert_eq!(
        steady.outline(&steady.titled("Both")),
        [
            "fork",
            "user: That way",
            "agent: Right.",
            "fresh session",
            "user: Later",
            "agent: Later."
        ]
    );
}

#[test]
fn a_t3_thread_that_went_back_to_an_earlier_session_grows_there() {
    let world = World::new();
    let repo = world.repo("web");
    let first = world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    let second = world.claude(SECOND, &repo, &turn("two", 60, "Other", "Yes."));
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "Both", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "claudeAgent", SECOND);
    let steady = world.start();
    steady.migrate();
    go_on(
        &first,
        FIRST,
        &repo,
        "one-a",
        &turn("three", 90, "Back", "Again."),
    );
    go_on(
        &second,
        SECOND,
        &repo,
        "two-a",
        &turn("four", 120, "Forth", "Sure."),
    );
    let report = steady.migrate();
    assert_eq!((report.records_appended, &report.skipped), (8, &vec![]));
    let items = steady.items(&steady.only_thread());
    let said: Vec<(u32, &str)> = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::UserMessage { text, .. } => Some((item.session_index, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(said, [(0, "Hi"), (1, "Other"), (0, "Back"), (1, "Forth")]);
    assert_eq!(steady.migrate().records_appended, 0);
}

#[test]
fn a_t3_subagent_stays_one_when_t3s_store_is_not_read_again() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Delegate it", "Done."));
    let child = world.claude(SECOND, &repo, &turn("two", 10, "Do it", "I did."));
    let below = world.claude(THIRD, &repo, &turn("three", 20, "Help", "I helped."));
    let lineage = |parent: &str| json!({"lineage": {"parentThreadId": parent, "relationshipToParent": "subagent"}});
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "The parent", json!({}))
        .session("a", "claudeAgent", FIRST)
        .thread("b", "The child", lineage("a"))
        .session("b", "claudeAgent", SECOND)
        .thread("c", "The helper", lineage("b"))
        .session("c", "claudeAgent", THIRD);
    // The one in the middle has to come before the one that it started.
    touch(&child);
    let steady = world.start();
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.being_written), (1, 1));
    let thread = steady.only_thread();
    assert_eq!(steady.outline(&thread).len(), 2);
    age(&child);
    steady.migrate();
    let whole = steady.outline(&thread);
    assert_eq!(whole[5], "  subagent: The helper");

    go_on(
        &below,
        THIRD,
        &repo,
        "three-a",
        &turn("last", 95, "And that", "Sure."),
    );
    let dry = steady.run(&["claude"], false, true);
    let real = steady.run(&["claude"], false, false);
    assert_eq!(dry, real);
    let report = source(&real, "claude");
    assert_eq!((report.new_threads, report.records_appended), (0, 2));
    let grown = steady.outline(&steady.only_thread());
    assert_eq!(grown[..8], whole[..]);
    assert_eq!(grown[8..], ["  user: And that", "  agent: Sure."]);
}

#[test]
fn a_thread_stays_one_when_t3_calls_its_session_a_subagents() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Delegate it", "Done."));
    let child = world.claude(SECOND, &repo, &turn("two", 10, "Do it", "I did."));
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "The parent", json!({}))
        .session("a", "claudeAgent", FIRST)
        .thread(
            "b",
            "The child",
            json!({"lineage": {"parentThreadId": "a", "relationshipToParent": "subagent"}}),
        )
        .session("b", "claudeAgent", SECOND);
    let steady = world.start();
    steady.run(&["claude"], false, false);
    assert_eq!(steady.threads().len(), 2);
    go_on(
        &child,
        SECOND,
        &repo,
        "two-a",
        &turn("more", 90, "And this", "Yes."),
    );
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (0, 4));
    assert_eq!(steady.outline(&steady.titled("Do it")).len(), 4);
}

/// The records of a session that the Agent SDK forked from `parent`, which gives what it copies ids
/// of its own, with `own` after them.
fn forked_by_sdk(parent: &str, copied: &[Value], own: &[Value]) -> Vec<Value> {
    let mut records = branched(parent, copied, own);
    for record in &mut records[..copied.len()] {
        record["uuid"] = json!(format!("new-{}", record["uuid"].as_str().unwrap()));
    }
    records
}

#[test]
fn a_fork_with_ids_of_its_own_is_linked_where_it_left_its_parent() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let mut parent = first.clone();
    parent.extend(turn("two", 60, "This way", "Left."));
    world.claude(FIRST, &repo, &parent);
    let own = turn("three", 120, "That way", "Right.");
    let fork = forked_by_sdk(FIRST, &first, &own);
    world.claude(SECOND, &repo, &fork);
    // This one left the Fork at an item that the Fork has from its own parent.
    let own = turn("four", 180, "Another way", "Up.");
    let again = forked_by_sdk(SECOND, &fork[..2], &own);
    world.claude(THIRD, &repo, &again);
    let steady = world.start();
    let dry = steady.run(&["claude"], true, true);
    let real = steady.run(&["claude"], true, false);
    assert_eq!(dry, real);
    let report = source(&real, "claude");
    assert_eq!((report.new_threads, &report.skipped), (3, &vec![]));

    let threads = steady.threads();
    let items = steady.items(&threads[0]);
    let is_answer = |item: &&Item| matches!(&item.kind, ItemKind::AssistantMessage { text } if text == "Hello.");
    let answer = items.iter().find(is_answer).unwrap();
    for (fork, said) in [
        (&threads[1], "user: That way"),
        (&threads[2], "user: Another way"),
    ] {
        assert_eq!(steady.outline(fork)[..2], ["fork", said]);
        let Some(ThreadParent::Fork { thread_id, item_id }) = fork.parent.as_deref() else {
            panic!("not a Fork: {fork:#?}");
        };
        assert_eq!(*thread_id, threads[0].id);
        let at = items.iter().find(|item| item.id == *item_id).unwrap();
        assert_eq!(at.anchor, answer.anchor);
    }
}

#[test]
fn a_fork_is_one_even_if_its_parent_took_the_fork_point_back_since() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let mut both = first.clone();
    both.extend(turn("two", 60, "This way", "Left."));
    let parent = world.claude(FIRST, &repo, &both);
    let steady = world.start();
    steady.migrate();
    write_lines(&parent, &chained(FIRST, &repo, &first));
    let own = turn("three", 120, "Further", "Sure.");
    world.claude(SECOND, &repo, &branched(FIRST, &both, &own));
    steady.migrate();
    let fork = &steady.threads()[1];
    assert_eq!(
        steady.outline(fork),
        ["fork", "user: Further", "agent: Sure."]
    );
}

const AGY_MAIN: &str = "00000000-0000-4000-8000-000000000001";
const AGY_SUBAGENT: &str = "00000000-0000-4000-8000-000000000002";
const AGY_FORK: &str = "00000000-0000-4000-8000-000000000003";

fn agy_transcript(home: &Path, conversation: &str) -> PathBuf {
    let logs = home
        .join("brain")
        .join(conversation)
        .join(".system_generated/logs");
    logs.join("transcript_full.jsonl")
}

#[test]
fn an_agy_fork_at_a_step_without_a_record_is_linked_to_the_one_before() {
    let world = World::new();
    let agy = world.user(".gemini/antigravity-cli");
    install_agy(&agy);
    for conversation in [AGY_MAIN, AGY_FORK] {
        let path = agy_transcript(&agy, conversation);
        let mut records = read_lines(&path);
        // The Fork was made at this step.
        records.retain(|record| record["step_index"] != json!(9));
        write_lines(&path, &records);
    }
    let steady = world.start();
    steady.run(&["agy"], false, false);
    let threads = steady.threads();
    let is_fork = |thread: &&Thread| thread.parent.is_some();
    let fork = threads.iter().find(is_fork).expect("the Fork is one");
    assert_eq!(
        steady.outline(fork),
        [
            "fork",
            "user: Add a changelog entry instead.",
            "agent: Which version is it for?"
        ]
    );
}

fn read_lines(path: &Path) -> Vec<Value> {
    let text = fs::read_to_string(path).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn a_copilot_fork_after_a_subagents_record_is_linked_to_the_item_before() {
    let world = World::new();
    let copilot = world.user(".copilot");
    copy(&pinned("copilot/1.0.129"), &copilot);
    let log = |session: &str| {
        let session = format!("session-state/00000000-0000-4000-8000-0000000000{session}");
        copilot.join(session).join("events.jsonl")
    };
    let mut parent = read_lines(&log("01"));
    let is_scoped = |record: &&Value| {
        record["type"] == json!("assistant.message") && record["agentId"].is_string()
    };
    let mut late = parent.iter().rev().find(is_scoped).unwrap().clone();
    late["id"] = json!("00000000-0000-4000-9000-000000000001");
    let last_prompt = parent
        .iter()
        .rposition(|record| record["type"] == json!("user.message"))
        .unwrap();
    // The Fork goes on with a Turn like the parent's last, whose records have ids of their own.
    let own = parent[last_prompt..].iter().map(|record| {
        let text = record.to_string().replace("-4000-8000-", "-4000-a000-");
        serde_json::from_str::<Value>(&text).unwrap()
    });
    let own: Vec<Value> = own.collect();
    let mut fork = read_lines(&log("58"));
    let note = fork.pop().unwrap();
    parent.push(late.clone());
    fork.extend([late, note]);
    fork.extend(own);
    write_lines(&log("01"), &parent);
    write_lines(&log("58"), &fork);
    let steady = world.start();
    steady.run(&["copilot"], false, false);
    let threads = steady.threads();
    let forks: Vec<_> = threads.iter().filter(|it| it.parent.is_some()).collect();
    assert_eq!(forks.len(), 1, "{threads:#?}");
    let outline = steady.outline(forks[0]);
    assert_eq!(outline.len(), 3, "{outline:?}");
}

#[test]
fn a_t3_thread_of_two_harnesses_can_come_in_with_a_run_for_each() {
    let world = World::new();
    install_pinned(&world);
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    let codex = "00000000-0000-4000-8000-000000000001";
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "Both", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "codex", codex);
    let steady = world.start();
    steady.run(&["claude"], true, false);
    let thread = steady.titled("Both");
    let dry = steady.run(&["codex"], true, true);
    assert_eq!(dry, steady.run(&["codex"], true, false));
    assert_eq!(steady.titled("Both").id, thread.id);
    let outline = steady.outline(&thread);
    assert_eq!(outline[..3], ["user: Hi", "agent: Hello.", "handoff"]);
}

#[test]
fn a_t3_subagent_of_another_harness_is_nested_in_a_run_of_its_own() {
    let world = World::new();
    copy(&pinned("codex/0.180.0/session"), &world.user(".codex"));
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    let codex = "00000000-0000-4000-8000-000000000001";
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "The parent", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "codex", "gone")
        .thread("b", "The child", subagent_of("a"))
        .session("b", "codex", codex);
    let steady = world.start();
    steady.run(&["claude"], true, false);
    let report = steady.run(&["codex"], true, false);
    // One of its sessions is still here.
    assert_eq!(source(&report, "codex").missing_content, []);
    let outline = steady.outline(&steady.titled("The parent"));
    assert_eq!(outline[2], "subagent: The child");
    assert!(outline[3].starts_with("  user: "), "{outline:?}");
}

/// What T3 has of a thread that `parent` started as a Subagent.
fn subagent_of(parent: &str) -> Value {
    json!({"lineage": {"parentThreadId": parent, "relationshipToParent": "subagent"}})
}

#[test]
fn a_t3_thread_that_went_on_after_steadys_first_turn_gets_no_second_thread() {
    let world = World::new();
    FakeClaude::install(&world.home, &turns(&["From Stead."]));
    world.claude(FIRST, Path::new("/"), &turn("one", 0, "Hi", "Hello."));
    let t3 = world.t3();
    t3.project("acme", "Acme", &world.repo("web"))
        .thread("a", "One", json!({"worktreePath": "/"}))
        .session("a", "claudeAgent", FIRST);
    let steady = world.start();
    steady.migrate();
    let follower = Follower::follow(world.home.connect().0, steady.only_thread().id);
    follower.send("Go on");
    follower.wait_for_turns(2);

    t3.session("a", "claudeAgent", SECOND);
    world.claude(SECOND, Path::new("/"), &turn("two", 60, "In T3", "Yes."));
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (0, 0));
    let skipped: Vec<_> = report.skipped.iter().map(|it| &it.session_id).collect();
    assert_eq!(skipped, [SECOND]);
    steady.only_thread();
}

#[test]
fn a_thread_that_leaves_its_session_in_steady_is_not_added_to() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo)
        .thread("a", "One", json!({}))
        .session("a", "claudeAgent", FIRST);
    let steady = world.start();
    steady.migrate();
    let thread = steady.only_thread();
    let fresh = steady.ask(RequestBody::ThreadFreshSession {
        thread_id: thread.id.clone(),
        on_background_work: None,
    });
    assert_eq!(
        fresh,
        Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
    );

    t3.session("a", "claudeAgent", SECOND);
    world.claude(SECOND, &repo, &turn("two", 60, "In T3", "Yes."));
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (0, 0));
    assert_eq!(
        steady.outline(&steady.only_thread()),
        ["user: Hi", "agent: Hello.", "fresh session"]
    );
}

#[test]
fn a_rewound_thread_is_not_added_to() {
    let world = World::new();
    let repo = world.repo("web");
    let mut records = turn("one", 0, "Hi", "Hello.");
    records.extend(turn("two", 60, "Wrong", "Oh."));
    let transcript = world.claude(FIRST, &repo, &records);
    // Rewinding needs the Harness.
    FakeClaude::install(&world.home, &turns(&["Unused."]));
    let steady = world.start();
    steady.migrate();
    let thread = steady.only_thread();
    let items = steady.items(&thread);
    let is_answer = |item: &&Item| matches!(&item.kind, ItemKind::AssistantMessage { text } if text == "Hello.");
    let answer = items.iter().find(is_answer).unwrap();
    let rewound = steady.ask(RequestBody::ThreadRewind {
        thread_id: thread.id.clone(),
        target_item_id: answer.id.clone(),
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(rewound, Outcome::Result(_)), "{rewound:?}");
    let more = turn("three", 90, "More", "Yes.");
    go_on(&transcript, FIRST, &repo, "two-a", &more);
    assert_eq!(steady.migrate().records_appended, 0);
}

#[test]
fn what_follows_a_session_that_waits_again_waits_too() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let busy = world.claude(FIRST, &repo, &first);
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo)
        .thread("a", "One", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "claudeAgent", SECOND);
    let steady = world.start();
    steady.migrate();

    let second = turn("two", 60, "More", "Sure.");
    go_on(&busy, FIRST, &repo, "one-a", &second);
    touch(&busy);
    world.claude(SECOND, &repo, &turn("three", 120, "Later", "Later."));
    // It has the Turn that isn't in its parent's Thread yet.
    let mut both = first.clone();
    both.extend(second);
    let own = turn("four", 180, "Aside", "Yes.");
    world.claude(THIRD, &repo, &branched(FIRST, &both, &own));
    let report = steady.migrate();
    assert_eq!((report.new_threads, report.records_appended), (0, 0));
    assert_eq!((report.being_written, report.skipped.len()), (1, 2));

    age(&busy);
    assert_eq!(steady.migrate().new_threads, 1);
    assert_eq!(
        steady.outline(&steady.titled("One")),
        [
            "user: Hi",
            "agent: Hello.",
            "user: More",
            "agent: Sure.",
            "fresh session",
            "user: Later",
            "agent: Later."
        ]
    );
    let threads = steady.threads();
    let fork = threads.iter().find(|it| it.parent.is_some()).unwrap();
    let Some(ThreadParent::Fork { item_id, .. }) = fork.parent.as_deref() else {
        panic!("not a Fork: {fork:#?}");
    };
    let items = steady.items(&steady.titled("One"));
    let at = items.iter().find(|item| item.id == *item_id).unwrap();
    assert_eq!(at.anchor.as_ref().unwrap().as_str(), "two-a");
}

#[test]
fn a_fork_after_what_its_parents_thread_lacks_keeps_all_of_it() {
    let world = World::new();
    FakeClaude::install(&world.home, &turns(&["From Stead."]));
    let first = turn("one", 0, "Hi", "Hello.");
    let parent = world.claude(FIRST, Path::new("/"), &first);
    let steady = world.start();
    steady.migrate();
    let follower = Follower::follow(world.home.connect().0, steady.only_thread().id);
    follower.send("Go on");
    follower.wait_for_turns(2);
    // Nothing more comes into the Thread, so it never gets this Turn.
    let second = turn("two", 60, "In T3", "Yes.");
    go_on(&parent, FIRST, Path::new("/"), "one-a", &second);
    let mut both = first;
    both.extend(second);
    let own = turn("three", 120, "Aside", "Sure.");
    world.claude(SECOND, Path::new("/"), &branched(FIRST, &both, &own));
    assert_eq!(steady.migrate().new_threads, 1);
    let threads = steady.threads();
    let fork = threads.last().unwrap();
    assert_eq!(fork.parent, None);
    assert_eq!(steady.outline(fork).len(), 6);
}

#[test]
fn a_subagent_that_had_said_nothing_yet_is_read_once_it_has() {
    let world = World::new();
    let home = world.user(".claude");
    let repo = world.repo("web");
    let mut records = vec![user("one-u", 0, "Look at it")];
    records.extend(runs_subagent("look", 1, "abc"));
    records.push(says("one-a", 5, "It is fine."));
    world.claude(FIRST, &repo, &records);
    claude_subagent(&home, FIRST, "abc", "toolu_look", &[]);
    let transcript = home.join(format!("projects/-work/{FIRST}/subagents/agent-abc.jsonl"));
    age(&transcript);
    let steady = world.start();
    steady.migrate();
    assert_eq!(steady.outline(&steady.only_thread()).len(), 4);

    let looked = turn("sub", 2, "Look", "I see it.");
    claude_subagent(&home, FIRST, "abc", "toolu_look", &looked);
    assert_eq!(steady.migrate().records_appended, 2);
    let outline = steady.outline(&steady.only_thread());
    assert!(outline.contains(&"  user: Look".to_owned()), "{outline:?}");
}

#[test]
fn a_subagent_that_nothing_tells_of_is_nested_in_the_one_above_it() {
    let world = World::new();
    let home = world.user(".claude");
    let mut records = vec![user("one-u", 0, "Look at it")];
    records.extend(runs_subagent("look", 1, "abc"));
    records.push(says("one-a", 5, "It is fine."));
    world.claude(FIRST, Path::new("/work"), &records);
    claude_subagent(
        &home,
        FIRST,
        "abc",
        "toolu_look",
        &turn("sub", 2, "Look", "I see it."),
    );
    claude_subagent(
        &home,
        FIRST,
        "def",
        "toolu_none",
        &turn("low", 3, "Help", "Helped."),
    );
    let meta = home.join(format!(
        "projects/-work/{FIRST}/subagents/agent-def.meta.json"
    ));
    let below = json!({"agentType": "Explore", "description": "Helper", "parentAgentId": "abc"});
    fs::write(&meta, below.to_string()).unwrap();
    let steady = world.start();
    steady.migrate();
    let items = steady.items(&steady.only_thread());
    let started = |wanted: &str| {
        let is_it = |item: &&Item| {
            matches!(&item.kind,
                ItemKind::SubagentStarted { description, .. } if description == wanted)
        };
        let item = items.iter().find(is_it).unwrap();
        let ItemKind::SubagentStarted { subagent_id, .. } = &item.kind else {
            unreachable!()
        };
        (subagent_id.clone(), item.scope.clone())
    };
    assert_eq!(started("Look around").1, None);
    assert_eq!(started("Helper").1, Some(started("Look around").0));
}

#[test]
fn t3_subagents_are_nested_whatever_order_t3_lists_them_in() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Delegate it", "Done."));
    world.claude(SECOND, &repo, &turn("two", 10, "Do it", "I did."));
    world.claude(THIRD, &repo, &turn("three", 20, "Help", "I helped."));
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo)
        .thread("m", "The parent", json!({}))
        .session("m", "claudeAgent", FIRST)
        .thread("z", "The child", subagent_of("m"))
        .session("z", "claudeAgent", SECOND)
        .thread("a", "The helper", subagent_of("z"))
        .session("a", "claudeAgent", THIRD);
    t3.update("UPDATE orchestration_v2_projection_threads SET created_at = '2026-12-01'");
    let steady = world.start();
    steady.migrate();
    let outline = steady.outline(&steady.only_thread());
    assert!(
        outline.contains(&"  subagent: The helper".to_owned()),
        "{outline:?}"
    );
}

#[test]
fn each_new_agy_home_of_t3s_gets_a_profile_of_its_own() {
    let world = World::new();
    let settings = format!(
        "{NO_AUTO_ARCHIVE}[profiles.t3-agy]\nharness = \"agy\"\nhome = \"{}\"\n",
        world.user("other").display()
    );
    world.home.configure(&settings);
    let instance = |home: &Path| {
        json!({"driver": "acpRegistry", "config": {"agentId": "agy"},
            "environment": [{"name": "GEMINI_HOME", "value": home}]})
    };
    let homes = [world.user("agy-one"), world.user("agy-two")];
    for home in &homes {
        install_agy(&home.join("antigravity-cli"));
    }
    // The second home has conversations of its own.
    let brain = homes[1].join("antigravity-cli/brain");
    for name in [AGY_MAIN, AGY_SUBAGENT, AGY_FORK] {
        let other = name.replace("-8000-", "-9000-");
        fs::rename(brain.join(name), brain.join(other)).unwrap();
    }
    fs::remove_dir_all(homes[1].join("antigravity-cli/conversations")).unwrap();
    fs::remove_file(homes[1].join("antigravity-cli/conversation_summaries.db")).unwrap();
    world.t3().settings(&json!({"providerInstances":
        {"agy": instance(&homes[0]), "agy-2": instance(&homes[1])}}));
    let steady = world.start();
    let report = steady.run(&["agy"], true, false);
    let of_t3 = report.sources.iter().filter(|it| it.new_threads > 0);
    let slugs: Vec<&str> = of_t3.map(|source| source.profile.as_str()).collect();
    assert_eq!(slugs, ["t3-agy-2", "t3-agy-2-2"], "{report:#?}");
    assert!(report.sources.iter().all(|source| source.failed.is_none()));
}

#[test]
fn t3s_pi_home_is_the_profiles_even_with_a_session_directory() {
    let world = World::new();
    install_pinned(&world);
    world.t3().settings(&json!({}));
    let elsewhere = world.user("pi-sessions");
    fs::create_dir_all(&elsewhere).unwrap();
    let options = world.home.options();
    let variables = Arc::clone(&options.variables);
    let steady = world.start_with(Options {
        variables: Arc::new(move |name| match name {
            "PI_CODING_AGENT_SESSION_DIR" => Some(elsewhere.clone().into()),
            _ => variables(name),
        }),
        ..options
    });
    let report = steady.run(&["pi"], true, false);
    assert_eq!(report.sources.len(), 1, "{report:#?}");
    assert_eq!(report.sources[0].duplicates_collapsed, 0);
    assert!(report.sources[0].new_threads > 0);
}

#[test]
fn a_subagent_whose_root_is_gone_since_is_reported() {
    let world = World::new();
    let agy = world.user(".gemini/antigravity-cli");
    install_agy(&agy);
    let of = |name: &str| agy.join("brain").join(name);
    let aside = world.user("aside");
    fs::rename(of(AGY_SUBAGENT), &aside).unwrap();
    fs::remove_dir_all(agy.join("conversations")).unwrap();
    let steady = world.start();
    steady.run(&["agy"], false, false);
    fs::rename(&aside, of(AGY_SUBAGENT)).unwrap();
    fs::remove_dir_all(of(AGY_MAIN)).unwrap();
    let index = Connection::open(agy.join("conversation_summaries.db")).unwrap();
    let table: String = index
        .query_row(
            "SELECT name FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let key: String = index
        .query_row(
            &format!("SELECT name FROM pragma_table_info('{table}')"),
            [],
            |row| row.get(0),
        )
        .unwrap();
    let delete = format!("DELETE FROM {table} WHERE {key} = '{AGY_MAIN}'");
    assert_eq!(index.execute(&delete, []).unwrap(), 1);
    drop(index);
    let report = steady.run(&["agy"], false, false);
    let skipped = &source(&report, "agy").skipped;
    let ids: Vec<&str> = skipped.iter().map(|it| it.session_id.as_str()).collect();
    assert_eq!(ids, [AGY_SUBAGENT]);
}

#[test]
fn a_session_that_was_written_anew_holds_nothing_else_up() {
    let world = World::new();
    let repo = world.repo("web");
    let first = turn("one", 0, "Hi", "Hello.");
    let transcript = world.claude(FIRST, &repo, &first);
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo)
        .thread("a", "One", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "claudeAgent", SECOND);
    let steady = world.start();
    steady.migrate();
    // Nothing that the Thread has is left, so nobody can tell what is new.
    let anew = turn("anew", 30, "Start over", "Fine.");
    write_lines(&transcript, &chained(FIRST, &repo, &anew));
    world.claude(SECOND, &repo, &turn("two", 60, "Later", "Later."));
    let own = turn("three", 120, "Aside", "Yes.");
    world.claude(THIRD, &repo, &branched(FIRST, &first, &own));
    let report = steady.migrate();
    let skipped: Vec<_> = report.skipped.iter().map(|it| &it.session_id).collect();
    assert_eq!(skipped, [FIRST]);
    assert_eq!(report.new_threads, 1);
    assert_eq!(
        steady.outline(&steady.titled("One"))[2..],
        ["fresh session", "user: Later", "agent: Later."]
    );
    let threads = steady.threads();
    let fork = threads.iter().find(|it| it.parent.is_some()).unwrap();
    assert_eq!(steady.outline(fork), ["fork", "user: Aside", "agent: Yes."]);
}

/// Takes the records from the step `from` on out of an agy conversation.
fn cut_agy(home: &Path, conversation: &str, from: u64) {
    let path = agy_transcript(home, conversation);
    let mut records = read_lines(&path);
    records.retain(|record| record["step_index"].as_u64().unwrap() < from);
    write_lines(&path, &records);
}

#[test]
fn an_agy_fork_that_has_said_nothing_of_its_own_is_empty() {
    let world = World::new();
    let agy = world.user(".gemini/antigravity-cli");
    install_agy(&agy);
    // It was made at step 9, which neither has a record of.
    cut_agy(&agy, AGY_MAIN, 9);
    cut_agy(&agy, AGY_FORK, 9);
    let steady = world.start();
    let report = steady.run(&["agy"], false, false);
    let agy = source(&report, "agy");
    assert_eq!((agy.new_threads, agy.empty, &agy.skipped), (1, 1, &vec![]));
}

#[test]
fn an_agy_fork_of_what_its_parent_has_lost_keeps_all_of_it() {
    let world = World::new();
    let agy = world.user(".gemini/antigravity-cli");
    install_agy(&agy);
    cut_agy(&agy, AGY_MAIN, 5);
    let steady = world.start();
    steady.run(&["agy"], false, false);
    let threads = steady.threads();
    assert!(threads.iter().all(|thread| thread.parent.is_none()));
    let title = "Test and Review Change (fork)";
    let outline = steady.outline(&steady.titled(title));
    let answer = "agent: The tests pass and the review found no problems.".to_owned();
    assert!(outline.contains(&answer), "{outline:?}");
}

#[test]
fn a_t3_thread_is_missing_only_once_all_its_harnesses_were_read() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Hi", "Hello."));
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("a", "Here", json!({}))
        .session("a", "claudeAgent", FIRST)
        .session("a", "codex", "gone")
        .thread("b", "Gone", json!({}))
        .session("b", "claudeAgent", SECOND)
        .session("b", "codex", "gone too");
    let steady = world.start();
    let report = steady.run(&["codex"], true, false);
    assert_eq!(source(&report, "codex").missing_content, []);
    let report = steady.run(&["claude", "codex"], true, false);
    let missing = report.sources.iter().flat_map(|it| &it.missing_content);
    let missing: Vec<_> = missing.map(|it| it.title.as_str()).collect();
    assert_eq!(missing, ["Gone"]);
}

/// Writes an aged pi v3 session with `turns` of `(user_id, asst_id, prompt, answer)` entries,
/// returning the message entries written after the session header.
fn write_pi_session(
    path: &Path,
    id: &str,
    cwd: &Path,
    turns: &[(&str, &str, &str, &str)],
) -> Vec<Value> {
    let mut lines = vec![json!({
        "type": "session",
        "version": 3,
        "id": id,
        "timestamp": "2026-12-01T00:00:00.000Z",
        "cwd": cwd,
    })];
    let mut parent: Option<&str> = None;
    for (idx, (u_id, a_id, prompt, answer)) in turns.iter().enumerate() {
        let base_ms = 1_796_000_000_000_u64 + (idx as u64) * 60_000;
        lines.push(json!({
            "type": "message",
            "id": u_id,
            "parentId": parent,
            "timestamp": at((idx as u32) * 2),
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": prompt}],
                "timestamp": base_ms,
            }
        }));
        lines.push(json!({
            "type": "message",
            "id": a_id,
            "parentId": u_id,
            "timestamp": at((idx as u32) * 2 + 1),
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": answer}],
                "provider": "scripted",
                "model": "small",
                "stopReason": "stop",
                "timestamp": base_ms + 1_000,
            }
        }));
        parent = Some(a_id);
    }
    write_lines(path, &lines);
    lines.split_off(1)
}

/// Creates a broken opencode SQLite database whose discovery fails.
fn broken_opencode(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let database = Connection::open(dir.join("opencode.db")).unwrap();
    database
        .execute_batch("CREATE TABLE unrelated (x INTEGER);")
        .unwrap();
}

#[test]
fn a_natively_rewound_pi_thread_is_not_added_to_after_its_process_ends() {
    let world = World::new();
    let repo = world.repo("web");
    let sessions_dir = world.user(".pi/agent/sessions/--work--");
    let first_path = sessions_dir.join("2026-12-01T00-00-00-000Z_pi-rewind.jsonl");
    let entries = write_pi_session(
        &first_path,
        "pi-rewind",
        &repo,
        &[
            ("e1-u", "e1-a", "Hi", "Hello."),
            ("e2-u", "e2-a", "Wrong", "Oh."),
        ],
    );
    let mut scenario = pi_scenario(&[]);
    scenario.pi.initial_entries = entries;
    let pi = FakePi::install(&world.home, &scenario);
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo)
        .thread("a", "Pi thread", json!({}))
        .session("a", "pi", "pi-rewind");

    let steady = world.start();
    let report = steady.run(&["pi"], true, false);
    assert_eq!(source(&report, "pi").new_threads, 1);
    let thread = steady.only_thread();
    let items = steady.items(&thread);
    let answer = items
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::AssistantMessage { text } if text == "Hello."))
        .unwrap();
    let rewound = steady.ask(RequestBody::ThreadRewind {
        thread_id: thread.id.clone(),
        target_item_id: answer.id.clone(),
        mode: RewindMode::ConversationOnly,
    });
    assert!(matches!(rewound, Outcome::Result(_)), "{rewound:?}");
    wait_for("pi native rewind command", || {
        pi.was_sent("/stead-rewind e1-a").then_some(())
    });
    // Wait for Steady to settle the RewindTo command out of the outbox and for FakePi to record
    // the native rewind marker without falling back to a Handoff.
    let db_path = world.home.paths().database();
    wait_for("outbox drained", || {
        let conn = Connection::open(&db_path).ok()?;
        let pending: i64 = conn
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .ok()?;
        (pending == 0).then_some(())
    });
    let state_path = world.home.claude().with_file_name("fake-pi/state.json");
    wait_for("pi native rewind persisted", || {
        let text = fs::read_to_string(&state_path).ok()?;
        let state: Value = serde_json::from_str(&text).ok()?;
        let entries = state["pi_entries"].as_array()?;
        entries
            .iter()
            .any(|entry| entry["data"]["rewoundTo"] == "e1-a")
            .then_some(())
    });
    let sockets = world.home.holder_sockets();
    assert_eq!(
        sockets.len(),
        1,
        "native pi rewind must keep its holder running instead of falling back to Handoff"
    );

    // Stop Steady and kill the running pi holder so every non-rewind can_grow guard is clear when
    // Steady comes back — only the live Rewind item in thread_log remains.
    drop(steady);
    for socket in sockets {
        end_holder(&socket).expect("stop pi holder");
    }
    world.home.wait_for_no_process();

    let steady = world.start();
    {
        let conn = Connection::open(&db_path).unwrap();
        let (sessions, next_sessions, dirty_sessions, outbox_len, queue_len, other_live, rewinds): (
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT
                     (SELECT count(*) FROM harness_sessions),
                     (SELECT count(*) FROM threads WHERE next_session IS NOT NULL),
                     (SELECT count(*) FROM harness_sessions
                      WHERE holder_id IS NOT NULL OR native_id IS NULL
                         OR pending_rewind IS NOT NULL),
                     (SELECT count(*) FROM outbox),
                     (SELECT count(*) FROM thread_queue),
                     (SELECT count(*) FROM thread_log
                      WHERE entry ->> '$.body.item.type'
                          IN ('turn_started', 'fresh_session', 'handoff')
                        AND entry ->> '$.body.item.origin' = 'live'),
                     (SELECT count(*) FROM thread_log
                      WHERE entry ->> '$.body.item.type' = 'rewind'
                        AND entry ->> '$.body.item.origin' = 'live')",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            (
                sessions,
                next_sessions,
                dirty_sessions,
                outbox_len,
                queue_len,
                other_live,
                rewinds,
            ),
            (1, 0, 0, 0, 0, 0, 1)
        );
    }

    // External records on the rewound session and a follow-on T3 session must not be imported.
    write_pi_session(
        &first_path,
        "pi-rewind",
        &repo,
        &[
            ("e1-u", "e1-a", "Hi", "Hello."),
            ("e2-u", "e2-a", "Wrong", "Oh."),
            ("e3-u", "e3-a", "More", "Yes."),
        ],
    );
    let second_path = sessions_dir.join("2026-12-01T01-00-00-000Z_pi-later.jsonl");
    write_pi_session(
        &second_path,
        "pi-later",
        &repo,
        &[("l1-u", "l1-a", "In T3", "Later.")],
    );
    t3.session("a", "pi", "pi-later");

    let report = steady.run(&["pi"], true, false);
    let pi_report = source(&report, "pi");
    assert_eq!((pi_report.new_threads, pi_report.records_appended), (0, 0));
    let skipped: Vec<_> = pi_report
        .skipped
        .iter()
        .map(|it| (it.session_id.as_str(), it.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [("pi-later", "its T3 thread has gone on in Steady since")]
    );
    steady.only_thread();
}

#[test]
fn a_t3_thread_is_not_missing_when_another_home_failed_to_read() {
    let world = World::new();
    let repo = world.repo("web");
    // 1. Multi-harness thread where the second harness's source fails discovery.
    broken_opencode(&world.user(".local/share/opencode"));
    let t3 = world.t3();
    t3.project("acme", "Acme", &repo)
        .thread("multi", "Multi-harness", json!({}))
        .session("multi", "claudeAgent", FIRST)
        .session("multi", "opencode", "oc-1")
        .thread("claude-only", "Claude only", json!({}))
        .session("claude-only", "claudeAgent", SECOND);

    let steady = world.start();
    let report = steady.run(&["claude", "opencode"], true, false);
    assert!(source(&report, "opencode").failed.is_some(), "{report:#?}");
    let missing: Vec<_> = source(&report, "claude")
        .missing_content
        .iter()
        .map(|it| it.title.as_str())
        .collect();
    assert_eq!(missing, ["Claude only"]);

    // 2. Two homes of one harness: default succeeds, second T3 instance fails discovery.
    fs::remove_file(world.user(".local/share/opencode/opencode.db")).unwrap();
    load_opencode(&world.user(".local/share/opencode"));
    let broken_xdg = world.user("broken-xdg");
    broken_opencode(&broken_xdg.join("opencode"));
    t3.settings(&json!({
        "providerInstances": {
            "opencode-broken": {
                "driver": "opencode",
                "environment": [{"name": "XDG_DATA_HOME", "value": broken_xdg}]
            }
        }
    }));
    t3.thread("two-homes", "Two homes", json!({}))
        .session_in("two-homes", "opencode", "opencode", "gone-1")
        .session_in("two-homes", "opencode", "opencode-broken", "gone-2")
        .thread("unlisted", "Unlisted instance", json!({}))
        .session_in("unlisted", "opencode", "removed-instance", "gone-3")
        .thread("healthy", "Healthy only", json!({}))
        .session_in("healthy", "opencode", "opencode", "gone-4");

    let report = steady.run(&["opencode"], true, false);
    assert_eq!(report.sources.len(), 2, "{report:#?}");
    assert!(report.sources[0].failed.is_none(), "{report:#?}");
    assert!(report.sources[1].failed.is_some(), "{report:#?}");
    let missing: Vec<_> = report
        .sources
        .iter()
        .flat_map(|it| &it.missing_content)
        .map(|it| it.title.as_str())
        .collect();
    assert_eq!(missing, ["Healthy only"]);
}

#[test]
fn a_nested_t3_subagent_waits_when_its_parents_home_failed_to_read() {
    let world = World::new();
    let repo = world.repo("web");
    world.claude(FIRST, &repo, &turn("one", 0, "Root", "Done."));
    world.claude(SECOND, &repo, &turn("two", 10, "Leaf", "Helped."));
    broken_opencode(&world.user(".local/share/opencode"));
    world
        .t3()
        .project("acme", "Acme", &repo)
        .thread("root", "Root", json!({}))
        .session("root", "claudeAgent", FIRST)
        .thread("mid", "Middle", subagent_of("root"))
        .session("mid", "opencode", "oc-mid")
        .thread("leaf", "Leaf", subagent_of("mid"))
        .session("leaf", "claudeAgent", SECOND);

    let steady = world.start();
    let report = steady.run(&["claude", "opencode"], true, false);
    assert!(source(&report, "opencode").failed.is_some(), "{report:#?}");
    let skipped: Vec<_> = source(&report, "claude")
        .skipped
        .iter()
        .map(|it| (it.session_id.as_str(), it.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [(SECOND, "the Subagent that started it has to come first")]
    );
    let outline = steady.outline(&steady.only_thread());
    assert_eq!(outline, ["user: Root", "agent: Done."]);
}

#[test]
fn a_post_cutoff_t3_thread_does_not_wait_for_a_session_being_written() {
    let world = World::new();
    FakeClaude::install(&world.home, &turns(&["From Stead."]));
    world.claude(FIRST, Path::new("/"), &turn("one", 0, "Hi", "Hello."));
    let t3 = world.t3();
    t3.project("acme", "Acme", &world.repo("web"))
        .thread("a", "One", json!({"worktreePath": "/"}))
        .session("a", "claudeAgent", FIRST);

    let steady = world.start();
    steady.migrate();
    let follower = Follower::follow(world.home.connect().0, steady.only_thread().id);
    follower.send("Go on");
    follower.wait_for_turns(2);

    // T3 adds a session currently being written, a later idle session, and an idle Fork of the
    // session being written. Because the migrated Thread is already past cutoff, none of them may
    // wait on the busy session.
    t3.session("a", "claudeAgent", SECOND)
        .session("a", "claudeAgent", THIRD);
    let second_records = turn("two", 60, "In T3 busy", "Working.");
    let busy = world.claude(SECOND, Path::new("/"), &second_records);
    touch(&busy);
    world.claude(THIRD, Path::new("/"), &turn("three", 120, "Later", "Done."));
    let own = turn("four", 180, "Aside", "Sure.");
    world.claude(
        FOURTH,
        Path::new("/"),
        &branched(SECOND, &second_records, &own),
    );

    let report = steady.migrate();
    assert_eq!(report.being_written, 0, "{report:#?}");
    assert_eq!((report.new_threads, report.records_appended), (1, 0));
    let skipped: Vec<_> = report
        .skipped
        .iter()
        .map(|it| (it.session_id.as_str(), it.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            (SECOND, "its T3 thread has gone on in Steady since"),
            (THIRD, "its T3 thread has gone on in Steady since"),
        ]
    );
    let threads = steady.threads();
    assert_eq!(threads.len(), 2, "{threads:#?}");
    let fork = threads
        .iter()
        .find(|it| it.title.as_deref() != Some("One"))
        .unwrap();
    assert_eq!(fork.parent, None);
    assert_eq!(
        steady.outline(fork),
        [
            "user: In T3 busy",
            "agent: Working.",
            "user: Aside",
            "agent: Sure.",
        ]
    );
}

#[test]
fn the_images_that_tools_returned_come_along_but_not_in_a_dry_run() {
    let world = World::new();
    let repo = world.repo("app");
    let input = json!({"file_path": "a.png"});
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "Read", "input": input});
    let image = json!({"type": "image", "source": {
        "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgoAAAAA",
    }});
    let result = json!({
        "role": "user",
        "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": [image]}],
    });
    let records = [
        user("u-1", 0, "Look"),
        assistant("a-1", 1, "tool_use", call),
        record("user", "r-1", 2, result),
        says("a-2", 3, "Seen"),
    ];
    world.claude(FIRST, &repo, &records);
    let steady = world.start();
    let stored = || {
        let files = fs::read_dir(world.home.paths().data.join("attachments"));
        files.map_or(0, Iterator::count)
    };
    steady.run(&["claude"], false, true);
    assert_eq!(stored(), 0);

    steady.run(&["claude"], false, false);
    let items = steady.items(&steady.only_thread());
    let returned = items.iter().find_map(|item| match &item.kind {
        ItemKind::ToolCall {
            output,
            attachments,
            ..
        } => Some((output.as_str(), attachments)),
        _ => None,
    });
    let (output, images) = returned.expect("the call came along");
    assert_eq!(output, "");
    let image = images[0].stored().expect("it is stored");
    assert_eq!((image.media_type.as_str(), image.size), ("image/png", 12));
    assert_eq!(stored(), 1);
}

#[test]
fn migration_strips_trailing_stead_instructions_and_leaves_claude_fingerprint_unknown() {
    let world = World::new();
    let repo = world.repo("app");
    let wrapped =
        stead_harness::instructions::wrap_prompt_block(&stead_harness::instructions::build());

    // 1. Codex session whose user message ends with a prompt-borne <stead_instructions> block,
    //    plus a second turn where the user quotes the block mid-message.
    let codex_path = world
        .user(".codex/sessions/2026/12/01")
        .join(format!("rollout-2026-12-01T10-00-00-{FIRST}.jsonl"));
    write_lines(
        &codex_path,
        &[
            json!({
                "timestamp": at(0),
                "type": "session_meta",
                "payload": {
                    "id": FIRST,
                    "timestamp": at(0),
                    "cwd": repo,
                    "cli_version": "0.180.0",
                }
            }),
            json!({
                "timestamp": at(1),
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "message": format!("Fix the bug\n\n{wrapped}"),
                    "images": [],
                    "local_images": [],
                }
            }),
            json!({
                "timestamp": at(2),
                "type": "event_msg",
                "payload": {
                    "type": "agent_message",
                    "message": "Fixed.",
                }
            }),
            json!({
                "timestamp": at(3),
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "message": format!("Quoted:\n{wrapped}\nstill here"),
                    "images": [],
                    "local_images": [],
                }
            }),
            json!({
                "timestamp": at(4),
                "type": "event_msg",
                "payload": {
                    "type": "agent_message",
                    "message": "Noted.",
                }
            }),
        ],
    );

    // 2. Migrated Claude session whose fingerprint must remain unknown so its first Stead launch
    //    passes `--system-prompt-snapshot off`.
    let claude = FakeClaude::install(&world.home, &turns(&["Resumed with Stead."]));
    world.claude(
        SECOND,
        &repo,
        &turn("one", 0, "Started outside Stead", "Hi."),
    );

    let steady = world.start();
    steady.run(&["codex", "claude"], false, false);

    let threads = steady.threads();
    assert_eq!(threads.len(), 2, "{threads:#?}");
    let codex_thread = threads.iter().find(|t| t.profile == "codex").unwrap();
    assert_eq!(
        steady.outline(codex_thread),
        [
            "user: Fix the bug",
            "agent: Fixed.",
            &format!("user: Quoted:\n{wrapped}\nstill here"),
            "agent: Noted.",
        ]
    );

    let claude_thread = threads.iter().find(|t| t.profile == "claude").unwrap();
    let follower = Follower::follow(world.home.connect().0, claude_thread.id.clone());
    follower.send("Continue in Stead");
    follower.wait_for_turns(2);

    let launches = claude.launches();
    assert_eq!(launches.len(), 1);
    assert!(
        launches[0].1.contains("--system-prompt-snapshot off"),
        "migrated Claude session must launch with --system-prompt-snapshot off: {}",
        launches[0].1
    );
}
