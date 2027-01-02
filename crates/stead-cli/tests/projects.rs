//! Golden tests for `pages::projects` and end-to-end project picker tests against the scripted
//! fake Steady.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::{self, ENVIRONMENT_ID, FakeSteady};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::{Color, Modifier};
use serde_json::{Value, json};
use stead_cli::app::pages::projects::{
    ALL_PROJECTS_NAME, NewThreadRow, PickerRow, ProjectEntry, new_thread_rows, picker_rows,
};
use stead_cli::config::{ClientState, ProjectKey, View};
use stead_cli::connect::EnvironmentName;
use stead_client::ClientEvent;
use stead_protocol::request::{
    ErrorCode, Outcome, Page, RequestBody, RequestError, ResponseBody, ViewedObject,
};
use stead_protocol::thread::ThreadState;
use stead_protocol::thread_log::ThreadId;

type Driver = AppDriver<SteadTui>;

fn project(id: &str, name: &str, active: bool, missing: bool) -> ProjectEntry {
    ProjectEntry {
        id: id.to_owned(),
        name: name.to_owned(),
        active,
        missing,
    }
}

fn ids(rows: Vec<PickerRow>) -> Vec<String> {
    rows.into_iter()
        .map(|row| match row {
            PickerRow::AllProjects => ALL_PROJECTS_NAME.to_owned(),
            PickerRow::Project(entry) => entry.id,
        })
        .collect()
}

fn entries_of(rows: Vec<PickerRow>) -> Vec<ProjectEntry> {
    rows.into_iter()
        .filter_map(|row| match row {
            PickerRow::AllProjects => None,
            PickerRow::Project(entry) => Some(entry),
        })
        .collect()
}

#[test]
fn empty_query_orders_all_projects_then_active_then_inactive_alphabetically() {
    let entries = vec![
        project("z-inact", "Zebra", false, false),
        project("b-act", "beta", true, false),
        project("a-inact", "alpha", false, true),
        project("a-act", "Alpha-Active", true, true),
        project("c-inact", "Beta-Idle", false, false),
        project("id-2", "dup", true, false),
        project("id-1", "Dup", true, false),
    ];

    let rows = picker_rows(&entries, "");
    assert_eq!(
        ids(rows.clone()),
        [
            "All Projects",
            "a-act",
            "b-act",
            "id-1",
            "id-2",
            "a-inact",
            "c-inact",
            "z-inact"
        ]
    );
    let projects = entries_of(rows.clone());
    assert!(projects[0].active && projects[0].missing);
    assert!(!projects[4].active && projects[4].missing);
    assert_eq!(ids(picker_rows(&entries, "   ")), ids(rows));

    // Control characters are stripped via `one_line` before alphabetical sorting.
    let with_ctrl = vec![
        project("beta", "beta", true, false),
        project("alpha", "\u{1b}[31malpha", true, false),
    ];
    assert_eq!(
        ids(picker_rows(&with_ctrl, "")),
        ["All Projects", "alpha", "beta"]
    );
}

#[test]
fn query_ranks_all_projects_alongside_projects_ignoring_active_part() {
    let entries = vec![
        project("all-dup", "all projects", false, false),
        project("alpha", "alpha", true, false),
        project("my-all", "my-all", false, false),
        project("small", "small", true, false),
    ];

    // On exact score + name tie, All Projects precedes a concrete Project with the same name.
    assert_eq!(
        ids(picker_rows(&entries, "all")),
        ["All Projects", "all-dup", "my-all", "small"]
    );
    // Word-boundary match on "Projects" matches All Projects and the concrete "all projects" Project.
    assert_eq!(
        ids(picker_rows(&entries, "proj")),
        ["All Projects", "all-dup"]
    );
    // Subsequence match keeps All Projects searchable.
    assert_eq!(
        ids(picker_rows(&entries, "ap")),
        ["alpha", "All Projects", "all-dup"]
    );
}

#[test]
fn query_ranks_every_row_by_fuzzy_match_ignoring_active_part() {
    let entries = vec![
        project("blog", "blog", true, false),
        project("stead", "stead", true, false),
        project("studio", "studio", false, false),
        project("my-std", "my-std", false, true),
        project("std-app", "Std-App", false, false),
        project("std-lib", "std-lib", true, false),
    ];

    // Prefix ("Std-App", "std-lib") > word-boundary substring ("my-std")
    // > tighter subsequence ("studio", spread 3) > wider subsequence ("stead", spread 4).
    // Active/inactive status does not affect order or tie-breaking ("Std-App" before "std-lib").
    assert_eq!(
        ids(picker_rows(&entries, "STD")),
        ["std-app", "std-lib", "my-std", "studio", "stead"]
    );
    assert!(picker_rows(&entries, "zzz").is_empty());
}

#[test]
fn query_ranks_prefix_boundary_substring_slash_titles_and_wide_subsequences() {
    let entries = vec![
        project("subseq", "s_x_t_x_a", true, false),
        project("substr", "xstax", true, false),
        project("bound", "my-sta", false, false),
        project("pref", "Staged", false, false),
        project("cafe", "café-api", false, false),
        project("slash", "org/repo", false, false),
        project("substr-org", "forget", true, false),
        project("wide", "a-very-long-unrelated-name-with-z", true, false),
        project("tight", "a-z", false, false),
    ];

    assert_eq!(
        ids(picker_rows(&entries, "sta")),
        ["pref", "bound", "substr", "subseq"]
    );
    assert_eq!(ids(picker_rows(&entries, "CAFÉ")), ["cafe"]);
    // `/` does not demote a title prefix below a substring elsewhere.
    assert_eq!(ids(picker_rows(&entries, "org")), ["slash", "substr-org"]);
    // Later word-boundary match beats an earlier non-boundary substring.
    let bar = vec![
        project("sub", "xbar", true, false),
        project("late-bound", "xbar-bar", false, false),
    ];
    assert_eq!(ids(picker_rows(&bar, "bar")), ["late-bound", "sub"]);
    // Wide subsequences stay searchable and rank behind tighter ones.
    assert_eq!(ids(picker_rows(&entries, "az")), ["tight", "wide"]);
    // Contextual lowercasing matches Greek final sigma on both query and name.
    let greek = vec![project("as", "ΑΣ", true, false)];
    assert_eq!(ids(picker_rows(&greek, "ΑΣ")), ["as"]);
    assert_eq!(ids(picker_rows(&greek, "ας")), ["as"]);
    // Subsequence spread uses the tightest occurrence, not the first greedy match.
    // "All Projects" also matches "ac" with a wider spread (10), so it ranks last.
    let tight_subseq = vec![
        project("wide-ac", "a-xxx-c", true, false),
        project("tight-ac", "a-xxxx-a-c", false, false),
    ];
    assert_eq!(
        ids(picker_rows(&tight_subseq, "ac")),
        ["tight-ac", "wide-ac", "All Projects"]
    );
}

#[test]
fn new_thread_rows_order_projects_then_unadded_directory_or_clone_source() {
    let entries = vec![
        project("stead", "Stead", true, false),
        project("blog", "blog", false, false),
        project("slash", "soodoh/stead", false, false),
    ];
    let path_of = |id: &str| Some(format!("/work/{id}"));

    // Blank query lists every Project in picker order (active then inactive), never All Projects.
    assert_eq!(
        new_thread_rows(&entries, path_of, &[], ""),
        vec![
            NewThreadRow::Project(entries[0].clone()),
            NewThreadRow::Project(entries[1].clone()),
            NewThreadRow::Project(entries[2].clone()),
        ]
    );

    // Fuzzy query ranks Projects without All Projects and adds no clone/directory row.
    assert_eq!(
        new_thread_rows(&entries, path_of, &[], "ste"),
        vec![
            NewThreadRow::Project(entries[0].clone()),
            NewThreadRow::Project(entries[2].clone()),
        ]
    );

    // `owner/repo` keeps matching Projects first, then appends the clone row.
    assert_eq!(
        new_thread_rows(&entries, path_of, &[], "soodoh/stead"),
        vec![
            NewThreadRow::Project(entries[2].clone()),
            NewThreadRow::Clone {
                source: "soodoh/stead".to_owned(),
                repo_name: "stead".to_owned(),
            },
        ]
    );

    // Full git URLs and SSH/SCP remotes produce a clone row.
    for (url, repo_name) in [
        ("https://github.com/soodoh/demo.git", "demo"),
        ("git@github.com:soodoh/demo.git", "demo"),
        ("ssh://git@example.com/team/demo", "demo"),
    ] {
        assert_eq!(
            new_thread_rows(&entries, path_of, &[], url),
            vec![NewThreadRow::Clone {
                source: url.to_owned(),
                repo_name: repo_name.to_owned(),
            }],
            "{url}"
        );
    }

    // Bare `/` never offers an add-folder row (even when a Project title contains `/`).
    for bare in ["/", "//"] {
        assert!(
            new_thread_rows(&entries, path_of, &[], bare)
                .into_iter()
                .all(|row| matches!(row, NewThreadRow::Project(_))),
            "{bare}"
        );
    }

    // Invalid clone sources offer no clone or directory row.
    for bad in ["foo/bar/baz", "-bad/repo", "https://", "ext::/tmp/r"] {
        assert_eq!(
            new_thread_rows(&entries, path_of, &[], bad),
            vec![],
            "{bad}"
        );
    }

    // An absolute path matching an existing Project returns that Project without a duplicate add row.
    assert_eq!(
        new_thread_rows(&entries, path_of, &[], "/work/stead/"),
        vec![NewThreadRow::Project(entries[0].clone())]
    );

    // An unadded absolute path offers a Directory row with trailing slash normalized.
    assert_eq!(
        new_thread_rows(&entries, path_of, &[], "/work/new-repo/"),
        vec![NewThreadRow::Directory("/work/new-repo".to_owned())]
    );
    // Paths containing control characters are rejected.
    assert_eq!(
        new_thread_rows(&entries, path_of, &[], "/work/\x1b[31mrepo"),
        vec![]
    );
}

