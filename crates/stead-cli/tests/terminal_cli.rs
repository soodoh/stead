//! The `stead terminal` commands as processes, against a scripted fake Steady.

mod common;

use std::process::{Command, Output};

use common::pty::Pty;
use common::{FakeSteady, Scratch};
use serde_json::{Value, json};
use stead_cli::build;
use stead_protocol::layout::SplitDirection;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::terminal::{
    NewTabPosition, TerminalId, TerminalOnExit, TerminalOpen, TerminalOpenPlacement,
};
use stead_protocol::thread_log::ThreadId;

const THREAD: &str = "01KCRT00000000000000000001";
const OTHER_THREAD: &str = "01KCRT00000000000000000002";
const PROJECT: &str = "01KCRT0000000000000000PR01";
const OTHER_PROJECT: &str = "01KCRT0000000000000000PR02";

struct World {
    steady: FakeSteady,
    scratch: Scratch,
}

impl World {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        let steady = FakeSteady::listen(scratch.socket(), build::current());
        Self { steady, scratch }
    }

    /// A `stead` with no Thread or Project in its environment.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stead"));
        command
            .args(args)
            .env("STEAD_HOME", self.scratch.home())
            .env_remove("STEAD_THREAD")
            .env_remove("STEAD_PROJECT")
            .current_dir(&self.scratch.root);
        command
    }

    fn stead(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// A `stead` run by an agent of `thread`.
    fn stead_on(&self, thread: &str, args: &[&str]) -> Output {
        let mut command = self.command(args);
        command.env("STEAD_THREAD", thread);
        command.output().unwrap()
    }

    fn seed(&self, record: &Value) {
        let id = record["id"].as_str().unwrap();
        self.steady
            .upsert_index_record("terminal", id, record.clone());
    }

    /// Opens every Terminal it is asked to, as `term-new`.
    fn opens(&self) {
        self.steady.respond_with(|body, _| {
            matches!(body, RequestBody::TerminalOpen(_)).then(|| {
                Outcome::Result(ResponseBody::TerminalOpened {
                    terminal_id: TerminalId::new("term-new"),
                })
            })
        });
    }

    /// Closes every Terminal it is asked to.
    fn closes(&self) {
        self.steady.respond_with(|body, _| {
            matches!(body, RequestBody::TerminalClose { .. })
                .then_some(Outcome::Result(ResponseBody::TerminalClosed))
        });
    }

    fn bodies(&self) -> Vec<RequestBody> {
        let requests = self.steady.requests().into_iter();
        requests.map(|request| request.body).collect()
    }

    /// The `terminal_open` requests so far.
    fn opened(&self) -> Vec<TerminalOpen> {
        let bodies = self.bodies().into_iter();
        bodies
            .filter_map(|body| match body {
                RequestBody::TerminalOpen(open) => Some(*open),
                _ => None,
            })
            .collect()
    }
}

