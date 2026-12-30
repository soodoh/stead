//! The Usage page's Cost & tokens tab against the scripted fake Steady.

mod common;

use common::app_driver::{AppDriver, SIZES, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::style::Color;
use serde_json::{Value, json};
use stead_cli::app::pages::route::{PageRoute, PageTab};
use stead_cli::config::ClientState;
use stead_client::ClientEvent;
use stead_protocol::request::{ErrorCode, Outcome, Page, RequestBody, RequestError, ResponseBody};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::usage_report::{UsageReport, UsageReportRequest};

type Driver = AppDriver<SteadTui>;

/// The time zone the Device is in.
const TIME_ZONE: &str = "America/New_York";

/// A day's use of Claude and Pi: $12.34 and 1,234,000 tokens.
fn a_report() -> Value {
    json!({
        "buckets": [],
        "series": [],
        "totals": { "turns": 42, "tokens": 1_234_000, "cost_nanos": 12_340_000_000_u64 },
        "tokens_by_type": {
            "input": 200_000,
            "cache_read": 900_000,
            "cache_write": 50_000,
            "output": 84_000,
        },
        "cost_by_type": {
            "input_nanos": 2_000_000_000_u64,
            "cache_read_nanos": 1_000_000_000_u64,
            "cache_write_nanos": 3_000_000_000_u64,
            "output_nanos": 5_840_000_000_u64,
            "unsplit_nanos": 500_000_000_u64,
        },
        "by_harness": [
            { "harness": "claude", "turns": 30, "tokens": 987_200, "cost_nanos": 8_000_000_000_u64 },
            { "harness": "pi", "turns": 12, "tokens": 246_800, "cost_nanos": 4_340_000_000_u64 },
        ],
        "by_model": [],
        "by_day": [],
        "cache_savings_nanos": 9_000_000_000_u64,
        "unpriced_turns": 3,
    })
}

fn answer(report: Value) -> Outcome {
    let report: UsageReport = serde_json::from_value(report).unwrap();
    Outcome::Result(ResponseBody::UsageReport {
        report: Box::new(report),
    })
}

/// A Steady with one Thread, which answers every `usage_report` with `report`.
fn a_steady_that_reports(report: Value) -> FakeSteady {
    a_steady_that_answers(move || answer(report.clone()))
}

/// The same, with `usage` for its answer to each `usage_report`.
fn a_steady_that_answers(mut usage: impl FnMut() -> Outcome + Send + 'static) -> FakeSteady {
    let steady = FakeSteady::new();
    let project = json!({ "path": "/work/stead", "title": "stead" });
    steady.upsert_index_record("project", "stead", project);
    let thread = json!({
        "cwd": "/work/stead",
        "title": "Fix the build",
        "profile": "claude",
        "state": "idle",
        "project_id": "stead",
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    steady.upsert_index_record("thread", "fix", thread);
    steady.append_thread_log(&ThreadId::new("fix"), []);
    steady.respond_with(move |body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::UsageReport(_) => Some(usage()),
        _ => None,
    });
    steady
}

/// `stead` on a Device that remembers `state`, once Steady is connected.
fn start(steady: &FakeSteady, state: ClientState) -> Driver {
    let app = SteadTui::on_device("/work/stead", state).in_time_zone(TIME_ZONE);
    let mut driver = AppDriver::new(app, steady.client());
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. }));
    driver
}

/// The tab, once its report has arrived.
fn open(steady: &FakeSteady) -> Driver {
    let mut driver = start(steady, ClientState::default());
    driver.open_page(PageRoute::tab(PageTab::CostAndTokens));
    arrive(&mut driver);
    driver
}

/// Waits for the next report.
fn arrive(driver: &mut Driver) {
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::UsageReport { .. }),
                ..
            }
        )
    });
}

/// Every `usage_report` that Steady was asked for.
fn asked(steady: &FakeSteady) -> Vec<UsageReportRequest> {
    let requests = steady.requests().into_iter();
    requests
        .filter_map(|request| match request.body {
            RequestBody::UsageReport(request) => Some(*request),
            _ => None,
        })
        .collect()
}