#[test]
fn new_thread_rows_put_suggested_directories_between_projects_and_clone() {
    let entries = vec![
        project("stead", "Stead", true, false),
        project("slash", "soodoh/stead", false, false),
    ];
    let path_of = |id: &str| Some(format!("/work/{id}"));
    let suggested = |paths: &[&str]| {
        paths
            .iter()
            .map(|&path| path.to_owned())
            .collect::<Vec<_>>()
    };
    let directory = |path: &str| NewThreadRow::Directory(path.to_owned());

    // One that became a Project since Steady suggested it isn't offered twice.
    assert_eq!(
        new_thread_rows(
            &entries,
            path_of,
            &suggested(&["/work/stead", "/home/me/dotfiles"]),
            ""
        ),
        vec![
            NewThreadRow::Project(entries[0].clone()),
            NewThreadRow::Project(entries[1].clone()),
            directory("/home/me/dotfiles"),
        ]
    );

    assert_eq!(
        new_thread_rows(
            &entries,
            path_of,
            &suggested(&["/code/soodoh/stead"]),
            "soodoh/stead"
        ),
        vec![
            NewThreadRow::Project(entries[1].clone()),
            directory("/code/soodoh/stead"),
            NewThreadRow::Clone {
                source: "soodoh/stead".to_owned(),
                repo_name: "stead".to_owned(),
            },
        ]
    );

    // A typed path comes before the suggestions that merely match it, and only once.
    assert_eq!(
        new_thread_rows(
            &entries,
            path_of,
            &suggested(&["/code/app-old", "/code/app"]),
            "/code/app/"
        ),
        vec![directory("/code/app"), directory("/code/app-old")]
    );
}

fn add_project(steady: &FakeSteady, id: &str, title: &str, missing: bool) {
    let record = json!({
        "path": format!("/work/{id}"),
        "title": title,
        "missing": missing,
    });
    steady.upsert_index_record("project", id, record);
}

fn add_thread(
    steady: &FakeSteady,
    project_id: &str,
    id: &str,
    title: &str,
    updated_at: &str,
    more: Value,
) {
    let mut thread = json!({
        "cwd": format!("/work/{project_id}"),
        "title": title,
        "profile": "claude",
        "harness": "claude",
        "state": "idle",
        "project_id": project_id,
        "updated_at": format!("2026-12-24T{updated_at}:00.000Z"),
    });
    let fields = more.as_object().unwrap().clone();
    thread.as_object_mut().unwrap().extend(fields);
    steady.append_thread_log(&ThreadId::new(id), []);
    steady.upsert_index_record("thread", id, thread);
}

fn a_picker_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    // Active Projects (out of alphabetical order, mixed case, one missing).
    add_project(&steady, "stead", "Stead", false);
    add_project(&steady, "gone-active", "Old-API", true);
    add_project(&steady, "blog", "blog", false);
    // Inactive Projects (empty or archived-only, one missing).
    add_project(&steady, "alpha", "Alpha", false);
    add_project(&steady, "gone-idle", "Archive-Repo", true);
    add_project(&steady, "zeta", "zeta", false);

    add_thread(&steady, "stead", "s-old", "Older stead", "09:00", json!({}));
    add_thread(
        &steady,
        "stead",
        "s-new",
        "Newest stead",
        "11:55",
        json!({}),
    );
    add_thread(&steady, "blog", "b-1", "Write post", "10:00", json!({}));
    add_thread(
        &steady,
        "gone-active",
        "g-1",
        "Legacy fix",
        "08:00",
        json!({}),
    );
    add_thread(
        &steady,
        "alpha",
        "a-arch",
        "Archived alpha",
        "07:00",
        json!({ "archived": true }),
    );
    add_thread(
        &steady,
        "gone-idle",
        "gi-arch",
        "Archived missing",
        "06:00",
        json!({ "archived": true }),
    );
    steady
}

fn is_index(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. })
}

fn is_log(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ThreadLogSnapshot { .. })
}

fn is_response(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::Response { .. }) && !is_background_response(event)
}

/// Whether `event` answers a request that the tests don't drive: View activity, or the New thread
/// picker's `directory_suggest`, which a fake Steady with no responder for it refuses.
fn is_background_response(event: &ClientEvent) -> bool {
    let is_suggestion = match event {
        ClientEvent::Response { outcome, .. } => match outcome {
            Outcome::Result(ResponseBody::DirectorySuggestions { .. }) => true,
            Outcome::Error(error) => error.message.contains("DirectorySuggest"),
            Outcome::Result(_) => false,
        },
        _ => false,
    };
    is_suggestion || common::is_view_response(event)
}

fn open(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(
        SteadTui::on_device("/work/stead", ClientState::default()),
        steady.client(),
    );
    driver.tick();
    driver.wait_for(is_index);
    driver.wait_for(is_log);
    driver
}

fn control(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL)
}

fn alt(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::ALT)
}

fn prefixed(driver: &mut Driver, key: char) {
    driver.key(control(' '));
    driver.key(KeyCode::Char(key));
}

fn press(driver: &mut Driver, keys: &str) {
    for key in keys.chars() {
        driver.key(KeyCode::Char(key));
    }
}

fn place_of(driver: &Driver, text: &str) -> (u16, u16) {
    let screen = driver.screen();
    for (row, line) in screen.lines().enumerate() {
        let line = line.trim_start_matches('"');
        if let Some(byte) = line.find(text) {
            let col = unicode_width::UnicodeWidthStr::width(&line[..byte]);
            return (u16::try_from(col).unwrap(), u16::try_from(row).unwrap());
        }
    }
    panic!("no {text:?} in:\n{screen}");
}

fn click_on(driver: &mut Driver, text: &str) {
    let (column, row) = place_of(driver, text);
    let kind = MouseEventKind::Down(MouseButton::Left);
    driver.mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
}

fn header(driver: &Driver) -> String {
    driver
        .screen()
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn bottom_bar(driver: &Driver) -> String {
    driver
        .screen()
        .lines()
        .last()
        .unwrap_or_default()
        .to_owned()
}

fn assert_shows(driver: &Driver, text: &str) {
    let screen = driver.screen();
    assert!(screen.contains(text), "no {text:?} in:\n{screen}");
}

fn assert_open(driver: &Driver, text: &str) {
    let header = header(driver);
    assert!(
        header.contains(text),
        "expected {text:?} in header:\n{header}"
    );
}

fn picker_text(driver: &Driver) -> String {
    let screen = driver.screen();
    let mut lines = screen.lines();
    let mut inside = Vec::new();
    for line in &mut lines {
        if line.contains("╭ Projects ") {
            inside.push(line);
            break;
        }
    }
    for line in lines {
        inside.push(line);
        if line.contains("╰ ") {
            break;
        }
    }
    assert!(!inside.is_empty(), "project picker is not open:\n{screen}");
    inside.join("\n")
}

fn row_positions<'a>(driver: &Driver, names: &[&'a str]) -> Vec<&'a str> {
    let picker = picker_text(driver);
    let mut found: Vec<_> = names
        .iter()
        .filter_map(|name| Some((picker.find(name)?, *name)))
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, name)| name).collect()
}

fn cell_at(driver: &Driver, text: &str) -> ratatui::buffer::Cell {
    let (col, row) = place_of(driver, text);
    driver.buffer()[(col, row)].clone()
}