fn record(id: &str, project: &str, thread: &str) -> Value {
    json!({
        "id": id,
        "project_id": project,
        "thread_id": thread,
        "kind": "shell",
        "ephemeral": false,
        "on_exit": "keep",
        "cwd": "/work",
        "size": { "columns": 80, "rows": 24 },
        "state": { "type": "running" },
        "attachable": true,
        "bell_count": 0,
        "output_count": 0,
    })
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

#[track_caller]
fn json_of(output: &Output) -> Value {
    assert_exit(output, 0);
    serde_json::from_str(&stdout(output)).unwrap()
}

#[test]
fn list_shows_each_terminal_and_narrows_to_a_thread_or_project() {
    let world = World::new("term-list");
    let mut server = record("term-1", PROJECT, THREAD);
    server["kind"] = json!("command");
    server["title"] = json!("dev\x1b[31m server");
    server["foreground_program"] = json!({ "name": "node", "is_shell": false });
    let mut ended = record("term-2", PROJECT, THREAD);
    ended["state"] = json!({ "type": "ended", "reason": { "type": "exited", "code": 1 } });
    // One that a newer Steady knows more about.
    let mut newer = record("term-3", PROJECT, OTHER_THREAD);
    newer["kind"] = json!("browser");
    newer["state"] = json!({ "type": "ended", "reason": { "type": "evicted_early" } });
    newer["added_later"] = json!(true);
    let elsewhere = record("term-4", OTHER_PROJECT, "01KCRT00000000000000000003");
    for record in [&server, &ended, &newer, &elsewhere] {
        world.seed(record);
    }

    let lines = [
        format!("term-1  {THREAD}  command  running  node  /work  dev server\n"),
        format!("term-2  {THREAD}  shell  exited 1  -  /work\n"),
        format!("term-3  {OTHER_THREAD}  browser  evicted early  -  /work\n"),
        "term-4  01KCRT00000000000000000003  shell  running  -  /work\n".to_owned(),
    ];
    let listed = |output: Output| {
        assert_exit(&output, 0);
        stdout(&output)
    };
    // Outside a Thread, every Terminal.
    assert_eq!(listed(world.stead(&["terminal", "list"])), lines.concat());
    // In one, its own.
    let own = world.stead_on(THREAD, &["terminal", "list"]);
    assert_eq!(listed(own), lines[..2].concat());
    let other = world.stead_on(THREAD, &["terminal", "list", "--thread", OTHER_THREAD]);
    assert_eq!(listed(other), lines[2]);
    let project = world.stead_on(THREAD, &["terminal", "list", "--project", PROJECT]);
    assert_eq!(listed(project), lines[..3].concat());
    let ids = world.stead(&["terminal", "list", "--quiet"]);
    assert_eq!(listed(ids), "term-1\nterm-2\nterm-3\nterm-4\n");

    // The records, as they are on the wire.
    let records = json_of(&world.stead_on(THREAD, &["terminal", "list", "--json"]));
    assert_eq!(records, json!([server, ended]));
    let records = json_of(&world.stead(&["terminal", "list", "--project", PROJECT, "--json"]));
    assert_eq!(records, json!([server, ended, newer]));

    let both = world.stead(&["terminal", "list", "--thread", THREAD, "--project", PROJECT]);
    assert_exit(&both, 2);
}

#[test]
fn open_asks_for_a_kept_new_tab_in_the_agents_own_thread_and_prints_the_id() {
    let world = World::new("term-open");
    world.opens();

    let opened = world.stead_on(
        THREAD,
        &["terminal", "open", "--", "npm run dev && echo up"],
    );
    assert_exit(&opened, 0);
    assert_eq!(stdout(&opened), "term-new\n");
    let new_tab = TerminalOpen {
        thread_id: Some(ThreadId::new(THREAD)),
        command: Some("npm run dev && echo up".to_owned()),
        on_exit: TerminalOnExit::Keep,
        placement: Some(TerminalOpenPlacement::NewTab {
            position: NewTabPosition::End,
        }),
        ..TerminalOpen::default()
    };
    assert_eq!(world.opened(), std::slice::from_ref(&new_tab));

    let json = world.stead(&[
        "terminal",
        "open",
        "--thread",
        OTHER_THREAD,
        "--tab",
        "--json",
        "--",
        "lazygit",
    ]);
    assert_eq!(
        json_of(&json),
        json!({ "terminal_id": "term-new", "thread_id": OTHER_THREAD })
    );
    // The id is what a script came for.
    let quiet = world.stead_on(THREAD, &["terminal", "open", "--quiet", "--", "true"]);
    assert_exit(&quiet, 0);
    assert_eq!(stdout(&quiet), "term-new\n");
}

#[test]
fn open_places_the_terminal_and_says_where_it_runs_and_what_happens_at_its_end() {
    let world = World::new("term-place");
    world.opens();
    let split = |direction| TerminalOpenPlacement::Split {
        terminal_id: TerminalId::new("term-1"),
        direction,
    };
    let cases: [(&[&str], TerminalOpenPlacement); 4] = [
        (&["--split-of", "term-1"], split(SplitDirection::Beside)),
        (
            &["--split-of", "term-1", "--beside"],
            split(SplitDirection::Beside),
        ),
        (
            &["--split-of", "term-1", "--below"],
            split(SplitDirection::Below),
        ),
        (&["--pane"], TerminalOpenPlacement::ConversationPane),
    ];
    for (flags, placement) in cases {
        let args = [&["terminal", "open"], flags, &["--", "top"]].concat();
        assert_exit(&world.stead_on(THREAD, &args), 0);
        let open = world.opened().pop().unwrap();
        assert_eq!(open.placement, Some(placement), "{flags:?}");
    }

    let relative = [
        "terminal",
        "open",
        "--cwd",
        "web",
        "--close-on-exit",
        "--",
        "ls",
    ];
    assert_exit(&world.stead_on(THREAD, &relative), 0);
    let open = world.opened().pop().unwrap();
    let root = world.scratch.root.canonicalize().unwrap();
    assert_eq!(open.cwd.as_deref(), root.join("web").to_str());
    assert_eq!(open.on_exit, TerminalOnExit::Close);
}

#[test]
fn open_runs_one_argument_as_a_command_line_and_several_as_they_are_written() {
    let world = World::new("term-words");
    world.opens();
    let cases: [(&[&str], &str); 3] = [
        (&["echo $HOME | wc -c"], "echo $HOME | wc -c"),
        (
            &["cargo", "test", "-p", "stead-cli", "--", "--exact", "a::b"],
            "cargo test -p stead-cli -- --exact a::b",
        ),
        (
            &[
                "A=b",
                "two words",
                "it's",
                r"a\b",
                "$HOME",
                "",
                "=ls",
                "--x=1",
            ],
            r"'A=b' 'two words' 'it'\''s' 'a'\\'b' '$HOME' '' '=ls' --x=1",
        ),
    ];
    for (words, line) in cases {
        let args = [&["terminal", "open", "--"], words].concat();
        assert_exit(&world.stead_on(THREAD, &args), 0);
        let open = world.opened().pop().unwrap();
        assert_eq!(open.command.as_deref(), Some(line), "{words:?}");
    }
}

#[test]
fn open_refuses_a_mistake_before_it_asks_and_reports_what_steady_refuses() {
    let world = World::new("term-open-bad");
    let mistakes: [&[&str]; 9] = [
        // No command, or one without `--`.
        &["terminal", "open"],
        &["terminal", "open", "top"],
        // Two places at once, and a direction with nothing to split.
        &["terminal", "open", "--tab", "--pane", "--", "top"],
        &["terminal", "open", "--tab", "--split-of", "t", "--", "top"],
        &["terminal", "open", "--pane", "--split-of", "t", "--", "top"],
        &["terminal", "open", "--beside", "--", "top"],
        &["terminal", "open", "--tab", "--below", "--", "top"],
        &["terminal", "open", "--pane", "--beside", "--", "top"],
        &[
            "terminal",
            "open",
            "--split-of",
            "t",
            "--beside",
            "--below",
            "--",
            "top",
        ],
    ];
    for args in mistakes {
        assert_exit(&world.stead_on(THREAD, args), 2);
    }
    let no_thread = world.stead(&["terminal", "open", "--", "top"]);
    assert_exit(&no_thread, 2);
    assert!(
        stderr(&no_thread).contains("--thread"),
        "{}",
        stderr(&no_thread)
    );
    assert_eq!(world.bodies(), []);

    world.steady.respond_with(|_, _| {
        Some(Outcome::Error(RequestError {
            code: ErrorCode::UnknownTerminal,
            message: "there is no such Terminal".to_owned(),
            details: None,
        }))
    });
    let refused = world.stead_on(
        THREAD,
        &["terminal", "open", "--split-of", "t", "--", "top"],
    );
    assert_exit(&refused, 2);
    assert_eq!(stderr(&refused), "stead: there is no such Terminal\n");
    assert_eq!(stdout(&refused), "");
}

fn close_of(id: &str) -> RequestBody {
    RequestBody::TerminalClose {
        terminal_id: TerminalId::new(id),
    }
}

#[test]
fn close_with_yes_closes_and_without_it_nobody_to_ask_means_no() {
    let world = World::new("term-close");
    world.closes();

    // A script has no terminal to be asked in.
    let unasked = world.stead(&["terminal", "close", "term-1"]);
    assert_exit(&unasked, 2);
    assert!(stderr(&unasked).contains("--yes"), "{}", stderr(&unasked));
    assert_eq!(world.bodies(), []);

    let closed = world.stead(&["terminal", "close", "term-1", "--yes"]);
    assert_exit(&closed, 0);
    assert_eq!(stdout(&closed), "closed\n");
    let closed = world.stead(&["terminal", "close", "term-2", "--yes", "--json"]);
    assert_eq!(
        json_of(&closed),
        json!({ "terminal_id": "term-2", "closed": true })
    );
    assert_eq!(world.bodies(), [close_of("term-1"), close_of("term-2")]);
}

#[test]
fn close_asks_first_and_closes_only_on_a_yes() {
    let world = World::new("term-ask");
    world.closes();

    let mut declined = Pty::spawn(world.command(&["terminal", "close", "term-1"]), false);
    declined.wait_until_shown("Close Terminal term-1? [y/N]");
    declined.send("\r");
    declined.wait_until_shown("aborted");
    assert_eq!(declined.wait().code(), Some(1));
    assert_eq!(world.bodies(), []);

    let mut accepted = Pty::spawn(world.command(&["terminal", "close", "term-1"]), false);
    accepted.wait_until_shown("[y/N]");
    accepted.send("y\r");
    accepted.wait_until_shown("closed");
    assert_eq!(accepted.wait().code(), Some(0));
    assert_eq!(world.bodies(), [close_of("term-1")]);
}

#[test]
fn restart_restarts_an_ended_terminal_and_refuses_a_running_one() {
    let world = World::new("term-restart");
    let mut ended = record("term-1", PROJECT, THREAD);
    ended["state"] = json!({ "type": "ended", "reason": { "type": "exited", "code": 0 } });
    world.seed(&ended);
    world.seed(&record("term-2", PROJECT, THREAD));
    world.steady.respond_with(|body, _| {
        matches!(body, RequestBody::TerminalRestart { .. })
            .then_some(Outcome::Result(ResponseBody::TerminalRestarted))
    });

    let restarted = world.stead(&["terminal", "restart", "term-1"]);
    assert_exit(&restarted, 0);
    assert_eq!(stdout(&restarted), "restarted\n");
    let restarted = world.stead(&["terminal", "restart", "term-1", "--json"]);
    assert_eq!(
        json_of(&restarted),
        json!({ "terminal_id": "term-1", "restarted": true })
    );
    let quiet = world.stead(&["terminal", "restart", "term-1", "--quiet"]);
    assert_exit(&quiet, 0);
    assert_eq!(stdout(&quiet), "");

    let running = world.stead(&["terminal", "restart", "term-2"]);
    assert_exit(&running, 2);
    assert_eq!(stderr(&running), "stead: the Terminal is still running\n");
}

#[test]
fn terminal_commands_follow_the_global_flags() {
    let world = World::new("term-env");
    let remote = world.stead(&["terminal", "list", "--env", "staging"]);
    assert_exit(&remote, 2);
    assert!(stderr(&remote).contains("staging"), "{}", stderr(&remote));
    // Neither `attach` nor `send` exists in v1.
    assert_exit(&world.stead(&["terminal", "attach", "term-1"]), 2);
    assert_exit(&world.stead(&["terminal", "send", "term-1", "ls"]), 2);
    assert_eq!(world.bodies(), []);
}
