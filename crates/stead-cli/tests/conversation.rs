//! The conversation in `stead`'s TUI: how every kind of item looks, and what a click or a key on
//! one does.

mod common;

use std::fs;
use std::path::PathBuf;

use common::Scratch;
use common::app_driver::{AppDriver, SIZES, SteadTui, assert_app_snapshots};
use common::fake_steady::{FakeSteady, whole_fixture_thread_log};
use common::open_thread::*;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Size;
use ratatui::style::{Color, Modifier, Style};
use serde_json::{Value, json};
use stead_cli::app::FileTarget;
use stead_client::ClientEvent;
use stead_protocol::request::{
    ErrorCode, MAX_ATTACHMENT_LEN, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::thread_log::{ContentRef, ThreadId};

/// The TUI with a Thread open whose log is these entries. It also knows the Thread `other`.
fn open_log(steady: &FakeSteady, bodies: impl IntoIterator<Item = Value>) -> AppDriver<SteadTui> {
    let mut log = Log::new(steady);
    log.append(bodies);
    open_beside(steady, THREAD, "other")
}

/// The TUI with a Thread open whose log is one of the protocol's fixtures.
fn open_fixture(steady: &FakeSteady, name: &str, other: &str) -> AppDriver<SteadTui> {
    let (thread_id, entries) = whole_fixture_thread_log(name);
    steady.append_thread_log(&thread_id, entries);
    open_beside(steady, thread_id.as_str(), other)
}

fn open_beside(steady: &FakeSteady, id: &str, other: &str) -> AppDriver<SteadTui> {
    let threads = vec![
        a_thread(id, CWD, Some("Fix the build")),
        a_thread(other, "/work/elsewhere", Some("Review the diff")),
    ];
    answer(steady, threads);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver
}

/// Opens the last blocks of the conversation, this many.
fn open_from_the_end(driver: &mut AppDriver<SteadTui>, count: usize) {
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('G'));
    for _ in 0..count {
        driver.key(KeyCode::Enter);
        driver.key(KeyCode::Char('k'));
    }
}

/// `body` with this field on its item.
fn with(mut body: Value, field: &str, value: Value) -> Value {
    body["item"][field] = value;
    body
}

/// How the first character of `text` looks.
#[track_caller]
fn style_of(driver: &AppDriver<SteadTui>, text: &str) -> Style {
    driver.buffer()[find(driver, text)].style()
}

#[track_caller]
fn has(driver: &AppDriver<SteadTui>, text: &str, modifier: Modifier) -> bool {
    style_of(driver, text).add_modifier.contains(modifier)
}

#[test]
fn messages_show_as_bubbles_and_markdown() {
    let steady = FakeSteady::new();
    let mut hello = user(
        "m1",
        "Why does the build fail?\n\n  cargo build\n\nThe log is at https://ci.dev/runs/42, and \
         it says more than I could make sense of when I read it this morning.",
    );
    hello["item"]["attachments"] = json!([
        { "type": "path", "path": "/work/stead/build.log" },
        {
            "type": "content",
            "content_ref": "01KCRT0000BLOB000000000001",
            "name": "screenshot.png",
            "media_type": "image/png",
            "size": 348_160,
        },
    ]);
    let reply = "# The build\n\nIt fails in **`stead-cli`**, see [the run](https://ci.dev/runs/42):\n\n\
                 ```rust\nlet x: u32 = \"no\"; // here\n```\n\n\
                 1. Fix the type\n2. Run it again\n   - with `--locked`\n\n\
                 | Crate | State |\n|---|---|\n| stead-cli | fails |\n| stead-vt | builds |\n\n\
                 > Nothing else is wrong.";
    let mut driver = open_log(
        &steady,
        [
            hello,
            started(),
            set_turn("m1"),
            text(
                "r1",
                "reasoning",
                "The user wants a green build.\nI should run it first.",
            ),
            text("a1", "assistant_message", reply),
            completed("f1"),
            user("m2", "Thanks"),
        ],
    );
    let link = ("the run".to_owned(), "https://ci.dev/runs/42".to_owned());
    assert!(driver.links().contains(&link), "{:?}", driver.links());
    let own = (
        "https://ci.dev/runs/42".to_owned(),
        "https://ci.dev/runs/42".to_owned(),
    );
    assert!(driver.links().contains(&own), "{:?}", driver.links());
    assert!(has(&driver, "stead-cli", Modifier::BOLD));
    assert_eq!(style_of(&driver, "let x").fg, Some(Color::Magenta));
    assert_eq!(style_of(&driver, "// here").fg, Some(Color::DarkGray));
    assert_pages!(driver, "messages");
}

#[test]
fn the_smallest_messages_have_a_bubble_too() {
    let steady = FakeSteady::new();
    let mut files = user("m2", "");
    files["item"]["attachments"] = json!([{ "type": "path", "path": "a.log" }]);
    let driver = open_log(&steady, [read(user("m1", "y")), read(files)]);
    assert_shows(&driver, "│ y │");
    // Without a text, the files come right under the border.
    let first = find(&driver, "│ a.log │");
    assert_eq!(first.y, find(&driver, "╰───╯").y + 3);
}

#[test]
fn a_row_that_goes_below_a_scrolled_conversation_does_not_move_it() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let lines: Vec<String> = (1..=40).map(|line| format!("line {line}.")).collect();
    let todos = |todos: Value| patch("l1", json!({ "type": "set_todos", "todos": todos }));
    log.append([
        text("a1", "assistant_message", &lines.join("  \n")),
        tool("t1", "one", "completed"),
        create(
            "l1",
            json!({ "type": "todo_list", "todos": [todo("x", "pending")] }),
        ),
        tool("t2", "two", "completed"),
    ]);
    let mut driver = open(&steady);
    driver.resize(SIZES[2]);
    driver.key(KeyCode::PageUp);
    let before = find(&driver, "line 30.");
    // Without the card, no blank row sets the calls around it apart either.
    log.stream(&mut driver, [todos(json!([]))]);
    assert_eq!(find(&driver, "line 30."), before);
    log.stream(&mut driver, [todos(json!([todo("x", "pending")]))]);
    assert_eq!(find(&driver, "line 30."), before);
}

