//! What Workflows, Pull requests, Issues and Usage have in common, against the scripted fake
//! Steady: page routes, tabs, folds and filters that last, links, keys and narrow screens. Where
//! rows are needed, the test lists them. What a page shows of its own is in a file of its own.

mod common;

use common::app_driver::{AppDriver, SIZES, SteadTui, assert_app_snapshots};
use common::fake_steady::{ENVIRONMENT_ID, FakeSteady};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Size;
use serde_json::json;
use stead_cli::app::outline::{Group, Row};
use stead_cli::app::pages::route::{PageRoute, PageTab};
use stead_cli::config::{ClientState, View};
use stead_client::ClientEvent;
use stead_protocol::request::{Outcome, Page, RequestBody, ResponseBody, ViewedObject};
use stead_protocol::thread_log::ThreadId;

type Driver = AppDriver<SteadTui>;

const NARROW: Size = SIZES[2];

/// A Steady with a Project at `/work/stead` that has one Thread.
fn a_steady() -> FakeSteady {
    let steady = an_older_steady();
    steady.respond_with(|body, _| {
        matches!(body, RequestBody::ViewActivity { .. })
            .then_some(Outcome::Result(ResponseBody::ViewActivityNoted))
    });
    steady
}

/// The same, but it doesn't know `view_activity`.
fn an_older_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    let project = json!({ "path": "/work/stead", "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    steady.append_thread_log(&ThreadId::new("fix"), []);
    let thread = json!({
        "cwd": "/work/stead",
        "title": "Fix the build",
        "profile": "claude",
        "state": "idle",
        "project_id": "stead",
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    steady.upsert_index_record("thread", "fix", thread);
    steady
}

/// `stead` on a Device that remembers `state`, on the Project's Thread.
fn start(steady: &FakeSteady, state: ClientState) -> Driver {
    let mut driver = AppDriver::new(SteadTui::on_device("/work/stead", state), steady.client());
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. }));
    driver
}

fn open(steady: &FakeSteady, route: PageRoute) -> Driver {
    let mut driver = start(steady, ClientState::default());
    driver.open_page(route);
    driver
}

fn press(driver: &mut Driver, keys: &str) {
    for key in keys.chars() {
        driver.key(KeyCode::Char(key));
    }
}

fn control(key: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL)
}

/// Clicks on the first `text` on the screen.
#[track_caller]
fn click_on(driver: &mut Driver, text: &str) {
    let screen = driver.screen();
    let mut rows = screen.lines().enumerate();
    let found = rows.find_map(|(row, line)| {
        let line = line.trim_start_matches('"');
        Some((row, line[..line.find(text)?].chars().count()))
    });
    let (row, column) = found.unwrap_or_else(|| panic!("no {text:?} in:\n{screen}"));
    driver.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: column as u16,
        row: row as u16,
        modifiers: KeyModifiers::NONE,
    });
}

