//! The shell around a View, against the scripted fake Steady: the sidebar, the header, the bottom
//! bar, what `stead` starts on, and what it remembers.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::{self, ENVIRONMENT_ID, FakeSteady};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Size;
use ratatui::style::Color;
use serde_json::{Value, json};
use stead_cli::app::Exit;
use stead_cli::config::{ClientState, ProjectKey, View};
use stead_client::ClientEvent;
use stead_protocol::environment_index::{IndexChange, IndexRecord};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::stream::{Cursor, Epoch, Stream};
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::{Entry, ThreadId};

const STEAD: &str = "/work/stead";
const ELSEWHERE: &str = "/tmp";

const PIN: &str = "\u{f0403}";
const DRAFT: &str = "\u{f0dc9}";

type Driver = AppDriver<SteadTui>;

/// Adds a Project at `/work/<id>`.
fn add_project(steady: &FakeSteady, id: &str) {
    let project = json!({ "path": format!("/work/{id}"), "title": id });
    steady.upsert_index_record("project", id, project);
}

/// Adds a Thread of the Project `stead`, or changes it, with an empty log. `updated_at` is a time
/// on 24 December, which it is noon of. `more` goes over the rest of the record.
fn add_thread(steady: &FakeSteady, id: &str, title: &str, updated_at: &str, more: Value) {
    let mut thread = json!({
        "cwd": STEAD,
        "title": title,
        "profile": "claude",
        "harness": "claude",
        "state": "idle",
        "project_id": "stead",
        "updated_at": format!("2026-12-24T{updated_at}:00.000Z"),
    });
    let fields = more.as_object().unwrap().clone();
    thread.as_object_mut().unwrap().extend(fields);
    steady.append_thread_log(&ThreadId::new(id), []);
    steady.upsert_index_record("thread", id, thread);
}

/// Two Projects, and in `stead` a Thread of every sort. "Fix the build" is the newest.
fn a_busy_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    add_project(&steady, "stead");
    add_project(&steady, "blog");
    let add = |id, title, updated_at, more| add_thread(&steady, id, title, updated_at, more);
    add(
        "ci",
        "Harden CI",
        "03:00",
        json!({ "state": "interrupted" }),
    );
    add(
        "fix",
        "Fix the build",
        "11:55",
        json!({ "state": "working", "parent_id": "ci" }),
    );
    add(
        "release",
        "Cut the first release and write its notes for everyone",
        "10:00",
        json!({ "state": "waiting_on_user", "pinned": true, "harness": "pi" }),
    );
    add(
        "docs",
        "Write the docs",
        "09:00",
        json!({ "draft": "Start with", "harness": "opencode" }),
    );
    add("new", "", "08:00", json!({ "title": null, "empty": true }));
    let old = |more: Value| {
        let mut record = json!({ "archived": true, "updated_at": "2026-12-04T12:00:00.000Z" });
        record
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        record
    };
    add("spike", "Try a spike", "00:00", old(json!({})));
    add(
        "notes",
        "Sort the notes",
        "00:00",
        old(json!({ "draft": "And then" })),
    );
    add(
        "post",
        "Post the news",
        "11:00",
        json!({ "project_id": "blog", "cwd": "/work/blog" }),
    );
    steady.upsert_index_record(
        "git_status",
        "release",
        json!({ "branch": "release", "pull_request": { "number": 57, "state": "open" } }),
    );
    steady.upsert_index_record(
        "needs_you",
        "n1",
        json!({
            "kind": "approval",
            "thread_id": "release",
            "title": "Run `git push --tags`?",
            "summary": "Cut the first release and write its notes for everyone",
            "created_at": "2026-12-24T10:00:00.000Z",
        }),
    );
    steady.upsert_index_record(
        "needs_you",
        "n2",
        json!({ "kind": "settings_error", "title": "steady.toml is broken" }),
    );
    steady
}

fn is_index(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. })
}

fn is_index_change(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexChange { .. })
}

fn is_log(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ThreadLogSnapshot { .. })
}

fn is_response(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::Response { .. })
}

/// `stead` started in `cwd` on a Device that remembers `state`, once it has chosen what to open.
fn start(steady: &FakeSteady, cwd: &str, state: ClientState) -> Driver {
    let mut driver = AppDriver::new(SteadTui::on_device(cwd, state), steady.client());
    driver.tick();
    driver.wait_for(is_index);
    driver
}

/// `stead` started in the Project `stead`, on its newest Thread.
fn open(steady: &FakeSteady) -> Driver {
    let mut driver = start(steady, STEAD, ClientState::default());
    driver.wait_for(is_log);
    driver
}

fn control(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL)
}

fn alt(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT)
}

fn press(driver: &mut Driver, keys: &str) {
    for key in keys.chars() {
        driver.key(KeyCode::Char(key));
    }
}

/// Goes on to the next region.
fn next_region(driver: &mut Driver) {
    driver.key(control('w'));
    driver.key(KeyCode::Char('w'));
}

/// From the composer to the sidebar.
fn focus_sidebar(driver: &mut Driver) {
    driver.key(KeyCode::Esc);
    next_region(driver);
}