#[test]
fn tool_calls_show_by_what_sort_of_tool_they_use() {
    let steady = FakeSteady::new();
    let old = "fn a() {\n    one();\n    two();\n    three();\n}\n";
    let new = "fn a() {\n    one();\n    2();\n    three();\n    four();\n}\n";
    let patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-old\n+new\n*** End Patch";
    let lines: Vec<String> = (1..=12).map(|line| format!("line {line}")).collect();
    let mut driver = open_log(
        &steady,
        [
            started(),
            call(
                "c1",
                ("Bash", "command"),
                "Run the tests",
                json!({ "command": "cargo test\n  --workspace", "description": "Run the tests" }),
                "completed",
            ),
            append_output("c1", &lines.join("\n")),
            call(
                "c2",
                ("exec", "command"),
                "",
                json!({ "command": ["ls", "-la"] }),
                "in_progress",
            ),
            append_output("c2", "\u{1b}[32mtotal 0\u{1b}[0m see https://a.dev\n"),
            tool("c3", "cargo clippy", "failed"),
            call(
                "e1",
                ("Edit", "edit"),
                "/work/stead/src/a.rs",
                json!({ "file_path": "/work/stead/src/a.rs", "old_string": old, "new_string": new }),
                "completed",
            ),
            call(
                "e2",
                ("write", "edit"),
                "src/new.rs",
                json!({ "path": "src/new.rs", "content": lines.join("\n") }),
                "completed",
            ),
            call(
                "e3",
                ("apply_patch", "edit"),
                "apply_patch",
                json!(patch),
                "completed",
            ),
            call("e4", ("edit", "edit"), "Edit src/b.rs", json!({}), "failed"),
            append_output("e4", "No such file"),
            call(
                "r1",
                ("Read", "read"),
                "/work/stead/src/lib.rs",
                json!({ "file_path": "/work/stead/src/lib.rs" }),
                "completed",
            ),
            append_output("r1", "what it read"),
            call(
                "r2",
                ("WebFetch", "read"),
                "https://b.dev/x",
                json!({ "url": "https://b.dev/x" }),
                "completed",
            ),
            call(
                "s1",
                ("Grep", "search"),
                "fn main",
                json!({ "pattern": "fn main", "path": "src" }),
                "completed",
            ),
            call(
                "p1",
                ("mcp__github__create_issue", "mcp"),
                "mcp__github__create_issue",
                json!({ "title": "A bug" }),
                "completed",
            ),
            call(
                "p2",
                ("call_mcp_tool", "mcp"),
                "Search the docs",
                json!({ "ServerName": "docs", "ToolName": "search" }),
                "in_progress",
            ),
            call(
                "o1",
                ("Skill", "other"),
                "tdd",
                json!({ "skill": "tdd" }),
                "pending",
            ),
        ],
    );
    // The output of a running command shows.
    let link = ("https://a.dev".to_owned(), "https://a.dev".to_owned());
    assert!(driver.links().contains(&link), "{:?}", driver.links());
    // Each call has a line of its own, which says no more until it is open.
    driver.save_config("conversation.tools = 'list'");
    assert_pages!(driver, "tool_calls");
    open_from_the_end(&mut driver, 13);
    driver.resize(Size::new(120, 80));
    assert_eq!(style_of(&driver, "- old").fg, Some(Color::Red));
    assert_eq!(style_of(&driver, "+ new").fg, Some(Color::Green));
    assert_pages!(driver, "open_tool_calls");
}

/// The titles are the ones that the Harness's adapter gives a call with this input.
#[test]
fn the_row_of_a_call_says_what_it_is_about() {
    let calls = [
        // Codex
        (
            ("exec", "command"),
            "exec",
            json!("throw 1\nawait x()"),
            "$ throw 1 await x()",
        ),
        (
            ("write_stdin", "command"),
            "write_stdin",
            json!({ "session_id": 3, "chars": "y\u{3}\n" }),
            "write_stdin  session_id: 3  chars: y␃",
        ),
        (
            ("write_stdin", "command"),
            "write_stdin",
            json!({ "session_id": 3, "chars": "" }),
            "write_stdin  session_id: 3",
        ),
        (
            ("read_mcp_resource", "read"),
            "read_mcp_resource",
            json!({ "server": "a", "uri": "b://c" }),
            "Read b://c",
        ),
        (
            ("exec_command", "command"),
            "bash -lc cargo test",
            json!({ "cmd": ["bash", "-lc", "cargo test"] }),
            "$ bash -lc 'cargo test'",
        ),
        // Copilot
        (
            ("read_bash", "command"),
            "read_bash",
            json!({ "shellId": "s1" }),
            "read_bash  shellId: s1",
        ),
        (
            ("write_bash", "command"),
            "Answer it",
            json!({ "description": "Answer it" }),
            "write_bash  Answer it",
        ),
        (
            ("stop_powershell", "command"),
            "stop_powershell",
            json!({}),
            "stop_powershell",
        ),
        (
            ("grep", "search"),
            "src",
            json!({ "pattern": "fn main", "path": "src" }),
            "Search fn main",
        ),
        // OpenCode
        (
            ("glob", "search"),
            "src",
            json!({ "pattern": "**/*.rs", "path": "src" }),
            "Search **/*.rs",
        ),
        (
            ("list", "search"),
            "src",
            json!({ "path": "src" }),
            "Search src",
        ),
        // Claude
        (
            ("Grep", "search"),
            "searchParams",
            json!({ "pattern": "searchParams" }),
            "Search searchParams",
        ),
        (
            ("LSP", "search"),
            "LSP",
            json!({ "operation": "hover", "filePath": "a.rs" }),
            "LSP  operation: hover  filePath: a.rs",
        ),
        // agy and ACP
        (
            ("search_web", "search"),
            "Search the web",
            json!({}),
            "Search the web",
        ),
        (
            ("search", "search"),
            "searchParams",
            json!({}),
            "Search searchParams",
        ),
        (
            ("execute", "command"),
            "cargo test",
            json!(null),
            "execute  cargo test",
        ),
    ];
    let steady = FakeSteady::new();
    let bodies = calls
        .iter()
        .enumerate()
        .map(|(at, (tool, title, input, _))| {
            call(&format!("c{at}"), *tool, title, input.clone(), "completed")
        });
    let mut driver = open_log(&steady, bodies.collect::<Vec<_>>());
    driver.save_config("conversation.tools = 'list'");
    for (.., shown) in &calls {
        assert_shows(&driver, &format!("│ ✓ {shown} "));
    }
}