/// The screen's row with `text`, or nothing.
fn line_with(driver: &Driver, text: &str) -> String {
    let screen = driver.screen();
    let mut lines = screen.lines();
    let line = lines.find(|line| line.contains(text));
    line.unwrap_or_default().to_owned()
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

/// The page's bottom line, which is over the bottom bar.
fn hints(driver: &Driver) -> String {
    let screen = driver.screen();
    let line = screen.lines().rev().nth(1).unwrap();
    line.rsplit('┃')
        .next()
        .unwrap()
        .trim_matches([' ', '"'])
        .to_owned()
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

fn viewed(page: Page) -> RequestBody {
    RequestBody::ViewActivity {
        object: ViewedObject::Page { page },
        focused: true,
        last_input: common::app_driver::NOW.parse().unwrap(),
    }
}

fn viewed_project(id: &str) -> RequestBody {
    RequestBody::ViewActivity {
        object: ViewedObject::Project {
            project_id: stead_protocol::project::ProjectId::new(id),
        },
        focused: false,
        last_input: common::app_driver::NOW.parse().unwrap(),
    }
}

fn viewed_thread(id: &str) -> RequestBody {
    RequestBody::ViewActivity {
        object: ViewedObject::Thread {
            thread_id: ThreadId::new(id),
        },
        focused: true,
        last_input: common::app_driver::NOW.parse().unwrap(),
    }
}

fn closed(object: ViewedObject) -> RequestBody {
    RequestBody::ViewClose { object }
}

fn pull_request(number: u32) -> String {
    format!("https://github.com/soodoh/stead/pull/{number}")
}

/// Two groups of pull requests.
fn pull_requests() -> Vec<Group> {
    let row = |number: u32, title: &str, age: &str, detail: &[&str]| Row {
        id: pull_request(number),
        mark: "●".into(),
        title: format!("#{number} {title}"),
        right: age.to_owned(),
        detail: detail.iter().map(|it| (*it).to_owned()).collect(),
        url: Some(pull_request(number)),
        ..Row::default()
    };
    let group = |name: &str, title: &str, rows| Group {
        name: format!("pull_requests.{name}"),
        title: title.to_owned(),
        folded: false,
        rows,
    };
    vec![
        group(
            "open",
            "Open",
            vec![
                row(
                    57,
                    "Cut the first release",
                    "2h",
                    &[
                        "Notes for everyone, see https://stead.dev/releases/first?with=notes&for=everyone.",
                        "Checks pass.",
                    ],
                ),
                row(58, "Harden CI", "1d", &["Pins every action."]),
            ],
        ),
        group(
            "drafts",
            "Drafts",
            vec![row(60, "Try a spike", "3d", &["Not yet."])],
        ),
    ]
}

/// The Pull requests page with rows.
fn listed(steady: &FakeSteady) -> Driver {
    let mut driver = open(steady, PageRoute::page(Page::PullRequests));
    driver.list(PageTab::PullRequests, pull_requests());
    driver
}

#[test]
fn a_page_opens_from_the_sidebar_with_its_tabs_and_tells_steady() {
    let steady = a_steady();
    let mut driver = start(&steady, ClientState::default());
    for (entry, name, page, tabs) in [
        (
            "Workflows",
            "workflows",
            Page::Workflows,
            " Runs   Workflows   Pools   Store ",
        ),
        ("Pull requests", "pull_requests", Page::PullRequests, ""),
        ("Issues", "issues", Page::Issues, ""),
        ("Usage", "usage", Page::Usage, " Quota   Cost & tokens "),
    ] {
        click_on(&mut driver, entry);
        assert_shows(&driver, &format!("stead / {entry}"));
        assert_shows(&driver, tabs);
        steady.wait_for_request(|body| *body == viewed(page));
        assert_app_snapshots!(driver, name);
    }
    assert_eq!(
        asked(&steady),
        [
            viewed_thread("fix"),
            viewed_project("stead"),
            closed(ViewedObject::Thread {
                thread_id: ThreadId::new("fix"),
            }),
            viewed(Page::Workflows),
            closed(ViewedObject::Page {
                page: Page::Workflows,
            }),
            viewed(Page::PullRequests),
            closed(ViewedObject::Page {
                page: Page::PullRequests,
            }),
            viewed(Page::Issues),
            closed(ViewedObject::Page { page: Page::Issues }),
            viewed(Page::Usage),
        ]
    );
}

#[test]
fn the_command_palette_opens_pages_and_tabs() {
    let steady = a_steady();
    let mut driver = start(&steady, ClientState::default());
    click_on(&mut driver, "Command Palette");
    assert_app_snapshots!(driver, "palette");
    press(&mut driver, ">store");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "stead / Workflows");
    assert_eq!(driver.app().remembered().page_tabs["workflows"], "store");
    steady.wait_for_request(|body| *body == viewed(Page::Workflows));

    // A page without a tab opens on the last one.
    driver.key(KeyEvent::new(KeyCode::Char('J'), KeyModifiers::ALT));
    click_on(&mut driver, "Command Palette");
    click_on(&mut driver, " Workflows  ");
    assert_eq!(driver.app().remembered().page_tabs["workflows"], "store");
}

#[test]
fn steady_hears_of_the_page_again_after_a_reconnect() {
    let steady = a_steady();
    let mut driver = open(&steady, PageRoute::page(Page::Issues));
    steady.wait_for_request(|body| *body == viewed_project("stead"));
    steady.wait_for_request(|body| *body == viewed(Page::Issues));
    steady.disconnect_clients();
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    common::wait_for(|| {
        let requests = asked(&steady);
        (requests
            .iter()
            .filter(|body| **body == viewed(Page::Issues))
            .count()
            == 2
            && requests
                .iter()
                .filter(|body| **body == viewed_project("stead"))
                .count()
                == 2)
            .then_some(())
    })
    .unwrap();
    assert_eq!(
        asked(&steady),
        [
            viewed_thread("fix"),
            viewed_project("stead"),
            closed(ViewedObject::Thread {
                thread_id: ThreadId::new("fix"),
            }),
            viewed(Page::Issues),
            viewed(Page::Issues),
            viewed_project("stead"),
        ]
    );
}

#[test]
fn a_steady_that_does_not_know_view_activity_is_no_trouble_to_the_user() {
    let steady = an_older_steady();
    let mut driver = open(&steady, PageRoute::page(Page::Usage));
    let before = driver.screen();
    // bare-response-wait: the response to `view_activity` is the one awaited.
    driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));
    assert_eq!(driver.screen(), before);
}