/// Selects the sidebar's row with this text, from the top.
#[track_caller]
fn select(driver: &mut Driver, text: &str) {
    for _ in 0..30 {
        driver.key(KeyCode::Up);
    }
    for _ in 0..30 {
        if row_of(driver, text).contains('›') {
            return;
        }
        driver.key(KeyCode::Down);
    }
    panic!("{text:?} can't be selected:\n{}", driver.screen());
}

/// What the sidebar shows, row by row.
fn sidebar(driver: &Driver) -> Vec<String> {
    let screen = driver.screen();
    let rows = screen.lines().map(|row| row.trim_start_matches('"'));
    rows.map(|row| row.chars().take(33).collect()).collect()
}

/// The first row of the sidebar that has `text`, or nothing.
fn row_of(driver: &Driver, text: &str) -> String {
    let mut rows = sidebar(driver).into_iter();
    rows.find(|row| row.contains(text)).unwrap_or_default()
}

/// Which of `texts` the sidebar has, by where they are.
fn in_order<'a>(driver: &Driver, texts: &[&'a str]) -> Vec<&'a str> {
    let sidebar = sidebar(driver).join("\n");
    let mut found: Vec<_> = texts
        .iter()
        .filter_map(|text| Some((sidebar.find(text)?, *text)))
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, text)| text).collect()
}

fn bottom_bar(driver: &Driver) -> String {
    driver
        .screen()
        .lines()
        .last()
        .unwrap_or_default()
        .to_owned()
}

fn header(driver: &Driver) -> String {
    driver
        .screen()
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[track_caller]
fn assert_shows(driver: &Driver, text: &str) {
    let screen = driver.screen();
    assert!(screen.contains(text), "no {text:?} in:\n{screen}");
}

#[track_caller]
fn assert_hides(driver: &Driver, text: &str) {
    let screen = driver.screen();
    assert!(!screen.contains(text), "{text:?} is in:\n{screen}");
}

fn stead() -> ProjectKey {
    one("stead")
}

fn one(project_id: &str) -> ProjectKey {
    ProjectKey::One {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
        project_id: project_id.to_owned(),
    }
}

fn thread(id: &str) -> View {
    View::Thread {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
        thread_id: ThreadId::new(id),
    }
}

/// A Device that had `project` open last, with `view` in it.
fn last(project: ProjectKey, view: Option<View>) -> ClientState {
    ClientState {
        last_views: view
            .map(|view| (project.clone(), view))
            .into_iter()
            .collect(),
        last_project: Some(project),
        ..ClientState::default()
    }
}

/// Every request but the subscriptions.
fn asked(steady: &FakeSteady) -> Vec<RequestBody> {
    let requests = steady.requests().into_iter().map(|request| request.body);
    let is_subscription = |body: &RequestBody| {
        matches!(
            body,
            RequestBody::Subscribe { .. } | RequestBody::Unsubscribe { .. }
        )
    };
    requests.filter(|body| !is_subscription(body)).collect()
}

/// Answers `thread_create` with the Thread `created`, which has an empty log.
fn answer_create(steady: &FakeSteady) {
    steady.append_thread_log(&ThreadId::new("created"), []);
    steady.respond_with(|body, _| {
        let RequestBody::ThreadCreate { cwd, .. } = body else {
            return None;
        };
        let thread = fake_steady::a_thread("created", cwd, None, ThreadState::Idle);
        Some(Outcome::Result(ResponseBody::ThreadCreated { thread }))
    });
}

fn create(cwd: &str) -> RequestBody {
    RequestBody::ThreadCreate {
        cwd: cwd.to_owned(),
        title: None,
    }
}

#[test]
fn the_shell_shows_the_project_around_its_newest_thread() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    assert_app_snapshots!(driver, "shell");
    assert_eq!(asked(&steady), []);
}

#[test]
fn the_sidebar_takes_the_focus_and_unfolds_the_archived_threads() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    focus_sidebar(&mut driver);
    select(&mut driver, "Archived");
    driver.key(KeyCode::Enter);
    assert_app_snapshots!(driver, "sidebar");
}

#[test]
fn the_panel_goes_beside_the_conversation_or_over_it() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    click(&mut driver, " details ");
    assert_shows(&driver, "Harness profile");
    click(&mut driver, " diff ");
    assert_app_snapshots!(driver, "panel");

    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Esc closes");
    assert_shows(&driver, "connected · idle");
    click(&mut driver, " details ");
    assert_hides(&driver, "Harness profile");
}

/// Clicks the first place in the top row that has `text`.
#[track_caller]
fn click(driver: &mut Driver, text: &str) {
    let row = header(driver);
    let row = row.trim_start_matches('"');
    let at = row
        .find(text)
        .unwrap_or_else(|| panic!("no {text:?} in {row}"));
    driver.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: u16::try_from(row[..at].chars().count()).unwrap() + 1,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
}

