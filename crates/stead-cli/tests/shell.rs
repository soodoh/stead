//! The shell around a View, against the scripted fake Steady: the sidebar, the header, the bottom
//! bar, what `stead` starts on, and what it remembers.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::{self, ENVIRONMENT_ID, FakeSteady};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Size};
use ratatui::style::Color;
use serde_json::{Value, json};
use stead_cli::app::Exit;
use stead_cli::config::{ClientState, ProjectKey, View};
use stead_client::ClientEvent;
use stead_protocol::environment_index::{IndexChange, IndexRecord};
use stead_protocol::project::ProjectId;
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
    matches!(event, ClientEvent::Response { .. }) && !common::is_view_response(event)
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

/// Every request but the ones that only have a View show something: the subscriptions, and what the
/// Settings View reads.
fn asked(steady: &FakeSteady) -> Vec<RequestBody> {
    let requests = steady.requests().into_iter().map(|request| request.body);
    let is_to_show = |body: &RequestBody| {
        matches!(
            body,
            RequestBody::Subscribe { .. }
                | RequestBody::Unsubscribe { .. }
                | RequestBody::ViewActivity { .. }
                | RequestBody::ViewClose { .. }
                | RequestBody::SettingsSchema
                | RequestBody::SettingsText
        )
    };
    requests.filter(|body| !is_to_show(body)).collect()
}

/// Answers `thread_create` with the Thread `created`, which has an empty log.
fn answer_create(steady: &FakeSteady) {
    steady.append_thread_log(&ThreadId::new("created"), []);
    steady.respond_with(|body, _| {
        let RequestBody::ThreadCreate { cwd, .. } = body else {
            return None;
        };
        let thread = fake_steady::a_thread("created", cwd, None, ThreadState::Idle);
        Some(Outcome::Result(ResponseBody::ThreadCreated {
            thread: Box::new(thread),
        }))
    });
}