fn approval(id: &str, (name, kind): (&str, &str), title: &str, input: Value) -> Value {
    let kind = json!({
        "type": "approval_request",
        "request_id": id,
        "tool_name": name,
        "tool_kind": kind,
        "input": input,
        "title": title,
        "can_always_allow": true,
    });
    create(id, kind)
}

fn question(id: &str) -> Value {
    let choice = |id: &str, label: &str, description: &str| json!({ "id": id, "label": label, "description": description });
    let kind = json!({
        "type": "question",
        "request_id": id,
        "prompts": [
            {
                "id": "1",
                "header": "Database",
                "text": "Which databases should the tests use?",
                "choices": [
                    choice("a", "SQLite", "In memory, so there is nothing to install"),
                    choice("b", "Postgres", ""),
                ],
                "multi_select": true,
                "free_text": false,
                "required": true,
            },
            {
                "id": "2",
                "text": "What should the crate be called?",
                "choices": [choice("c", "stead-store", "")],
                "multi_select": false,
                "free_text": true,
                "required": false,
            },
        ],
    });
    create(id, kind)
}

fn resolve(id: &str, resolution: Value) -> Value {
    patch(id, json!({ "type": "resolve", "resolution": resolution }))
}

fn decide(id: &str, decision: &str) -> Value {
    resolve(id, json!({ "answer": { "decision": decision } }))
}

#[test]
fn a_request_shows_in_full_until_it_is_answered() {
    let steady = FakeSteady::new();
    let mut driver = open_log(
        &steady,
        [
            started(),
            approval(
                "q1",
                ("Bash", "command"),
                "Publish the crate",
                json!({
                    "command": "cargo publish -p stead-protocol --token \"$TOKEN\" &&\n  git push --tags",
                    "description": "Publish the crate",
                    "timeout": 120_000,
                }),
            ),
            approval(
                "q2",
                ("Edit", "edit"),
                "/work/stead/a.rs",
                json!({ "file_path": "/work/stead/a.rs", "old_string": "a\nb", "new_string": "a\nc", "replace_all": true }),
            ),
            approval(
                "q3",
                ("mcp__github__create_issue", "mcp"),
                "mcp__github__create_issue",
                json!({ "title": "A bug", "labels": ["bug"] }),
            ),
            question("q4"),
        ],
    );
    assert_pages!(driver, "open_requests");

    // What doesn't show in another way shows as a field.
    let steady = FakeSteady::new();
    let patch = "--- a.lua\n+++ a.lua\n@@ -1 +1 @@\n--- old\n+++ new\n";
    let edits = json!([{ "oldText": "x", "newText": "y", "all": true }]);
    let driver = open_log(
        &steady,
        [
            approval(
                "q1",
                ("Bash", "command"),
                "ls",
                json!({ "command": "ls", "cmd": "rm -r" }),
            ),
            approval(
                "q2",
                ("edit", "edit"),
                "Tidy up",
                json!({ "path": "b.rs", "edits": edits }),
            ),
            approval(
                "q3",
                ("patch", "edit"),
                "",
                json!({ "patch": patch, "content": "z" }),
            ),
            approval("q4", ("Wipe", "other"), "Wipe", json!("everything")),
        ],
    );
    let agy = json!({ "Path": "src/lib.rs", "Target": "fn a", "Replacement": "fn b" });
    let other = FakeSteady::new();
    let agy = open_log(&other, [approval("q", ("edit_file", "edit"), "", agy)]);
    for text in ["src/lib.rs", "- fn a", "+ fn b"] {
        assert_shows(&agy, text);
    }
    assert_hides(&agy, "Target");
    for text in [
        "$ ls",
        "cmd: rm -r",
        "Tidy up",
        "b.rs",
        "- x",
        "+ y",
        "\"all\":true",
    ] {
        assert_shows(&driver, text);
    }
    for text in [
        "│ --- a.lua",
        "│ - -- old",
        "│ + ++ new",
        "content: z",
        "│ everything",
    ] {
        assert_shows(&driver, text);
    }
}

#[test]
fn an_edit_says_when_only_one_text_ends_with_a_newline() {
    let note = "\\ No newline at the end";
    let steady = FakeSteady::new();
    let edits = json!([
        { "old_string": "a", "new_string": "b" },
        { "old_string": "# c\n", "new_string": "# c" },
    ]);
    let same = json!([
        { "old_string": "k", "new_string": "l" },
        { "old_string": "same", "new_string": "same" },
    ]);
    let edit = |path: &str, old: &str, new: &str| json!({ "file_path": path, "old_string": old, "new_string": new });
    let mut driver = open_log(
        &steady,
        [
            approval(
                "q1",
                ("Edit", "edit"),
                "",
                edit("one.rs", "x = 1 # c\n", "x = 2 # c"),
            ),
            approval(
                "q2",
                ("MultiEdit", "edit"),
                "",
                json!({ "file_path": "two.rs", "edits": edits }),
            ),
            approval(
                "q3",
                ("MultiEdit", "edit"),
                "",
                json!({ "file_path": "three.rs", "edits": same }),
            ),
            approval("q4", ("Edit", "edit"), "", edit("four.rs", "p", "q")),
            approval("q5", ("Edit", "edit"), "", edit("five.rs", "", "r\ns")),
        ],
    );
    let shown = pages(&mut driver);
    let after = |path: &str, lines: &[&str]| {
        let from = shown.rsplit_once(path).expect("the card shows").1;
        let mut rows = from.lines().skip(1);
        for line in lines {
            let row = rows.next().unwrap_or_default();
            assert!(row.contains(line), "no {line:?} in {row:?} of:\n{shown}");
        }
    };
    after("one.rs", &["- x = 1 # c", "+ x = 2 # c", note]);
    after("two.rs", &["- a", "+ b", "⋮", "- # c", "+ # c", note]);
    after(
        "three.rs",
        &["- k", "+ l", "edits:", "\"new_string\":\"same\"}]"],
    );
    after("four.rs", &["- p", "+ q", "╰"]);
    after("five.rs", &["+ r", "+ s", note]);
}