#[test]
fn a_panel_that_is_over_the_conversation_gives_way_to_it_and_comes_back() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    for (width, toggle) in [(60, " ± "), (100, " diff ")] {
        driver.resize(Size::new(width, 20));
        click(&mut driver, toggle);
        assert_shows(&driver, "Esc closes");
        assert_hides(&driver, "connected · idle");
        // On to the sidebar, then to the composer.
        next_region(&mut driver);
        assert_shows(&driver, "Command Palette");
        next_region(&mut driver);
        assert_shows(&driver, "connected · idle");
        assert_hides(&driver, "Esc closes");
        click(&mut driver, toggle);
        assert_shows(&driver, "Esc closes");
        driver.key(KeyCode::Esc);
        assert_shows(&driver, "connected · idle");
    }
}

#[test]
fn needs_you_shows_outside_any_project_with_a_broken_config_and_the_prefix() {
    let steady = FakeSteady::new();
    add_project(&steady, "stead");
    let driver = start(&steady, ELSEWHERE, ClientState::default());
    assert_shows(&driver, "Nothing needs you.");
    assert_shows(&driver, "No threads yet");
    assert_shows(&driver, "Opened All Projects");

    let steady = a_busy_steady();
    let mut driver = start(
        &steady,
        ELSEWHERE,
        last(ProjectKey::All, Some(View::NeedsYou)),
    );
    driver.save_config("[sidebar]\nshow_palette = 'yes'\n");
    driver.key(control(' '));
    assert_app_snapshots!(driver, "needs_you");
}

#[test]
fn the_config_error_stays_until_the_file_is_mended() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.save_config("sidebar.show_palette = false");
    assert_hides(&driver, "Command Palette");
    driver.save_config("sidebar.show_palette = 1");
    press(&mut driver, "abc");
    assert!(bottom_bar(&driver).contains("config.toml: line 1: "));
    driver.resize(Size::new(60, 20));
    assert!(bottom_bar(&driver).contains("config.toml: line 1: "));
    driver.resize(Size::new(120, 40));
    // The last good version is still in force.
    assert_hides(&driver, "Command Palette");
    driver.save_config("sidebar.show_new_thread = false");
    assert!(!bottom_bar(&driver).contains("config.toml"));
    assert_shows(&driver, "Command Palette");
    assert_hides(&driver, "+ New thread");
}

#[test]
fn the_sidebar_lists_the_groups_that_the_config_names_in_its_order() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    let threads = [
        "Harden CI",
        "Cut the first",
        "Write the docs",
        "Sort the notes",
        "Try a spike",
        "Archived",
    ];
    // Pinned first, then the newest. The archived Thread with a Draft shows though they're folded.
    let by_default = [
        "Cut the first",
        "Write the docs",
        "Harden CI",
        "Archived",
        "Sort the notes",
    ];
    assert_eq!(in_order(&driver, &threads), by_default);
    assert_shows(&driver, "+ New thread");

    driver.save_config("sidebar.groups = ['archived', 'active']");
    let archived_first = [
        "Archived",
        "Sort the notes",
        "Cut the first",
        "Write the docs",
        "Harden CI",
    ];
    assert_eq!(in_order(&driver, &threads), archived_first);
    driver.save_config("sidebar.groups = ['drafts']");
    assert_eq!(in_order(&driver, &threads), [""; 0]);
    driver.save_config("sidebar.groups = []");
    assert_hides(&driver, "No threads yet");
}

#[test]
fn threads_with_a_hidden_tag_are_neither_listed_nor_opened_at_the_start() {
    let steady = a_busy_steady();
    add_thread(
        &steady,
        "run",
        "Nightly run",
        "11:59",
        json!({ "tags": ["workflow"] }),
    );
    let mut driver = AppDriver::new(SteadTui::new(STEAD), steady.client());
    driver.save_config("sidebar.hide_tagged = ['workflow']");
    driver.wait_for(is_log);
    assert_hides(&driver, "Nightly run");
    assert!(header(&driver).contains("Fix the build"));
    driver.save_config("");
    assert_shows(&driver, "Nightly run");
}

#[test]
fn a_card_shows_what_its_thread_is_doing() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    let card = |driver: &Driver, title: &str| {
        let rows = sidebar(driver);
        let at = rows.iter().position(|row| row.contains(title));
        let at = at.unwrap_or_else(|| panic!("no {title:?} in {rows:#?}"));
        [rows[at].clone(), rows[at + 1].clone()]
    };
    let [title, status] = card(&driver, "Cut the first");
    assert!(title.contains(PIN) && title.trim_end().ends_with("2h"));
    assert!(title.contains("π "));
    assert!(status.contains("Needs you · local") && status.contains("#57 ◆"));
    let [title, status] = card(&driver, "Write the docs");
    assert!(title.contains("o Write"), "no look, so its first letter");
    assert!(status.contains(&format!("{DRAFT} Draft · local")));

    for (state, word) in [
        ("idle", "Idle"),
        ("working", "Working"),
        ("waiting_for_reset", "Limited"),
        ("setup_failed", "Setup failed"),
        ("something_new", "Unknown"),
    ] {
        add_thread(
            &steady,
            "ci",
            "Harden CI",
            "03:00",
            json!({ "state": state }),
        );
        driver.wait_for(is_index_change);
        let [_, status] = card(&driver, "Harden CI");
        assert!(status.contains(word), "{state}: {status}");
    }

    // Unsent text here makes a Draft as well.
    assert!(!card(&driver, "Fix the build")[1].contains("Draft"));
    press(&mut driver, "Try");
    assert!(card(&driver, "Fix the build")[1].contains("Draft"));
}

