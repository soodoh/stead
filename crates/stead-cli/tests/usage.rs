//! The Usage page's two tabs, Quota and Cost & tokens, against the scripted fake Steady.

mod common;

use common::app_driver::{AppDriver, SIZES, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::{click_on, find};
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::style::{Color, Modifier};
use serde_json::{Value, json};
use stead_cli::app::pages::route::{PageRoute, PageTab};
use stead_cli::config::ClientState;
use stead_client::ClientEvent;
use stead_protocol::request::{
    ErrorCode, Outcome, Page, RequestBody, RequestError, ResponseBody, ViewedObject,
};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::usage_report::{UsageReport, UsageReportRequest};

type Driver = AppDriver<SteadTui>;

/// The time zone the Device is in.
const TIME_ZONE: &str = "America/New_York";

/// 24 hourly buckets matching [`past_day`] in `America/New_York` (EST, UTC-5).
fn hourly_buckets() -> Vec<Value> {
    (0..24)
        .map(|offset| {
            let start_ms = 1_798_027_200_000_i64 + offset * 3_600_000;
            let end_ms = start_ms + 3_600_000;
            let start = stead_protocol::Timestamp::from_unix_millis(start_ms).unwrap();
            let end = stead_protocol::Timestamp::from_unix_millis(end_ms).unwrap();
            let local = 7 + offset;
            let (local_date, local_hour) = if local < 24 {
                ("2026-12-23", local)
            } else {
                ("2026-12-24", local - 24)
            };
            json!({
                "start": start,
                "end": end,
                "local_date": local_date,
                "local_hour": local_hour,
            })
        })
        .collect()
}

fn series_points(points: &[(u64, u64)]) -> Vec<Value> {
    points
        .iter()
        .map(|&(tokens, cost_nanos)| json!({ "tokens": tokens, "cost_nanos": cost_nanos }))
        .collect()
}

/// A daily report covering 7 days (8 rolling calendar buckets) for range-switch tests.
fn a_daily_report() -> Value {
    let mut report = a_report();
    let buckets: Vec<Value> = (0..8)
        .map(|day| {
            let date = format!("2026-12-{:02}", 17 + day);
            let start_ms = 1_797_483_600_000_i64 + day * 86_400_000;
            let end_ms = start_ms + 86_400_000;
            let start = stead_protocol::Timestamp::from_unix_millis(start_ms).unwrap();
            let end = stead_protocol::Timestamp::from_unix_millis(end_ms).unwrap();
            json!({ "start": start, "end": end, "local_date": date })
        })
        .collect();
    let claude = [
        (50_000, 400_000_000_u64),
        (180_000, 1_500_000_000),
        (90_000, 700_000_000),
        (220_000, 1_800_000_000),
        (60_000, 500_000_000),
        (140_000, 1_100_000_000),
        (110_000, 900_000_000),
        (137_200, 1_100_000_000),
    ];
    let pi = [
        (20_000, 300_000_000_u64),
        (10_000, 150_000_000),
        (60_000, 1_100_000_000),
        (30_000, 500_000_000),
        (50_000, 900_000_000),
        (26_800, 490_000_000),
        (15_000, 250_000_000),
        (35_000, 650_000_000),
    ];
    report["buckets"] = Value::Array(buckets);
    report["series"] = json!([
        { "harness": "claude", "points": series_points(&claude) },
        { "harness": "pi", "points": series_points(&pi) },
    ]);
    report
}

/// A day's use of Claude and Pi: $12.34 and 1,234,000 tokens.
fn a_report() -> Value {
    let claude: [(u64, u64); 24] = [
        (20_000, 160_000_000),
        (80_000, 640_000_000),
        (150_000, 1_200_000_000),
        (90_000, 720_000_000),
        (30_000, 240_000_000),
        (10_000, 80_000_000),
        (60_000, 480_000_000),
        (110_000, 900_000_000),
        (40_000, 320_000_000),
        (20_000, 160_000_000),
        (5_000, 40_000_000),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (15_000, 120_000_000),
        (45_000, 360_000_000),
        (95_000, 780_000_000),
        (130_000, 1_060_000_000),
        (50_000, 400_000_000),
        (20_000, 160_000_000),
        (10_000, 80_000_000),
        (5_000, 60_000_000),
        (2_200, 40_000_000),
    ];
    let pi: [(u64, u64); 24] = [
        (0, 0),
        (10_000, 180_000_000),
        (5_000, 90_000_000),
        (25_000, 440_000_000),
        (40_000, 700_000_000),
        (35_000, 620_000_000),
        (15_000, 260_000_000),
        (5_000, 90_000_000),
        (20_000, 350_000_000),
        (10_000, 180_000_000),
        (0, 0),
        (0, 0),
        (0, 0),
        (5_000, 90_000_000),
        (15_000, 260_000_000),
        (30_000, 520_000_000),
        (10_000, 180_000_000),
        (5_000, 90_000_000),
        (0, 0),
        (5_000, 90_000_000),
        (6_800, 120_000_000),
        (5_000, 80_000_000),
        (0, 0),
        (0, 0),
    ];
    json!({
        "buckets": hourly_buckets(),
        "series": [
            { "harness": "claude", "points": series_points(&claude) },
            { "harness": "pi", "points": series_points(&pi) },
        ],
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
        "by_model": [
            { "model": "claude-sonnet-4", "harness": "claude", "turns": 20, "tokens": 387_200, "cost_nanos": 6_500_000_000_u64 },
            { "model": "pi-coder", "harness": "pi", "turns": 12, "tokens": 246_800, "cost_nanos": 4_340_000_000_u64 },
            { "model": "claude-haiku-4", "harness": "claude", "turns": 10, "tokens": 600_000, "cost_nanos": 1_500_000_000_u64 },
        ],
        "by_day": [
            { "day": "2026-12-23", "turns": 18, "tokens": 734_000, "cost_nanos": 4_840_000_000_u64 },
            { "day": "2026-12-24", "turns": 24, "tokens": 500_000, "cost_nanos": 7_500_000_000_u64 },
        ],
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
    a_steady_that_answers_request(move |_| usage())
}

/// The same, inspecting each `usage_report` request to choose its answer.
fn a_steady_that_answers_request(
    mut usage: impl FnMut(&UsageReportRequest) -> Outcome + Send + 'static,
) -> FakeSteady {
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
        RequestBody::UsageReport(request) => Some(usage(request)),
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
        ("Processed", "$12.34"),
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

/// Whether any cell in the screen has a braille pattern character in `color`.
fn has_braille_color(driver: &Driver, color: Color) -> bool {
    let buffer = driver.buffer();
    buffer.content.iter().any(|cell| {
        cell.fg == color
            && cell
                .symbol()
                .chars()
                .any(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
    })
}

#[test]
fn the_timeline_draws_one_braille_line_per_harness_and_switches_to_daily_buckets() {
    let steady = a_steady_that_answers_request(|req| match req.bucket {
        stead_protocol::usage_report::UsageBucket::Day => answer(a_daily_report()),
        _ => answer(a_report()),
    });

    let mut driver = open(&steady);
    assert_eq!(asked(&steady), [past_day()]);
    assert_shows(&driver, "Hourly timeline");
    assert_shows(&driver, "07:00");
    assert_shows(&driver, "06:00");
    assert!(has_braille_color(&driver, Color::Rgb(0xd9, 0x77, 0x57)));
    assert!(has_braille_color(&driver, Color::Rgb(0x7a, 0xa2, 0xf7)));

    driver.save_config("[harness.pi]\ncolor = \"#00ff00\"\nlabel = \"Pie\"");
    assert!(has_braille_color(&driver, Color::Rgb(0, 255, 0)));
    assert_shows(&driver, "Pie");

    choose(&mut driver, 1);
    arrive(&mut driver);
    assert_shows(&driver, "Daily timeline");
    assert_shows(&driver, "12-17");
    assert_shows(&driver, "12-24");
    assert_eq!(
        asked(&steady).pop().unwrap(),
        request(
            "2026-12-17T12:00:00.000Z",
            "2026-12-24T12:00:00.000Z",
            "day",
            &[],
        )
    );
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
            details: None,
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
    press(&mut driver, "tm");
    assert_hides(&driver, "t tokens");
    assert_hides(&driver, "m by day");
    driver.key(KeyCode::Tab);
    arrive(&mut driver);
    assert_eq!(asked(&steady), [past_day()]);
    assert_shows(&driver, "API estimate");
    assert_shows(&driver, "By model");
}

/// The screen's row indices containing each needle, asserting strictly ascending vertical order.
#[track_caller]
fn assert_order(driver: &Driver, needles: &[&str]) {
    let screen = driver.screen();
    let mut previous = None;
    for needle in needles {
        let row = screen
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in:\n{screen}"));
        if let Some(prev) = previous {
            assert!(
                row > prev,
                "expected {needle:?} (row {row}) below previous row {prev} in:\n{screen}"
            );
        }
        previous = Some(row);
    }
}

#[test]
fn m_toggles_model_and_day_tables_sorted_by_current_unit() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);

    assert_shows(&driver, "By model");
    assert_shows(&driver, "m by day");
    assert_order(
        &driver,
        &["Model", "claude-sonnet-4", "pi-coder", "claude-haiku-4"],
    );
    assert_eq!(
        line_with(&driver, "claude-sonnet-4"),
        "claude-sonnet-4 claude 20 387.2k $6.50"
    );
    assert_eq!(
        line_with(&driver, "pi-coder"),
        "pi-coder pi 12 246.8k $4.34"
    );
    assert_eq!(
        line_with(&driver, "claude-haiku-4"),
        "claude-haiku-4 claude 10 600k $1.50"
    );

    // Toggling to tokens re-sorts By model descending by tokens.
    press(&mut driver, "t");
    assert_order(
        &driver,
        &["Model", "claude-haiku-4", "claude-sonnet-4", "pi-coder"],
    );

    // Toggling breakdown to Day shows day, tokens, cost sorted by tokens.
    press(&mut driver, "m");
    assert_shows(&driver, "By day");
    assert_shows(&driver, "m by model");
    assert_hides(&driver, "By model");
    assert_hides(&driver, "claude-sonnet-4");
    assert_order(&driver, &["Day", "2026-12-23", "2026-12-24"]);
    assert_eq!(line_with(&driver, "2026-12-23"), "2026-12-23 734k $4.84");
    assert_eq!(line_with(&driver, "2026-12-24"), "2026-12-24 500k $7.50");

    // Toggling back to cost re-sorts By day descending by cost.
    press(&mut driver, "t");
    assert_order(&driver, &["Day", "2026-12-24", "2026-12-23"]);
    assert_app_snapshots!(driver, "by_day");

    // At 60 columns, scrolling brings the chart's X labels, legend, and Day table cleanly into view.
    driver.resize(SIZES[2]);
    press(&mut driver, "jj");
    assert_shows(&driver, "07:00");
    assert_shows(&driver, "06:00");
    assert_shows(&driver, "─ claude   ─ pi");
    press(&mut driver, &"j".repeat(30));
    assert_order(&driver, &["By day", "Day", "2026-12-24", "2026-12-23"]);
    assert_eq!(line_with(&driver, "2026-12-24"), "2026-12-24 500k $7.50");
    assert_eq!(line_with(&driver, "2026-12-23"), "2026-12-23 734k $4.84");
    driver.resize(SIZES[0]);

    // Toggling back to Model keeps the cost sort order without asking Steady again.
    press(&mut driver, "m");
    assert_shows(&driver, "By model");
    assert_order(
        &driver,
        &["Model", "claude-sonnet-4", "pi-coder", "claude-haiku-4"],
    );
    assert_eq!(asked(&steady), [past_day()]);
}

#[test]
fn handles_empty_model_single_bucket_and_unpriced_chart() {
    let report = json!({
        "buckets": [
            {
                "start": "2026-12-24T11:00:00.000Z",
                "end": "2026-12-24T12:00:00.000Z",
                "local_date": "2026-12-24",
                "local_hour": 6,
            }
        ],
        "series": [
            { "harness": "codex", "points": [{ "tokens": 500, "cost_nanos": 0 }] }
        ],
        "totals": { "turns": 1, "tokens": 500, "cost_nanos": 0 },
        "tokens_by_type": { "input": 400, "cache_read": 0, "cache_write": 0, "output": 100 },
        "cost_by_type": {
            "input_nanos": 0, "cache_read_nanos": 0, "cache_write_nanos": 0,
            "output_nanos": 0, "unsplit_nanos": 0,
        },
        "by_harness": [{ "harness": "codex", "turns": 1, "tokens": 500, "cost_nanos": 0 }],
        "by_model": [{ "model": "", "harness": "codex", "turns": 1, "tokens": 500, "cost_nanos": 0 }],
        "by_day": [{ "day": "2026-12-24", "turns": 1, "tokens": 500, "cost_nanos": 0 }],
        "cache_savings_nanos": 0,
        "unpriced_turns": 1,
    });
    let steady = a_steady_that_reports(report);
    let driver = open(&steady);
    assert_shows(&driver, "Hourly timeline");
    assert_shows(&driver, "06:00");
    assert_hides(&driver, "$0.01");
    assert!(has_braille_color(&driver, Color::Reset));
    assert_shows(&driver, "unknown");
    assert_shows(&driver, "1 Turn had no price");
}

#[test]
fn figures_that_do_not_fit_scroll_and_there_is_nothing_to_search() {
    let steady = a_steady_that_reports(a_report());
    let mut driver = open(&steady);
    driver.resize(SIZES[2]);
    assert_hides(&driver, "claude-haiku-4");
    press(&mut driver, &"j".repeat(30));
    assert_shows(&driver, "claude-haiku-4");
    assert_hides(&driver, "API estimate");
    assert_app_snapshots!(driver, "scrolled");
    // It ends with the last line at the bottom, so one up hides it.
    press(&mut driver, "k");
    assert_hides(&driver, "claude-haiku-4");

    let wheel = |kind| MouseEvent {
        kind,
        column: 10,
        row: 8,
        modifiers: KeyModifiers::NONE,
    };
    for _ in 0..30 {
        driver.mouse(wheel(MouseEventKind::ScrollUp));
    }
    assert_shows(&driver, "API estimate");
    for _ in 0..30 {
        driver.mouse(wheel(MouseEventKind::ScrollDown));
    }
    assert_shows(&driver, "claude-haiku-4");

    press(&mut driver, "/x");
    assert_hides(&driver, "/x");
}

/// A `quota` record that `harness` reported three minutes ago, for `profiles`, with a window for
/// each name, percentage used and reset.
fn quota(account: &str, profiles: &[&str], windows: &[(&str, u32, Option<&str>)]) -> Value {
    let windows: Vec<Value> = windows
        .iter()
        .map(|(name, used, resets_at)| {
            json!({ "name": name, "used": used, "limit": 100, "resets_at": resets_at })
        })
        .collect();
    json!({
        "account": account,
        "windows": windows,
        "source": { "type": "harness", "harness": "claude" },
        "updated_at": "2026-12-24T11:57:00.000Z",
        "stale_after_secs": 900,
        "profiles": profiles,
    })
}

/// A Steady with the quota of three billing accounts. `work`'s 7-day window is the tightest, then
/// `corp`'s, then `gemini`'s, whose `agy usage` reading is stale.
fn a_steady_with_quota() -> FakeSteady {
    let steady = a_steady_that_reports(a_report());
    let mut gemini = quota("gemini", &["agy"], &[("5h", 20, None)]);
    gemini["source"] = json!({ "type": "agy_usage" });
    gemini["updated_at"] = json!("2026-12-24T10:00:00.000Z");
    gemini["stale_after_secs"] = json!(600);
    gemini["stale"] = json!(true);
    steady.upsert_index_record("quota", "gemini", gemini);
    let mut corp = quota(
        "corp",
        &["pi"],
        &[("weekly", 40, Some("2026-12-28T00:00:00.000Z"))],
    );
    corp["source"] = json!({ "type": "http", "id": "proxy" });
    steady.upsert_index_record("quota", "corp", corp);
    let work = quota(
        "work",
        &["claude", "claude-max"],
        &[
            ("5h", 62, Some("2026-12-24T14:15:00.000Z")),
            ("7d", 91, Some("2026-12-27T19:00:00.000Z")),
            ("monthly", 12, None),
        ],
    );
    steady.upsert_index_record("quota", "work", work);
    steady
}

/// Puts a Thread of `profile` into the Project, waiting for a reset at 09:15 in New York, with
/// what `more` adds to its record.
fn waiting(steady: &FakeSteady, id: &str, title: &str, profile: &str, more: Value) {
    let mut thread = json!({
        "cwd": "/work/stead",
        "title": title,
        "profile": profile,
        "state": "waiting_for_reset",
        "resets_at": "2026-12-24T14:15:00.000Z",
        "project_id": "stead",
        "updated_at": "2026-12-24T11:00:00.000Z",
    });
    let record = thread.as_object_mut().unwrap();
    record.extend(more.as_object().unwrap().clone());
    steady.upsert_index_record("thread", id, thread);
    steady.append_thread_log(&ThreadId::new(id), []);
}

fn open_quota(steady: &FakeSteady) -> Driver {
    let mut driver = start(steady, ClientState::default());
    driver.open_page(PageRoute::tab(PageTab::Quota));
    driver
}

#[test]
fn quota_has_a_row_for_each_billing_account_with_the_tightest_first() {
    let driver = open_quota(&a_steady_with_quota());
    assert_order(&driver, &["work", "corp", "gemini"]);
    let work = line_with(&driver, "work");
    assert!(work.contains("7d 9% left"), "{work}");
    assert!(work.contains("in 79h 00m"), "{work}");
    assert!(line_with(&driver, "corp").contains("◈"));
    assert!(line_with(&driver, "gemini").contains("5h 80% left"));
}

#[test]
fn the_selected_accounts_detail_has_every_window_and_where_the_reading_is_from() {
    let driver = open_quota(&a_steady_with_quota());
    for (window, figure) in [
        ("5h", "38% left"),
        ("7d", "9% left"),
        ("monthly", "88% left"),
    ] {
        let line = line_with(&driver, &format!("{window}  "));
        assert!(line.contains('░'), "{line}");
        assert_shows(&driver, figure);
    }
    // Relative and absolute.
    assert_shows(&driver, "resets 09:15 (in 2h 15m)");
    assert_shows(&driver, "resets Dec 27 14:00 (in 79h 00m)");
    assert_shows(&driver, "Source: claude harness");
    assert_shows(&driver, "Age: 3m");
    assert_shows(&driver, "Profiles: claude, claude-max");
}

/// Whether the first cell of `text` on the screen is dimmed.
#[track_caller]
fn is_dimmed(driver: &Driver, text: &str) -> bool {
    let at = find(driver, text);
    driver.buffer()[at].modifier.contains(Modifier::DIM)
}

#[test]
fn accounts_with_nothing_left_come_by_how_soon_they_reset() {
    let steady = a_steady_that_reports(a_report());
    let later = quota(
        "over",
        &[],
        &[("5h", 105, Some("2026-12-24T18:00:00.000Z"))],
    );
    steady.upsert_index_record("quota", "over", later);
    let sooner = quota(
        "spent",
        &[],
        &[("5h", 100, Some("2026-12-24T13:00:00.000Z"))],
    );
    steady.upsert_index_record("quota", "spent", sooner);
    let driver = open_quota(&steady);
    assert_order(&driver, &["spent", "over"]);
}

#[test]
fn a_stale_reading_is_dimmed_with_its_age() {
    let driver = open_quota(&a_steady_with_quota());
    assert!(line_with(&driver, "gemini").contains("2h old"));
    assert!(is_dimmed(&driver, "gemini"));
    assert!(!is_dimmed(&driver, "corp"));
    assert_hides(&driver, "3m old");
}

#[test]
fn a_reading_goes_stale_once_it_is_older_than_it_stays_good_for() {
    let steady = a_steady_with_quota();
    let mut driver = open_quota(&steady);
    // Read at 11:57 and good for 15 minutes, as a Harness's report is.
    driver.tick_at(11 * 60_000);
    assert_hides(&driver, "14m old");
    assert!(!is_dimmed(&driver, "corp"));
    driver.tick_at(12 * 60_000);
    assert!(line_with(&driver, "corp").contains("15m old"));
    assert!(is_dimmed(&driver, "corp"));
    assert_shows(&driver, "Age: 15m (stale)");
}

#[test]
fn the_times_to_a_reset_move_on_while_the_tab_shows() {
    let mut driver = open_quota(&a_steady_with_quota());
    driver.tick_at(60_000);
    assert_shows(&driver, "resets 09:15 (in 2h 14m)");
    assert_shows(&driver, "Age: 4m");
}

#[test]
fn threads_that_wait_for_a_reset_are_listed_under_their_account() {
    let steady = a_steady_with_quota();
    waiting(
        &steady,
        "deploy",
        "Deploy the docs",
        "claude-max",
        json!({}),
    );
    waiting(&steady, "port", "Port the parser", "pi", json!({}));
    waiting(
        &steady,
        "old",
        "Old work",
        "pi",
        json!({ "archived": true }),
    );
    let driver = open_quota(&steady);
    assert_order(
        &driver,
        &[
            "7d 9% left",
            "Waiting for a reset",
            "↳ Deploy the docs",
            "corp",
            "↳ Port the parser",
            "gemini",
        ],
    );
    let body = driver.screen();
    assert!(
        line_with(&driver, "↳ Port the parser").contains("in 2h 15m"),
        "{body}"
    );
    assert!(
        !line_with(&driver, "↳ Deploy the docs").contains("Run"),
        "{body}"
    );
    // Nor an idle Thread, nor an archived one.
    assert!(!body.contains("↳ Fix the build"), "{body}");
    assert!(!body.contains("↳ Old work"), "{body}");
    // The group counts the accounts.
    assert!(line_with(&driver, "Billing accounts").contains("3"));
}

#[test]
fn a_workflows_waiting_thread_shows_its_run_and_step_at_every_size() {
    let steady = a_steady_with_quota();
    let origin = json!({ "run_id": "run-7", "step": "implement" });
    waiting(&steady, "triage", "Triage the issue", "pi", origin);
    let mut driver = open_quota(&steady);
    for size in SIZES {
        driver.resize(size);
        assert_shows(&driver, "↳ Triage the issue");
        assert_shows(&driver, "Run: run-7 · step implement");
    }
}

#[test]
fn enter_opens_a_waiting_thread() {
    let steady = a_steady_with_quota();
    waiting(&steady, "port", "Port the parser", "pi", json!({}));
    for size in SIZES {
        let mut driver = open_quota(&steady);
        driver.resize(size);
        // The tightest account, the next one, then its Thread.
        press(&mut driver, "jj");
        assert_shows(&driver, "open its Thread");
        driver.key(KeyCode::Enter);
        assert_shows(&driver, "/ Port the parser");
    }
}

#[test]
fn the_search_goes_by_accounts_and_by_waiting_threads() {
    let steady = a_steady_with_quota();
    waiting(&steady, "port", "Port the parser", "pi", json!({}));
    let mut driver = open_quota(&steady);
    press(&mut driver, "/parser");
    assert_shows(&driver, "corp");
    assert_shows(&driver, "↳ Port the parser");
    assert_hides(&driver, "gemini");
    driver.key(KeyCode::Esc);
    press(&mut driver, "/gem");
    assert_shows(&driver, "gemini");
    assert_hides(&driver, "corp");
    press(&mut driver, "x");
    assert_shows(&driver, "Nothing matches the search and the filters.");
}

#[test]
fn a_steady_without_quota_says_so() {
    let driver = open_quota(&a_steady_that_reports(a_report()));
    assert_shows(&driver, "No quota has been reported.");
}

#[test]
fn percent_switches_the_page_and_the_statusline_between_left_and_used() {
    let steady = a_steady_with_quota();
    let mut driver = start(&steady, ClientState::default());
    driver.save_config("# Mine.\n[sidebar]\nhidden = false\n");
    // The Thread's profile is Claude's, which bills to `work`.
    assert_shows(&driver, "9% left");
    driver.open_page(PageRoute::tab(PageTab::Quota));
    assert_shows(&driver, "% show used");

    press(&mut driver, "%");
    let saved = driver.saved_config();
    assert!(saved.starts_with("# Mine.\n"), "{saved}");
    assert!(saved.contains("[usage]\nshow = \"used\""), "{saved}");
    assert!(line_with(&driver, "work").contains("7d 91% used"));
    assert_shows(&driver, "62% used");
    assert_shows(&driver, "% show left");
    press(&mut driver, "%");
    assert!(driver.saved_config().contains("show = \"left\""));
    assert!(line_with(&driver, "work").contains("7d 9% left"));

    // The statusline under the Thread's composer follows.
    press(&mut driver, "%");
    click_on(&mut driver, "Fix the build");
    assert_shows(&driver, "91% used");
    assert_hides(&driver, "% left");
}

#[test]
fn percent_leaves_a_file_that_has_changed_unnoticed_as_it_is() {
    let mut driver = open_quota(&a_steady_with_quota());
    driver.write_config_unnoticed("[usage]\nshow = \"used\"\n# By hand.\n");
    press(&mut driver, "%");
    assert_shows(&driver, "config.toml wasn't changed: the file has changed");
    assert_eq!(
        driver.saved_config(),
        "[usage]\nshow = \"used\"\n# By hand.\n"
    );
    // The page shows what the file says now, and `%` goes on from there.
    assert!(line_with(&driver, "work").contains("91% used"));
    press(&mut driver, "%");
    assert!(driver.saved_config().contains("show = \"left\""));
}

#[test]
fn the_quota_tab_looks_right_at_each_size() {
    let steady = a_steady_with_quota();
    waiting(&steady, "port", "Port the parser", "pi", json!({}));
    let origin = json!({ "run_id": "run-7", "step": "implement" });
    waiting(&steady, "triage", "Triage the issue", "claude", origin);
    let mut driver = open_quota(&steady);
    assert_app_snapshots!(driver, "quota");
    // It reads the index: Steady is told that the page is looked at, and asked for no report.
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ViewActivity {
                object: ViewedObject::Page { page: Page::Usage },
                ..
            }
        )
    });
    assert_eq!(asked(&steady), []);
}