#[test]
fn an_open_approval_hides_nothing_that_would_run() {
    let title = "\u{1b}]0;";
    let requests = [
        // A terminal takes all that follows an unterminated sequence for a part of it.
        (
            ("Bash", "command"),
            title,
            json!({ "command": "ls \u{1b}]0;\nrm -rf ~" }),
        ),
        (
            ("Bash", "command"),
            "",
            json!({ "command": "a \u{1b}]0;hidden one\u{7} b\r", "cwd": "\u{1b}Phidden two" }),
        ),
        (
            ("Bash", "command"),
            "\u{1b}_hidden three",
            json!({ "command": ["rm", "/tmp/a b", "it's"] }),
        ),
        (("exec", "command"), "exec", json!("\u{1b}^hidden four")),
        (
            ("Edit", "edit"),
            "",
            json!({ "file_path": "\u{1b}]hidden five", "old_string": "x", "new_string": "\u{1b}]hidden six" }),
        ),
        (
            ("odd\u{1b}]hidden seven", "other"),
            "",
            json!({ "\u{1b}]hidden eight": "a\u{202e}b" }),
        ),
    ];
    let steady = FakeSteady::new();
    let bodies = requests
        .into_iter()
        .enumerate()
        .map(|(at, (tool, title, input))| approval(&format!("q{at}"), tool, title, input));
    let mut driver = open_log(&steady, bodies.collect::<Vec<_>>());
    let shown = pages(&mut driver);
    for text in [
        "$ ls ␛]0;",
        "rm -rf ~",
        "␛]0;hidden one␇ b␍",
        "cwd: ␛Phidden two",
        "␛_hidden three",
        "$ rm '/tmp/a b' 'it'\\''s'",
        "$ ␛^hidden four",
        "␛]hidden five",
        "+ ␛]hidden six",
        "odd␛]hidden seven",
        "␛]hidden eight: a\\u{202e}b",
    ] {
        assert!(shown.contains(text), "no {text:?} in:\n{shown}");
    }
}

#[test]
fn an_added_line_that_starts_with_pluses_is_no_header() {
    let steady = FakeSteady::new();
    let patch = "*** Begin Patch\n*** Add File: a.c\n+int i;\n+++i;\n*** End Patch";
    let patch = call(
        "e1",
        ("apply_patch", "edit"),
        "apply_patch",
        json!(patch),
        "completed",
    );
    let mut driver = open_log(&steady, [patch]);
    driver.save_config("conversation.tools = 'list'");
    assert_shows(&driver, "apply_patch +2");
    open_from_the_end(&mut driver, 1);
    assert_shows(&driver, "│ + ++i;");
}

#[test]
fn an_answered_request_says_how() {
    let steady = FakeSteady::new();
    let ask = |id| approval(id, ("Bash", "command"), "ls", json!({ "command": "ls" }));
    let picked = json!({
        "type": "answered",
        "answers": [
            { "prompt_id": "1", "choices": ["a", "b"] },
            { "prompt_id": "2", "choices": [], "other": "stead-keep" },
        ],
    });
    let skipped = json!({
        "type": "answered",
        "answers": [{ "prompt_id": "1", "choices": ["b"] }],
    });
    let mut driver = open_log(
        &steady,
        [
            started(),
            ask("q1"),
            decide("q1", "allow_once"),
            ask("q2"),
            decide("q2", "allow_always"),
            ask("q3"),
            decide("q3", "deny"),
            ask("q4"),
            decide("q4", "cancelled"),
            question("q5"),
            resolve("q5", json!({ "answer": picked })),
            question("q6"),
            resolve("q6", json!({ "answer": skipped, "thread_id": "other" })),
            question("q7"),
            resolve("q7", json!({ "answer": { "type": "dismissed" } })),
            question("q8"),
            resolve("q8", json!({ "answer": { "type": "later" } })),
        ],
    );
    assert_pages!(driver, "answered_requests");
}

fn todo(text: &str, status: &str) -> Value {
    json!({ "text": text, "status": status })
}

fn a_plan(id: &str) -> Value {
    text(
        id,
        "plan",
        "# Fix the build\n\n1. Read the *error*\n2. Fix it",
    )
}

#[test]
fn plans_and_todos_show_on_cards() {
    let steady = FakeSteady::new();
    let todos = [
        todo("Read the error", "completed"),
        todo(
            "Fix it, and make sure that it doesn't come back with the next release",
            "in_progress",
        ),
        todo("Run the tests", "pending"),
    ];
    let mut driver = open_log(
        &steady,
        [
            started(),
            a_plan("p1"),
            create("t1", json!({ "type": "todo_list", "todos": todos })),
            completed("f1"),
        ],
    );
    assert_pages!(driver, "plan_and_todos");
}

#[test]
fn a_proposed_plan_can_be_implemented() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([
        user("m1", "Plan it"),
        started(),
        set_turn("m1"),
        a_plan("p1"),
    ]);
    let mut driver = open(&steady);
    // The agent may still be changing it.
    assert_shows(&driver, "─ Plan ─");
    assert_hides(&driver, "Implement");
    log.stream(&mut driver, [completed("f1")]);
    assert_shows(&driver, "Space y Implement");

    // What is being written stays, and is no part of the message.
    type_text(&mut driver, "Later");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.wait_for(is_response);
    driver.key(KeyCode::Char(' '));
    driver.key(KeyCode::Char('y'));
    assert_hides(&driver, "Implement ─");
    driver.wait_for(is_response);
    let implement = send("Implement the plan.");
    let draft = RequestBody::ThreadSetDraft {
        thread_id: ThreadId::new(THREAD),
        text: Some("Later".to_owned()),
        attachments: None,
    };
    assert_eq!(asked(&steady)[1..], [draft.clone(), implement.clone()]);
    assert_shows(&driver, "› Later");

    // Once anything was said, the plan isn't the last word any more.
    log.stream(
        &mut driver,
        [
            user("m2", "Implement the plan."),
            create("s2", json!({ "type": "turn_started" })),
            set_turn("m2"),
            completed("f2"),
        ],
    );
    assert_hides(&driver, "Space y");
    driver.key(KeyCode::Char(' '));
    driver.key(KeyCode::Char('y'));
    assert_shows(&driver, "There is no plan to implement");

    log.stream(
        &mut driver,
        [
            create("s3", json!({ "type": "turn_started" })),
            a_plan("p2"),
            completed("f3"),
        ],
    );
    // The rest of the card is only text.
    click_on(&mut driver, "─ Plan ─");
    assert_eq!(asked(&steady).len(), 3);
    click_on(&mut driver, "y Implement");
    driver.wait_for(is_response);
    assert_eq!(asked(&steady)[1..], [draft, implement.clone(), implement]);
}