#[test]
fn the_pin_is_red_and_a_draft_is_yellow() {
    let steady = a_busy_steady();
    let buffer = open(&steady).buffer();
    let color_of = |symbol: &str| {
        let cell = buffer.content().iter().find(|it| it.symbol() == symbol);
        cell.unwrap().fg
    };
    assert_eq!(color_of(PIN), Color::Red);
    assert_eq!(color_of(DRAFT), Color::Yellow);
}

#[test]
fn the_region_with_the_focus_has_a_heavy_coloured_edge() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    // The sidebar's border, the conversation's gutter and the composer's border.
    let edges = |driver: &Driver| {
        let buffer = driver.buffer();
        [(33, 10), (34, 10), (60, 36)].map(|at| {
            let cell = &buffer[at];
            (cell.symbol().to_owned(), cell.fg == Color::Cyan)
        })
    };
    let edge = |symbol: &str, has_focus| (symbol.to_owned(), has_focus);
    let quiet = [edge("│", false), edge(" ", false), edge("─", false)];

    let [sidebar, conversation, _] = quiet.clone();
    assert_eq!(
        edges(&driver),
        [sidebar.clone(), conversation.clone(), edge("━", true)],
        "a Thread opens in the composer"
    );
    driver.key(KeyCode::Esc);
    let [_, _, composer] = quiet;
    assert_eq!(
        edges(&driver),
        [sidebar.clone(), edge("┃", true), composer.clone()]
    );
    // Plain keys aren't text here.
    press(&mut driver, "x");
    next_region(&mut driver);
    assert_eq!(
        edges(&driver),
        [edge("┃", true), conversation.clone(), composer]
    );
    next_region(&mut driver);
    assert_eq!(edges(&driver), [sidebar, conversation, edge("━", true)]);
    press(&mut driver, "y");
    assert_shows(&driver, "› y ");
}

#[test]
fn choosing_a_thread_opens_it_in_its_own_composer() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    press(&mut driver, "For the build");
    focus_sidebar(&mut driver);
    select(&mut driver, "Harden CI");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_log);
    assert!(header(&driver).contains("stead / Harden CI"));
    assert_hides(&driver, "For the build");
    press(&mut driver, "For CI");
    assert_shows(&driver, "› For CI");
    assert_eq!(driver.app().remembered(), last(stead(), Some(thread("ci"))));

    focus_sidebar(&mut driver);
    select(&mut driver, "Fix the build");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_log);
    assert_shows(&driver, "› For the build");
    assert_hides(&driver, "For CI");

    // Only the open Thread's log is streamed.
    let bodies: Vec<_> = steady.requests().into_iter().map(|it| it.body).collect();
    let logs = bodies.iter().filter(|body| {
        matches!(
            body,
            RequestBody::Subscribe {
                stream: Stream::ThreadLog { .. },
                ..
            }
        )
    });
    let ended = bodies
        .iter()
        .filter(|body| matches!(body, RequestBody::Unsubscribe { .. }));
    assert_eq!((logs.count(), ended.count()), (3, 2));
}

#[test]
fn a_message_refused_after_its_thread_was_left_goes_back_to_that_thread() {
    let steady = a_busy_steady();
    steady.respond_with(|body, _| {
        let error = RequestError {
            code: ErrorCode::InvalidMessage,
            message: "too long".to_owned(),
        };
        matches!(body, RequestBody::ThreadSend { .. }).then_some(Outcome::Error(error))
    });
    let mut driver = open(&steady);
    press(&mut driver, "Long");
    driver.key(KeyCode::Enter);
    focus_sidebar(&mut driver);
    select(&mut driver, "Harden CI");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert!(bottom_bar(&driver).contains("too long"));
    assert_hides(&driver, "› Long");
    focus_sidebar(&mut driver);
    select(&mut driver, "Fix the build");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "› Long");
}

#[test]
fn the_archived_fold_and_the_hidden_sidebar_last_across_restarts() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    assert_hides(&driver, "Try a spike");
    focus_sidebar(&mut driver);
    select(&mut driver, "Archived");
    driver.key(KeyCode::Char('z'));
    assert_shows(&driver, "Try a spike");
    driver.key(alt('B'));
    assert_hides(&driver, "Command Palette");
    // The focus doesn't stay in a sidebar that is gone.
    press(&mut driver, "hi");
    assert_shows(&driver, "› hi");
    let remembered = driver.app().remembered();
    assert!(remembered.sidebar_hidden);

    let mut driver = start(&steady, STEAD, remembered);
    assert_hides(&driver, "Command Palette");
    driver.key(control(' '));
    assert!(bottom_bar(&driver).contains(" PREFIX "));
    driver.key(KeyCode::Char('b'));
    assert!(!bottom_bar(&driver).contains(" PREFIX "));
    assert_shows(&driver, "Command Palette");
    assert_shows(&driver, "Try a spike");
    assert!(!driver.app().remembered().sidebar_hidden);

    // From one of its Threads, the group folds as well.
    focus_sidebar(&mut driver);
    select(&mut driver, "Try a spike");
    driver.key(KeyCode::Char('z'));
    assert_hides(&driver, "Try a spike");
    assert!(row_of(&driver, "Archived").contains('›'));
}