fn create(cwd: &str) -> RequestBody {
    RequestBody::ThreadCreate {
        cwd: cwd.to_owned(),
        title: None,
        options: None,
        workspace: None,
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
fn ages_go_on_while_nothing_else_happens() {
    let steady = a_busy_steady();
    // Its age changes between two whole seconds.
    let updated = json!({ "updated_at": "2026-12-24T11:58:00.450Z" });
    add_thread(&steady, "new", "New", "11:58", updated);
    let mut driver = open(&steady);
    let mut drawn = driver.screen();
    driver.draw_changes(|_| {});
    let mut draws = 0;
    for step in 0..200 {
        driver.tick_at(step * 300);
        let screen = driver.screen();
        let mut is_drawn = false;
        driver.draw_changes(|_| is_drawn = true);
        if is_drawn {
            draws += 1;
            drawn = screen;
        } else {
            assert_eq!(screen, drawn);
        }
    }
    assert!((1..100).contains(&draws), "{draws}");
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
        [(33, 10), (34, 10), (60, 34)].map(|at| {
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
    assert_eq!(
        edges(&driver),
        [sidebar.clone(), conversation.clone(), edge("━", true)],
        "NORMAL is still in the composer"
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
            details: None,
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
            details: None,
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
    let old = RequestBody::ThreadSetDraft {
        thread_id: ThreadId::new("fix"),
        text: Some("Old".to_owned()),
        attachments: None,
    };
    assert_eq!(asked(&steady), [old, create(STEAD)]);
}

#[test]
fn the_text_for_a_thread_that_is_refused_is_for_the_next_new_one() {
    let steady = a_busy_steady();
    let refuse = || {
        let error = RequestError {
            code: ErrorCode::InvalidCwd,
            message: "no such directory".to_owned(),
            details: None,
        };
        steady.respond(create(STEAD), Outcome::Error(error));
    };
    refuse();
    let mut driver = open(&steady);
    press(&mut driver, "Old");
    driver.key(alt('n'));
    press(&mut driver, "One");
    // The old text is saved first.
    driver.wait_for(is_response);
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
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                ..
            }
        )
    });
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

/// Steady knows which Project a git worktree belongs to, wherever it is.
#[test]
fn a_new_thread_goes_to_the_project_that_steady_says_it_is_in() {
    let steady = a_busy_steady();
    steady.append_thread_log(&ThreadId::new("created"), []);
    steady.respond_with(|body, _| {
        let RequestBody::ThreadCreate { cwd, .. } = body else {
            return None;
        };
        let mut thread = fake_steady::a_thread("created", cwd, None, ThreadState::Idle);
        thread.project_id = Some(ProjectId::new("blog"));
        Some(Outcome::Result(ResponseBody::ThreadCreated {
            thread: Box::new(thread),
        }))
    });
    let mut driver = open(&steady);
    driver.key(alt('n'));
    driver.wait_for(is_response);
    assert!(
        header(&driver).contains("blog / New thread"),
        "{}",
        driver.screen()
    );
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
            details: None,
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

    // Out of INSERT, then to the Turn.
    driver.key(control('c'));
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
    // Without a Thread, there is no Turn to stop, so C-c only asks before it quits.
    driver.key(control('c'));
    assert!(bottom_bar(&driver).contains("Press C-c again to quit"));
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
    // In INSERT, C-c only leaves it.
    assert_shows(&driver, " C-d quit");
    press(&mut driver, "x");
    assert_shows(&driver, " C-Space d quit");
    driver.key(KeyCode::Backspace);
    driver.key(KeyCode::Esc);
    assert_shows(&driver, " C-c quit");
    press(&mut driver, "i");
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
    // Back in the composer, the first press leaves INSERT and the next one interrupts.
    next_region(&mut driver);
    assert_shows(&driver, " C-c C-c interrupt");
    driver.key(KeyCode::Esc);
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
    // With each popup, the hint and a page.
    type_with_option(&mut driver, '∆');
    for key in [KeyCode::F(1).into(), alt('w'), alt('5')] {
        driver.key(key);
        for width in [1, 2, 5, 20, 60, 80] {
            for height in [0, 1, 2, 3, 6, 10] {
                driver.resize(Size::new(width, height));
                driver.screen();
                for at in [(0, 0), (width / 2, height / 2)] {
                    mouse_at(&mut driver, MouseEventKind::Moved, at);
                }
            }
        }
        driver.key(KeyCode::Esc);
    }
    driver.resize(Size::new(120, 40));
    click_on(&mut driver, "◆ 2  F1");
    for width in [1, 2, 5, 20, 80] {
        for height in [0, 1, 2, 3, 6] {
            driver.resize(Size::new(width, height));
            driver.screen();
        }
    }
}

/// Presses the prefix key and then `key`.
fn prefixed(driver: &mut Driver, key: char) {
    driver.key(control(' '));
    driver.key(KeyCode::Char(key));
}

/// Whose View is open, as the header names it.
#[track_caller]
fn assert_open(driver: &Driver, names: &str) {
    let header = header(driver);
    assert!(header.contains(names), "no {names:?} in {header}");
}

#[test]
fn global_keys_walk_the_threads_even_mid_sentence() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    press(&mut driver, "Half a");
    // The sidebar's order: the Draft, the pinned one, then the newest first.
    driver.key(alt('J'));
    assert_open(&driver, "Write the docs");
    assert_hides(&driver, "Half a");
    driver.key(alt('K'));
    assert_open(&driver, "Fix the build");
    assert_shows(&driver, "› Half a ");
    for title in ["Cut the first", "New thread", "Harden CI"] {
        driver.key(alt('K'));
        assert_open(&driver, title);
    }
    driver.key(alt('J'));
    assert_open(&driver, "New thread");

    driver.key(alt('2'));
    assert_open(&driver, "Cut the first");
    prefixed(&mut driver, 'j');
    assert_open(&driver, "Fix the build");
    driver.key(alt('9'));
    assert_open(&driver, "Fix the build");
    assert!(bottom_bar(&driver).contains("There is no Thread 9"));
}

#[test]
fn the_prefix_and_l_goes_back_to_the_last_thread() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    prefixed(&mut driver, 'l');
    assert!(bottom_bar(&driver).contains("No last Thread"));
    driver.key(alt('5'));
    assert_open(&driver, "Harden CI");
    for title in ["Fix the build", "Harden CI", "Fix the build"] {
        prefixed(&mut driver, 'l');
        assert_open(&driver, title);
    }
    // From a page, it is the Thread that was left for it.
    focus_sidebar(&mut driver);
    select(&mut driver, "Usage");
    driver.key(KeyCode::Enter);
    prefixed(&mut driver, 'l');
    assert_open(&driver, "Fix the build");
}

#[test]
fn the_needs_you_keys_go_to_the_threads_that_wait_wherever_they_are() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(alt('a'));
    assert_open(&driver, "Cut the first");
    driver.key(alt('a'));
    assert!(bottom_bar(&driver).contains("No other Thread needs you"));

    steady.upsert_index_record("needs_you", "n3", json!({ "thread_id": "post" }));
    driver.wait_for(is_index_change);
    driver.key(alt('a'));
    assert_open(&driver, "blog / Post the news");
    assert_shows(&driver, "blog ▾");
    assert!(bottom_bar(&driver).contains("Switched to blog"));
    driver.key(alt('A'));
    assert_open(&driver, "Cut the first");
    assert_shows(&driver, "stead ▾");
}