fn asked(steady: &FakeSteady) -> Vec<RequestBody> {
    steady
        .requests()
        .into_iter()
        .map(|request| request.body)
        .filter(|body| {
            !matches!(
                body,
                RequestBody::Subscribe { .. }
                    | RequestBody::Unsubscribe { .. }
                    | RequestBody::ViewActivity { .. }
                    | RequestBody::ViewClose { .. }
                    | RequestBody::SettingsSchema
                    | RequestBody::SettingsText
                    | RequestBody::DirectorySuggest { .. }
            )
        })
        .collect()
}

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

fn one(project_id: &str) -> ProjectKey {
    ProjectKey::One {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
        project_id: project_id.to_owned(),
    }
}

fn thread_view(id: &str) -> View {
    View::Thread {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
        thread_id: ThreadId::new(id),
    }
}

#[test]
fn pill_and_prefix_s_open_picker_with_active_then_dimmed_inactive_and_missing_badge() {
    let steady = a_picker_steady();
    let mut driver = open(&steady);

    prefixed(&mut driver, 's');
    let order = [
        "All Projects",
        "blog",
        "Old-API",
        "Stead",
        "Alpha",
        "Archive-Repo",
        "zeta",
    ];
    assert_eq!(row_positions(&driver, &order), order);
    // All Projects and active row names are regular; inactive row names are dimmed.
    assert!(
        !cell_at(&driver, "All Projects")
            .modifier
            .contains(Modifier::DIM)
    );
    assert!(cell_at(&driver, "Alpha").modifier.contains(Modifier::DIM));
    assert!(!cell_at(&driver, "blog").modifier.contains(Modifier::DIM));
    let old_api_missing = cell_at(&driver, "Old-API [missing]");
    assert_eq!(old_api_missing.symbol(), "O");
    let (old_col, old_row) = place_of(&driver, "Old-API [missing]");
    let badge_cell = &driver.buffer()[(old_col + "Old-API ".len() as u16, old_row)];
    assert_eq!(badge_cell.fg, Color::Yellow);
    assert!(!badge_cell.modifier.contains(Modifier::DIM));
    let (idle_col, idle_row) = place_of(&driver, "Archive-Repo [missing]");
    let idle_badge_cell = &driver.buffer()[(idle_col + "Archive-Repo ".len() as u16, idle_row)];
    assert_eq!(idle_badge_cell.fg, Color::Yellow);
    assert!(idle_badge_cell.modifier.contains(Modifier::DIM));
    assert_app_snapshots!(driver, "project_picker");

    driver.key(KeyCode::Esc);
    assert!(!driver.screen().contains("╭ Projects "));

    // Clicking the Project pill opens the same picker.
    click_on(&mut driver, "Stead ▾");
    assert_eq!(row_positions(&driver, &order), order);
}

#[test]
fn typing_in_project_picker_ranks_matches_ignoring_parts() {
    let steady = a_picker_steady();
    let mut driver = open(&steady);

    prefixed(&mut driver, 's');
    press(&mut driver, "a");
    // "All Projects", "Alpha", and "Archive-Repo" (prefixes, tier 0) rank above "Old-API"
    // (word-boundary "API", tier 1), "Stead" and "zeta" (substring, tier 2, alphabetical).
    let expected = [
        "All Projects",
        "Alpha",
        "Archive-Repo",
        "Old-API",
        "Stead",
        "zeta",
    ];
    assert_eq!(row_positions(&driver, &expected), expected);
    let picker = picker_text(&driver);
    assert!(!picker.contains("blog"));

    // Selecting All Projects switches to it, and reopening the picker selects row 0.
    press(&mut driver, "ll");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "All Projects ▾");
    assert!(bottom_bar(&driver).contains("Switched to All Projects"));
    assert_eq!(
        driver.app().remembered().last_project,
        Some(ProjectKey::All)
    );
    prefixed(&mut driver, 's');
    assert!(picker_text(&driver).contains("› All Projects"));
    // Confirming All Projects while already on it leaves the View unchanged.
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "All Projects ▾");
}

#[test]
fn choosing_projects_opens_last_view_or_newest_thread_or_new_draft_and_keeps_missing_reachable() {
    let steady = a_picker_steady();
    answer_create(&steady);
    // Start in `blog` so `stead`'s remembered `s-old` View isn't overwritten by startup.
    let mut state = ClientState::default();
    state.last_views.insert(one("stead"), thread_view("s-old"));
    let mut driver = AppDriver::new(SteadTui::on_device("/work/blog", state), steady.client());
    driver.tick();
    driver.wait_for(is_index);
    driver.wait_for(is_log);

    // Active Project with last View returns to that View.
    prefixed(&mut driver, 's');
    press(&mut driver, "stead");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Stead / Older stead");

    // Active Project without last View opens its most recent active Thread.
    add_project(&steady, "docs", "Docs", false);
    add_thread(&steady, "docs", "d-old", "Old doc", "08:00", json!({}));
    add_thread(&steady, "docs", "d-new", "New doc", "11:00", json!({}));
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    prefixed(&mut driver, 's');
    press(&mut driver, "docs");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Docs / New doc");

    // Missing active Project stays reachable and opens its Thread.
    prefixed(&mut driver, 's');
    press(&mut driver, "old-api");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Old-API / Legacy fix");

    // Missing inactive Project does not ask Steady to create a Draft and lands in Needs you.
    prefixed(&mut driver, 's');
    press(&mut driver, "archive-repo");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Archive-Repo / Needs you");
    assert_eq!(asked(&steady), []);

    // Non-missing inactive Project sends ThreadCreate and opens the new Draft.
    prefixed(&mut driver, 's');
    press(&mut driver, "alpha");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert_open(&driver, "Alpha / New thread");
    assert_eq!(
        asked(&steady),
        [RequestBody::ThreadCreate {
            cwd: "/work/alpha".to_owned(),
            title: None,
            options: None,
            workspace: None,
        }]
    );
}

#[test]
fn failing_draft_creation_on_inactive_project_lands_in_its_needs_you() {
    let steady = a_picker_steady();
    steady.respond_with(|body, _| {
        matches!(body, RequestBody::ThreadCreate { .. }).then(|| {
            Outcome::Error(RequestError {
                code: ErrorCode::InvalidCwd,
                message: "directory not found".to_owned(),
                details: None,
            })
        })
    });
    let mut driver = open(&steady);

    prefixed(&mut driver, 's');
    press(&mut driver, "zeta");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert_open(&driver, "zeta / Needs you");
    assert!(driver.screen().contains("directory not found"));
}

#[test]
fn alt_h_and_alt_l_step_in_picker_order() {
    let steady = a_picker_steady();
    answer_create(&steady);
    let mut driver = open(&steady);

    // Picker order: All Projects, blog, Old-API, Stead, Alpha, Archive-Repo, zeta.
    // Starting on Stead (index 3):
    driver.key(alt('H'));
    assert_open(&driver, "Old-API / Legacy fix");
    driver.key(alt('H'));
    assert_open(&driver, "blog / Write post");
    driver.key(alt('H'));
    assert_shows(&driver, "All Projects ▾");
    assert!(bottom_bar(&driver).contains("Switched to All Projects"));
    driver.key(alt('L'));
    assert_open(&driver, "blog / Write post");
    driver.key(alt('L'));
    assert_open(&driver, "Old-API / Legacy fix");
    driver.key(alt('L'));
    assert_open(&driver, "Stead / Newest stead");
    driver.key(alt('L'));
    driver.wait_for(is_response);
    assert_open(&driver, "Alpha / New thread");
}

#[test]
fn switch_project_returns_to_remembered_page_view_and_blank_draft_only_project() {
    let steady = a_picker_steady();
    answer_create(&steady);
    // Start in `blog` so `stead`'s remembered `View::Usage` isn't overwritten by startup.
    let mut state = ClientState::default();
    state.last_views.insert(one("stead"), View::Usage);
    let mut driver = AppDriver::new(SteadTui::on_device("/work/blog", state), steady.client());
    driver.tick();
    driver.wait_for(is_index);
    driver.wait_for(is_log);

    // Switching to `stead` restores its remembered page View rather than falling back to a Thread.
    prefixed(&mut driver, 's');
    press(&mut driver, "stead");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Stead / Usage");

    // Revisiting a blank-Draft-only Project returns to its blank Draft (not Needs you).
    add_project(&steady, "blank-only", "Blank-Only", false);
    add_thread(
        &steady,
        "blank-only",
        "bo-draft",
        "",
        "11:00",
        json!({ "title": null, "empty": true }),
    );
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    prefixed(&mut driver, 's');
    press(&mut driver, "blank-only");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Blank-Only / New thread");

    // Entering an inactive Project, leaving without typing, and returning reopens that same Draft.
    prefixed(&mut driver, 's');
    press(&mut driver, "alpha");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert_open(&driver, "Alpha / New thread");
    prefixed(&mut driver, 's');
    press(&mut driver, "blog");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "blog / Write post");
    prefixed(&mut driver, 's');
    press(&mut driver, "alpha");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Alpha / New thread");
    let creates = asked(&steady)
        .into_iter()
        .filter(|body| matches!(body, RequestBody::ThreadCreate { .. }))
        .count();
    assert_eq!(creates, 1);
}