#[test]
fn a_narrow_sidebar_is_a_sheet_that_leaves_the_remembered_one_alone() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.resize(Size::new(79, 24));
    assert_hides(&driver, "Command Palette");
    driver.key(alt('B'));
    assert_shows(&driver, "Command Palette");
    assert_hides(&driver, "connected · idle");
    driver.key(alt('B'));
    assert_hides(&driver, "Command Palette");
    assert!(!driver.app().remembered().sidebar_hidden);

    // Choosing a Thread closes the sheet.
    driver.key(alt('B'));
    select(&mut driver, "Cut the first");
    driver.key(KeyCode::Enter);
    assert_hides(&driver, "Command Palette");
    assert!(header(&driver).contains("Cut the first"));
}

#[test]
fn a_list_that_overflows_counts_the_threads_that_dont_show() {
    let steady = FakeSteady::new();
    add_project(&steady, "stead");
    for at in 10..30 {
        let title = format!("Thread {at}");
        add_thread(
            &steady,
            &title,
            &title,
            &format!("10:{}", 59 - at),
            json!({}),
        );
    }
    let mut driver = open(&steady);
    driver.resize(Size::new(80, 24));
    // Three cards of two lines, with a line between them, and the count.
    assert_shows(&driver, "Thread 12");
    assert_hides(&driver, "Thread 13");
    assert_shows(&driver, "↓ 17 more threads");
    assert_hides(&driver, "↑");
    assert!(bottom_bar(&driver).contains(" 1/20 "));

    focus_sidebar(&mut driver);
    select(&mut driver, "Thread 20");
    assert_app_snapshots!(driver, "overflow");
    select(&mut driver, "Thread 29");
    assert_hides(&driver, "↓");
    // The next one down is the first page.
    driver.key(KeyCode::Down);
    assert!(row_of(&driver, "Workflows").contains('›'));
}

#[test]
fn it_starts_in_the_project_of_the_current_directory() {
    let steady = a_busy_steady();
    // What was open last doesn't matter then.
    let elsewhere = last(one("blog"), Some(thread("post")));
    let driver = start(&steady, "/work/stead/crates/stead-cli", elsewhere);
    assert!(header(&driver).contains("Fix the build"));
    assert!(bottom_bar(&driver).contains("Opened stead, the Project of this directory"));
    let remembered = driver.app().remembered();
    assert_eq!(remembered.last_project, Some(stead()));
    assert_eq!(remembered.last_views[&stead()], thread("fix"));
    assert_eq!(remembered.last_views[&one("blog")], thread("post"));

    // A directory whose name only starts the same isn't in it.
    let driver = start(&steady, "/work/stead-old", ClientState::default());
    assert!(bottom_bar(&driver).contains("Opened All Projects"));
}

#[test]
fn a_worktree_of_a_thread_is_in_its_project() {
    let steady = a_busy_steady();
    add_thread(
        &steady,
        "tree",
        "In a Worktree",
        "01:00",
        json!({ "cwd": "/worktrees/tree", "archived": true }),
    );
    let driver = start(&steady, "/worktrees/tree/docs", ClientState::default());
    assert!(bottom_bar(&driver).contains("Opened stead"));
}

#[test]
fn a_project_without_active_threads_starts_on_a_new_draft() {
    let steady = FakeSteady::new();
    add_project(&steady, "stead");
    add_thread(&steady, "old", "Old", "01:00", json!({ "archived": true }));
    answer_create(&steady);
    let mut driver = start(&steady, "/work/stead/docs", ClientState::default());
    // What is typed before it is there isn't lost.
    press(&mut driver, "Hello");
    driver.wait_for(is_log);
    assert_eq!(asked(&steady), [create(STEAD)]);
    assert!(header(&driver).contains("stead / New thread"));
    assert_shows(&driver, "› Hello");
    assert!(row_of(&driver, "Draft").contains(DRAFT));
    assert_eq!(
        driver.app().remembered(),
        last(stead(), Some(thread("created")))
    );

    // The next start opens an empty Draft again rather than leave another one behind.
    add_thread(&steady, "created", "", "02:00", json!({ "empty": true }));
    let mut driver = start(&steady, STEAD, ClientState::default());
    driver.wait_for(is_log);
    assert_eq!(asked(&steady).len(), 1);
    assert!(header(&driver).contains("New thread"));
}