#[test]
fn the_project_keys_step_through_the_projects_from_any_region() {
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    driver.key(alt('5'));
    press(&mut driver, "Half a");
    // Picker order: All Projects, blog, then stead.
    driver.key(alt('L'));
    assert_shows(&driver, "All Projects ▾");
    assert!(bottom_bar(&driver).contains("Switched to All Projects"));
    assert_eq!(
        driver.app().remembered().last_project,
        Some(ProjectKey::All)
    );
    driver.key(alt('L'));
    assert_open(&driver, "blog / Post the news");
    assert!(bottom_bar(&driver).contains("Switched to blog"));
    assert_eq!(driver.app().remembered().last_project, Some(one("blog")));
    // From the sidebar, back through All Projects to the View last used in stead.
    focus_sidebar(&mut driver);
    driver.key(alt('H'));
    assert_shows(&driver, "All Projects ▾");
    driver.key(alt('H'));
    assert_open(&driver, "stead / Harden CI");
    assert_shows(&driver, "› Half a ");
    // From the conversation.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    prefixed(&mut driver, ')');
    assert_shows(&driver, "All Projects ▾");
    prefixed(&mut driver, ')');
    assert_open(&driver, "blog / Post the news");
    prefixed(&mut driver, '(');
    assert_shows(&driver, "All Projects ▾");
    prefixed(&mut driver, '(');
    assert_open(&driver, "stead / Harden CI");

    // Inactive Projects come after active ones (All Projects, blog, stead, empty) and open a new Draft.
    add_project(&steady, "empty");
    driver.wait_for(is_index_change);
    driver.key(alt('L'));
    driver.wait_for(is_response);
    assert_open(&driver, "empty / New thread");
    assert!(asked(&steady).contains(&create("/work/empty")));
}

#[test]
fn a_thread_created_after_a_switch_of_project_stays_in_its_own() {
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    driver.key(alt('n'));
    driver.key(alt('L'));
    assert_shows(&driver, "All Projects ▾");
    driver.key(alt('L'));
    driver.wait_for(is_response);
    assert_open(&driver, "blog / Post the news");
    assert_hides(&driver, DRAFT);
    driver.key(alt('H'));
    driver.key(alt('H'));
    assert!(row_of(&driver, "New thread").contains("New thread"));
}

#[test]
fn the_thread_picker_filters_the_projects_threads() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    press(&mut driver, "Half a");
    driver.key(alt('w'));
    assert_app_snapshots!(driver, "thread_picker");
    // Keys are the popup's: they don't reach the composer.
    press(&mut driver, "hci");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Harden CI");
    assert_hides(&driver, "hci");

    // Archived Threads are found by name.
    prefixed(&mut driver, 'w');
    assert_hides(&driver, "Try a spike");
    press(&mut driver, "spikx");
    assert_shows(&driver, "No match");
    driver.key(KeyCode::Backspace);
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Try a spike");

    driver.key(alt('w'));
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Esc);
    assert_open(&driver, "Try a spike");
    assert_hides(&driver, "Threads ─");
    driver.key(alt('w'));
    driver.key(control('c'));
    assert_hides(&driver, "Threads ─");
    assert_eq!(driver.app().exit, None);
    // A global key closes it and acts.
    driver.key(alt('w'));
    driver.key(alt('1'));
    assert_hides(&driver, "Threads ─");
    assert_open(&driver, "New thread");
}

#[test]
fn the_project_picker_lists_the_projects_alphabetically() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    prefixed(&mut driver, 's');
    assert_app_snapshots!(driver, "project_picker");
    driver.key(KeyCode::Up);
    driver.key(KeyCode::Enter);
    assert_open(&driver, "blog / Post the news");
    assert_hides(&driver, "Projects ─");
}

#[test]
fn a_long_picker_query_shows_its_end_with_the_cursor_after_it() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.resize(Size::new(60, 20));
    prefixed(&mut driver, 'w');
    // One that fits is shown whole.
    press(&mut driver, "a query ");
    assert_shows(&driver, "› a query ");

    driver.paste("that is far too long to fit in the picker, up to its very END");
    assert_shows(
        &driver,
        "› … far too long to fit in the picker, up to its very END │",
    );
    // Right after the END, in the last column inside the border.
    let after_the_end = Some(Position::new(58, 2));
    assert_eq!(driver.cursor().map(|(at, _)| at), after_the_end);

    press(&mut driver, "!?");
    assert_shows(
        &driver,
        "› …ar too long to fit in the picker, up to its very END!? │",
    );
    assert_eq!(driver.cursor().map(|(at, _)| at), after_the_end);
    for _ in 0..3 {
        driver.key(KeyCode::Backspace);
    }
    assert_shows(
        &driver,
        "› …s far too long to fit in the picker, up to its very EN │",
    );
}