#[test]
fn switching_between_inactive_projects_keeps_pending_draft_text_separate() {
    let steady = a_picker_steady();
    steady.append_thread_log(&ThreadId::new("created-alpha"), []);
    steady.append_thread_log(&ThreadId::new("created-zeta"), []);
    steady.respond_with(|body, _| {
        let RequestBody::ThreadCreate { cwd, .. } = body else {
            return None;
        };
        let id = if cwd == "/work/alpha" {
            "created-alpha"
        } else {
            "created-zeta"
        };
        let thread = fake_steady::a_thread(id, cwd, None, ThreadState::Idle);
        Some(Outcome::Result(ResponseBody::ThreadCreated {
            thread: Box::new(thread),
        }))
    });
    let mut driver = open(&steady);

    // Switch to inactive `Alpha`, type before its `ThreadCreate` response is pumped, then switch
    // to inactive `zeta` and type there too.
    prefixed(&mut driver, 's');
    press(&mut driver, "alpha");
    driver.key(KeyCode::Enter);
    press(&mut driver, "notes for alpha");

    prefixed(&mut driver, 's');
    press(&mut driver, "zeta");
    driver.key(KeyCode::Enter);
    press(&mut driver, "notes for zeta");

    // Wait for both `ThreadCreate` responses.
    let mut created = 0;
    while created < 2 {
        driver.wait_for(|event| {
            matches!(
                event,
                ClientEvent::Response {
                    outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                    ..
                }
            )
        });
        created += 1;
    }

    assert_open(&driver, "zeta / New thread");
    assert!(driver.screen().contains("notes for zeta"));
    assert!(!driver.screen().contains("notes for alpha"));

    // Returning to `Alpha` shows its stashed Draft text without `zeta`'s text.
    prefixed(&mut driver, 's');
    press(&mut driver, "alpha");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Alpha / New thread");
    assert!(driver.screen().contains("notes for alpha"));
    assert!(!driver.screen().contains("notes for zeta"));
}

#[test]
fn wrap_around_narrow_missing_badge_and_archived_thread_of_missing_project() {
    let steady = a_picker_steady();
    add_project(
        &steady,
        "zzz-very-long-missing-project-name",
        "ZZZ-Very-Long-Missing-Project-Name",
        true,
    );
    let mut driver = open(&steady);

    // Narrow 60x20 picker preserves the `[missing]` badge even on a long Project name.
    driver.resize(ratatui::layout::Size::new(60, 20));
    prefixed(&mut driver, 's');
    press(&mut driver, "very-long");
    assert!(picker_text(&driver).contains("[missing]"));
    driver.key(KeyCode::Esc);
    driver.resize(ratatui::layout::Size::new(120, 40));

    // Missing inactive Project still exposes and opens its archived Thread from the sidebar.
    prefixed(&mut driver, 's');
    press(&mut driver, "archive-repo");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Archive-Repo / Needs you");
    assert!(driver.screen().contains("Archived"));
    prefixed(&mut driver, 'w');
    press(&mut driver, "archived missing");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Archive-Repo / Archived missing");

    // `A-H` steps from `blog` to `All Projects`, then wraps to the last inactive Project;
    // `A-L` steps back to `All Projects`, then `blog`.
    prefixed(&mut driver, 's');
    press(&mut driver, "blog");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "blog / Write post");
    driver.key(alt('H'));
    assert_shows(&driver, "All Projects ▾");
    driver.key(alt('H'));
    assert_open(&driver, "ZZZ-Very-Long-Missing-Project-Name / Needs you");
    driver.key(alt('L'));
    assert_shows(&driver, "All Projects ▾");
    driver.key(alt('L'));
    assert_open(&driver, "blog / Write post");
}

#[test]
fn switching_to_all_projects_restores_remembered_page_and_blank_draft_and_restarts_there() {
    let steady = a_picker_steady();
    let mut state = ClientState::default();
    state.last_views.insert(ProjectKey::All, View::Usage);
    let mut driver = AppDriver::new(SteadTui::on_device("/work/blog", state), steady.client());
    driver.tick();
    driver.wait_for(is_index);
    driver.wait_for(is_log);

    // Choosing All Projects restores its remembered unscoped page View and records last_project.
    prefixed(&mut driver, 's');
    press(&mut driver, "all");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "All Projects / Usage");
    assert_eq!(
        driver.app().remembered().last_project,
        Some(ProjectKey::All)
    );

    // Restarting outside any Project directory after leaving All Projects selected opens it.
    let saved = driver.app().remembered();
    let mut restarted = AppDriver::new(SteadTui::on_device("/tmp", saved), steady.client());
    restarted.tick();
    restarted.wait_for(is_index);
    assert_shows(&restarted, "All Projects ▾");
    assert!(bottom_bar(&restarted).contains("Opened All Projects"));

    // Switching to All Projects also restores a remembered blank Draft.
    add_thread(
        &steady,
        "blog",
        "b-blank",
        "",
        "11:59",
        json!({ "title": null, "empty": true }),
    );
    let mut blank_state = ClientState::default();
    blank_state
        .last_views
        .insert(ProjectKey::All, thread_view("b-blank"));
    let mut blank_driver = AppDriver::new(
        SteadTui::on_device("/work/stead", blank_state),
        steady.client(),
    );
    blank_driver.tick();
    blank_driver.wait_for(is_index);
    blank_driver.wait_for(is_log);
    prefixed(&mut blank_driver, 's');
    press(&mut blank_driver, "all");
    blank_driver.key(KeyCode::Enter);
    assert_open(&blank_driver, "blog / New thread");
}

#[test]
fn archiving_last_active_thread_switches_to_all_projects_and_skips_archived_memory() {
    fn archive_only_thread(last_all_view: View) -> Driver {
        let steady = FakeSteady::new();
        add_project(&steady, "stead", "Stead", false);
        add_project(&steady, "blog", "blog", false);
        add_thread(&steady, "stead", "only", "Only thread", "11:00", json!({}));
        add_thread(&steady, "blog", "b-1", "Write post", "10:00", json!({}));
        steady.respond_with(|body, _| {
            matches!(body, RequestBody::ThreadArchive { .. })
                .then_some(Outcome::Result(ResponseBody::ThreadArchived))
        });

        let mut state = ClientState::default();
        state.last_views.insert(ProjectKey::All, last_all_view);
        let mut driver = AppDriver::new(SteadTui::on_device("/work/stead", state), steady.client());
        driver.tick();
        driver.wait_for(is_index);
        driver.wait_for(is_log);
        driver.key(KeyCode::Esc);
        driver.key(KeyCode::Esc);
        driver.key(control('w'));
        driver.key(KeyCode::Char('w'));
        driver.key(KeyCode::Char('D'));
        driver.key(KeyCode::Enter);
        steady.wait_for_request(|body| {
            *body
                == RequestBody::ThreadArchive {
                    thread_id: ThreadId::new("only"),
                }
        });
        driver.wait_for(|event| {
            matches!(
                event,
                ClientEvent::Response {
                    outcome: Outcome::Result(ResponseBody::ThreadArchived),
                    ..
                }
            )
        });
        driver
    }

    // When All Projects remembered the Thread being archived, fallback picks another active Thread.
    let driver = archive_only_thread(thread_view("only"));
    assert_open(&driver, "blog / Write post");
    assert_shows(&driver, "All Projects ▾");
    assert_eq!(
        driver.app().remembered().last_project,
        Some(ProjectKey::All)
    );
    assert!(bottom_bar(&driver).contains("Archived the Thread; switched to All Projects"));

    // When All Projects remembered a page View, archiving the last active Thread restores it.
    let page_driver = archive_only_thread(View::Usage);
    assert_open(&page_driver, "All Projects / Usage");
    assert_eq!(
        page_driver.app().remembered().last_project,
        Some(ProjectKey::All)
    );
}