/// The request for the window from `start` to `end`.
fn request(start: &str, end: &str, bucket: &str, harnesses: &[&str]) -> UsageReportRequest {
    serde_json::from_value(json!({
        "start": start,
        "end": end,
        "bucket": bucket,
        "time_zone": TIME_ZONE,
        "harnesses": harnesses,
    }))
    .unwrap()
}

/// The request for the 24 hours up to when the tests start.
fn past_day() -> UsageReportRequest {
    request(
        "2026-12-23T12:00:00.000Z",
        "2026-12-24T12:00:00.000Z",
        "hour",
        &[],
    )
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

/// The screen's row with `text`, with its runs of spaces as one.
#[track_caller]
fn line_with(driver: &Driver, text: &str) -> String {
    let screen = driver.screen();
    let line = screen.lines().find(|line| line.contains(text));
    let line = line.unwrap_or_else(|| panic!("no {text:?} in:\n{screen}"));
    let line = line.rsplit('┃').next().unwrap().trim_matches([' ', '"']);
    let words: Vec<&str> = line.split_whitespace().collect();
    words.join(" ")
}

#[test]
fn the_tab_asks_for_the_past_day_and_shows_what_it_came_to() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);

    assert_eq!(asked(&steady), [past_day()]);
    assert_shows(&driver, "Past 24h · API estimate");
    assert_shows(&driver, "$12.34");
    assert!(line_with(&driver, "claude").ends_with("$8.00 65%"));
    assert!(line_with(&driver, "pi ").ends_with("$4.34 35%"));
    for (label, figure) in [
        ("Processed tokens", "$12.34"),
        ("Cached input", "$1.00"),
        ("Uncached input", "$5.00"),
        ("Output ", "$5.84"),
        ("Cache savings", "$9.00"),
    ] {
        let line = line_with(&driver, label);
        assert_eq!(line, format!("{} {figure}", label.trim_end()));
    }
    assert_shows(&driver, "Cost by type");
    for legend in [
        "Input $2.00 16%",
        "Cache read $1.00 8%",
        "Cache write $3.00 24%",
        "Output $5.84 48%",
        "unsplit $0.50 4%",
    ] {
        assert_shows(&driver, legend);
    }
    assert_shows(&driver, "3 Turns had no price");
    assert_app_snapshots!(driver, "cost");
}

fn press(driver: &mut Driver, keys: &str) {
    for key in keys.chars() {
        driver.key(KeyCode::Char(key));
    }
}

/// Chooses the option of the filters popup that is this many under the first, and closes it.
fn choose(driver: &mut Driver, down: usize) {
    press(driver, "F");
    for _ in 0..down {
        driver.key(KeyCode::Down);
    }
    driver.key(KeyCode::Enter);
    driver.key(KeyCode::Esc);
}

#[test]
fn the_range_filter_changes_what_is_asked() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);
    press(&mut driver, "F");
    assert_app_snapshots!(driver, "filters");
    driver.key(KeyCode::Esc);

    let ranges = [
        (1, "2026-12-17T12:00:00.000Z", "7 days"),
        (2, "2026-11-24T12:00:00.000Z", "30 days"),
        (3, "2026-09-25T12:00:00.000Z", "90 days"),
    ];
    for (down, start, name) in ranges {
        choose(&mut driver, down);
        // Nothing of another range shows under this one's name.
        assert_shows(&driver, "Loading…");
        arrive(&mut driver);
        let last = asked(&steady).pop().unwrap();
        let expected = request(start, "2026-12-24T12:00:00.000Z", "day", &[]);
        assert_eq!(last, expected);
        assert_shows(&driver, &format!("Past {name} · API estimate"));
        assert_shows(&driver, &format!(" Range: {name} "));
    }
    choose(&mut driver, 0);
    arrive(&mut driver);
    assert_eq!(asked(&steady).pop().unwrap(), past_day());
    assert_hides(&driver, "Range:");
    assert_eq!(asked(&steady).len(), 5);
}