#[test]
fn a_route_selects_its_record_once_the_page_lists_it() {
    let steady = a_steady();
    let route = PageRoute::pull_request(pull_request(60));
    let mut driver = open(&steady, route.clone());
    assert_shows(&driver, "stead / Pull requests");
    driver.list(PageTab::PullRequests, pull_requests());
    assert!(line_with(&driver, "#60").contains("›"));
    assert_shows(&driver, "Not yet.");

    // Neither a fold nor a filter hides it, and both are as they were once the user goes on.
    press(&mut driver, "z");
    assert_hides(&driver, "#60");
    press(&mut driver, "/spike");
    driver.key(KeyCode::Enter);
    let remembered = driver.app().remembered();
    driver.open_page(route);
    assert!(line_with(&driver, "#60").contains("›"));
    assert_hides(&driver, "/spike");
    assert_eq!(driver.app().remembered(), remembered);
    driver.open_page(PageRoute::page(Page::PullRequests));
    assert_hides(&driver, "#60");
    assert_shows(&driver, "/spike");

    // A Run is one on its Environment.
    let run = Row {
        id: format!("{ENVIRONMENT_ID}/run-2"),
        title: "Triage #272".to_owned(),
        ..Row::default()
    };
    let first = Row {
        id: format!("{ENVIRONMENT_ID}/run-1"),
        title: "Sweep".to_owned(),
        ..Row::default()
    };
    let runs = Group {
        name: "runs.running".to_owned(),
        title: "Running".to_owned(),
        folded: false,
        rows: vec![first, run],
    };
    driver.list(PageTab::Runs, vec![runs]);
    driver.open_page(PageRoute::tab(PageTab::Pools));
    driver.open_page(PageRoute::run(ENVIRONMENT_ID.parse().unwrap(), "run-2"));
    assert!(line_with(&driver, "Triage #272").contains("›"));
}

#[test]
fn the_tab_the_folds_and_the_filters_last_across_a_restart() {
    let steady = a_steady();
    let mut driver = open(&steady, PageRoute::page(Page::Usage));
    press(&mut driver, "/opus");
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Tab);

    driver.open_page(PageRoute::page(Page::PullRequests));
    driver.list(PageTab::PullRequests, pull_requests());
    press(&mut driver, "z");
    press(&mut driver, "F");
    press(&mut driver, " ");
    driver.key(KeyCode::Esc);

    let mut driver = start(&steady, driver.app().remembered());
    driver.open_page(PageRoute::page(Page::Usage));
    let state = driver.app().remembered();
    assert_eq!(state.page_tabs["usage"], "cost_and_tokens");
    // Each tab has its own filters.
    assert_hides(&driver, "opus");
    driver.key(KeyCode::Tab);
    assert_shows(&driver, " /opus ");

    driver.open_page(PageRoute::page(Page::PullRequests));
    driver.list(PageTab::PullRequests, pull_requests());
    assert_shows(&driver, " State: Open ");
    assert_shows(&driver, "▸ Open");
    assert_hides(&driver, "#57");
    assert_shows(&driver, "#60");
}

