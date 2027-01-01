//! The Needs you View, against the scripted fake Steady: what it lists, and what opening a row
//! does.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{
    Log, THREAD, asked, assert_hides, assert_shows, click_on, completed, create, find, is_snapshot,
    started, text, user,
};
use common::terminal_pane::is_change;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Size;
use serde_json::{Value, json};
use stead_cli::config::{ClientState, ProjectKey, View};
use stead_client::ClientEvent;
use stead_protocol::request::RequestBody;
use stead_protocol::terminal::{TerminalOnExit, TerminalOpen};

type Driver = AppDriver<SteadTui>;

/// Where `stead` starts, which is in no Project.
const ELSEWHERE: &str = "/tmp";

const SETTINGS_FILE: &str = "/home/me/.config/stead/steady.toml";

fn is_index(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. })
}

/// A Project with one Thread, "Cut the first release", whose log is empty.
fn a_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    let project = json!({ "path": "/work/stead", "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    let thread = json!({
        "cwd": "/work/stead",
        "title": "Cut the first release",
        "profile": "claude",
        "harness": "claude",
        "state": "waiting_on_user",
        "project_id": "stead",
        "updated_at": "2026-12-24T10:00:00.000Z",
    });
    steady.upsert_index_record("thread", THREAD, thread);
    steady
}

/// Adds a Needs you record that has waited since `hour` on 24 December, which it is noon of.
/// `more` goes over the rest of the record.
fn add_record(steady: &FakeSteady, key: &str, kind: &str, title: &str, hour: &str, more: Value) {
    let mut record = json!({
        "kind": kind,
        "title": title,
        "created_at": format!("2026-12-24T{hour}:00:00.000Z"),
    });
    let fields = more.as_object().unwrap().clone();
    record.as_object_mut().unwrap().extend(fields);
    steady.upsert_index_record("needs_you", key, record);
}

/// One of each kind: the approval `push` and the question `db` of the Thread, and a refused
/// settings file.
fn a_waiting_steady() -> FakeSteady {
    let steady = a_steady();
    add_record(
        &steady,
        "push",
        "approval",
        "Run `git push --tags`?",
        "10",
        json!({ "thread_id": THREAD, "summary": "Publishes the release tags" }),
    );
    add_record(
        &steady,
        "db",
        "question",
        "Database",
        "11",
        json!({ "thread_id": THREAD, "summary": "Which databases should the tests use?" }),
    );
    add_record(
        &steady,
        "settings_error",
        "settings_error",
        "steady.toml was refused",
        "09",
        json!({
            "file": SETTINGS_FILE,
            "line": 3,
            "summary": "line 3: unknown field `colour`",
        }),
    );
    steady
}

/// The TUI on the Needs you View.
fn start(steady: &FakeSteady) -> Driver {
    let state = ClientState {
        last_views: [(ProjectKey::All, View::NeedsYou)].into(),
        ..ClientState::default()
    };
    let tui = SteadTui::on_device(ELSEWHERE, state);
    let mut driver = AppDriver::new(tui, steady.client());
    driver.wait_for(is_index);
    driver.tick();
    driver
}

#[test]
fn records_of_each_kind_are_grouped_and_say_which_environment_they_are_of() {
    let steady = a_waiting_steady();
    let mut driver = start(&steady);
    assert_shows(&driver, "local · 2h");
    assert_app_snapshots!(driver, "grouped");
    // A record that doesn't say since when has its chip all the same.
    let kind = json!({ "kind": "question", "title": "Since when?" });
    steady.upsert_index_record("needs_you", "when", kind);
    driver.wait_for(is_change);
    let row = find(&driver, "Since when?").y;
    let screen = driver.screen();
    let row = screen.lines().nth(row.into()).unwrap();
    assert!(row.contains(" local "), "{row}");
}

/// The line with the sidebar's Needs you entry, and the bottom bar.
fn counts(driver: &Driver) -> (String, String) {
    let screen = driver.screen();
    let entry = screen.lines().find(|line| line.contains("◆ Needs you"));
    let bar = screen.lines().last();
    (entry.unwrap().to_owned(), bar.unwrap().to_owned())
}

#[test]
fn the_counts_follow_the_index_down_to_the_empty_view() {
    let steady = a_waiting_steady();
    let mut driver = start(&steady);
    let (entry, bar) = counts(&driver);
    assert!(entry.contains("Needs you                   3 │"), "{entry}");
    assert!(bar.contains("◆ 3  F1 keys"), "{bar}");

    add_record(&steady, "more", "question", "Another one", "11", json!({}));
    driver.wait_for(is_change);
    let (entry, bar) = counts(&driver);
    assert!(entry.contains("Needs you                   4 │"), "{entry}");
    assert!(bar.contains("◆ 4  F1 keys"), "{bar}");

    for key in ["push", "db", "settings_error", "more"] {
        steady.delete_index_record("needs_you", key);
        driver.wait_for(is_change);
    }
    assert_shows(&driver, "Nothing needs you.");
    let (entry, bar) = counts(&driver);
    assert!(entry.contains("Needs you                   0 │"), "{entry}");
    assert!(!bar.contains('◆'), "{bar}");
    assert_app_snapshots!(driver, "empty");
}