#[test]
fn the_harness_filter_takes_several_and_changes_what_is_asked() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);
    // Under the four ranges come agy, claude and pi.
    choose(&mut driver, 5);
    arrive(&mut driver);
    choose(&mut driver, 6);
    arrive(&mut driver);

    let harnesses: Vec<Vec<String>> = asked(&steady)
        .into_iter()
        .map(|request| request.harnesses)
        .collect();
    let expected: [&[&str]; 3] = [&[], &["claude"], &["claude", "pi"]];
    assert_eq!(harnesses, expected);
    assert_shows(&driver, " Harness: claude, pi ");

    // It lasts on this Device.
    let state = driver.app().remembered();
    let mut driver = start(&steady, state);
    driver.open_page(PageRoute::tab(PageTab::CostAndTokens));
    arrive(&mut driver);
    assert_eq!(asked(&steady).pop().unwrap().harnesses, ["claude", "pi"]);
}

#[test]
fn a_harness_that_only_a_report_knows_can_be_chosen_and_stays() {
    let mut report = a_report();
    report["by_harness"][0]["harness"] = json!("codex");
    let steady = a_steady_that_reports(report);
    let mut driver = open(&steady);
    press(&mut driver, "F");
    assert_shows(&driver, "[ ] codex");
}

#[test]
fn t_switches_every_figure_between_cost_and_tokens() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);
    press(&mut driver, "t");

    assert_shows(&driver, "Past 24h · tokens");
    assert_shows(&driver, "1.2M");
    assert!(line_with(&driver, "claude").ends_with("987.2k 80%"));
    assert!(line_with(&driver, "pi ").ends_with("246.8k 20%"));
    assert_eq!(line_with(&driver, "Processed"), "Processed tokens 1.2M");
    assert_eq!(line_with(&driver, "Cached input"), "Cached input 900k");
    assert_eq!(line_with(&driver, "Uncached"), "Uncached input 250k");
    assert_eq!(line_with(&driver, "Output "), "Output 84k");
    // Money in either unit.
    assert_eq!(line_with(&driver, "savings"), "Cache savings $9.00");
    assert_shows(&driver, "Tokens by type");
    for legend in [
        "Input 200k 16%",
        "Cache read 900k 73%",
        "Cache write 50k 4%",
        "Output 84k 7%",
    ] {
        assert_shows(&driver, legend);
    }
    assert_hides(&driver, "unsplit");
    assert_hides(&driver, "$12.34");
    assert_app_snapshots!(driver, "tokens");

    press(&mut driver, "t");
    assert_shows(&driver, "$12.34");
    assert_shows(&driver, "Cost by type");
    // Nothing else is asked for.
    assert_eq!(asked(&steady), [past_day()]);
}

#[test]
fn the_unpriced_count_shows_only_when_there_is_one() {
    for (unpriced, shown) in [(0, None), (1, Some("1 Turn had no price"))] {
        let mut report = a_report();
        report["unpriced_turns"] = json!(unpriced);
        let steady = a_steady_that_reports(report);
        let driver = open(&steady);
        match shown {
            Some(shown) => assert_shows(&driver, shown),
            None => assert_hides(&driver, "no price"),
        }
    }
}

/// The color of the first bar on the line with `text`.
fn bar_color(driver: &Driver, text: &str) -> Color {
    let screen = driver.screen();
    let row = screen.lines().position(|line| line.contains(text));
    let row = row.unwrap_or_else(|| panic!("no {text:?} in:\n{screen}"));
    let buffer = driver.buffer();
    let row = u16::try_from(row).unwrap();
    let cells = (0..buffer.area.width).map(|column| &buffer[(column, row)]);
    let bar = cells.into_iter().find(|cell| cell.symbol() == "█");
    bar.unwrap_or_else(|| panic!("no bar with {text:?}")).fg
}