#[test]
fn the_search_takes_plain_keys_until_enter_or_esc() {
    let steady = a_steady();
    let mut driver = listed(&steady);
    press(&mut driver, "/jo");
    driver.paste("in\n");
    driver.key(KeyCode::Char('x'));
    driver.key(KeyCode::Backspace);
    assert_eq!(hints(&driver), "Enter keep · Esc clear");
    assert_app_snapshots!(driver, "search");
    // The rows can still be gone through.
    driver.key(KeyCode::Down);
    assert!(line_with(&driver, "#58").contains("›"));
    assert_shows(&driver, "/join");
    // The file isn't written with every key.
    assert!(driver.app().remembered().page_filters.is_empty());
    driver.key(KeyCode::Enter);
    let remembered = driver.app().remembered();
    assert_eq!(remembered.page_filters["pull_requests"].text, "join");
    assert_shows(&driver, " /join ");
    // Keys act again.
    press(&mut driver, "k");
    assert!(line_with(&driver, "#57").contains("›"));

    press(&mut driver, "/er");
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "/join");
    assert!(driver.app().remembered().page_filters.is_empty());

    // Going somewhere else, by key or mouse, or quitting leaves it with what it has.
    press(&mut driver, "/a");
    driver.key(KeyEvent::new(KeyCode::Char('J'), KeyModifiers::ALT));
    let text = |driver: &Driver| {
        let filters = driver.app().remembered().page_filters;
        filters["pull_requests"].text.clone()
    };
    assert_eq!(text(&driver), "a");
    driver.open_page(PageRoute::page(Page::PullRequests));
    press(&mut driver, "/b");
    click_on(&mut driver, "#58");
    assert_eq!(text(&driver), "ab");
    press(&mut driver, "/c");
    driver.key(control(' '));
    press(&mut driver, "d");
    assert!(driver.app().exit.is_some());
    assert_eq!(text(&driver), "abc");
}

#[test]
fn a_click_in_a_search_is_on_what_was_there() {
    let steady = a_steady();
    let mut driver = listed(&steady);
    driver.resize(NARROW);
    // Leaving the empty search takes its line away.
    press(&mut driver, "/");
    click_on(&mut driver, "#58");
    assert!(line_with(&driver, "#58").contains("›"));
    assert!(driver.app().remembered().folds.is_empty());
}

#[test]
fn letters_bound_in_popups_are_still_text_in_the_search() {
    let steady = a_steady();
    let mut driver = listed(&steady);
    driver.save_config("[keys.popup]\n'q' = 'close'\n'C-g' = 'close'");
    press(&mut driver, "/req");
    assert_shows(&driver, "/req");
    assert_eq!(hints(&driver), "Enter keep · Esc clear");
    driver.key(control('g'));
    assert_hides(&driver, "/req");
}