/// A Steady whose accounts have Steady's own names for them, which are long and differ at their
/// ends, and windows as Claude names them.
fn a_steady_with_long_accounts() -> FakeSteady {
    let steady = a_steady_that_reports(a_report());
    let today = Some("2026-12-24T14:15:00.000Z");
    let home = quota("claude:/home/dev/.claude", &[], &[("five_hour", 62, today)]);
    steady.upsert_index_record("quota", "claude:/home/dev/.claude", home);
    let later = Some("2026-12-27T19:00:00.000Z");
    let windows = [("seven_day", 91, later)];
    let work = quota("claude:/home/dev/.claude-work", &[], &windows);
    steady.upsert_index_record("quota", "claude:/home/dev/.claude-work", work);
    let mut old = quota(
        "claude:/home/dev/.claude-old",
        &[],
        &[("five_hour", 20, today)],
    );
    old["updated_at"] = json!("2026-12-24T11:45:00.000Z");
    steady.upsert_index_record("quota", "claude:/home/dev/.claude-old", old);
    steady
}

#[test]
fn a_long_account_gives_way_to_its_window_and_figure() {
    let mut driver = open_quota(&a_steady_with_long_accounts());
    for size in SIZES {
        driver.resize(size);
        // Each row's window and figure, whole, and the end of its account.
        for (reading, account) in [
            ("seven_day 9% left", ".claude-work"),
            ("five_hour 38% left", ".claude "),
            ("five_hour 80% left", "-old"),
        ] {
            let line = line_with(&driver, reading);
            let name = account.trim_end();
            let end = &name[name.len() - 4..];
            assert!(line.contains(end), "{size:?}: {line}");
        }
        // The stale one keeps its age too.
        let stale = line_with(&driver, "five_hour 80% left");
        assert!(stale.contains("15m old"), "{size:?}: {stale}");
    }
}

#[test]
fn an_accounts_whole_name_is_in_its_detail_and_sheet() {
    let mut driver = open_quota(&a_steady_with_long_accounts());
    for size in [SIZES[0], SIZES[1]] {
        driver.resize(size);
        assert_shows(&driver, "claude:/home/dev/.claude-work");
    }
    driver.resize(SIZES[2]);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "claude:/home/dev/.claude-work");
    assert_shows(&driver, "seven_day 9% left · in 79h 00m");
}

#[test]
fn a_windows_figure_is_never_split_in_the_detail() {
    let steady = a_steady_that_reports(a_report());
    let names = ["five_hour", "seven_day", "seven_day_oauth_apps"];
    let windows = names.map(|name| (name, 0, None));
    steady.upsert_index_record("quota", "work", quota("work", &[], &windows));
    let mut driver = open_quota(&steady);
    for size in [SIZES[0], SIZES[1]] {
        driver.resize(size);
        for name in names {
            let line = line_with(&driver, &format!("{name}  "));
            assert!(line.contains("100% left"), "{size:?}: {line}");
        }
    }
}
