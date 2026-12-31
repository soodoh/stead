//! `stead terminal …` end to end: the real `stead`, `steady` and `steady hold` holders.

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use common::e2e::E2e;
use common::wait_for;
use serde_json::{Value, json};

/// One Environment with a Thread in a Project, whose agent the commands run as.
struct World {
    e2e: E2e,
    /// The Thread's directory.
    repository: PathBuf,
    thread: String,
}

impl World {
    fn new(name: &str) -> Self {
        let e2e = E2e::new(name);
        // Whatever the shell of the user running the tests.
        e2e.steady_settings("[terminal]\nshell = \"/bin/sh\"\n");
        let repository = e2e.home().join("work");
        let init = e2e.command("git").arg("init").arg(&repository).output();
        let init = init.unwrap();
        assert!(init.status.success(), "{init:?}");
        let repository = repository.canonicalize().unwrap();
        let mut world = Self {
            e2e,
            repository,
            thread: String::new(),
        };
        let path = world.repository.to_str().unwrap().to_owned();
        world.json(&["project", "add", &path]);
        let thread = world.json(&["thread", "new", "--cwd", &path]);
        world.thread = thread["id"].as_str().unwrap().to_owned();
        world
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.e2e.stead();
        command
            .args(args)
            .arg("--json")
            .current_dir(self.e2e.home())
            .env("STEAD_THREAD", &self.thread);
        command
    }

    /// Runs `stead … --json`, which must succeed, and returns what it printed.
    #[track_caller]
    fn json(&self, args: &[&str]) -> Value {
        // `--json` goes before `--`, after which everything is the Terminal's command.
        let split = args.iter().position(|arg| *arg == "--");
        let (flags, words) = args.split_at(split.unwrap_or(args.len()));
        let mut command = self.command(flags);
        command.args(words);
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// Opens a Terminal that runs `words`, and returns its id.
    #[track_caller]
    fn open(&self, flags: &[&str], words: &[&str]) -> String {
        let args = [&["terminal", "open"], flags, &["--"], words].concat();
        let opened = self.json(&args);
        assert_eq!(opened["thread_id"], *self.thread);
        opened["terminal_id"].as_str().unwrap().to_owned()
    }

    /// The Thread's Terminals.
    fn list(&self) -> Vec<Value> {
        let listed = self.json(&["terminal", "list"]);
        listed.as_array().unwrap().clone()
    }

    /// Waits until `is_so` of the Terminal `id`, and returns its record.
    #[track_caller]
    fn wait_for_terminal(&self, id: &str, is_so: impl Fn(&Value) -> bool) -> Value {
        let found = wait_for(|| {
            let mut listed = self.list().into_iter();
            listed.find(|record| record["id"] == id && is_so(record))
        });
        found.unwrap_or_else(|| panic!("{:#?}", self.list()))
    }

    /// Waits until a program has written `name` in the Thread's directory, to its last line.
    #[track_caller]
    fn wait_for_file(&self, name: &str, text: &str) {
        let path = self.repository.join(name);
        let written = wait_for(|| (fs::read_to_string(&path).ok()? == text).then_some(()));
        assert!(written.is_some(), "{:?}", fs::read_to_string(&path));
    }
}

fn exited(code: i32) -> Value {
    json!({ "type": "ended", "reason": { "type": "exited", "code": code } })
}

#[test]
fn terminals_open_in_the_threads_tabs_and_panes_are_listed_and_close() {
    let world = World::new("term-e2e");
    // Each word reaches the program as it was written, through the shell that Steady runs.
    let script = r#"printf '%s\n' "$STEAD_TERMINAL" "$PWD" "$@" > said; exec sleep 60"#;
    let words = [
        "sh",
        "-c",
        script,
        "sh",
        "two words",
        "it's",
        r"a\\b",
        "$HOME;",
        "",
    ];
    let tab = world.open(&[], &words);
    let said = format!(
        "{tab}\n{}\ntwo words\nit's\na\\\\b\n$HOME;\n\n",
        world.repository.display()
    );
    world.wait_for_file("said", &said);

    let record = world.wait_for_terminal(&tab, |_| true);
    assert_eq!(record["thread_id"], *world.thread);
    assert_eq!(record["kind"], "command");
    assert_eq!(record["state"], json!({ "type": "running" }));
    assert_eq!(record["on_exit"], "keep");
    assert_eq!(record["cwd"], world.repository.to_str().unwrap());

    // One argument is a command line for the shell.
    fs::create_dir(world.repository.join("web")).unwrap();
    let cwd = world.repository.join("web");
    let cwd = cwd.to_str().unwrap();
    let split = world.open(
        &["--split-of", &tab, "--below", "--cwd", cwd],
        &["pwd > where && exec sleep 60"],
    );
    world.wait_for_file("web/where", &format!("{cwd}\n"));
    let pane = world.open(&["--pane"], &["exec sleep 60"]);
    // The command took the shell's place.
    world.wait_for_terminal(&pane, |record| {
        record["foreground_program"]["name"] == "sleep"
    });
    let ids: Vec<Value> = world.list().iter().map(|it| it["id"].clone()).collect();
    assert_eq!(ids, [&*tab, &*split, &*pane]);

    for id in [&tab, &split, &pane] {
        let closed = world.json(&["terminal", "close", id, "--yes"]);
        assert_eq!(closed, json!({ "terminal_id": id, "closed": true }));
    }
    assert_eq!(world.list(), Vec::<Value>::new());
}

#[test]
fn an_ended_terminal_stays_until_closed_and_restarts_and_close_on_exit_takes_it_away() {
    let world = World::new("term-ends");
    let id = world.open(&[], &["echo ran >> runs; exit 3"]);
    let record = world.wait_for_terminal(&id, |record| record["state"] == exited(3));
    assert_eq!(record["thread_id"], *world.thread);

    let restarted = world.json(&["terminal", "restart", &id]);
    assert_eq!(restarted, json!({ "terminal_id": id, "restarted": true }));
    world.wait_for_file("runs", "ran\nran\n");
    world.wait_for_terminal(&id, |record| record["state"] == exited(3));

    let gone = world.open(&["--close-on-exit"], &["true"]);
    let left = wait_for(|| {
        let listed = world.list();
        listed.iter().all(|it| it["id"] != *gone).then_some(listed)
    });
    let left = left.unwrap_or_else(|| panic!("{:#?}", world.list()));
    assert_eq!(left.len(), 1, "{left:#?}");
    assert_eq!(left[0]["id"], *id);

    let restart = world
        .command(&["terminal", "restart", &gone])
        .output()
        .unwrap();
    assert_eq!(restart.status.code(), Some(2), "{restart:?}");
}