#[test]
fn a_draft_that_cannot_be_created_leaves_needs_you() {
    let steady = FakeSteady::new();
    add_project(&steady, "stead");
    steady.respond(
        create(STEAD),
        Outcome::Error(RequestError {
            code: ErrorCode::InvalidCwd,
            message: "no such directory".to_owned(),
        }),
    );
    let mut driver = start(&steady, STEAD, ClientState::default());
    driver.wait_for(is_response);
    assert!(header(&driver).contains("stead / Needs you"));
    assert!(bottom_bar(&driver).contains("no such directory"));
    // The user didn't leave it there.
    assert_eq!(driver.app().remembered(), ClientState::default());
}

#[test]
fn anywhere_else_it_starts_where_the_last_project_was_left() {
    let steady = a_busy_steady();
    add_project(&steady, "empty");
    let opened = |state| {
        let driver = start(&steady, ELSEWHERE, state);
        (
            header(&driver)
                .chars()
                .skip(35)
                .take(45)
                .collect::<String>()
                .trim()
                .to_owned(),
            bottom_bar(&driver),
        )
    };
    #[track_caller]
    fn assert_opened((header, bar): (String, String), title: &str, announced: &str) {
        assert!(header.contains(title), "{header}");
        assert!(bar.contains(announced), "{bar}");
    }
    let stead_again = "Opened stead, the last Project";
    // Its last Thread, though it isn't the newest.
    let state = last(stead(), Some(thread("ci")));
    assert_opened(opened(state), "stead / Harden CI", stead_again);
    let state = last(stead(), Some(View::NeedsYou));
    assert_opened(opened(state), "stead / Needs you", stead_again);
    // Neither an archived or deleted Thread nor a page: the newest active Thread.
    for view in [thread("spike"), thread("gone"), View::Usage] {
        let state = last(stead(), Some(view));
        assert_opened(opened(state), "Fix the build", stead_again);
    }
    let state = last(one("empty"), None);
    assert_opened(
        opened(state),
        "empty / Needs you",
        "Opened empty, the last Project",
    );

    // All Projects, by choice or because there is no last one.
    let state = last(ProjectKey::All, Some(thread("post")));
    assert_opened(opened(state), "blog / Post the news", "Opened All Projects");
    for state in [ClientState::default(), last(one("gone"), None)] {
        assert_opened(opened(state), "Fix the build", "Opened All Projects");
    }

    // Never a blank Draft, whether it was open last or is all there is.
    let state = last(stead(), Some(thread("new")));
    assert_opened(opened(state), "Fix the build", stead_again);
    let blank = json!({ "project_id": "empty", "empty": true });
    add_thread(&steady, "blank", "", "11:58", blank);
    for view in [None, Some(thread("blank"))] {
        let state = last(one("empty"), view);
        assert_opened(
            opened(state),
            "empty / Needs you",
            "Opened empty, the last Project",
        );
    }
    // With text in it, it isn't blank.
    let written = json!({ "title": null, "project_id": "empty", "empty": true, "draft": "Hi" });
    add_thread(&steady, "blank", "", "11:58", written);
    let state = last(one("empty"), None);
    assert_opened(
        opened(state),
        "empty / New thread",
        "Opened empty, the last Project",
    );
    assert_eq!(asked(&steady), []);
}

#[test]
fn all_projects_lists_every_thread_with_its_project() {
    let steady = a_busy_steady();
    let driver = start(&steady, ELSEWHERE, last(ProjectKey::All, None));
    assert_shows(&driver, "Post the news");
    assert_shows(&driver, "Idle · local · blog");
    assert_shows(&driver, "All Projects ▾");
}

#[test]
fn new_thread_creates_a_draft_in_the_open_project() {
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    driver.key(alt('n'));
    driver.wait_for(is_log);
    assert!(header(&driver).contains("stead / New thread"));
    focus_sidebar(&mut driver);
    select(&mut driver, "+ New thread");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert_eq!(asked(&steady), [create(STEAD), create(STEAD)]);
}

#[test]
fn what_is_typed_while_a_thread_is_created_is_for_that_thread() {
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    press(&mut driver, "Old");
    driver.key(alt('n'));
    press(&mut driver, "New");
    // One at a time.
    driver.key(alt('n'));
    driver.wait_for(is_log);
    assert!(header(&driver).contains("stead / New thread"));
    assert_shows(&driver, "› New ");
    assert_hides(&driver, "Old");
    assert_eq!(asked(&steady), [create(STEAD)]);
}

#[test]
fn the_text_for_a_thread_that_is_refused_is_for_the_next_new_one() {
    let steady = a_busy_steady();
    let refuse = || {
        let error = RequestError {
            code: ErrorCode::InvalidCwd,
            message: "no such directory".to_owned(),
        };
        steady.respond(create(STEAD), Outcome::Error(error));
    };
    refuse();
    let mut driver = open(&steady);
    press(&mut driver, "Old");
    driver.key(alt('n'));
    press(&mut driver, "One");
    driver.wait_for(is_response);
    // It leads back, to the text that was there.
    assert!(header(&driver).contains("Fix the build"));
    assert_shows(&driver, "› Old ");
    assert_hides(&driver, "One");
    assert!(bottom_bar(&driver).contains("no such directory (the next new Thread gets your text)"));

    // The same for one that was left before the answer.
    refuse();
    driver.key(alt('n'));
    assert_shows(&driver, "› One ");
    driver.key(control('j'));
    press(&mut driver, "Two");
    focus_sidebar(&mut driver);
    select(&mut driver, "Harden CI");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert!(header(&driver).contains("Harden CI"));
    assert_shows(&driver, "› ");
    assert_hides(&driver, "One");

    answer_create(&steady);
    driver.key(alt('n'));
    driver.wait_for(is_response);
    assert!(header(&driver).contains("stead / New thread"));
    assert_shows(&driver, "› One ");
    assert_shows(&driver, "  Two ");
}