#[test]
fn only_a_plan_that_was_not_carried_out_yet_can_be_implemented() {
    let ask = || approval("q1", ("ExitPlanMode", "other"), "ExitPlanMode", json!({}));
    let logs = [
        (vec![a_plan("p1"), ask(), decide("q1", "deny")], true),
        (vec![a_plan("p1"), ask(), decide("q1", "allow_once")], false),
        // With full access, nobody is asked.
        (
            vec![a_plan("p1"), tool("t1", "cargo build", "completed")],
            false,
        ),
    ];
    for (bodies, can_be) in logs {
        let steady = FakeSteady::new();
        let driver = open_log(&steady, bodies);
        assert_eq!(driver.screen().contains("Space y Implement"), can_be);
    }
}

#[test]
fn a_plan_that_a_rewind_or_a_subagent_left_cannot_be_implemented() {
    let left = patch("p1", json!({ "type": "mark_rewound", "rewind_id": "w1" }));
    let of_a_subagent = with(a_plan("p1"), "scope", json!("helper"));
    for bodies in [vec![a_plan("p1"), left], vec![of_a_subagent]] {
        let steady = FakeSteady::new();
        let driver = open_log(&steady, bodies);
        assert_shows(&driver, "connected · idle");
        assert_shows(&driver, "─ Plan ─");
        assert_hides(&driver, "Implement");
    }
}

#[test]
fn the_kinds_of_the_protocols_fixture_all_show() {
    let steady = FakeSteady::new();
    let other = "01KCRT0000THREAD0000000002";
    let mut driver = open_fixture(&steady, "fold/item_kinds", other);
    assert_pages!(driver, "item_kinds");
}

#[test]
fn what_a_rewind_left_behind_is_struck_through() {
    let steady = FakeSteady::new();
    let mut driver = open_fixture(&steady, "fold/rewind", "other");
    let rewound = Modifier::DIM | Modifier::CROSSED_OUT;
    assert!(has(&driver, "Now delete it", rewound));
    for text in ["Rewind: ", "Keep it"] {
        assert!(!has(&driver, text, Modifier::CROSSED_OUT), "{text}");
    }
    assert_pages!(driver, "rewind");

    let steady = FakeSteady::new();
    let mark = |id| patch(id, json!({ "type": "mark_rewound", "rewind_id": "w1" }));
    let mut driver = open_log(
        &steady,
        [
            user("m1", "Question"),
            text("a1", "assistant_message", "A **reply** with `code`"),
            tool("t1", "cargo test", "completed"),
            create(
                "w",
                json!({ "type": "rewind", "rewind_id": "w1", "target_item_id": "m0" }),
            ),
            mark("m1"),
            mark("a1"),
            mark("t1"),
        ],
    );
    driver.save_config("conversation.tools = 'list'");
    for text in ["Question", "A ", "reply", "code", "cargo test"] {
        assert!(has(&driver, text, rewound), "{text}");
    }
    assert!(!has(&driver, "╭", Modifier::CROSSED_OUT));
}

#[test]
fn items_say_where_they_came_from() {
    let steady = FakeSteady::new();
    let from = |origin: &str, body| with(body, "origin", json!(origin));
    let mut driver = open_log(
        &steady,
        [
            from("migrated", user("m1", "From an old session")),
            from("migrated", text("a1", "assistant_message", "One.\n\nTwo.")),
            from("migrated", tool("t1", "ls", "completed")),
            create("c1", json!({ "type": "external_catch_up" })),
            from("external", tool("t2", "cargo test", "completed")),
            from("external", tool("t3", "cargo build", "completed")),
            read(user("m2", "From here")),
        ],
    );
    assert_pages!(driver, "origins");
}

#[test]
fn dividers_and_notices_say_what_happened() {
    let steady = FakeSteady::new();
    let handoff = |id: &str, reason: &str| {
        let kind = json!({
            "type": "handoff",
            "to_session_index": 1,
            "reason": reason,
            "digest_tokens": 3120,
        });
        create(id, kind)
    };
    let profile = |id: &str, switch: &str| {
        let kind = json!({
            "type": "profile_changed",
            "from_profile": "claude",
            "to_profile": "claude-work",
            "switch": switch,
        });
        create(id, kind)
    };
    let notice = |id: &str, level: &str, text: &str| {
        create(
            id,
            json!({ "type": "notice", "level": level, "text": text }),
        )
    };
    let mut driver = open_log(
        &steady,
        [
            profile("d1", "native"),
            profile("d2", "handoff"),
            handoff("d3", "profile_switch"),
            handoff("d4", "fork"),
            handoff("d5", "rewind"),
            handoff("d6", "recovery"),
            create("d7", json!({ "type": "fresh_session" })),
            create("d8", json!({ "type": "external_catch_up" })),
            create(
                "d9",
                json!({ "type": "context_usage", "used_tokens": 1, "window_tokens": 2 }),
            ),
            notice(
                "n1",
                "info",
                "Claude 9.9 is newer than the versions Stead was tested with, so some things may look different.",
            ),
            notice("n2", "warning", "Couldn't fetch origin/main."),
            notice("n3", "error", "The Worktree is gone."),
        ],
    );
    assert_eq!(style_of(&driver, "Couldn't").fg, Some(Color::Yellow));
    assert_eq!(style_of(&driver, "The Worktree").fg, Some(Color::Red));
    assert_pages!(driver, "dividers_and_notices");
}

#[test]
fn a_turns_changes_open_the_diff_and_a_link_opens_its_thread() {
    let steady = FakeSteady::new();
    let diff = json!({ "type": "turn_diff", "start_ref": "a", "end_ref": "b" });
    let gone = json!({ "type": "thread_link", "thread_id": "gone", "relation": "delegated" });
    let origin =
        json!({ "type": "fork_origin", "parent_thread_id": "other", "parent_item_id": "i" });
    let mut driver = open_log(
        &steady,
        [create("o1", origin), create("l1", gone), create("d1", diff)],
    );
    steady.append_thread_log(&ThreadId::new("other"), []);
    click_on(&mut driver, "Changes of this Turn");
    assert_shows(&driver, "Esc closes");
    // It stays open.
    click_on(&mut driver, "Changes of this Turn");
    assert_shows(&driver, "Esc closes");

    // The Thread it delegated to isn't here any more.
    assert!(has(&driver, "Review the diff", Modifier::UNDERLINED));
    let gone = "a Thread that isn't here";
    assert!(!has(&driver, gone, Modifier::UNDERLINED));
    let subscriptions = |steady: &FakeSteady| {
        let requests = steady.requests().into_iter();
        requests
            .filter(|it| matches!(it.body, RequestBody::Subscribe { .. }))
            .count()
    };
    let before = subscriptions(&steady);
    click_on(&mut driver, gone);
    assert_eq!(subscriptions(&steady), before);
    click_on(&mut driver, "Forked from");
    driver.wait_for(is_snapshot);
    assert_shows(&driver, "/ Review the diff ");
}