/// A Turn that is running in the Thread `fix`.
fn start_a_turn(steady: &FakeSteady) {
    let started = json!({
        "seq": 1,
        "timestamp": "2026-12-24T11:00:00.000Z",
        "turn_id": "turn",
        "body": { "type": "create", "item": {
            "id": "started", "session_index": 0, "origin": "live", "type": "turn_started",
        } },
    });
    let started: Entry = serde_json::from_value(started).unwrap();
    steady.append_thread_log(&ThreadId::new("fix"), [started]);
}

fn interrupt_fix() -> RequestBody {
    RequestBody::ThreadInterrupt {
        thread_id: ThreadId::new("fix"),
    }
}

#[test]
fn c_c_leaves_insert_then_clears_then_asks_before_it_quits() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    press(&mut driver, "Half a");

    // Out of INSERT, with the text kept.
    driver.key(control('c'));
    assert_shows(&driver, "› Half a ");
    press(&mut driver, "x");
    assert_hides(&driver, "Half ax");
    // Then the composer is cleared.
    driver.key(control('c'));
    assert_hides(&driver, "Half a");
    // Then it asks, and another key takes the question back.
    driver.key(control('c'));
    assert!(bottom_bar(&driver).contains("Press C-c again to quit"));
    press(&mut driver, "j");
    assert!(!bottom_bar(&driver).contains("again to quit"));
    driver.key(control('c'));
    assert_eq!(driver.app().exit, None);
    assert_app_snapshots!(driver, "quit_prompt");
    driver.key(control('c'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
    assert_eq!(asked(&steady), []);
}

#[test]
fn c_c_interrupts_a_running_turn_before_it_clears_the_composer() {
    let steady = a_busy_steady();
    start_a_turn(&steady);
    let mut driver = open(&steady);
    press(&mut driver, "Next");
    driver.key(control('c'));
    driver.key(control('c'));
    assert_shows(&driver, "interrupting");
    assert_shows(&driver, "› Next ");
    steady.wait_for_request(|body| *body == interrupt_fix());
    // While the interrupt is on its way, the composer is next.
    driver.key(control('c'));
    assert_hides(&driver, "› Next");
    assert_eq!(driver.app().exit, None);
}

#[test]
fn c_d_on_an_empty_composer_asks_and_otherwise_deletes_forward() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    press(&mut driver, "abc");
    driver.key(KeyCode::Home);
    driver.key(control('d'));
    assert_shows(&driver, "› bc ");
    driver.key(KeyCode::End);
    driver.key(control('d'));
    assert_shows(&driver, "› bc ");
    assert!(!bottom_bar(&driver).contains("again to quit"));

    driver.key(KeyCode::Backspace);
    driver.key(KeyCode::Backspace);
    driver.key(control('d'));
    assert!(bottom_bar(&driver).contains("Press C-d again to quit"));
    // C-c doesn't answer what C-d asked.
    driver.key(control('c'));
    driver.key(control('c'));
    assert_eq!(driver.app().exit, None);
    press(&mut driver, "i");
    driver.key(control('d'));
    driver.key(control('d'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
}

#[test]
fn quitting_leaves_a_running_turn_alone() {
    let steady = a_busy_steady();
    start_a_turn(&steady);
    let mut driver = open(&steady);
    prefixed(&mut driver, 'd');
    assert_eq!(driver.app().exit, Some(Exit::Quit));
    assert_eq!(asked(&steady), []);

    // As do the two presses of C-d.
    let mut driver = open(&steady);
    driver.key(control('d'));
    driver.key(control('d'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
    assert_eq!(asked(&steady), []);
}

#[test]
fn the_emacs_preset_quits_with_c_d_and_with_c_x_c_c() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.save_config("keys.preset = 'emacs'");
    press(&mut driver, "a");
    driver.key(KeyCode::Home);
    driver.key(control('d'));
    assert_hides(&driver, "› a");
    driver.key(control('d'));
    assert!(bottom_bar(&driver).contains("Press C-d again to quit"));
    driver.key(control('d'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));

    let mut driver = open(&steady);
    driver.save_config("keys.preset = 'emacs'");
    driver.key(control('x'));
    driver.key(control('c'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
}

/// The column and row of the first place on the screen that has `text`.
#[track_caller]
fn place_of(driver: &Driver, text: &str) -> (u16, u16) {
    let screen = driver.screen();
    let found = screen.lines().enumerate().find_map(|(row, line)| {
        let line = line.trim_start_matches('"');
        let column = line[..line.find(text)?].chars().count();
        Some((u16::try_from(column).unwrap(), u16::try_from(row).unwrap()))
    });
    found.unwrap_or_else(|| panic!("no {text:?} in:\n{screen}"))
}

#[track_caller]
fn mouse_at(driver: &mut Driver, kind: MouseEventKind, (column, row): (u16, u16)) {
    driver.mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
}

/// Clicks the first place on the screen that has `text`.
#[track_caller]
fn click_on(driver: &mut Driver, text: &str) {
    let (column, row) = place_of(driver, text);
    mouse_at(
        driver,
        MouseEventKind::Down(MouseButton::Left),
        (column, row),
    );
}

#[test]
fn a_click_on_a_sidebar_row_opens_or_folds_it() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    click_on(&mut driver, "Harden CI  ");
    driver.wait_for(is_log);
    assert_open(&driver, "Harden CI");
    // A card's second line is the same row.
    click_on(&mut driver, "Needs you · local");
    assert_open(&driver, "Cut the first");
    click_on(&mut driver, "▸ Archived");
    assert_shows(&driver, "Try a spike");
    click_on(&mut driver, "Try a spike");
    assert_open(&driver, "Try a spike");
    click_on(&mut driver, "▾ Archived");
    assert_shows(&driver, "▸ Archived");
    click_on(&mut driver, "⚙ Settings");
    assert_open(&driver, "Settings");
    click_on(&mut driver, "◆ Needs you");
    assert_open(&driver, "Needs you");
    // A blank line between rows is no row.
    let (column, row) = place_of(&driver, "Harden CI  ");
    mouse_at(
        &mut driver,
        MouseEventKind::Down(MouseButton::Left),
        (column, row - 1),
    );
    assert_open(&driver, "Needs you");
    click_on(&mut driver, "+ New thread");
    steady.wait_for_request(|body| *body == create(STEAD));
}

#[test]
fn the_button_hides_and_shows_the_sidebar() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    click_on(&mut driver, "≡");
    assert_hides(&driver, "Command Palette");
    assert!(driver.app().remembered().sidebar_hidden);
    click_on(&mut driver, "≡");
    assert_shows(&driver, "Command Palette");
    assert!(!driver.app().remembered().sidebar_hidden);

    // Where it is a sheet, it has the button itself.
    driver.resize(Size::new(60, 20));
    click_on(&mut driver, "≡");
    assert_shows(&driver, "Command Palette");
    click_on(&mut driver, "≡");
    assert_hides(&driver, "Command Palette");
    assert!(!driver.app().remembered().sidebar_hidden);
}

#[test]
fn the_chips_and_the_regions_take_clicks() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    click_on(&mut driver, "stead ▾");
    assert_shows(&driver, "Projects ─");
    click_on(&mut driver, "/work/blog");
    assert_open(&driver, "blog / Post the news");
    // The bottom bar's: the Project, what needs the user and the help.
    click_on(&mut driver, " blog  ●");
    assert_shows(&driver, "Projects ─");
    driver.key(KeyCode::Esc);
    click_on(&mut driver, "F1 keys");
    assert_shows(&driver, "Keys ─");
    driver.key(KeyCode::Esc);
    click_on(&mut driver, "◆ 2  F1");
    assert_open(&driver, "Needs you");
    click_on(&mut driver, "⚙ Settings");
    assert_open(&driver, "Settings");

    click_on(&mut driver, "Post the news");
    // A click puts the focus on the conversation, and on the composer again.
    mouse_at(
        &mut driver,
        MouseEventKind::Down(MouseButton::Left),
        (60, 10),
    );
    press(&mut driver, "x");
    assert_hides(&driver, "› x");
    click_on(&mut driver, "› ");
    press(&mut driver, "y");
    assert_shows(&driver, "› y");
}

#[test]
fn a_popups_rows_take_clicks_and_a_click_outside_closes_it() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(alt('w'));
    // Inside it, but on no row.
    click_on(&mut driver, "Threads ─");
    assert_shows(&driver, "Threads ─");
    // The wheel moves through it.
    mouse_at(&mut driver, MouseEventKind::ScrollDown, (60, 10));
    mouse_at(&mut driver, MouseEventKind::ScrollUp, (60, 10));
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Fix the build");

    driver.key(alt('w'));
    // The sidebar's row of this Thread is under the popup, or beside it.
    mouse_at(
        &mut driver,
        MouseEventKind::Down(MouseButton::Left),
        (2, 16),
    );
    assert_hides(&driver, "Threads ─");
    assert_open(&driver, "Fix the build");

    driver.key(alt('w'));
    let (column, row) = place_of(&driver, "Enter opens");
    // The last row is just over the popup's foot.
    mouse_at(
        &mut driver,
        MouseEventKind::Down(MouseButton::Left),
        (column, row - 1),
    );
    assert_hides(&driver, "Threads ─");
    assert_open(&driver, "Harden CI");
}

/// Types the character that a Mac's Option composes.
fn type_with_option(driver: &mut Driver, typed: char) {
    driver.key(KeyCode::Char(typed));
}

#[test]
fn a_character_that_option_composed_brings_the_hint_once_on_this_device() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    type_with_option(&mut driver, '∆');
    // The character still goes where it was going.
    assert_shows(&driver, "› ∆ ");
    assert!(
        driver
            .app()
            .remembered()
            .hints_shown
            .contains("option_as_alt")
    );
    // It stays while the user types on.
    press(&mut driver, "ab");
    assert_shows(&driver, "Tip ─");
    assert_app_snapshots!(driver, "option_hint");
    click_on(&mut driver, "Tip ─");
    assert_hides(&driver, "Tip ─");
    type_with_option(&mut driver, '∆');
    assert_hides(&driver, "Tip ─");

    // Nor again after a restart.
    let remembered = driver.app().remembered();
    let mut driver = start(&steady, STEAD, remembered);
    driver.wait_for(is_log);
    type_with_option(&mut driver, '˚');
    assert_hides(&driver, "Tip ─");
}