#[test]
fn text_for_a_new_thread_waits_for_it_wherever_the_user_goes() {
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    focus_sidebar(&mut driver);
    select(&mut driver, "Harden CI");
    driver.key(KeyCode::Enter);
    press(&mut driver, "For CI");

    // By way of a page to a Thread that has text of its own.
    driver.key(alt('n'));
    press(&mut driver, "For the new one");
    focus_sidebar(&mut driver);
    select(&mut driver, "Usage");
    driver.key(KeyCode::Enter);
    next_region(&mut driver);
    select(&mut driver, "Harden CI");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "› For CI ");
    assert_hides(&driver, "For the new one");
    driver.wait_for(is_response);
    assert!(header(&driver).contains("Harden CI"));
    assert_shows(&driver, "› For CI ");
    assert_hides(&driver, "For the new one");

    focus_sidebar(&mut driver);
    // Its id has no time in it, so its row has no age, unlike the other new Thread's.
    select(&mut driver, &format!("New thread{}", " ".repeat(18)));
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "› For the new one ");
    assert_hides(&driver, "For CI");
}

#[test]
fn a_new_thread_opened_from_the_index_before_the_answer_gets_its_text() {
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    driver.key(alt('n'));
    press(&mut driver, "Hello");
    // Its record arrives first.
    driver.client_event(ClientEvent::EnvironmentIndexChange {
        subscription_id: 1,
        cursor: Cursor {
            epoch: Epoch(ENVIRONMENT_ID.parse().unwrap()),
            seq: 1,
        },
        change: IndexChange::Upsert {
            record: IndexRecord {
                kind: "thread".to_owned(),
                key: "created".to_owned(),
                value: json!({ "title": "Created", "project_id": "stead", "empty": true }),
            },
        },
    });
    focus_sidebar(&mut driver);
    select(&mut driver, "Created");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert!(header(&driver).contains("stead / Created"));
    assert_shows(&driver, "› Hello ");
}

#[test]
fn another_request_that_fails_leaves_a_new_thread_waiting() {
    let steady = FakeSteady::new();
    let threads = vec![fake_steady::a_thread(
        "t1",
        STEAD,
        None,
        ThreadState::Working,
    )];
    steady.respond_with(move |body, _| match body {
        RequestBody::ThreadList => Some(Outcome::Result(ResponseBody::ThreadList {
            threads: threads.clone(),
        })),
        RequestBody::ThreadInterrupt { .. } => Some(Outcome::Error(RequestError {
            code: ErrorCode::UnknownThread,
            message: "no such Thread".to_owned(),
        })),
        _ => None,
    });
    answer_create(&steady);
    let started = json!({
        "seq": 1,
        "timestamp": "2026-12-24T11:00:00.000Z",
        "turn_id": "turn",
        "body": { "type": "create", "item": {
            "id": "started", "session_index": 0, "origin": "live", "type": "turn_started",
        } },
    });
    let started: Entry = serde_json::from_value(started).unwrap();
    steady.append_thread_log(&ThreadId::new("t1"), [started]);
    let mut driver = open(&steady);

    driver.key(control('c'));
    driver.key(alt('n'));
    press(&mut driver, "New");
    driver.wait_for(is_response);
    assert!(bottom_bar(&driver).contains("no such Thread"));
    assert_shows(&driver, "› New ");
    assert!(!header(&driver).contains("Untitled thread"));
    driver.wait_for(is_response);
    assert!(header(&driver).contains("stead / New thread"));
    assert_shows(&driver, "› New ");
}

#[test]
fn a_thread_that_is_created_late_does_not_take_the_user_away() {
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    driver.key(alt('n'));
    focus_sidebar(&mut driver);
    select(&mut driver, "Harden CI");
    driver.key(KeyCode::Enter);
    press(&mut driver, "For CI");
    driver.wait_for(is_response);
    assert!(header(&driver).contains("stead / Harden CI"));
    assert_shows(&driver, "› For CI");
    assert_shows(&driver, "The new Thread is in the sidebar");
    focus_sidebar(&mut driver);
    select(&mut driver, " New thread    ");
}