/// The approval request `push` for a `git push --tags`, and the question `db`.
fn requests() -> [Value; 2] {
    let approval = json!({
        "type": "approval_request",
        "request_id": "req-push",
        "tool_name": "Bash",
        "tool_kind": "command",
        "input": { "command": "git push --tags" },
        "title": "git push --tags",
        "can_always_allow": true,
    });
    let question = json!({
        "type": "question",
        "request_id": "req-db",
        "prompts": [{
            "id": "1",
            "header": "Database",
            "text": "Which databases should the tests use?",
            "choices": [{ "id": "a", "label": "SQLite", "description": "" }],
            "multi_select": false,
            "free_text": false,
            "required": true,
        }],
    });
    [create("push", approval), create("db", question)]
}

/// Lines of a reply, the `number`th of which is its own item.
fn replies(numbers: std::ops::RangeInclusive<usize>) -> impl Iterator<Item = Value> {
    numbers.map(|number| {
        let said = format!("reply {number:03}");
        text(&format!("r{number:03}"), "assistant_message", &said)
    })
}

/// The text of the conversation block marked by the `█` cursor gutter.
fn at_cursor(driver: &mut Driver) -> String {
    driver
        .screen()
        .lines()
        .filter_map(|line| line.split_once('█').map(|(_, rest)| rest))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether nothing was asked of Steady but what showing a View asks.
fn answered_nothing(steady: &FakeSteady) -> bool {
    asked(steady).iter().all(|request| {
        matches!(
            request,
            RequestBody::ViewActivity { .. }
                | RequestBody::ViewClose { .. }
                | RequestBody::ThreadMarkRead { .. }
                | RequestBody::Unsubscribe { .. }
                | RequestBody::SettingsSchema
                | RequestBody::SettingsText
        )
    })
}

#[test]
fn opening_an_approval_or_a_question_puts_the_cursor_on_it_in_its_thread() {
    let steady = a_waiting_steady();
    let mut log = Log::new(&steady);
    log.append([user("m1", "Release it"), started()]);
    log.append(requests());
    log.append(replies(1..=1));
    let mut driver = start(&steady);

    driver.key(KeyCode::Enter);
    driver.wait_for(is_snapshot);
    assert_shows(&driver, "stead / Cut the first release");
    assert_app_snapshots!(driver, "jumped");
    // The request has the focus, not the composer or the reply after it.
    assert!(at_cursor(&mut driver).contains("git push --tags"));
    assert!(answered_nothing(&steady), "{:?}", asked(&steady));

    // The question, by two clicks.
    click_on(&mut driver, "◆ Needs you");
    click_on(&mut driver, "◆ Database");
    click_on(&mut driver, "◆ Database");
    driver.wait_for(is_snapshot);
    assert!(at_cursor(&mut driver).contains("Which databases"));
    assert!(answered_nothing(&steady), "{:?}", asked(&steady));
}

#[test]
fn a_request_from_before_what_the_thread_opens_with_is_loaded_and_focused() {
    let steady = a_waiting_steady();
    let mut log = Log::new(&steady);
    log.append([user("m1", "Release it"), started()]);
    log.append(replies(1..=10));
    log.append(requests());
    log.append(replies(11..=300));
    let mut driver = start(&steady);

    driver.key(KeyCode::Enter);
    driver.wait_for(is_snapshot);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogPage { .. }));
    assert_shows(&driver, "git push --tags");
    assert!(at_cursor(&mut driver).contains("git push --tags"));
}

#[test]
fn a_request_that_is_not_in_the_log_is_said_to_be_gone() {
    let steady = a_waiting_steady();
    let mut log = Log::new(&steady);
    log.append([user("m1", "Release it"), started(), completed("done")]);
    let mut driver = start(&steady);

    driver.key(KeyCode::Enter);
    driver.wait_for(is_snapshot);
    assert_shows(&driver, "The request isn't in the conversation");
    assert_hides(&driver, "Nothing needs you.");
}

#[test]
fn going_on_to_something_else_is_not_undone_when_the_request_arrives() {
    let steady = a_waiting_steady();
    let mut log = Log::new(&steady);
    log.append([user("m1", "Release it"), started()]);
    log.append(requests());
    log.append(replies(1..=300));
    let mut driver = start(&steady);

    driver.key(KeyCode::Enter);
    driver.wait_for(is_snapshot);
    driver.key(KeyCode::Char('k'));
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogPage { .. }));
    assert_shows(&driver, "reply 300");
    assert_hides(&driver, "git push --tags");
}