#[test]
fn the_card_of_a_subagent_links_what_it_fetches_as_a_whole() {
    let steady = FakeSteady::new();
    // Half-width brackets take one column each.
    let url = "https://a.dev/｢x｣";
    let helper = json!({
        "type": "subagent_started",
        "subagent_id": "s",
        "description": "Help",
        "harness_ids": [],
        "status": "in_progress",
    });
    let input = json!({ "url": url });
    let fetch = call("t1", ("WebFetch", "read"), url, input, "in_progress");
    let fetch = with(fetch, "scope", json!("s"));
    let mut driver = open_log(&steady, [started(), create("h1", helper), fetch]);
    driver.save_config("conversation.subagents = 'cards'");
    let link = (
        url.to_owned(),
        "https://a.dev/%EF%BD%A2x%EF%BD%A3".to_owned(),
    );
    assert!(driver.links().contains(&link), "{:?}", driver.links());
}

#[test]
fn a_setting_clicked_over_the_conversation_stays_on_its_line_and_opens_on_a_second_click() {
    let steady = FakeSteady::new();
    let mut driver = open_log(&steady, []);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char(' '));
    driver.key(KeyCode::Char('a'));
    // The last of its settings that shows, under the first one's detail.
    let at = find(&driver, "motion");

    click_on(&mut driver, "motion");
    assert_eq!(find(&driver, "motion"), at);
    click_on(&mut driver, "motion");
    assert_shows(&driver, "Enter saves");
}

/// Minimal PNG header bytes carrying `width` and `height` so `imagesize` reads them without a
/// full encoder dependency in tests.
fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::from(&b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..]);
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

fn answer_with_attachments(
    steady: &FakeSteady,
    cwd: &str,
    id: &str,
    paths: Vec<(&'static str, Result<&'static str, &'static str>)>,
) {
    let threads = vec![a_thread(id, cwd, Some("Fix the build"))];
    steady.respond_with(move |body, _| match body {
        RequestBody::ThreadList => Some(Outcome::Result(ResponseBody::ThreadList {
            threads: threads.clone(),
        })),
        RequestBody::AttachmentPath { content_ref } => {
            let entry = paths
                .iter()
                .find(|(key, _)| *key == content_ref.as_str())
                .map(|(_, result)| *result)?;
            Some(match entry {
                Ok(path) => Outcome::Result(ResponseBody::AttachmentPath {
                    path: path.to_owned(),
                }),
                Err(message) => Outcome::Error(RequestError {
                    code: ErrorCode::UnknownAttachment,
                    message: message.to_owned(),
                    details: None,
                }),
            })
        }
        _ => None,
    });
}

fn wait_for_response(driver: &mut AppDriver<SteadTui>) {
    driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));
}

#[test]
fn sent_message_attachments_open_by_click_enter_and_picker() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut message = user("m1", "Check these");
    message["item"]["attachments"] = json!([
        {
            "type": "content",
            "content_ref": "img-ref",
            "name": "screenshot.png",
            "media_type": "image/png",
            "size": 348_160,
            "dimensions": { "width": 1512, "height": 982 },
        },
        {
            "type": "content",
            "content_ref": "pdf-ref",
            "name": "report.pdf",
            "media_type": "application/pdf",
            "size": 51_200,
        },
        {
            "type": "content",
            "content_ref": "gone-ref",
            "name": "old.png",
            "media_type": "image/png",
            "size": 1024,
        },
        { "type": "path", "path": "/work/notes.txt" },
    ]);
    log.append([read(message)]);
    answer_with_attachments(
        &steady,
        CWD,
        THREAD,
        vec![
            ("img-ref", Ok("/data/blobs/abc.png")),
            ("pdf-ref", Ok("/data/blobs/report.pdf")),
            ("gone-ref", Err("the Attachment file is gone")),
        ],
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);

    assert_shows(&driver, "Image 1 · PNG · 1512×982 · 340 KB");
    assert_shows(&driver, "report.pdf · PDF · 50 KB");
    assert_shows(&driver, "Image 2 · PNG · 1 KB");
    assert_shows(&driver, "/work/notes.txt");
    assert!(has(&driver, "Image 1", Modifier::UNDERLINED));

    // Clicking a stored image asks Steady for its path and opens it.
    click_on(&mut driver, "Image 1 · PNG · 1512×982 · 340 KB");
    wait_for_response(&mut driver);
    assert_eq!(
        driver.opened_paths(),
        [PathBuf::from("/data/blobs/abc.png")]
    );

    // Clicking a path attachment opens it directly without asking Steady.
    let before = steady.requests().len();
    click_on(&mut driver, "/work/notes.txt");
    assert_eq!(steady.requests().len(), before);
    assert_eq!(
        driver.opened_paths(),
        [
            PathBuf::from("/data/blobs/abc.png"),
            PathBuf::from("/work/notes.txt")
        ]
    );

    // Enter on a message with multiple attachments opens the picker so each can be reached.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Open file");
    assert_shows(&driver, "report.pdf · PDF · 50 KB");
    assert_app_snapshots!(driver, "open_file_picker");
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Enter);
    wait_for_response(&mut driver);
    assert_eq!(
        driver.opened_paths(),
        [
            PathBuf::from("/data/blobs/abc.png"),
            PathBuf::from("/work/notes.txt"),
            PathBuf::from("/data/blobs/report.pdf"),
        ]
    );

    // UnknownAttachment reports an error instead of opening anything.
    driver.open_file(FileTarget::Stored(ContentRef::new("gone-ref")));
    wait_for_response(&mut driver);
    assert_shows(&driver, "the Attachment file is gone");
    assert_eq!(driver.opened_paths().len(), 3);

    // A viewer spawn error reports a file error instead of a browser error.
    driver.lose_the_viewer("xdg-open missing");
    driver.open_file(FileTarget::Path(PathBuf::from("/work/notes.txt")));
    assert_shows(&driver, "The file can't be opened: xdg-open missing");

    // A message with a single attachment opens directly on Enter with no picker.
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut single = user("m1", "Solo");
    single["item"]["attachments"] = json!([{
        "type": "content",
        "content_ref": "solo-ref",
        "name": "solo.png",
        "media_type": "image/png",
        "size": 2048,
    }]);
    log.append([read(single)]);
    answer_with_attachments(
        &steady,
        CWD,
        THREAD,
        vec![("solo-ref", Ok("/data/solo.png"))],
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    wait_for_response(&mut driver);
    assert_hides(&driver, "Enter opens · Esc closes");
    assert_eq!(driver.opened_paths(), [PathBuf::from("/data/solo.png")]);
}