#[test]
fn a_page_opens_from_the_sidebar_and_is_remembered() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    focus_sidebar(&mut driver);
    select(&mut driver, "Usage");
    driver.key(KeyCode::Enter);
    assert!(header(&driver).contains("stead / Usage"));
    assert_eq!(driver.app().remembered(), last(stead(), Some(View::Usage)));
    // Without a Thread, there is no Turn to stop.
    driver.key(control('c'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
}

#[test]
fn the_shell_follows_the_index() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    assert!(bottom_bar(&driver).contains("◆ 2 "));
    steady.delete_index_record("needs_you", "n1");
    driver.wait_for(is_index_change);
    assert!(bottom_bar(&driver).contains("◆ 1 "));

    add_thread(&steady, "fix", "Mend the build", "11:58", json!({}));
    driver.wait_for(is_index_change);
    assert!(header(&driver).contains("Mend the build"));

    // Another Device deletes the open Thread. The rest of what is typed goes nowhere.
    press(&mut driver, "Half a");
    steady.delete_index_record("thread", "fix");
    driver.wait_for(is_index_change);
    assert!(header(&driver).contains("stead / Needs you"));
    assert!(bottom_bar(&driver).contains("The Thread was deleted"));
    press(&mut driver, " sentence");
    driver.key(KeyCode::Enter);
    assert_eq!(asked(&steady), []);
    // The next Thread that opens gets the text, but doesn't send it.
    next_region(&mut driver);
    select(&mut driver, "Harden CI");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "› Half a ");

    // Then the Project goes.
    steady.delete_index_record("project", "stead");
    driver.wait_for(is_index_change);
    assert_shows(&driver, "All Projects ▾");
}

#[test]
fn text_from_records_cannot_drive_the_terminal() {
    let steady = FakeSteady::new();
    let project = json!({ "path": STEAD, "title": "st\u{1b}[2Jead" });
    steady.upsert_index_record("project", "stead", project);
    let title = "Fix\u{1b}]0;x\u{7} it\nnow";
    add_thread(&steady, "fix", title, "11:00", json!({}));
    let needs_you = json!({ "title": "A\u{1b}[1mB", "summary": "C\nD" });
    steady.upsert_index_record("needs_you", "n1", needs_you);
    let mut driver = open(&steady);
    assert!(header(&driver).contains("stead / Fix it now"));
    focus_sidebar(&mut driver);
    select(&mut driver, "Needs you");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "AB");
    assert_shows(&driver, "C D");
}

#[test]
fn a_record_that_cannot_be_read_is_left_out() {
    let steady = a_busy_steady();
    steady.upsert_index_record("thread", "bad", json!({ "cwd": 7, "title": "Bad" }));
    steady.upsert_index_record("recipe", "r1", json!("unknown"));
    let mut driver = open(&steady);
    assert_hides(&driver, "Bad");
    assert_shows(&driver, "Fix the build");
    // A version of a record that can't be read leaves the one before it.
    steady.upsert_index_record("thread", "fix", json!({ "cwd": 7 }));
    driver.wait_for(is_index_change);
    assert!(header(&driver).contains("Fix the build"));
}

#[test]
fn the_emacs_preset_has_its_own_prefix_and_regions() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.save_config("keys.preset = 'emacs'");
    driver.key(control('z'));
    assert!(bottom_bar(&driver).contains(" PREFIX "));
    driver.key(KeyCode::Char('b'));
    assert_hides(&driver, "Command Palette");
    driver.key(control('x'));
    // Half a sequence that isn't the prefix's has no badge.
    assert!(!bottom_bar(&driver).contains("PREFIX"));
    driver.key(KeyCode::Char('o'));
    press(&mut driver, "x");
    assert_hides(&driver, "› x");
}

#[test]
fn the_status_line_names_the_keys_that_work() {
    let steady = a_busy_steady();
    steady.respond_with(|body, _| {
        matches!(body, RequestBody::ThreadInterrupt { .. })
            .then_some(Outcome::Result(ResponseBody::ThreadInterruptRequested))
    });
    let mut driver = open(&steady);
    assert_shows(&driver, " C-c quit");
    driver.save_config("keys.composer.insert.C-c = 'none'");
    assert_shows(&driver, " C-Space d quit");
    driver.save_config("keys.preset = 'emacs'");
    assert_shows(&driver, " C-x C-c quit");

    // Until Steady answers, a message counts as a Turn that is about to run.
    press(&mut driver, "Go");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, " C-c C-s interrupt");
    // The key does nothing in the sidebar, so it isn't named there.
    driver.key(control('x'));
    driver.key(KeyCode::Char('o'));
    assert_shows(&driver, " C-c C-s interrupt");
    driver.key(control('x'));
    driver.key(KeyCode::Char('o'));
    assert_hides(&driver, " interrupt");
    driver.save_config("");
    assert_shows(&driver, " C-c interrupt");
}

#[test]
fn the_smallest_shells_draw() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    click(&mut driver, " details ");
    click(&mut driver, " diff ");
    for _ in 0..4 {
        next_region(&mut driver);
        for width in [1, 2, 5, 20, 79, 80, 81, 113, 114] {
            for height in [0, 1, 2, 3, 6, 10, 14] {
                driver.resize(Size::new(width, height));
                driver.screen();
            }
        }
        driver.key(KeyCode::Esc);
    }
}