#[test]
fn a_share_has_its_harnesses_color_and_name_from_config_toml() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);
    assert_eq!(bar_color(&driver, "claude"), Color::Rgb(0xd9, 0x77, 0x57));
    assert_eq!(bar_color(&driver, "pi "), Color::Rgb(0x7a, 0xa2, 0xf7));

    driver.save_config("[harness.pi]\ncolor = \"#00ff00\"\nlabel = \"Pie\"");
    assert_eq!(bar_color(&driver, "Pie"), Color::Rgb(0, 255, 0));
}

#[test]
fn a_period_without_turns_says_so() {
    let steady = a_steady_that_reports(serde_json::to_value(UsageReport::default()).unwrap());
    let driver = open(&steady);
    assert_shows(&driver, "No Turns in the past 24h.");
    assert_hides(&driver, "$0.00");
}

#[test]
fn a_refusal_shows_on_the_page() {
    let steady = a_steady_that_answers(|| {
        Outcome::Error(RequestError {
            code: ErrorCode::InvalidTimeZone,
            message: "unknown IANA time zone".to_owned(),
        })
    });
    let mut driver = start(&steady, ClientState::default());
    driver.open_page(PageRoute::tab(PageTab::CostAndTokens));
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(_),
                ..
            }
        )
    });
    assert_shows(&driver, "Steady couldn't report usage:");
    assert_shows(&driver, "unknown IANA time zone");
}

#[test]
fn it_is_asked_again_every_minute_while_the_tab_shows_and_after_a_reconnect() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);
    driver.tick_at(59_900);
    assert_eq!(asked(&steady).len(), 1);
    driver.tick_at(60_000);
    // The figures stay while the next ones are on their way.
    assert_shows(&driver, "$12.34");
    arrive(&mut driver);
    assert_eq!(asked(&steady).len(), 2);
    let expected = request(
        "2026-12-23T12:01:00.000Z",
        "2026-12-24T12:01:00.000Z",
        "hour",
        &[],
    );
    assert_eq!(asked(&steady)[1], expected);

    steady.disconnect_clients();
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    arrive(&mut driver);
    assert_eq!(asked(&steady).len(), 3);

    // Neither the other tab nor another View asks.
    driver.key(KeyCode::Tab);
    driver.tick_at(200_000);
    driver.open_page(PageRoute::page(Page::Issues));
    driver.tick_at(300_000);
    assert_eq!(asked(&steady).len(), 3);
    // Coming back does, at once.
    driver.open_page(PageRoute::page(Page::Usage));
    driver.key(KeyCode::Tab);
    arrive(&mut driver);
    assert_eq!(asked(&steady).len(), 4);
}

#[test]
fn the_quota_tab_asks_for_nothing_and_has_no_unit() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = start(&steady, ClientState::default());
    driver.open_page(PageRoute::page(Page::Usage));
    press(&mut driver, "t");
    assert_hides(&driver, "t tokens");
    driver.key(KeyCode::Tab);
    arrive(&mut driver);
    assert_eq!(asked(&steady), [past_day()]);
    assert_shows(&driver, "API estimate");
}

#[test]
fn figures_that_do_not_fit_scroll_and_there_is_nothing_to_search() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);
    driver.resize(SIZES[2]);
    assert_hides(&driver, "unsplit");
    press(&mut driver, "jjjjjjjjjjjjjjjj");
    assert_shows(&driver, "unsplit");
    assert_hides(&driver, "API estimate");
    assert_app_snapshots!(driver, "scrolled");
    // It ends with the last line at the bottom, so one up shows.
    press(&mut driver, "k");
    assert_hides(&driver, "unsplit");

    let wheel = |kind| MouseEvent {
        kind,
        column: 10,
        row: 8,
        modifiers: KeyModifiers::NONE,
    };
    for _ in 0..9 {
        driver.mouse(wheel(MouseEventKind::ScrollUp));
    }
    assert_shows(&driver, "API estimate");
    for _ in 0..9 {
        driver.mouse(wheel(MouseEventKind::ScrollDown));
    }
    assert_shows(&driver, "unsplit");

    press(&mut driver, "/x");
    assert_hides(&driver, "/x");
}