#[test]
fn tool_call_images_show_inside_output_and_open() {
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut screenshot = call(
        "t1",
        ("mcp__browser__screenshot", "mcp"),
        "mcp__browser__screenshot",
        json!({}),
        "completed",
    );
    screenshot["item"]["output"] = json!("");
    screenshot["item"]["attachments"] = json!([
        {
            "type": "content",
            "content_ref": "tool-img-1",
            "name": "image.png",
            "media_type": "image/png",
            "size": 348_160,
            "dimensions": { "width": 1512, "height": 982 },
        },
        {
            "type": "left_out",
            "media_type": "image/png",
            "size": MAX_ATTACHMENT_LEN as u64 + 1024 * 1024,
        },
        {
            "type": "left_out",
            "media_type": "image/png",
            "size": 409_600,
        },
    ]);
    log.append([started(), screenshot]);
    answer_with_attachments(
        &steady,
        CWD,
        THREAD,
        vec![("tool-img-1", Ok("/data/blobs/tool-img-1.png"))],
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver.save_config("conversation.tools = 'list'");
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Char('G'));

    // Collapsed call stays one row until opened.
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Image 1 · PNG · 1512×982 · 340 KB");
    assert_shows(&driver, "Image 2 · PNG · 11 MB · not stored (over 10 MiB)");
    assert_shows(&driver, "Image 3 · PNG · 400 KB · not stored");
    assert_hides(&driver, "Image 3 · PNG · 400 KB · not stored (over 10 MiB)");
    assert_hides(&driver, "No output");
    assert_hides(&driver, "image.png");
    assert_pages!(driver, "tool_images");

    // Clicking the stored image requests its path and opens it.
    click_on(&mut driver, "Image 1 · PNG · 1512×982 · 340 KB");
    wait_for_response(&mut driver);
    assert_eq!(
        driver.opened_paths(),
        [PathBuf::from("/data/blobs/tool-img-1.png")]
    );

    // Clicking a left-out image does nothing.
    let before = steady.requests().len();
    click_on(&mut driver, "Image 2 · PNG · 11 MB");
    assert_eq!(steady.requests().len(), before);

    // Enter on the open call with one stored image opens it directly.
    driver.key(KeyCode::Enter);
    wait_for_response(&mut driver);
    assert_eq!(
        driver.opened_paths(),
        [
            PathBuf::from("/data/blobs/tool-img-1.png"),
            PathBuf::from("/data/blobs/tool-img-1.png"),
        ]
    );

    // Clicking the call's header row still folds it instead of opening the image.
    click_on(&mut driver, "browser · screenshot");
    assert_hides(&driver, "Image 1 · PNG · 1512×982 · 340 KB");
    assert_eq!(driver.opened_paths().len(), 2);
}

#[test]
fn markdown_local_images_read_in_place_and_urls_stay_links() {
    let scratch = Scratch::new("md-images");
    let out = scratch.root.join("out");
    fs::create_dir_all(&out).unwrap();
    let chart = out.join("chart.png");
    let bytes = png_header(320, 200);
    let size = bytes.len();
    fs::write(&chart, &bytes).unwrap();
    let cwd = scratch.root.to_str().unwrap();

    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let reply = "Here is the output:\n\n\
                 ![chart](out/chart.png)\n\n\
                 ![missing chart](out/missing.png)\n\n\
                 ![remote](https://example.com/pic.png)\n\n\
                 [![badge](out/badge.png)](https://example.com/ci)";
    log.append([text("a1", "assistant_message", reply)]);
    answer(&steady, vec![a_thread(THREAD, cwd, Some("Charts"))]);
    let mut driver = AppDriver::new(SteadTui::new(cwd), steady.client());
    driver.wait_for(is_snapshot);

    let expected_chart = format!("chart · PNG · 320×200 · {size} B");
    assert_shows(&driver, &expected_chart);
    assert_shows(&driver, "missing chart · missing (out/missing.png)");
    assert!(
        driver.links().contains(&(
            "remote".to_owned(),
            "https://example.com/pic.png".to_owned()
        )),
        "{:?}",
        driver.links()
    );
    assert!(
        driver
            .links()
            .contains(&("badge".to_owned(), "https://example.com/ci".to_owned())),
        "{:?}",
        driver.links()
    );
    assert_pages!(driver, "markdown_images");

    // Opening reads the file where it is, with no AttachmentPath request and no copy.
    let before = steady.requests().len();
    click_on(&mut driver, &expected_chart);
    assert_eq!(steady.requests().len(), before);
    assert_eq!(driver.opened_paths(), std::slice::from_ref(&chart));

    // Enter on the assistant message opens the one found local image directly.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    assert_eq!(steady.requests().len(), before);
    assert_eq!(driver.opened_paths(), [chart.clone(), chart]);
}