/// The popup that edits this file, at this line if there is one.
fn editing(line: Option<&str>) -> RequestBody {
    let line = line.map(|line| format!(" '+{line}'")).unwrap_or_default();
    let command =
        format!(r#"exec /bin/sh -c 'eval "${{EDITOR:-vi}} \"\$@\""' sh{line} '{SETTINGS_FILE}'"#);
    RequestBody::TerminalOpen(Box::new(TerminalOpen {
        command: Some(command),
        on_exit: TerminalOnExit::Close,
        ephemeral: true,
        ..TerminalOpen::default()
    }))
}

/// The requests to open a Terminal.
fn opened(steady: &FakeSteady) -> Vec<RequestBody> {
    let asked = asked(steady).into_iter();
    asked
        .filter(|request| matches!(request, RequestBody::TerminalOpen(_)))
        .collect()
}

#[test]
fn a_settings_error_shows_its_file_and_opens_the_settings_view() {
    let steady = a_waiting_steady();
    let mut driver = start(&steady);
    click_on(&mut driver, "steady.toml was refused");
    assert_shows(&driver, SETTINGS_FILE);
    assert_shows(&driver, "line 3: unknown field `colour`");
    assert_shows(&driver, "Enter open Settings · e edit the file");
    assert_app_snapshots!(driver, "settings_error");

    driver.key(KeyCode::Enter);
    assert_shows(&driver, "All Projects / Settings");
    assert_eq!(opened(&steady), []);
}

#[test]
fn a_second_click_where_a_row_was_clicked_opens_that_row() {
    let steady = a_waiting_steady();
    add_record(
        &steady,
        "more",
        "settings_error",
        "config.toml was refused",
        "12",
        json!({}),
    );
    let mut driver = start(&steady);
    // The error's two lines of detail are over the other one once it is selected.
    click_on(&mut driver, "steady.toml was refused");
    assert_shows(&driver, "line 3: unknown field `colour`");
    let at = find(&driver, "config.toml was refused");

    click_on(&mut driver, "config.toml was refused");
    assert_hides(&driver, "line 3: unknown field `colour`");
    assert_eq!(find(&driver, "config.toml was refused"), at);

    click_on(&mut driver, "config.toml was refused");
    assert_shows(&driver, "All Projects / Settings");
}

#[test]
fn a_clicked_heading_stays_where_it_was_clicked() {
    let steady = a_waiting_steady();
    let mut driver = start(&steady);
    click_on(&mut driver, "steady.toml was refused");
    let at = find(&driver, "Approvals");

    // It folds, and a second click there unfolds it.
    click_on(&mut driver, "Approvals");
    assert_hides(&driver, "git push --tags");
    assert_eq!(find(&driver, "Approvals"), at);
    click_on(&mut driver, "Approvals");
    assert_shows(&driver, "git push --tags");
    assert_eq!(find(&driver, "Approvals"), at);
}

#[test]
fn a_resize_lets_go_of_a_clicked_row() {
    let steady = a_waiting_steady();
    let mut driver = start(&steady);
    let top = find(&driver, "Approvals");
    click_on(&mut driver, "steady.toml was refused");
    assert_eq!(find(&driver, "Approvals").y, top.y + 1);

    driver.resize(Size::new(80, 23));
    assert_eq!(find(&driver, "Approvals").y, top.y);
}

#[test]
fn the_keys_let_go_of_a_clicked_row() {
    let steady = a_waiting_steady();
    let mut driver = start(&steady);
    let top = find(&driver, "Approvals");
    click_on(&mut driver, "steady.toml was refused");
    // The approval's detail left an empty line over everything.
    assert_eq!(find(&driver, "Approvals").y, top.y + 1);

    // Even where the selection has no further to go.
    driver.key(KeyCode::Down);
    assert_eq!(find(&driver, "Approvals"), top);
}

#[test]
fn a_settings_error_opens_its_file_in_the_editor_in_a_popup() {
    let steady = a_waiting_steady();
    let mut driver = start(&steady);
    // Only its own row has the file.
    driver.key(KeyCode::Char('e'));
    assert_hides(&driver, "$EDITOR");
    click_on(&mut driver, "steady.toml was refused");
    driver.key(KeyCode::Char('e'));
    steady.wait_for_request(|body| matches!(body, RequestBody::TerminalOpen(_)));
    assert_eq!(opened(&steady), [editing(Some("3"))]);
    assert_shows(&driver, "$EDITOR");
}

#[test]
fn a_settings_error_on_no_line_opens_the_file_at_its_start() {
    let steady = a_steady();
    let file = json!({ "file": SETTINGS_FILE });
    add_record(
        &steady,
        "settings_error",
        "settings_error",
        "Broken",
        "09",
        file,
    );
    let mut driver = start(&steady);
    driver.key(KeyCode::Char('e'));
    steady.wait_for_request(|body| matches!(body, RequestBody::TerminalOpen(_)));
    assert_eq!(opened(&steady), [editing(None)]);
}