#[test]
fn the_filters_popup_sets_the_chips_over_the_rows() {
    let steady = a_steady();
    let mut driver = listed(&steady);
    press(&mut driver, "F");
    driver.key(KeyCode::Enter);
    press(&mut driver, "j jjj j");
    assert_app_snapshots!(driver, "filters_popup");
    click_on(&mut driver, "Failing");
    driver.key(KeyCode::Esc);
    press(&mut driver, "/release");
    driver.key(KeyCode::Enter);
    assert_app_snapshots!(driver, "chips");
    let filters = &driver.app().remembered().page_filters["pull_requests"];
    let chosen = |filter: &str| -> Vec<String> { filters.chosen[filter].iter().cloned().collect() };
    assert_eq!(chosen("state"), ["draft", "open"]);
    // Of these, one option at most.
    assert_eq!(chosen("involvement"), ["review_requested"]);
    assert_eq!(chosen("checks"), ["failing"]);

    // The chips open the popup too, and each option can be taken back.
    click_on(&mut driver, "Checks: Failing");
    click_on(&mut driver, "(•) Failing");
    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Checks:");
    let filters = &driver.app().remembered().page_filters["pull_requests"];
    assert!(!filters.chosen.contains_key("checks"));

    // A tab without filters says so.
    driver.open_page(PageRoute::tab(PageTab::Quota));
    press(&mut driver, "F");
    assert_shows(&driver, "There are no filters here");
    assert_hides(&driver, "Enter toggles");
    // So its bar leads back to the search.
    press(&mut driver, "/pro");
    driver.key(KeyCode::Enter);
    click_on(&mut driver, " /pro ");
    press(&mut driver, "x");
    assert_shows(&driver, "/prox");
}

#[test]
fn web_addresses_are_hyperlinks_and_o_opens_the_selected_rows() {
    let steady = a_steady();
    let mut driver = listed(&steady);
    let notes = "https://stead.dev/releases/first?with=notes&for=everyone";
    let own = |text: &str, url: &str| (text.to_owned(), url.to_owned());
    assert_eq!(
        driver.links(),
        [
            own("#57 Cut the first release", &pull_request(57)),
            own(notes, notes),
            own("#58 Harden CI", &pull_request(58)),
            own("#60 Try a spike", &pull_request(60)),
        ]
    );
    press(&mut driver, "jo");
    assert_eq!(driver.opened(), [pull_request(58)]);
    // Clicking a link in Stead only selects its row.
    click_on(&mut driver, "#60");
    assert_eq!(driver.opened().len(), 1);

    // A group has no link.
    press(&mut driver, "ko");
    assert_shows(&driver, "There is no link to open here");
    assert_eq!(driver.opened().len(), 1);

    press(&mut driver, "j");
    driver.lose_the_browser("xdg-open: not found");
    press(&mut driver, "o");
    assert_shows(&driver, "The browser can't be opened: xdg-open: not found");

    // An address that takes several lines is one link, and one that is cut off still leads there.
    driver.resize(Size::new(80, 24));
    press(&mut driver, "kkk");
    let links = driver.links();
    let on_lines: String = links
        .iter()
        .filter(|(_, url)| url == notes)
        .map(|(text, _)| text.as_str())
        .collect();
    assert_eq!(on_lines, notes);
    let long = format!("See {notes}/{}", "x".repeat(100));
    let row = Row {
        id: "long".to_owned(),
        title: long.clone(),
        right: "https://é.dev".to_owned(),
        ..Row::default()
    };
    let group = Group {
        name: "long".to_owned(),
        title: "Long".to_owned(),
        folded: false,
        rows: vec![row],
    };
    driver.list(PageTab::PullRequests, vec![group]);
    let links = driver.links();
    assert_eq!(links[0].1, long["See ".len()..]);
    assert!(links[0].0.starts_with("https://stead.dev"), "{links:?}");
    // The sequence holds nothing but ASCII.
    assert_eq!(links[1], own("https://é.dev", "https://%C3%A9.dev"));
}

#[test]
fn only_web_addresses_are_opened() {
    let steady = a_steady();
    let mut driver = open(&steady, PageRoute::page(Page::PullRequests));
    let mut groups = pull_requests();
    groups[0].rows[0].url = Some("file:///etc/passwd".to_owned());
    driver.list(PageTab::PullRequests, groups);
    assert!(!hints(&driver).contains("open link"));
    press(&mut driver, "o");
    assert_eq!(driver.opened(), [""; 0]);
    assert!(
        driver
            .links()
            .iter()
            .all(|(_, url)| url.starts_with("https://"))
    );
}