#[test]
fn opening_over_ssh_copies_path_and_announces_it() {
    // Snapshot with the fixed CWD so no temp-dir PID appears in the header bar.
    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    let mut message = user("m1", "Look");
    message["item"]["attachments"] = json!([{
        "type": "content",
        "content_ref": "img-ref",
        "name": "shot.png",
        "media_type": "image/png",
        "size": 1024,
    }]);
    log.append([read(message)]);
    answer_with_attachments(
        &steady,
        CWD,
        THREAD,
        vec![("img-ref", Ok("/remote/blobs/shot.png"))],
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD).over_ssh(), steady.client());
    driver.wait_for(is_snapshot);

    click_on(&mut driver, "Image 1 · PNG · 1 KB");
    wait_for_response(&mut driver);
    assert!(driver.opened_paths().is_empty());
    assert_eq!(driver.copied(), ["/remote/blobs/shot.png"]);
    assert_shows(&driver, "Over SSH, copied /remote/blobs/shot.png");
    assert_app_snapshots!(driver, "ssh_copy_notice");

    // Local markdown images also copy their path instead of opening over SSH.
    let scratch = Scratch::new("ssh-images");
    let chart = scratch.root.join("chart.png");
    fs::write(&chart, png_header(100, 50)).unwrap();
    let cwd = scratch.root.to_str().unwrap();

    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([text("a1", "assistant_message", "![chart](chart.png)")]);
    answer(&steady, vec![a_thread(THREAD, cwd, Some("Look"))]);
    let mut driver = AppDriver::new(SteadTui::new(cwd).over_ssh(), steady.client());
    driver.wait_for(is_snapshot);

    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Enter);
    assert!(driver.opened_paths().is_empty());
    let expected = chart.to_string_lossy().into_owned();
    assert_eq!(driver.copied(), [expected.as_str()]);
    assert_shows(&driver, "Over SSH, copied ");
}

#[test]
fn relative_attachment_path_resolves_against_thread_cwd() {
    let launch_cwd = "/work/repo";
    let thread_cwd = "/work/repo-wt-1";
    let setup = |attachments: Value| {
        let steady = FakeSteady::new();
        steady.upsert_index_record(
            "project",
            "repo",
            json!({ "path": launch_cwd, "title": "repo" }),
        );
        steady.upsert_index_record(
            "thread",
            THREAD,
            json!({
                "cwd": thread_cwd,
                "title": "Work",
                "profile": "claude",
                "project_id": "repo",
                "updated_at": "2026-12-24T11:00:00.000Z",
            }),
        );
        let mut log = Log::new(&steady);
        let mut message = user("m1", "Files");
        message["item"]["attachments"] = attachments;
        log.append([read(message)]);
        steady
    };

    let steady = setup(json!([
        { "type": "path", "path": "docs/diagram.png" },
        { "type": "path", "path": "ssh://host" },
    ]));
    let mut driver = AppDriver::new(SteadTui::new(launch_cwd), steady.client());
    driver.wait_for(is_snapshot);

    // Bubble keeps the original relative display text.
    assert_shows(&driver, "docs/diagram.png");
    assert_shows(&driver, "ssh://host");

    click_on(&mut driver, "docs/diagram.png");
    click_on(&mut driver, "ssh://host");
    driver.open_file(FileTarget::Path(PathBuf::from("rel.log")));
    assert_eq!(
        driver.opened_paths(),
        [
            PathBuf::from("/work/repo-wt-1/docs/diagram.png"),
            PathBuf::from("/work/repo-wt-1/ssh://host"),
            PathBuf::from("/work/repo-wt-1/rel.log"),
        ]
    );

    // Over SSH, copies the Thread-qualified path rather than the unresolved relative path.
    let steady = setup(json!([{ "type": "path", "path": "docs/diagram.png" }]));
    let mut driver = AppDriver::new(SteadTui::new(launch_cwd).over_ssh(), steady.client());
    driver.wait_for(is_snapshot);

    click_on(&mut driver, "docs/diagram.png");
    assert!(driver.opened_paths().is_empty());
    assert_eq!(driver.copied(), ["/work/repo-wt-1/docs/diagram.png"]);
    assert_shows(&driver, "Over SSH, copied /work/repo-wt-1/docs/diagram.png");
}

#[test]
fn streamed_reference_markdown_images_and_stale_cache_refresh() {
    let scratch = Scratch::new("stream-ref-img");
    let out = scratch.root.join("out");
    fs::create_dir_all(&out).unwrap();
    let chart = out.join("chart.png");
    let shot = scratch.root.join("2026-01-01T12:30:00.png");
    let shot_bytes = png_header(100, 50);
    fs::write(&shot, &shot_bytes).unwrap();
    let cwd = scratch.root.to_str().unwrap();

    let steady = FakeSteady::new();
    let mut log = Log::new(&steady);
    log.append([]);
    answer(&steady, vec![a_thread(THREAD, cwd, Some("Charts"))]);
    let mut driver = AppDriver::new(SteadTui::new(cwd), steady.client());
    driver.wait_for(is_snapshot);

    // Turn 1: reference-style image with definition on the last line and no trailing newline.
    let append = |id: &str, chunk: &str| patch(id, json!({ "type": "append_text", "text": chunk }));
    log.stream(
        &mut driver,
        [
            started(),
            text("a1", "assistant_message", ""),
            append("a1", "![chart][c]\n\n"),
            append("a1", "[c]: out/chart.png"),
            completed("f1"),
        ],
    );
    assert_shows(&driver, "chart · missing (out/chart.png)");

    // Turn 2: create the file, stream a reference image ending in `\n` (no `)`).
    let bytes = png_header(320, 200);
    let size = bytes.len();
    fs::write(&chart, &bytes).unwrap();
    log.stream(
        &mut driver,
        [
            text("a2", "assistant_message", ""),
            append("a2", "![chart][c]\n\n[c]: out/chart.png\n"),
        ],
    );
    assert_shows(&driver, &format!("chart · PNG · 320×200 · {size} B"));

    // Turn 3: overwrite the file with new dimensions and reference it in a new message, plus a
    // digit-leading colon timestamp filename.
    let updated = png_header(640, 480);
    let updated_size = updated.len();
    fs::write(&chart, &updated).unwrap();
    log.stream(
        &mut driver,
        [
            text("a3", "assistant_message", ""),
            append(
                "a3",
                "![chart](out/chart.png)\n\n![shot](2026-01-01T12:30:00.png)",
            ),
        ],
    );
    assert_shows(
        &driver,
        &format!("chart · PNG · 640×480 · {updated_size} B"),
    );
    let expected_shot = format!("shot · PNG · 100×50 · {} B", shot_bytes.len());
    assert_shows(&driver, &expected_shot);

    // Clicking the timestamp filename opens it as a local file.
    click_on(&mut driver, &expected_shot);
    assert_eq!(driver.opened_paths(), [shot]);
}
