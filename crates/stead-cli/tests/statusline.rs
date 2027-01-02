//! Pure golden tests for the declarative statusline formatter and `AppDriver` snapshots for
//! statusline styles, `[mode_indicator]` positions, and `[harness.<name>]` consistency across
//! the sidebar, header, and statusline.

mod common;

use std::collections::BTreeMap;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use common::open_thread::*;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Size;
use ratatui::style::Color;
use serde_json::json;
use stead_cli::config::{Config, LoadedConfig, Segment, SegmentName};
use stead_cli::keymap::ComposerMode;
use stead_cli::render::statusline::{
    StatuslineContext, StatuslineGit, format_lines, format_options, format_tokens, render_lines,
};
use stead_client::ClientEvent;
use stead_protocol::Timestamp;
use stead_protocol::quota::{QuotaRecord, QuotaSource, QuotaWindow};
use stead_protocol::thread::{AccessLevel, ModelOption, ModelOptionChoice, ModelOptionValue};

fn is_index_change(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::EnvironmentIndexChange { .. })
}

fn config(toml: &str) -> Config {
    toml.parse::<LoadedConfig>()
        .expect("valid config.toml")
        .config
}

fn ts(text: &str) -> Timestamp {
    text.parse().unwrap()
}

fn sample_quota(source: QuotaSource, stale: bool) -> QuotaRecord {
    QuotaRecord {
        account: "acct-1".to_owned(),
        windows: vec![
            QuotaWindow {
                name: "7d".to_owned(),
                used: 30.0,
                limit: 100.0,
                resets_at: Some(ts("2026-12-31T00:00:00.000Z")),
            },
            QuotaWindow {
                name: "5h".to_owned(),
                used: 72.0,
                limit: 100.0,
                resets_at: Some(ts("2026-12-24T15:00:00.000Z")),
            },
            // Invalid window must be ignored.
            QuotaWindow {
                name: "bad".to_owned(),
                used: 10.0,
                limit: 0.0,
                resets_at: None,
            },
        ],
        source,
        updated_at: ts("2026-12-24T12:00:00.000Z"),
        stale_after_secs: 900,
        stale,
        profiles: vec!["claude".to_owned()],
    }
}

fn base_ctx<'a>(
    model_options: &'a BTreeMap<String, ModelOptionValue>,
    offered: &'a [ModelOption],
    quota: Option<&'a QuotaRecord>,
) -> StatuslineContext<'a> {
    StatuslineContext {
        harness: "claude",
        profile: "claude",
        model: Some("opus-4"),
        effort: Some("high"),
        model_options,
        offered_model_options: offered,
        access_level: AccessLevel::AutoAcceptEdits,
        plan_mode: false,
        quota,
        context_used: Some(42_500),
        context_window: Some(100_000),
        git: Some(StatuslineGit {
            branch: Some("feat/options"),
            dirty_count: 3,
            ahead: Some(2),
            behind: Some(1),
        }),
        environment: "local",
        workspace: "checkout",
        dir: "stead",
        cwd: "/work/stead",
        composer_mode: ComposerMode::Insert,
    }
}

fn offered_options() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: "warp-x".to_owned(),
            name: "Turbo".to_owned(),
            description: "Faster replies at higher cost.".to_owned(),
            category: Some("speed".to_owned()),
            choices: Vec::new(),
            value: Some(ModelOptionValue::Switch(true)),
            held_back: None,
        },
        ModelOption {
            id: "depth-z".to_owned(),
            name: "Depth".to_owned(),
            description: "Reasoning depth.".to_owned(),
            category: None,
            choices: vec![
                ModelOptionChoice {
                    value: "std".to_owned(),
                    name: "Standard".to_owned(),
                },
                ModelOptionChoice {
                    value: "deep".to_owned(),
                    name: "Deep".to_owned(),
                },
            ],
            value: Some(ModelOptionValue::Choice("deep".to_owned())),
            held_back: None,
        },
    ]
}