#[test]
fn the_pages_keys_can_be_remapped_and_are_listed() {
    let steady = a_steady();
    let mut driver = listed(&steady);
    let default = "o open link · / search · F filter · z fold";
    assert_eq!(hints(&driver), default);
    driver.save_config(
        "[keys.page.pull_requests]\n'/' = 'none'\n's' = 'search_page'\n'F' = 'none'\n\
         'C-f' = 'filter_page'\n'o' = 'none'\n'b' = 'open_link'",
    );
    let remapped = "b open link · s search · C-f filter · z fold";
    assert_eq!(hints(&driver), remapped);
    press(&mut driver, "/ob");
    assert_eq!(driver.opened(), [pull_request(57)]);
    driver.key(control('f'));
    assert_shows(&driver, "Enter toggles");
    driver.key(KeyCode::Esc);
    press(&mut driver, "srel");
    assert_shows(&driver, "/rel");
    driver.key(KeyCode::Esc);

    driver.key(KeyCode::F(1));
    assert_shows(&driver, "│ page.pull_requests ");
    for line in [
        "s                         Search the page",
        "C-f                       Filter the page",
        "b                         Open the link in the browser",
    ] {
        assert_shows(&driver, line);
    }
    driver.key(KeyCode::Esc);

    // The other pages keep theirs.
    driver.open_page(PageRoute::page(Page::Workflows));
    assert_eq!(hints(&driver), "/ search · F filter · Tab next tab");
    driver.open_page(PageRoute::page(Page::Usage));
    assert_eq!(hints(&driver), "/ search · % show used · Tab next tab");
}

#[test]
fn a_page_with_rows_shows_the_detail_or_a_sheet_of_it() {
    let steady = a_steady();
    let mut driver = listed(&steady);
    assert_app_snapshots!(driver, "rows");
    driver.resize(NARROW);
    // One region at a time: the row, or its detail.
    assert_hides(&driver, "Checks pass.");
    assert_shows(&driver, "Enter details · o open link");
    driver.key(KeyCode::Enter);
    assert_app_snapshots!(driver, "sheet");
    assert_shows(&driver, "Checks pass.");
    assert_hides(&driver, "#58");
    assert!(
        driver
            .links()
            .iter()
            .any(|(_, url)| *url == pull_request(57))
    );
    press(&mut driver, "o");
    assert_eq!(driver.opened(), [pull_request(57)]);

    driver.key(KeyCode::Esc);
    assert_hides(&driver, "Checks pass.");
    assert_shows(&driver, "#58");
    // By mouse, the selected row opens, and the sheet's first line closes it.
    click_on(&mut driver, "#58");
    assert_shows(&driver, "#57");
    click_on(&mut driver, "#58");
    assert_shows(&driver, "Pins every action.");
    assert_hides(&driver, "#57");
    click_on(&mut driver, "‹ Pull requests");
    assert_shows(&driver, "#57");

    // A link to a record opens its sheet, and never another record's while it isn't listed.
    let mut groups = pull_requests();
    let drafts = groups.pop().unwrap();
    driver.list(PageTab::PullRequests, groups.clone());
    driver.open_page(PageRoute::pull_request(pull_request(60)));
    assert_shows(&driver, "#58");
    groups.push(drafts);
    driver.list(PageTab::PullRequests, groups);
    assert_shows(&driver, "Not yet.");
    assert_hides(&driver, "#57");

    // A row that goes takes its sheet along, and the next one opens at once.
    driver.list(PageTab::PullRequests, pull_requests()[..1].to_vec());
    assert_shows(&driver, "#58");
    assert_hides(&driver, "Checks pass.");
    // Only Enter opens one, not going to a row.
    driver.key(KeyCode::Down);
    assert_hides(&driver, "Pins every action.");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Pins every action.");
    // Nor does the screen, once another row was selected on a wide one.
    driver.resize(SIZES[0]);
    press(&mut driver, "k");
    driver.resize(NARROW);
    assert_shows(&driver, "#58");
}