#[test]
fn the_option_hint_goes_after_a_while() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    // A letter that some keyboard types is text, and brings no hint.
    type_with_option(&mut driver, 'Ô');
    assert_hides(&driver, "Tip ─");
    type_with_option(&mut driver, '∆');
    assert_shows(&driver, "so A-j didn't");
    assert_shows(&driver, "C-Space Down instead");
    for _ in 0..199 {
        driver.tick();
    }
    assert_shows(&driver, "Tip ─");
    driver.tick();
    assert_hides(&driver, "Tip ─");
}

#[test]
fn the_help_lists_the_keys_of_what_has_the_focus() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(KeyCode::F(1));
    assert_shows(&driver, " composer.insert");
    assert_shows(&driver, "Send the message");
    assert_app_snapshots!(driver, "help");
    // It scrolls on to the global keys, and stops at their end.
    driver.resize(Size::new(80, 24));
    assert_hides(&driver, "Go to Tab 9");
    for _ in 0..80 {
        driver.key(KeyCode::Down);
    }
    assert_shows(&driver, "Go to Tab 9");
    assert_hides(&driver, "Send the message");
    driver.key(KeyCode::Char('k'));
    assert_hides(&driver, "Go to Tab 9");
    mouse_at(&mut driver, MouseEventKind::ScrollDown, (60, 10));
    assert_shows(&driver, "Go to Tab 9");
    // Any other key closes it, and goes nowhere else.
    driver.key(KeyCode::Char('x'));
    assert_hides(&driver, "Keys ─");
    assert_hides(&driver, "› x");

    // What has the focus has its own keys, and the file's.
    driver.key(KeyCode::Esc);
    prefixed(&mut driver, '?');
    assert_shows(&driver, " composer.normal");
    prefixed(&mut driver, '?');
    driver.key(KeyCode::Esc);
    driver.save_config("keys.conversation.Q = 'next_thread'");
    prefixed(&mut driver, '?');
    assert_shows(&driver, " conversation");
    assert_shows(&driver, "Write in the composer");
    assert_shows(&driver, "Q");
    assert_hides(&driver, "composer.insert");
    prefixed(&mut driver, '?');
    assert_hides(&driver, "Keys ─");
}