#[test]
fn all_projects_sidebar_shows_sections_with_project_chips_and_unscoped_page_routes() {
    let steady = FakeSteady::new();
    steady.respond_with(|body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ViewClose { .. } => Some(Outcome::Result(ResponseBody::ViewClosed)),
        _ => None,
    });
    add_project(&steady, "stead", "stead", false);
    add_project(&steady, "blog", "blog", false);
    add_thread(
        &steady,
        "stead",
        "s-draft",
        "",
        "09:00",
        json!({ "title": null, "empty": true }),
    );
    add_thread(
        &steady,
        "blog",
        "b-pinned",
        "Ship launch",
        "08:00",
        json!({ "pinned": true, "state": "waiting_on_user" }),
    );
    add_thread(
        &steady,
        "stead",
        "s-active",
        "Fix the build",
        "11:00",
        json!({}),
    );
    add_thread(
        &steady,
        "stead",
        "s-arch-draft",
        "Draft notes",
        "07:00",
        json!({ "archived": true, "draft": "Later" }),
    );
    add_thread(
        &steady,
        "blog",
        "b-arch-long",
        "Investigate the flaky network retry timeout",
        "06:00",
        json!({ "archived": true }),
    );
    steady.upsert_index_record(
        "needs_you",
        "n1",
        json!({
            "kind": "approval",
            "thread_id": "b-pinned",
            "title": "Publish release?",
            "created_at": "2026-12-24T10:00:00.000Z",
        }),
    );

    let mut state = ClientState::default();
    state.folds.insert("sidebar.archived".to_owned(), false);
    let mut driver = AppDriver::new(SteadTui::on_device("/work/stead", state), steady.client());
    driver.tick();
    driver.wait_for(is_index);
    driver.wait_for(is_log);
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ViewActivity {
                object: ViewedObject::Project { project_id },
                ..
            } if project_id.as_str() == "stead"
        )
    });

    let before_switch = steady.requests().len();
    prefixed(&mut driver, 's');
    press(&mut driver, "all");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "All Projects ▾");

    // Verify Needs you / Drafts / active (pins first) / Archived order and Project chips on
    // every row (including archived draft and long-title archived non-draft rows).
    let screen = driver.screen();
    let sidebar_column: String = screen
        .lines()
        .skip(1)
        .filter_map(|line| line.split('│').next())
        .collect::<Vec<_>>()
        .join("\n");
    let positions: Vec<usize> = [
        "◆ Needs you",
        "Draft · local · stead",
        "Ship launch",
        "Fix the build",
        "▾ Archived",
        "Draft notes · stead",
        "Investigate",
    ]
    .into_iter()
    .map(|needle| {
        sidebar_column
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?} in sidebar:\n{sidebar_column}"))
    })
    .collect();
    for pair in positions.windows(2) {
        assert!(
            pair[0] < pair[1],
            "sidebar order violated in:\n{sidebar_column}"
        );
    }
    assert_shows(&driver, "Draft · local · stead");
    assert_shows(&driver, "Needs you · local · blog");
    assert_shows(&driver, "Idle · local · stead");
    assert_shows(&driver, "Draft notes · stead");
    let archived_long_line = sidebar_column
        .lines()
        .find(|line| line.contains("Investigate"))
        .expect("long archived row");
    assert!(
        archived_long_line.contains("· blog"),
        "expected Project chip on long archived row:\n{archived_long_line}"
    );
    assert_app_snapshots!(driver, "all_projects_sidebar");

    // Opening every page route from All Projects sends unscoped ViewedObject::Page requests with
    // no ViewedObject::Project scope, and closes the previous Project's view_activity.
    let routes = [
        (
            Page::Workflows,
            "Workflows",
            stead_cli::app::pages::route::PageRoute::page(Page::Workflows),
        ),
        (
            Page::PullRequests,
            "Pull requests",
            stead_cli::app::pages::route::PageRoute::page(Page::PullRequests),
        ),
        (
            Page::Issues,
            "Issues",
            stead_cli::app::pages::route::PageRoute::page(Page::Issues),
        ),
        (
            Page::Usage,
            "Usage",
            stead_cli::app::pages::route::PageRoute::page(Page::Usage),
        ),
    ];
    for (page, title, route) in routes {
        driver.open_page(route);
        assert_open(&driver, &format!("All Projects / {title}"));
        steady.wait_for_request(|body| {
            matches!(
                body,
                RequestBody::ViewActivity {
                    object: ViewedObject::Page { page: seen },
                    focused: true,
                    ..
                } if *seen == page
            )
        });
    }
    driver.open_page(stead_cli::app::pages::route::PageRoute::page(
        Page::Workflows,
    ));
    assert_open(&driver, "All Projects / Workflows");
    assert_app_snapshots!(driver, "all_projects_page");

    let after_switch: Vec<RequestBody> = steady
        .requests()
        .into_iter()
        .skip(before_switch)
        .map(|req| req.body)
        .collect();
    assert!(
        after_switch.iter().any(|body| matches!(
            body,
            RequestBody::ViewClose {
                object: ViewedObject::Project { project_id },
            } if project_id.as_str() == "stead"
        )),
        "expected ViewClose for stead:\n{after_switch:?}"
    );
    assert!(
        !after_switch.iter().any(|body| matches!(
            body,
            RequestBody::ViewActivity {
                object: ViewedObject::Project { .. },
                ..
            }
        )),
        "unexpected Project-scoped ViewActivity after switching to All Projects:\n{after_switch:?}"
    );
    for page in Page::ALL {
        assert!(
            after_switch.iter().any(|body| matches!(
                body,
                RequestBody::ViewActivity {
                    object: ViewedObject::Page { page: seen },
                    focused: true,
                    ..
                } if *seen == page
            )),
            "expected unscoped ViewActivity for {page:?}:\n{after_switch:?}"
        );
    }
}

#[test]
fn all_projects_card_budgets_status_environment_and_project_at_33_columns() {
    let steady = FakeSteady::new();
    add_project(&steady, "stead", "stead", false);
    add_project(&steady, "billing", "customer-billing-service", false);
    add_project(&steady, "jp", "日本語プロジェクト", false);

    let add_card =
        |id: &str, project_id: &str, title: &str, state: &str, needs: usize, pr: bool| {
            add_thread(
                &steady,
                project_id,
                id,
                title,
                "11:00",
                json!({ "state": state }),
            );
            if pr {
                steady.upsert_index_record(
                    "git_status",
                    id,
                    json!({ "branch": id, "pull_request": { "number": 57, "state": "open" } }),
                );
            }
            for n in 0..needs {
                steady.upsert_index_record(
                    "needs_you",
                    &format!("{id}-n{n}"),
                    json!({
                        "kind": "approval",
                        "thread_id": id,
                        "title": "Approve?",
                        "created_at": "2026-12-24T10:00:00.000Z",
                    }),
                );
            }
        };

    add_card(
        "t-needs-1",
        "stead",
        "Card needs one",
        "waiting_on_user",
        1,
        true,
    );
    add_card(
        "t-needs-2",
        "stead",
        "Card needs two",
        "waiting_on_user",
        2,
        true,
    );
    add_card(
        "t-int-1",
        "stead",
        "Card interrupted",
        "interrupted",
        1,
        true,
    );
    add_card("t-int-2", "stead", "Card int two", "interrupted", 2, true);
    add_card(
        "t-fail-1",
        "stead",
        "Card fail one",
        "setup_failed",
        1,
        true,
    );
    add_card(
        "t-fail-2",
        "stead",
        "Card fail two",
        "setup_failed",
        2,
        true,
    );
    add_card(
        "t-long-p",
        "billing",
        "Card long project",
        "waiting_on_user",
        1,
        true,
    );
    add_card("t-cjk", "jp", "Card cjk", "waiting_on_user", 1, true);
    add_card("t-idle-long", "billing", "Card idle long", "idle", 0, false);

    let card_line = |driver: &Driver, title: &str| {
        let screen = driver.screen();
        let rows: Vec<String> = screen
            .lines()
            .skip(1)
            .filter_map(|row| row.trim_start_matches('"').split('│').next())
            .map(str::to_owned)
            .collect();
        let at = rows
            .iter()
            .position(|row| row.contains(title))
            .unwrap_or_else(|| panic!("no {title:?} in:\n{screen}"));
        rows[at + 1].clone()
    };

    let mut state = ClientState {
        last_project: Some(ProjectKey::All),
        ..ClientState::default()
    };
    state.last_views.insert(ProjectKey::All, View::NeedsYou);
    state.last_views.insert(one("stead"), View::NeedsYou);
    let mut driver = AppDriver::new(SteadTui::on_device("/tmp", state), steady.client());
    driver.tick();
    driver.wait_for(is_index);
    assert_shows(&driver, "All Projects ▾");

    for (title, expected) in [
        ("Card needs one", "   ◆ Need… · local · stead #57 ◆ "),
        ("Card needs two", "   ◆ Need… · loc… · stead #57 ◆2 "),
        ("Card interrupted", "   ◌ Inte… · local · stead #57 ◆ "),
        ("Card int two", "   ◌ Inte… · loc… · stead #57 ◆2 "),
        ("Card fail one", "   ✗ Setu… · local · stead #57 ◆ "),
        ("Card fail two", "   ✗ Setu… · loc… · stead #57 ◆2 "),
        ("Card long project", "   ◆ Need… · local · cust… #57 ◆ "),
        ("Card cjk", "   ◆ Need… · local · 日本… #57 ◆ "),
        ("Card idle long", "   ○ Idle · local · customer-bi… "),
    ] {
        assert_eq!(card_line(&driver, title), expected, "{title}");
    }

    // Long Environment name alongside long Project name and longest status + badges.
    driver.environment_event(
        EnvironmentName::Named("production-east".to_owned()),
        ClientEvent::Connected {
            environment_id: ENVIRONMENT_ID.parse().unwrap(),
        },
    );
    assert_eq!(
        card_line(&driver, "Card fail two"),
        "   ✗ Setu… · pro… · stead #57 ◆2 "
    );
    assert_eq!(
        card_line(&driver, "Card long project"),
        "   ◆ Need… · prod… · cust… #57 ◆ "
    );

    // Single-Project cards keep their full status and Environment chip untouched.
    prefixed(&mut driver, 's');
    press(&mut driver, "stead");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "stead ▾");
    assert_eq!(
        card_line(&driver, "Card needs one"),
        "   ◆ Needs you · producti… #57 ◆ "
    );
}