#[test]
fn a_long_sheet_scrolls() {
    let steady = a_steady();
    let mut driver = open(&steady, PageRoute::page(Page::PullRequests));
    let mut groups = pull_requests();
    groups[0].rows[0].detail = (1..=40).map(|at| format!("Line {at}.")).collect();
    driver.list(PageTab::PullRequests, groups);
    driver.resize(NARROW);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Line 1.");
    press(&mut driver, "jjjj");
    assert_hides(&driver, "Line 1.");
    driver.key(KeyCode::PageDown);
    driver.key(KeyCode::PageDown);
    driver.key(KeyCode::PageDown);
    driver.key(KeyCode::PageDown);
    assert_shows(&driver, "Line 40.");
    // It ends with the last line at the bottom, so one up shows.
    press(&mut driver, "k");
    assert_hides(&driver, "Line 40.");
    driver.key(KeyCode::PageUp);
    driver.key(KeyCode::PageUp);
    driver.key(KeyCode::PageUp);
    driver.key(KeyCode::PageUp);
    assert_shows(&driver, "Line 1.");
    // Nothing folds behind it.
    press(&mut driver, "z");
    assert_shows(&driver, "Line 1.");
}

#[test]
fn a_narrow_page_abbreviates_its_tabs() {
    let steady = a_steady();
    let mut driver = open(&steady, PageRoute::page(Page::Workflows));
    driver.resize(Size::new(80, 24));
    assert_shows(&driver, " Runs   Workflows   Pools   Store ");
    driver.resize(Size::new(79, 24));
    assert_shows(&driver, " Runs   Flows   Pools   Store ");
    click_on(&mut driver, "Flows");
    assert_eq!(
        driver.app().remembered().page_tabs["workflows"],
        "workflows"
    );
    driver.open_page(PageRoute::page(Page::Usage));
    assert_shows(&driver, " Quota   Cost ");
}

#[test]
fn a_state_that_another_stead_wrote_does_not_break_a_page() {
    let steady = a_steady();
    let mut state = ClientState::default();
    let filters =
        json!({ "text": "", "chosen": { "state": ["open", "merged"], "label": ["bug"] } });
    state
        .page_tabs
        .insert("usage".to_owned(), "by_moon".to_owned());
    let filters = serde_json::from_value(filters).unwrap();
    state
        .page_filters
        .insert("pull_requests".to_owned(), filters);
    let mut driver = start(&steady, state);
    driver.open_page(PageRoute::page(Page::Usage));
    assert_shows(&driver, " Quota   Cost & tokens ");
    driver.open_page(PageRoute::page(Page::PullRequests));
    // An option that isn't offered still shows, since the rows may go by it.
    assert_shows(&driver, " State: merged, Open ");
}

#[test]
fn pages_draw_on_the_smallest_screens() {
    let steady = a_steady();
    let mut driver = listed(&steady);
    press(&mut driver, "F   ");
    press(&mut driver, "jjjjj ");
    for width in [1, 2, 5, 12, 40, 80, 82] {
        for height in [1, 2, 3, 6, 9] {
            driver.resize(Size::new(width, height));
            driver.screen();
        }
    }
    driver.key(KeyCode::Esc);
    press(&mut driver, "/日本語");
    for keys in [None, Some(KeyCode::Enter), Some(KeyCode::Enter)] {
        for width in [1, 2, 5, 12, 40, 80, 82] {
            for height in [1, 2, 3, 6, 9] {
                driver.resize(Size::new(width, height));
                driver.screen();
                use_mouse_at(&mut driver, width - 1, height - 1);
            }
        }
        driver.resize(NARROW);
        if let Some(key) = keys {
            driver.key(key);
        }
    }
    assert_eq!(driver.app().exit, None);
    assert_eq!(
        driver.app().remembered().last_views.values().last(),
        Some(&View::PullRequests)
    );
}

/// Clicks, and turns the wheel, at this place.
fn use_mouse_at(driver: &mut Driver, column: u16, row: u16) {
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::ScrollDown,
    ] {
        driver.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }
}