#[test]
fn the_needs_you_page_folds_its_groups_and_opens_a_thread() {
    let steady = a_busy_steady();
    let mut driver = start(&steady, STEAD, ClientState::default());
    driver.wait_for(is_log);
    click_on(&mut driver, "◆ Needs you");
    assert_shows(&driver, "›   ◆ Run `git push --tags`?");
    assert_shows(&driver, "Enter open its Thread");

    // A row without a Thread has none to open, and this one says nothing more about itself.
    driver.key(KeyCode::Down);
    driver.key(KeyCode::Down);
    assert_shows(&driver, "›   ◆ steady.toml is broken");
    assert_hides(&driver, "open its Thread");
    assert_hides(
        &driver,
        "Cut the first release and write its notes for everyone ",
    );
    driver.key(KeyCode::Char('z'));
    assert_shows(&driver, "› ▸ Settings errors");
    assert_shows(&driver, "z fold or unfold");
    assert_hides(&driver, "steady.toml is broken");
    assert_eq!(
        driver
            .app()
            .remembered()
            .folds
            .get("needs_you.settings_error"),
        Some(&true)
    );
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "steady.toml is broken");

    // The mouse folds as well, and a second click on a row opens its Thread.
    click_on(&mut driver, "▾ Approvals");
    assert_hides(&driver, "git push");
    click_on(&mut driver, "▸ Approvals");
    click_on(&mut driver, "steady.toml is broken");
    assert_shows(&driver, "›   ◆ steady.toml is broken");
    click_on(&mut driver, "git push");
    assert_open(&driver, "Needs you");
    click_on(&mut driver, "git push");
    assert_open(&driver, "Cut the first release");

    // By key, too.
    click_on(&mut driver, "◆ Needs you   ");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Cut the first release");
    // Nothing was answered.
    assert_eq!(asked(&steady), []);
}