fn plain_text(lines: &[ratatui::text::Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

#[test]
fn golden_all_segments_formats_and_styles() {
    let chosen = BTreeMap::new();
    let offered = offered_options();
    let quota = sample_quota(
        QuotaSource::Harness {
            harness: "claude".to_owned(),
        },
        false,
    );
    let ctx = base_ctx(&chosen, &offered, Some(&quota));

    // Default config renders two lines with `options` immediately after `effort`.
    let default_cfg = config("");
    let default_lines = format_lines(&default_cfg, &ctx);
    assert_eq!(default_lines.len(), 2);
    let kinds_0: Vec<SegmentName> = default_lines[0].iter().map(|s| s.kind).collect();
    assert_eq!(
        kinds_0,
        [
            SegmentName::Model,
            SegmentName::Effort,
            SegmentName::Options,
            SegmentName::Usage,
            SegmentName::Context,
        ],
        "mode stays hidden in default composer_border position"
    );
    assert_eq!(default_lines[0][0].text, "\u{ec82} opus-4");
    assert_eq!(default_lines[0][1].text, "high");
    assert_eq!(default_lines[0][2].text, "Turbo · Deep");
    assert_eq!(default_lines[0][3].text, "\u{ec82} 28% left");
    assert_eq!(default_lines[0][3].color, Some(Color::Yellow));
    assert_eq!(default_lines[0][4].text, "43% ctx");
    assert_eq!(default_lines[0][4].color, Some(Color::Green));
    assert_eq!(default_lines[1][0].text, "local");
    assert_eq!(default_lines[1][1].text, "checkout");

    // Chips style.
    assert_eq!(
        plain_text(&render_lines(&default_cfg, &ctx, 120)),
        [
            " \u{ec82} opus-4   high   Turbo · Deep   \u{ec82} 28% left   43% ctx ",
            " local   checkout ",
        ]
    );

    // Powerline style with all 10 segments and mode in statusline.
    let powerline = config(
        r#"
        [usage]
        show = "used"
        [mode_indicator]
        position = "statusline"
        [statusline]
        style = "powerline"
        lines = [
            ["model", "effort", "options", "mode", "usage", "context"],
            ["git", "env", "workspace", "vim"],
        ]
        "#,
    );
    assert_eq!(
        plain_text(&render_lines(&powerline, &ctx, 120)),
        [
            "\u{ec82} opus-4 \u{e0b1} high \u{e0b1} Turbo · Deep \u{e0b1} ⏵⏵ accept edits \u{e0b1} \u{ec82} 72% used \u{e0b1} 43% ctx",
            "feat/options ●3 ↑2 ↓1 \u{e0b1} local \u{e0b1} checkout \u{e0b1} INSERT",
        ]
    );

    // Plain style with custom separator and format/color overrides.
    let plain = config(
        r#"
        [statusline]
        style = "plain"
        separator = " | "
        lines = [[
            { segment = "model", format = "{harness}:{model} {unknown", color = "magenta" },
            { segment = "usage", format = "{window} {pct}% {label} {nope}" },
            { segment = "context", format = "{used}/{window} ({pct}%)" },
            { segment = "git", format = "{branch}+{dirty}" },
        ]]
        "#,
    );
    let formatted = format_lines(&plain, &ctx);
    assert_eq!(formatted[0][0].color, Some(Color::Magenta));
    assert_eq!(
        plain_text(&render_lines(&plain, &ctx, 120)),
        ["claude:opus-4 {unknown | 5h 28% left {nope} | 42.5k/100k (43%) | feat/options+3"]
    );

    // Plain default separator, empty lines skipped, and empty `lines = []`.
    let plain_default = config(
        r#"
        [statusline]
        style = "plain"
        lines = [[], ["env", "workspace"], ["effort"]]
        "#,
    );
    let mut no_effort = ctx.clone();
    no_effort.effort = None;
    assert_eq!(
        plain_text(&render_lines(&plain_default, &no_effort, 80)),
        ["local · checkout"]
    );
    let empty_cfg = config("[statusline]\nlines = []");
    assert!(render_lines(&empty_cfg, &ctx, 80).is_empty());

    // Custom format tokens with Harness label and stale AgyUsage/Http quotas.
    let labeled = config(
        r#"
        [harness.claude]
        icon = "C"
        color = "red"
        label = "CC"
        [statusline]
        style = "plain"
        lines = [["model", "usage"]]
        "#,
    );
    let stale_agy = sample_quota(QuotaSource::AgyUsage, true);
    let mut stale_ctx = ctx.clone();
    stale_ctx.quota = Some(&stale_agy);
    assert_eq!(
        plain_text(&render_lines(&labeled, &stale_ctx, 80)),
        ["C CC opus-4 · \u{f1a0} 28% left (stale)"]
    );
    let http_quota = sample_quota(QuotaSource::Http { id: "corp".into() }, false);
    stale_ctx.quota = Some(&http_quota);
    assert_eq!(
        plain_text(&render_lines(&labeled, &stale_ctx, 80)),
        ["C CC opus-4 · ◈ 28% left"]
    );

    // Supervised mode stays quiet by default, and renders when given custom text.
    let quiet_cfg = config("[mode_indicator]\nposition = \"statusline\"");
    let mut supervised_ctx = ctx.clone();
    supervised_ctx.access_level = AccessLevel::Supervised;
    assert!(
        !format_lines(&quiet_cfg, &supervised_ctx)[0]
            .iter()
            .any(|seg| seg.kind == SegmentName::Mode)
    );
    let custom_mode = config(
        r#"
        [mode_indicator]
        position = "statusline"
        supervised = { text = "SAFE", color = "green" }
        [statusline]
        style = "plain"
        lines = [["env"]]
        "#,
    );
    assert_eq!(
        plain_text(&render_lines(&custom_mode, &supervised_ctx, 80)),
        ["local · SAFE"]
    );

    // Token formatting helper sanity.
    assert_eq!(format_tokens(950), "950");
    assert_eq!(format_tokens(12_000), "12k");
    assert_eq!(format_tokens(12_400), "12.4k");
    assert_eq!(format_tokens(128_000), "128k");
    assert_eq!(format_tokens(1_200_000), "1.2M");
}

#[test]
fn golden_options_segment_names_active_and_paused_options() {
    let mut offered = offered_options();
    // Nothing active when switch is off and choice is its first value.
    let off = BTreeMap::from([
        ("warp-x".to_owned(), ModelOptionValue::Switch(false)),
        (
            "depth-z".to_owned(),
            ModelOptionValue::Choice("std".to_owned()),
        ),
    ]);
    assert_eq!(format_options(&off, &offered), None);

    // Switch on and non-first choice held back show `(paused)` for the held-back option only.
    let chosen = BTreeMap::from([
        ("warp-x".to_owned(), ModelOptionValue::Switch(true)),
        (
            "depth-z".to_owned(),
            ModelOptionValue::Choice("deep".to_owned()),
        ),
    ]);
    offered[0].value = Some(ModelOptionValue::Switch(false));
    offered[0].held_back = Some("cooldown".to_owned());
    offered[1].value = Some(ModelOptionValue::Choice("deep".to_owned()));
    assert_eq!(
        format_options(&chosen, &offered).as_deref(),
        Some("Turbo (paused) · Deep")
    );
    assert_eq!(
        SegmentName::Options,
        Segment::from(SegmentName::Options).segment
    );
}

fn open_rich_thread(steady: &FakeSteady, record: serde_json::Value) -> AppDriver<SteadTui> {
    let mut log = Log::new(steady);
    log.append([
        user("m1", "Check the statusline"),
        started(),
        set_turn("m1"),
        text("a1", "assistant_message", "Ready."),
        completed("f1"),
    ]);
    steady.upsert_index_record("project", "stead", json!({ "path": CWD, "title": "stead" }));
    steady.upsert_index_record("thread", THREAD, record);
    steady.upsert_index_record(
        "git_status",
        THREAD,
        json!({
            "branch": "feat/statusline",
            "dirty_count": 2,
            "ahead": 1,
            "behind": 0,
        }),
    );
    steady.upsert_index_record(
        "quota",
        "acct-claude",
        json!({
            "account": "acct-claude",
            "windows": [
                { "name": "5h", "used": 35.0, "limit": 100.0, "resets_at": "2026-12-24T15:00:00.000Z" },
                { "name": "7d", "used": 60.0, "limit": 100.0, "resets_at": "2026-12-28T00:00:00.000Z" }
            ],
            "source": { "type": "harness", "harness": "claude" },
            "updated_at": "2026-12-24T12:00:00.000Z",
            "stale_after_secs": 900,
            "stale": false,
            "profiles": ["claude"]
        }),
    );
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.wait_for(is_snapshot);
    driver
}

fn rich_thread_record() -> serde_json::Value {
    json!({
        "cwd": CWD,
        "title": "Fix the build",
        "profile": "claude",
        "harness": "claude",
        "model": "claude-opus-4",
        "effort": "high",
        "model_options": {
            "warp-x": true,
            "depth-z": "deep"
        },
        "offered_model_options": [
            {
                "id": "warp-x",
                "name": "Turbo",
                "description": "Faster replies at higher cost.",
                "category": "speed",
                "value": false,
                "held_back": "cooldown"
            },
            {
                "id": "depth-z",
                "name": "Depth",
                "description": "Reasoning depth.",
                "choices": [
                    { "value": "std", "name": "Standard" },
                    { "value": "deep", "name": "Deep" }
                ],
                "value": "deep"
            }
        ],
        "access_level": "auto_accept_edits",
        "plan_mode": false,
        "state": "idle",
        "project_id": "stead",
        "empty": false,
        "context_usage": { "used_tokens": 52_000, "window_tokens": 100_000 },
        "updated_at": "2026-12-24T12:00:00.000Z"
    })
}

fn fg_of(driver: &AppDriver<SteadTui>, needle: &str) -> Color {
    let buffer = driver.buffer();
    for y in 0..buffer.area.height {
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        if let Some(byte_at) = row.find(needle) {
            let col = row[..byte_at].chars().count() as u16;
            return buffer[(col, y)].fg;
        }
    }
    panic!("text `{needle}` not found on screen:\n{}", driver.screen());
}

#[test]
fn statusline_styles_and_custom_separator_snapshots() {
    let steady = FakeSteady::new();
    let mut driver = open_rich_thread(&steady, rich_thread_record());
    assert_app_snapshots!(driver, "chips");

    driver.save_config(
        r#"
        [statusline]
        style = "powerline"
        lines = [
            ["model", "effort", "options", "usage", "context"],
            ["git", "env", "workspace", "vim"],
        ]
        "#,
    );
    assert_app_snapshots!(driver, "powerline");

    driver.save_config(
        r#"
        [usage]
        show = "used"
        [statusline]
        style = "plain"
        separator = " | "
        lines = [["model", "options", "usage", "context", "git"]]
        "#,
    );
    assert_app_snapshots!(driver, "plain");
}

#[test]
fn the_context_segment_follows_the_record_without_a_usage_item_in_the_log() {
    let steady = FakeSteady::new();
    let mut record = rich_thread_record();
    let mut driver = open_rich_thread(&steady, record.clone());
    driver.save_config("[statusline]\nlines = [[\"context\"]]");
    assert_shows(&driver, "52% ctx");

    record["context_usage"] = json!({ "used_tokens": 61_000, "window_tokens": 100_000 });
    steady.upsert_index_record("thread", THREAD, record.clone());
    driver.wait_for(is_index_change);
    assert_shows(&driver, "61% ctx");

    // A Rewind can leave none.
    record.as_object_mut().unwrap().remove("context_usage");
    steady.upsert_index_record("thread", THREAD, record);
    driver.wait_for(is_index_change);
    assert_hides(&driver, "% ctx");
}

#[test]
fn mode_indicator_positions_and_supervised_quiet_snapshots() {
    let steady = FakeSteady::new();
    let mut driver = open_rich_thread(&steady, rich_thread_record());
    // Default position is composer_border.
    assert_shows(&driver, "⏵⏵ accept edits");
    assert_app_snapshots!(driver, "mode_border");

    // Composer prefix shifts the cursor right by the prefix width.
    driver.save_config("[mode_indicator]\nposition = \"composer_prefix\"");
    type_text(&mut driver, "hi");
    assert_shows(&driver, "› ⏵⏵ accept edits hi");
    let cursor = driver.cursor().expect("cursor visible").0;
    // Border + sidebar (34) + edge (1) + gutter (2) + prefix (16) + "hi" (2).
    assert_eq!(cursor.x, 34 + 1 + 2 + 16 + 2);
    assert_app_snapshots!(driver, "mode_prefix");

    // Statusline position with custom text and color (placed on line 2 so it fits at all widths).
    driver.save_config(
        r#"
        [mode_indicator]
        position = "statusline"
        accept_edits = { text = "EDITS", color = "magenta" }
        [statusline]
        lines = [["model", "effort", "options"], ["mode", "env", "workspace"]]
        "#,
    );
    assert_shows(&driver, "EDITS");
    assert_eq!(fg_of(&driver, "EDITS"), Color::Magenta);
    assert_app_snapshots!(driver, "mode_statusline");

    // Hidden position shows mode nowhere.
    driver.save_config("[mode_indicator]\nposition = \"hidden\"");
    assert_hides(&driver, "accept edits");
    assert_hides(&driver, "EDITS");
    assert_app_snapshots!(driver, "mode_hidden");

    // Supervised stays quiet by default across positions.
    driver.save_config("[mode_indicator]\nposition = \"composer_border\"");
    let mut supervised = rich_thread_record();
    supervised["access_level"] = json!("supervised");
    steady.upsert_index_record("thread", THREAD, supervised);
    driver.wait_for(is_index_change);
    assert_hides(&driver, "accept edits");
    assert_hides(&driver, "supervised");
    driver.resize(Size::new(120, 40));
    assert_app_snapshots!(driver, "mode_supervised_quiet");
}

#[test]
fn harness_look_applies_to_sidebar_header_and_statusline() {
    let steady = FakeSteady::new();
    let mut driver = open_rich_thread(&steady, rich_thread_record());
    driver.save_config(
        r#"
        [harness.claude]
        icon = "◆"
        color = "magenta"
        label = "CC"
        "#,
    );
    driver.resize(Size::new(120, 40));
    let lines: Vec<String> = driver.screen().lines().map(str::to_owned).collect();
    // Header line (row 0), sidebar card (row 6), and statusline line 1 (near bottom) all carry
    // `◆ CC` in magenta.
    assert!(lines[0].contains("◆ CC"), "header: {}", lines[0]);
    assert!(lines[6].contains("◆ CC"), "sidebar: {}", lines[6]);
    assert!(
        lines.iter().any(|l| l.contains("◆ CC claude-opus-4")),
        "statusline missing badge:\n{}",
        driver.screen()
    );
    assert_eq!(fg_of(&driver, "◆ CC"), Color::Magenta);
    driver.key(KeyCode::Esc);
    assert_app_snapshots!(driver, "harness_look");
}