fn new_thread_picker_text(driver: &Driver) -> String {
    let screen = driver.screen();
    let mut lines = screen.lines();
    let mut inside = Vec::new();
    for line in &mut lines {
        if line.contains("╭ New thread ") {
            inside.push(line);
            break;
        }
    }
    for line in lines {
        inside.push(line);
        if line.contains("╰ ") {
            break;
        }
    }
    assert!(
        !inside.is_empty(),
        "new thread picker is not open:\n{screen}"
    );
    inside.join("\n")
}

fn open_in_all_projects(steady: &FakeSteady) -> Driver {
    let state = ClientState {
        last_project: Some(ProjectKey::All),
        ..ClientState::default()
    };
    let mut driver = AppDriver::new(SteadTui::on_device("/tmp", state), steady.client());
    driver.tick();
    driver.wait_for(is_index);
    driver.wait_for(is_log);
    assert_shows(&driver, "All Projects ▾");
    driver
}

fn a_project_record(id: &str, path: &str, title: Option<&str>) -> stead_protocol::project::Project {
    stead_protocol::project::Project {
        id: stead_protocol::project::ProjectId::new(id),
        path: path.to_owned(),
        title: title.map(str::to_owned),
        found_by_root: false,
        missing: false,
        remote_url: None,
    }
}

#[test]
fn alt_n_in_all_projects_opens_new_thread_picker_fuzzy_ranks_and_opens_draft() {
    let steady = a_picker_steady();
    answer_create(&steady);
    let mut driver = open_in_all_projects(&steady);

    driver.key(alt('n'));
    let picker = new_thread_picker_text(&driver);
    assert!(!picker.contains("All Projects"));
    let order = ["blog", "Old-API", "Stead", "Alpha", "Archive-Repo", "zeta"];
    let mut found: Vec<_> = order
        .iter()
        .map(|name| (picker.find(name).expect(name), *name))
        .collect();
    found.sort_unstable();
    assert_eq!(
        found.into_iter().map(|(_, name)| name).collect::<Vec<_>>(),
        order
    );
    assert_app_snapshots!(driver, "new_thread_picker");

    press(&mut driver, "std");
    let filtered = new_thread_picker_text(&driver);
    assert!(filtered.contains("› Stead"), "{filtered}");
    assert!(!filtered.contains("blog"), "{filtered}");

    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    driver.wait_for(is_log);
    assert_open(&driver, "Stead / New thread");
    assert_shows(&driver, "What should we work on in Stead?");
    assert_shows(&driver, "env: local");
    assert_shows(&driver, "workspace: checkout");
    assert_eq!(
        asked(&steady),
        [RequestBody::ThreadCreate {
            cwd: "/work/stead".to_owned(),
            title: None,
            options: None,
            workspace: None,
        }]
    );
}

#[test]
fn new_thread_picker_adds_unregistered_repo_before_creating_draft_and_refuses_non_git() {
    let steady = a_picker_steady();
    let created = a_project_record("new-repo", "/work/new-repo", Some("New Repo"));
    steady.append_thread_log(&ThreadId::new("draft-new"), []);
    steady.respond_with(move |body, _| match body {
        RequestBody::ProjectAdd { path, .. } if path == "/work/not-git" => {
            Some(Outcome::Error(RequestError {
                code: ErrorCode::NotAGitRepository,
                message: "the directory isn't a git repository; run `git init` there first"
                    .to_owned(),
                details: None,
            }))
        }
        RequestBody::ProjectAdd { path, .. } if path == "/work/new-repo" => {
            Some(Outcome::Result(ResponseBody::ProjectAdded {
                project: created.clone(),
            }))
        }
        RequestBody::ThreadCreate { cwd, .. } => {
            let thread = fake_steady::a_thread("draft-new", cwd, None, ThreadState::Idle);
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(thread),
            }))
        }
        _ => None,
    });
    let mut driver = open_in_all_projects(&steady);

    // A non-git folder is refused with the `git init` hint and no Project or Draft is created.
    driver.key(alt('n'));
    press(&mut driver, "/work/not-git");
    assert!(new_thread_picker_text(&driver).contains("Add not-git"));
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    let refused = new_thread_picker_text(&driver);
    assert!(refused.contains("git init"), "{refused}");
    assert_app_snapshots!(driver, "new_thread_picker_not_git");
    assert_eq!(
        asked(&steady),
        [RequestBody::ProjectAdd {
            path: "/work/not-git".to_owned(),
            title: None,
        }]
    );

    // Typing clears the error; picking an unadded git repo sends `project_add` before
    // `thread_create` and opens the Draft with setup chips.
    driver.key(control('u'));
    assert!(!new_thread_picker_text(&driver).contains("git init"));
    press(&mut driver, "/work/new-repo");
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ProjectAdded { .. }),
                ..
            }
        )
    });
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                ..
            }
        )
    });
    driver.wait_for(is_log);
    assert_open(&driver, "New Repo / New thread");
    assert_shows(&driver, "What should we work on in New Repo?");
    assert_shows(&driver, "env: local");
    assert_shows(&driver, "workspace: checkout");
    assert_eq!(
        asked(&steady),
        [
            RequestBody::ProjectAdd {
                path: "/work/not-git".to_owned(),
                title: None,
            },
            RequestBody::ProjectAdd {
                path: "/work/new-repo".to_owned(),
                title: None,
            },
            RequestBody::ThreadCreate {
                cwd: "/work/new-repo".to_owned(),
                title: None,
                options: None,
                workspace: None,
            },
        ]
    );
}