#[test]
fn a_quit_binding_of_two_keys_is_confirmed_by_pressing_it_again() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.save_config("keys.composer.insert.'prefix y' = 'quit_if_empty'");
    prefixed(&mut driver, 'y');
    assert!(bottom_bar(&driver).contains("again to quit"));
    prefixed(&mut driver, 'y');
    assert_eq!(driver.app().exit, Some(Exit::Quit));
}

#[test]
fn the_last_thread_is_still_reached_after_the_open_one_is_deleted() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(alt('5'));
    steady.delete_index_record("thread", "ci");
    driver.wait_for(is_index_change);
    assert_open(&driver, "Needs you");
    prefixed(&mut driver, 'l');
    assert_open(&driver, "Fix the build");
}

#[test]
fn the_option_hint_waits_behind_a_popup() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(alt('w'));
    type_with_option(&mut driver, '∆');
    for _ in 0..300 {
        driver.tick();
    }
    driver.key(KeyCode::Esc);
    assert_shows(&driver, "Tip ─");
}

#[test]
fn a_tight_bottom_bar_keeps_the_help_key() {
    let steady = a_busy_steady();
    add_project(&steady, "a-project-with-a-very-long-name");
    let mut driver = open(&steady);
    driver.key(alt('H'));
    driver.client_event(ClientEvent::Disconnected);
    driver.key(control(' '));
    driver.resize(Size::new(40, 20));
    let bar = bottom_bar(&driver);
    assert!(bar.contains(" PREFIX ") && bar.contains("F1 keys"), "{bar}");
}

#[test]
fn the_needs_you_keys_reach_threads_that_the_sidebar_leaves_out() {
    for (config, waiting) in [
        ("sidebar.hide_tagged = ['workflow']", "run"),
        ("sidebar.groups = ['drafts']", "run"),
        ("", "spike"),
    ] {
        let steady = a_busy_steady();
        steady.delete_index_record("needs_you", "n1");
        let tagged = json!({ "tags": ["workflow"] });
        add_thread(&steady, "run", "Nightly run", "01:00", tagged);
        steady.upsert_index_record("needs_you", "n3", json!({ "thread_id": waiting }));
        // Its record says that "release" waits on the user too.
        steady.upsert_index_record("thread", "release", json!({ "state": "idle" }));
        let mut driver = start(&steady, STEAD, ClientState::default());
        driver.wait_for(is_log);
        driver.save_config(config);
        assert_open(&driver, "Fix the build");
        let title = if waiting == "run" {
            "Nightly run"
        } else {
            "Try a spike"
        };
        for key in ['a', 'A'] {
            // From a Thread, and from a page.
            driver.key(alt(key));
            assert_open(&driver, title);
            driver.key(alt(key));
            assert!(bottom_bar(&driver).contains("No other Thread needs you"));
            click_on(&mut driver, "◆ 2  F1");
            driver.key(alt(key));
            assert_open(&driver, title);
            driver.key(alt('L'));
        }
    }
}