#[test]
fn new_thread_picker_clones_url_and_owner_repo_with_waiting_state_and_id_matching() {
    let steady = a_picker_steady();
    steady.append_thread_log(&ThreadId::new("draft-clone"), []);
    let (started_tx, started_rx) = std::sync::mpsc::channel::<String>();
    let (clone_tx, clone_rx) = std::sync::mpsc::channel::<()>();
    let cloned = a_project_record("demo", "/clones/demo", None);
    let clone_rx = std::sync::Mutex::new(clone_rx);
    steady.respond_with(move |body, _| match body {
        RequestBody::ProjectClone { source, .. } if source == "soodoh/fail" => {
            Some(Outcome::Error(RequestError {
                code: ErrorCode::CloneFailed,
                message: "set `project.clone_dir` in steady.toml or provide a destination"
                    .to_owned(),
                details: None,
            }))
        }
        RequestBody::ProjectClone { source, .. } if source == "soodoh/demo" => {
            let _ = started_tx.send(source.clone());
            let _ = clone_rx.lock().unwrap().recv();
            Some(Outcome::Result(ResponseBody::ProjectCloned {
                project: cloned.clone(),
            }))
        }
        RequestBody::ProjectClone { source, .. }
            if source == "https://github.com/soodoh/late.git" =>
        {
            let _ = started_tx.send(source.clone());
            let _ = clone_rx.lock().unwrap().recv();
            Some(Outcome::Result(ResponseBody::ProjectCloned {
                project: a_project_record("late", "/clones/late", Some("Late Repo")),
            }))
        }
        RequestBody::ThreadCreate { cwd, .. } => {
            let thread = fake_steady::a_thread("draft-clone", cwd, None, ThreadState::Idle);
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(thread),
            }))
        }
        _ => None,
    });
    let mut driver = open_in_all_projects(&steady);

    // Unset `project.clone_dir` keeps the picker open with Steady's message naming the setting.
    driver.key(alt('n'));
    press(&mut driver, "soodoh/fail");
    assert!(new_thread_picker_text(&driver).contains("Clone fail"));
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    assert!(new_thread_picker_text(&driver).contains("project.clone_dir"));

    // Start cloning `soodoh/demo`; picker enters a waiting state and ignores extra typing/Enter.
    driver.key(control('u'));
    press(&mut driver, "soodoh/demo");
    assert!(new_thread_picker_text(&driver).contains("Clone demo"));
    driver.key(KeyCode::Enter);
    assert_eq!(
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        "soodoh/demo"
    );
    let waiting = new_thread_picker_text(&driver);
    assert!(waiting.contains("Cloning soodoh/demo…"), "{waiting}");
    assert_app_snapshots!(driver, "new_thread_picker_cloning");
    press(&mut driver, "ignored");
    driver.key(KeyCode::Enter);
    assert!(new_thread_picker_text(&driver).contains("Cloning soodoh/demo…"));

    // Release the clone response; Draft opens in the newly cloned Project with setup chips.
    clone_tx.send(()).unwrap();
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ProjectCloned { .. }),
                ..
            }
        )
    });
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                ..
            }
        )
    });
    driver.wait_for(is_log);
    assert_open(&driver, "demo / New thread");
    assert_shows(&driver, "What should we work on in demo?");
    assert_shows(&driver, "env: local");
    assert_shows(&driver, "workspace: checkout");
    assert_eq!(
        asked(&steady),
        [
            RequestBody::ProjectClone {
                source: "soodoh/fail".to_owned(),
                destination: None,
                title: None,
            },
            RequestBody::ProjectClone {
                source: "soodoh/demo".to_owned(),
                destination: None,
                title: None,
            },
            RequestBody::ThreadCreate {
                cwd: "/clones/demo".to_owned(),
                title: None,
                options: None,
                workspace: None,
            },
        ]
    );

    // Full URL clone dismissed with Esc completes in the background and notifies without stealing
    // the open View.
    prefixed(&mut driver, 's');
    press(&mut driver, "all");
    driver.key(KeyCode::Enter);
    driver.key(alt('n'));
    press(&mut driver, "https://github.com/soodoh/late.git");
    assert!(new_thread_picker_text(&driver).contains("Clone late"));
    driver.key(KeyCode::Enter);
    assert_eq!(
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        "https://github.com/soodoh/late.git"
    );
    driver.key(KeyCode::Esc);
    assert!(!driver.screen().contains("╭ New thread "));
    clone_tx.send(()).unwrap();
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ProjectCloned { .. }),
                ..
            }
        )
    });
    assert!(bottom_bar(&driver).contains("Cloned Project Late Repo"));
    assert_shows(&driver, "All Projects ▾");
}

#[test]
fn new_thread_picker_matches_clone_responses_by_request_id_out_of_order() {
    use stead_cli::app::{App, AppInput, Effect};
    use stead_cli::connect::EnvironmentEvent;
    use stead_client::RequestId;
    use stead_protocol::environment_index::IndexRecords;
    use stead_protocol::stream::{Cursor, Epoch};

    let mut app = App::new(
        "/tmp".to_owned(),
        ClientState {
            last_project: Some(ProjectKey::All),
            ..ClientState::default()
        },
    );
    let env_id = ENVIRONMENT_ID.parse().unwrap();
    let _ = app.handle(AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event: ClientEvent::Connected {
            environment_id: env_id,
        },
    }));
    let sub_id = 1;
    app.subscribed(&stead_cli::app::Topic::EnvironmentIndex, sub_id);
    let mut records = IndexRecords::new();
    records.apply(stead_protocol::environment_index::IndexChange::Upsert {
        record: stead_protocol::environment_index::IndexRecord {
            kind: "project".to_owned(),
            key: "existing".to_owned(),
            value: json!({ "path": "/work/existing", "title": "Existing" }),
        },
    });
    let _ = app.handle(AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event: ClientEvent::EnvironmentIndexSnapshot {
            subscription_id: sub_id,
            records,
            cursor: Cursor {
                epoch: Epoch("01KCRT0000EP0CH00000000001".parse().unwrap()),
                seq: 1,
            },
        },
    }));

    // Start first clone, press Esc to keep it running in the background.
    let _ = app.handle(AppInput::Tty(ratatui::crossterm::event::Event::Key(alt(
        'n',
    ))));
    for ch in "soodoh/first".chars() {
        let _ = app.handle(AppInput::Tty(ratatui::crossterm::event::Event::Key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        )));
    }
    let first_effects = app.handle(AppInput::Tty(ratatui::crossterm::event::Event::Key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    )));
    let first_body = first_effects
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Request(body @ RequestBody::ProjectClone { .. }) => Some(body),
            _ => None,
        })
        .expect("first ProjectClone request");
    let first_id = RequestId(10);
    app.requested(first_id, first_body);
    let _ = app.handle(AppInput::Tty(ratatui::crossterm::event::Event::Key(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    )));

    // Start second clone and keep the picker open waiting on it.
    let _ = app.handle(AppInput::Tty(ratatui::crossterm::event::Event::Key(alt(
        'n',
    ))));
    for ch in "soodoh/second".chars() {
        let _ = app.handle(AppInput::Tty(ratatui::crossterm::event::Event::Key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        )));
    }
    let second_effects = app.handle(AppInput::Tty(ratatui::crossterm::event::Event::Key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    )));
    let second_body = second_effects
        .into_iter()
        .find_map(|effect| match effect {
            Effect::Request(body @ RequestBody::ProjectClone { .. }) => Some(body),
            _ => None,
        })
        .expect("second ProjectClone request");
    let second_id = RequestId(11);
    app.requested(second_id, second_body);

    // An intervening unrelated response and the first clone completing must not close the picker
    // or start a Draft in `first`.
    let other_id = RequestId(12);
    app.requested(other_id, RequestBody::SettingsText);
    let other_effects = app.handle(AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event: ClientEvent::Response {
            request_id: other_id,
            outcome: Outcome::Result(ResponseBody::SettingsText {
                text: String::new(),
                revision: stead_protocol::settings::SettingsRevision::new("r1"),
            }),
        },
    }));
    assert!(
        !other_effects
            .iter()
            .any(|effect| matches!(effect, Effect::Request(RequestBody::ThreadCreate { .. })))
    );
    let first_reply = app.handle(AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event: ClientEvent::Response {
            request_id: first_id,
            outcome: Outcome::Result(ResponseBody::ProjectCloned {
                project: a_project_record("first", "/clones/first", Some("First")),
            }),
        },
    }));
    assert!(
        !first_reply
            .iter()
            .any(|effect| matches!(effect, Effect::Request(RequestBody::ThreadCreate { .. })))
    );
    // Still waiting on the second clone, so Enter must not start another request.
    let ignored = app.handle(AppInput::Tty(ratatui::crossterm::event::Event::Key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    )));
    assert!(
        !ignored
            .iter()
            .any(|effect| matches!(effect, Effect::Request(_)))
    );

    // When the second clone's id answers, the picker closes and opens a Draft in `second`.
    let second_reply = app.handle(AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event: ClientEvent::Response {
            request_id: second_id,
            outcome: Outcome::Result(ResponseBody::ProjectCloned {
                project: a_project_record("second", "/clones/second", Some("Second")),
            }),
        },
    }));
    assert!(second_reply.iter().any(|effect| matches!(
        effect,
        Effect::Request(RequestBody::ThreadCreate { cwd, .. }) if cwd == "/clones/second"
    )));
}

#[test]
fn new_thread_picker_failed_create_lands_in_chosen_project_needs_you() {
    let steady = a_picker_steady();
    let added = a_project_record("new-repo", "/work/new-repo", Some("New Repo"));
    steady.respond_with(move |body, _| match body {
        RequestBody::ProjectAdd { path, .. } if path == "/work/new-repo" => {
            Some(Outcome::Result(ResponseBody::ProjectAdded {
                project: added.clone(),
            }))
        }
        RequestBody::ThreadCreate { .. } => Some(Outcome::Error(RequestError {
            code: ErrorCode::InvalidCwd,
            message: "directory not found".to_owned(),
            details: None,
        })),
        _ => None,
    });
    let mut driver = open_in_all_projects(&steady);
    assert_open(&driver, "Stead / Newest stead");

    // Picking a `[missing]` Project whose `ThreadCreate` fails lands in that Project's Needs you
    // instead of restoring the previous Project's Thread under the new Project pill.
    driver.key(alt('n'));
    press(&mut driver, "old-api");
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(_),
                ..
            }
        ) && !is_background_response(event)
    });
    assert_shows(&driver, "Old-API ▾");
    assert_open(&driver, "Old-API / Needs you");
    assert!(bottom_bar(&driver).contains("directory not found"));

    // Same invariant when `ThreadCreate` fails after `project_add` succeeds.
    prefixed(&mut driver, 's');
    press(&mut driver, "all");
    driver.key(KeyCode::Enter);
    prefixed(&mut driver, 'w');
    press(&mut driver, "newest stead");
    driver.key(KeyCode::Enter);
    assert_open(&driver, "Stead / Newest stead");

    driver.key(alt('n'));
    press(&mut driver, "/work/new-repo");
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ProjectAdded { .. }),
                ..
            }
        )
    });
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(_),
                ..
            }
        ) && !is_background_response(event)
    });
    assert_shows(&driver, "New Repo ▾");
    assert_open(&driver, "New Repo / Needs you");
    assert!(bottom_bar(&driver).contains("directory not found"));
}

#[test]
fn new_thread_picker_waiting_pins_clicked_row_and_ignores_mouse_wheel() {
    let steady = a_picker_steady();
    add_project(&steady, "slash-stead", "soodoh/stead", false);
    steady.append_thread_log(&ThreadId::new("draft-click"), []);
    let (started_tx, started_rx) = std::sync::mpsc::channel::<String>();
    let (clone_tx, clone_rx) = std::sync::mpsc::channel::<()>();
    let clone_rx = std::sync::Mutex::new(clone_rx);
    steady.respond_with(move |body, _| match body {
        RequestBody::ProjectClone { source, .. } if source == "soodoh/stead" => {
            let _ = started_tx.send(source.clone());
            let _ = clone_rx.lock().unwrap().recv();
            Some(Outcome::Result(ResponseBody::ProjectCloned {
                project: a_project_record("cloned-stead", "/clones/stead", Some("Cloned Stead")),
            }))
        }
        RequestBody::ThreadCreate { cwd, .. } => {
            let thread = fake_steady::a_thread("draft-click", cwd, None, ThreadState::Idle);
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(thread),
            }))
        }
        _ => None,
    });
    let mut driver = open_in_all_projects(&steady);

    let assert_clone_row_selected = |driver: &Driver| {
        let picker = new_thread_picker_text(driver);
        let rows: Vec<&str> = picker.lines().skip(4).collect();
        assert!(
            rows.iter().any(|l| l.contains("│› Clone stead")),
            "{picker}"
        );
        assert!(
            rows.iter().any(|l| l.contains("│  soodoh/stead")),
            "{picker}"
        );
        assert!(
            !rows.iter().any(|l| l.contains("│› soodoh/stead")),
            "{picker}"
        );
    };

    driver.key(alt('n'));
    press(&mut driver, "soodoh/stead");
    let before = new_thread_picker_text(&driver);
    let before_rows: Vec<&str> = before.lines().skip(3).collect();
    assert!(
        before_rows.iter().any(|l| l.contains("│› soodoh/stead")),
        "{before}"
    );
    assert!(
        before_rows.iter().any(|l| l.contains("│  Clone stead")),
        "{before}"
    );

    // Clicking row 1 (`Clone stead`) pins the highlight onto row 1 while waiting.
    click_on(&mut driver, "Clone stead");
    assert_eq!(
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap(),
        "soodoh/stead"
    );
    let waiting = new_thread_picker_text(&driver);
    assert!(waiting.contains("Cloning soodoh/stead…"), "{waiting}");
    assert_clone_row_selected(&driver);

    // Scrolling the mouse wheel up/down or clicking row 0 must not move selection or start work.
    let (column, row) = place_of(&driver, "Clone stead");
    for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
        driver.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
        assert_clone_row_selected(&driver);
    }
    // Click row 0's path to target the Project row rather than the query line.
    click_on(&mut driver, "/work/slash-stead");
    assert_clone_row_selected(&driver);

    clone_tx.send(()).unwrap();
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ProjectCloned { .. }),
                ..
            }
        )
    });
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadCreated { .. }),
                ..
            }
        )
    });
    assert_eq!(
        asked(&steady),
        [
            RequestBody::ProjectClone {
                source: "soodoh/stead".to_owned(),
                destination: None,
                title: None,
            },
            RequestBody::ThreadCreate {
                cwd: "/clones/stead".to_owned(),
                title: None,
                options: None,
                workspace: None,
            },
        ]
    );
}

/// The queries and limits of the `directory_suggest` requests so far.
fn suggestion_requests(steady: &FakeSteady) -> Vec<(Option<String>, Option<u32>)> {
    steady
        .requests()
        .into_iter()
        .filter_map(|request| match request.body {
            RequestBody::DirectorySuggest { query, limit } => Some((query, limit)),
            _ => None,
        })
        .collect()
}

fn suggests(path: &'static str) -> impl Fn(&ClientEvent) -> bool {
    move |event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::DirectorySuggestions { directories }),
                ..
            } if directories.iter().any(|directory| directory == path)
        )
    }
}

#[test]
fn new_thread_picker_lists_zoxide_repos_before_clone_and_adds_the_picked_one() {
    let steady = a_picker_steady();
    let added = a_project_record("site", "/code/soodoh/site", None);
    steady.append_thread_log(&ThreadId::new("draft-site"), []);
    steady.respond_with(move |body, _| match body {
        RequestBody::DirectorySuggest { query, .. } => {
            let directories = match query.as_deref() {
                None => vec!["/code/dotfiles".to_owned(), "/code/soodoh/site".to_owned()],
                Some("soodoh/site") => vec!["/code/soodoh/site".to_owned()],
                Some(_) => Vec::new(),
            };
            Some(Outcome::Result(ResponseBody::DirectorySuggestions {
                directories,
            }))
        }
        RequestBody::ProjectAdd { path, .. } if path == "/code/soodoh/site" => {
            Some(Outcome::Result(ResponseBody::ProjectAdded {
                project: added.clone(),
            }))
        }
        RequestBody::ThreadCreate { cwd, .. } => {
            let thread = fake_steady::a_thread("draft-site", cwd, None, ThreadState::Idle);
            Some(Outcome::Result(ResponseBody::ThreadCreated {
                thread: Box::new(thread),
            }))
        }
        _ => None,
    });
    let mut driver = open_in_all_projects(&steady);

    driver.key(alt('n'));
    driver.wait_for(suggests("/code/dotfiles"));
    let picker = new_thread_picker_text(&driver);
    let last_project = picker.find("zeta").expect("the last Project");
    let first_suggestion = picker.find("Add dotfiles").expect("a suggestion");
    assert!(last_project < first_suggestion, "{picker}");
    assert_app_snapshots!(driver, "new_thread_picker_zoxide");

    press(&mut driver, "soodoh/site");
    driver.wait_for(suggests("/code/soodoh/site"));
    let picker = new_thread_picker_text(&driver);
    let suggestion = picker.find("› Add site").expect("the suggestion, selected");
    assert!(
        suggestion < picker.find("Clone site").expect("clone"),
        "{picker}"
    );

    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    driver.wait_for(is_response);
    driver.wait_for(is_log);
    assert_open(&driver, "site / New thread");
    assert_eq!(
        asked(&steady),
        [
            RequestBody::ProjectAdd {
                path: "/code/soodoh/site".to_owned(),
                title: None,
            },
            RequestBody::ThreadCreate {
                cwd: "/code/soodoh/site".to_owned(),
                title: None,
                options: None,
                workspace: None,
            },
        ]
    );
    let requests = suggestion_requests(&steady);
    assert_eq!(requests.first(), Some(&(None, None)));
    assert_eq!(
        requests.last(),
        Some(&(Some("soodoh/site".to_owned()), None))
    );
}

#[test]
fn new_thread_zoxide_false_sends_no_directory_suggest() {
    let steady = a_picker_steady();
    answer_create(&steady);
    let mut driver = open_in_all_projects(&steady);
    driver.save_config("[new_thread]\nzoxide = false\n");

    driver.key(alt('n'));
    press(&mut driver, "std");
    driver.key(KeyCode::Enter);
    driver.wait_for(is_response);
    driver.wait_for(is_log);
    assert_open(&driver, "Stead / New thread");
    assert_eq!(suggestion_requests(&steady), []);
}

#[test]
fn turning_zoxide_off_drops_the_rows_the_open_picker_has() {
    let steady = a_picker_steady();
    steady.respond_with(|body, _| match body {
        RequestBody::DirectorySuggest { .. } => {
            Some(Outcome::Result(ResponseBody::DirectorySuggestions {
                directories: vec!["/code/dotfiles".to_owned()],
            }))
        }
        _ => None,
    });
    let mut driver = open_in_all_projects(&steady);
    driver.key(alt('n'));
    driver.wait_for(suggests("/code/dotfiles"));

    driver.save_config("[new_thread]\nzoxide = false\n");
    press(&mut driver, "dot");

    let picker = new_thread_picker_text(&driver);
    assert!(!picker.contains("Add dotfiles"), "{picker}");
}