#[test]
fn the_needs_you_keys_take_the_listed_threads_first_and_then_the_rest() {
    let steady = a_busy_steady();
    let tagged = json!({ "tags": ["workflow"] });
    add_thread(&steady, "run", "Nightly run", "01:00", tagged);
    for (key, id) in [("n3", "run"), ("n4", "spike")] {
        steady.upsert_index_record("needs_you", key, json!({ "thread_id": id }));
    }
    let mut driver = start(&steady, STEAD, ClientState::default());
    driver.wait_for(is_log);
    driver.save_config("sidebar.hide_tagged = ['workflow']");
    // The one that the sidebar lists, then the ones it doesn't by their ids, and around.
    assert_open(&driver, "Fix the build");
    for title in ["Nightly run", "Try a spike", "Cut the first", "Nightly run"] {
        driver.key(alt('a'));
        assert_open(&driver, title);
    }
    driver.key(alt('A'));
    assert_open(&driver, "Cut the first");
}

/// Whether the bottom bar asks for a second press.
fn asks_to_quit(driver: &Driver) -> bool {
    bottom_bar(driver).contains("again to quit")
}

#[test]
fn a_paste_takes_the_quit_question_off_the_screen() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(control('d'));
    assert!(asks_to_quit(&driver));
    driver.paste("abc");
    assert!(!asks_to_quit(&driver));
    driver.key(control('d'));
    assert_eq!(driver.app().exit, None);

    // Where the paste goes nowhere, it takes the question back all the same.
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    driver.key(control('c'));
    driver.key(control('c'));
    assert!(asks_to_quit(&driver));
    driver.paste("abc");
    assert!(!asks_to_quit(&driver));
    driver.key(control('c'));
    assert_eq!(driver.app().exit, None);
}

#[test]
fn the_quit_question_goes_once_its_key_would_do_something_else() {
    // A Turn that starts meanwhile is what C-c would stop.
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(KeyCode::Esc);
    driver.key(control('c'));
    assert!(asks_to_quit(&driver));
    start_a_turn(&steady);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogEntry { .. }));
    assert!(!asks_to_quit(&driver));

    // A new Thread that opens takes the focus to its composer, where C-c leaves INSERT.
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    driver.key(alt('n'));
    driver.key(control('c'));
    driver.key(control('c'));
    assert!(asks_to_quit(&driver));
    driver.wait_for(is_response);
    assert!(!asks_to_quit(&driver));

    // Another config may give the key another meaning.
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(control('d'));
    driver.save_config("keys.composer.insert.C-d = 'none'");
    assert!(!asks_to_quit(&driver));
}

#[test]
fn the_quit_question_stays_while_its_key_still_quits() {
    let steady = a_busy_steady();
    let mut driver = open(&steady);
    driver.key(control('d'));
    driver.tick();
    driver.resize(Size::new(80, 24));
    mouse_at(&mut driver, MouseEventKind::ScrollUp, (60, 10));
    add_thread(&steady, "ci", "Harden CI", "03:00", json!({}));
    driver.wait_for(is_index_change);
    assert!(asks_to_quit(&driver));
    driver.key(control('d'));
    assert_eq!(driver.app().exit, Some(Exit::Quit));
}

#[test]
fn quit_if_empty_quits_wherever_it_is_bound() {
    let steady = a_busy_steady();
    for (config, key, places) in [
        ("keys.conversation.C-d = 'quit_if_empty'", 'd', 1),
        ("keys.global.C-q = 'quit_if_empty'", 'q', 3),
    ] {
        // In the conversation, in the sidebar and on a page.
        for place in 0..places {
            let mut driver = open(&steady);
            driver.save_config(config);
            driver.key(KeyCode::Esc);
            match place {
                0 => {}
                1 => {
                    driver.key(control('w'));
                    driver.key(KeyCode::Char('w'));
                }
                _ => click_on(&mut driver, "◆ Needs you"),
            }
            driver.key(control(key));
            assert!(asks_to_quit(&driver), "{config} {place}");
            assert_eq!(driver.app().exit, None);
            driver.key(control(key));
            assert_eq!(driver.app().exit, Some(Exit::Quit), "{config} {place}");
        }
    }
}

#[test]
fn the_quit_question_goes_once_the_focus_is_where_its_key_is_not_bound() {
    let steady = a_busy_steady();
    answer_create(&steady);
    let mut driver = open(&steady);
    driver.save_config("keys.preset = 'emacs'\nkeys.conversation.C-g = 'cancel'");
    driver.key(control('z'));
    driver.key(KeyCode::Char('N'));
    driver.key(control('x'));
    driver.key(KeyCode::Char('o'));
    driver.key(control('g'));
    assert!(asks_to_quit(&driver));
    // The new Thread opens, and takes the focus to its composer.
    driver.wait_for(is_response);
    assert!(!asks_to_quit(&driver));
}
