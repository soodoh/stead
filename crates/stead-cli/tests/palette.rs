//! The Command Palette and fuzzy file picker, against the scripted fake Steady:
//! commands and custom entries, Thread search with filters and snippets, jumping to matching
//! items, and opening files in `$EDITOR +line`.

mod common;

use common::app_driver::{AppDriver, SteadTui, assert_app_snapshots};
use common::fake_steady::FakeSteady;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use serde_json::json;
use stead_cli::app::PaletteCommand;
use stead_cli::config::ClientState;
use stead_client::ClientEvent;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    FileSearchMatch, Outcome, RequestBody, ResponseBody, SearchItemKind, ThreadSearchHit,
};
use stead_protocol::terminal::{TerminalOnExit, TerminalOpenPlacement};
use stead_protocol::thread_log::{
    Entry, EntryBody, Item, ItemId, ItemKind, ItemStatus, Origin, SubagentId, ThreadId, ToolCallId,
    ToolKind, TurnId, TurnOutcome,
};

type Driver = AppDriver<SteadTui>;

fn a_steady() -> FakeSteady {
    let steady = FakeSteady::new();
    steady.upsert_index_record(
        "project",
        "stead",
        json!({ "path": "/work/stead", "title": "stead" }),
    );
    steady.append_thread_log(&ThreadId::new("fix"), []);
    steady.upsert_index_record(
        "thread",
        "fix",
        json!({
            "cwd": "/work/stead",
            "title": "Fix the build",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    steady.respond_with(|body, _| match body {
        RequestBody::ViewActivity { .. } => Some(Outcome::Result(ResponseBody::ViewActivityNoted)),
        RequestBody::ThreadRename { .. } => Some(Outcome::Result(ResponseBody::ThreadRenamed)),
        RequestBody::ThreadArchive { .. } => Some(Outcome::Result(ResponseBody::ThreadArchived)),
        RequestBody::ThreadUnarchive { .. } => {
            Some(Outcome::Result(ResponseBody::ThreadUnarchived))
        }
        RequestBody::ThreadDiff { .. } => Some(Outcome::Result(ResponseBody::ThreadDiff {
            patch: String::new(),
            truncated: false,
            base_ref: None,
            labeled_turns: Vec::new(),
        })),
        _ => None,
    });
    steady
}

fn start(steady: &FakeSteady) -> Driver {
    let mut driver = AppDriver::new(
        SteadTui::on_device("/work/stead", ClientState::default()),
        steady.client(),
    );
    driver.tick();
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexSnapshot { .. }));
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    driver
}

fn press(driver: &mut Driver, keys: &str) {
    for key in keys.chars() {
        driver.key(KeyCode::Char(key));
    }
}

#[track_caller]
fn click_on(driver: &mut Driver, text: &str) {
    let screen = driver.screen();
    let found = screen.lines().enumerate().find_map(|(row, line)| {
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

#[track_caller]
fn assert_shows(driver: &Driver, text: &str) {
    let screen = driver.screen();
    assert!(screen.contains(text), "no {text:?} in:\n{screen}");
}

#[track_caller]
fn popup_text(driver: &Driver) -> String {
    let screen = driver.screen();
    let mut lines = Vec::new();
    let mut left_col = None;
    for line in screen.lines() {
        let line = line.trim_matches('"');
        if let Some(col) = left_col {
            let tail = &line[line
                .char_indices()
                .nth(col)
                .map_or(line.len(), |(byte, _)| byte)..];
            if let Some(ch) = tail.chars().next() {
                if ch == '╰' {
                    if let Some(end) = tail.find('╯') {
                        lines.push(tail[..end + '╯'.len_utf8()].to_owned());
                    }
                    break;
                }
                if ch == '│'
                    && let Some(end) = tail[ch.len_utf8()..].find('│')
                {
                    lines.push(tail[..ch.len_utf8() + end + '│'.len_utf8()].to_owned());
                }
            }
        } else if let Some(start) = line
            .find("╭ Command Palette ")
            .or_else(|| line.find("╭ Files "))
        {
            left_col = Some(line[..start].chars().count());
            let tail = &line[start..];
            if let Some(end) = tail.find('╮') {
                lines.push(tail[..end + '╮'.len_utf8()].to_owned());
            }
        }
    }
    lines.join("\n")
}

#[track_caller]
fn assert_popup_shows(driver: &Driver, text: &str) {
    let popup = popup_text(driver);
    assert!(popup.contains(text), "no {text:?} in popup:\n{popup}");
}

#[track_caller]
fn assert_popup_hides(driver: &Driver, text: &str) {
    let popup = popup_text(driver);
    assert!(!popup.contains(text), "{text:?} is in popup:\n{popup}");
}

#[test]
fn empty_palette_and_gt_prefix_list_commands_and_registered_entries() {
    let steady = a_steady();
    let mut driver = start(&steady);
    driver.register_palette_command(PaletteCommand::new("attach_file", "Attach file…", |_| {
        Vec::new()
    }));

    click_on(&mut driver, "Command Palette");
    for label in [
        "Rename Thread",
        "Archive Thread",
        "Open diff",
        "Thread options",
        "Help",
        "Rewind Thread",
        "Attach file…",
        "Workflows",
    ] {
        assert_shows(&driver, label);
    }

    // Prefixing `>` restricts results to commands without issuing ThreadSearch.
    press(&mut driver, ">attach");
    assert_popup_shows(&driver, "Attach file…");
    assert_popup_hides(&driver, "Workflows");
    assert!(
        !steady
            .requests()
            .iter()
            .any(|request| matches!(request.body, RequestBody::ThreadSearch { .. }))
    );

    // Executing Rename opens a rename popup prefilled with the Thread's title.
    driver.key(KeyCode::Esc);
    click_on(&mut driver, "Command Palette");
    press(&mut driver, ">rename");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Rename the Thread");
    driver.key(KeyCode::Char('!'));
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadRename {
                thread_id: ThreadId::new("fix"),
                title: Some("Fix the build!".to_owned()),
            }
    });

    // Executing Archive sends ThreadArchive.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, ">archive");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadArchive {
                thread_id: ThreadId::new("fix"),
            }
    });

    // Executing Diff opens the diff panel.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, ">diff");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Diff");

    // Executing Help opens the Keys popup for the underlying context.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, ">help");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Keys");
    driver.key(KeyCode::Esc);

    // Options and Rewind delegate to their existing actions.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, ">options");
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "Thread options");
    assert_shows(&driver, "Profile");
    driver.key(KeyCode::Esc);

    click_on(&mut driver, "Command Palette");
    press(&mut driver, ">rewind");
    driver.key(KeyCode::Enter);
    // No item is picked yet, so it says how to.
    assert_shows(&driver, "Move to an item, then press r");
}

fn wait_until_settled(driver: &mut Driver, matches: impl Fn(&ClientEvent) -> bool) {
    for _ in 0..200 {
        if !popup_text(driver).contains("Searching…") {
            return;
        }
        driver.wait_for(&matches);
    }
    panic!("search never settled:\n{}", driver.screen());
}

fn wait_until_search_settled(driver: &mut Driver) {
    wait_until_settled(driver, |event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::ThreadSearchResults { .. }),
                ..
            }
        )
    });
}

fn wait_until_files_settled(driver: &mut Driver) {
    wait_until_settled(driver, |event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Result(ResponseBody::FileSearchResults { .. }),
                ..
            }
        )
    });
}

#[test]
fn typing_runs_filtered_thread_search_with_snippets_and_ignores_stale_results() {
    let steady = a_steady();
    steady.upsert_index_record(
        "project",
        "docs",
        json!({ "path": "/work/docs", "title": "docs" }),
    );
    steady.upsert_index_record(
        "thread",
        "arch",
        json!({
            "cwd": "/work/stead",
            "title": "Old deploy notes",
            "profile": "pi",
            "harness": "pi",
            "state": "idle",
            "project_id": "stead",
            "archived": true,
            "updated_at": "2026-12-20T10:00:00.000Z",
        }),
    );

    let hits = [
        ThreadSearchHit {
            thread_id: ThreadId::new("arch"),
            thread_title: Some("Old deploy notes".to_owned()),
            project_id: Some(ProjectId::new("stead")),
            archived: true,
            item_id: ItemId::new("itm_1"),
            scope: Some(SubagentId::new("sub_1")),
            kind: SearchItemKind::SubagentPrompt,
            origin: Origin::Migrated,
            harness: Some("pi".to_owned()),
            snippet: "Investigate deploy retry backoff".to_owned(),
        },
        ThreadSearchHit {
            thread_id: ThreadId::new("wf"),
            thread_title: Some("Nightly workflow".to_owned()),
            project_id: Some(ProjectId::new("docs")),
            archived: false,
            item_id: ItemId::new("itm_2"),
            scope: None,
            kind: SearchItemKind::Plan,
            origin: Origin::External,
            harness: Some("claude".to_owned()),
            snippet: "Deploy docs after checks pass".to_owned(),
        },
    ];
    steady.respond_with(move |body, _| match body {
        RequestBody::ThreadSearch { query, .. } if query == "d" => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: vec![ThreadSearchHit {
                    thread_id: ThreadId::new("stale"),
                    thread_title: Some("Stale result".to_owned()),
                    project_id: None,
                    archived: false,
                    item_id: ItemId::new("itm_stale"),
                    scope: None,
                    kind: SearchItemKind::UserMessage,
                    origin: Origin::Live,
                    harness: None,
                    snippet: "should be ignored".to_owned(),
                }],
                truncated: false,
            }))
        }
        RequestBody::ThreadSearch {
            query,
            project_id,
            harness,
            kinds,
            origin,
            ..
        } if query == "deploy" => {
            let filtered: Vec<_> = hits
                .iter()
                .filter(|hit| {
                    project_id
                        .as_ref()
                        .is_none_or(|p| hit.project_id.as_ref() == Some(p))
                        && harness
                            .as_ref()
                            .is_none_or(|h| hit.harness.as_ref() == Some(h))
                        && (kinds.is_empty() || kinds.contains(&hit.kind))
                        && origin.is_none_or(|o| hit.origin == o)
                })
                .cloned()
                .collect();
            let truncated =
                project_id.is_none() && harness.is_none() && kinds.is_empty() && origin.is_none();
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: filtered,
                truncated,
            }))
        }
        RequestBody::ThreadSearch { .. } => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: Vec::new(),
                truncated: false,
            }))
        }
        _ => None,
    });

    let mut driver = start(&steady);
    click_on(&mut driver, "Command Palette");
    // Type `d`, then immediately type `eploy` before waiting for responses.
    press(&mut driver, "d");
    press(&mut driver, "eploy");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch { query, project_id: None, harness: None, kinds, origin: None, .. }
                if query == "deploy" && kinds.is_empty()
        )
    });
    // Wait for all 6 responses (`d`, `de`, `dep`, `depl`, `deplo`, `deploy`); earlier ones are ignored.
    wait_until_search_settled(&mut driver);
    assert_popup_hides(&driver, "Stale result");
    assert_popup_shows(&driver, "Old deploy notes");
    assert_popup_shows(&driver, "Investigate deploy retry backoff");
    assert_popup_shows(&driver, "archived");
    assert_popup_shows(&driver, "migrated");
    assert_popup_shows(&driver, "subagent");
    assert_popup_shows(&driver, "Nightly workflow");
    assert_popup_shows(&driver, "Deploy docs after checks pass");
    assert_popup_shows(&driver, "More matches");
    assert_app_snapshots!(driver, "search");

    // Inline filter tokens narrow the ThreadSearch request.
    driver.key(KeyCode::Char(' '));
    let tokens = "project:stead harness:pi kind:subagent origin:migrated";
    press(&mut driver, tokens);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadSearch {
                query: "deploy".to_owned(),
                project_id: Some(ProjectId::new("stead")),
                harness: Some("pi".to_owned()),
                kinds: vec![SearchItemKind::SubagentPrompt],
                origin: Some(Origin::Migrated),
                limit: None,
            }
    });
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Old deploy notes");
    assert_popup_hides(&driver, "Nightly workflow");
    assert_popup_shows(&driver, "Project:stead");
    assert_popup_shows(&driver, "Harness:pi");
    assert_popup_shows(&driver, "Kind:subagent");
    assert_popup_shows(&driver, "Origin:migrated");
    // Ensure 4 active long filter chips fit without clipping `Orig:` at 60x20.
    let narrow_popup = {
        let original_size = ratatui::layout::Size::new(120, 40);
        driver.resize(ratatui::layout::Size::new(60, 20));
        let text = popup_text(&driver);
        driver.resize(original_size);
        text
    };
    assert!(
        narrow_popup.contains("Orig:"),
        "Origin chip clipped at 60x20:\n{narrow_popup}"
    );
    assert_app_snapshots!(driver, "search_filtered");

    // Non-matching filter returns empty results.
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    ));
    press(&mut driver, "deploy project:docs harness:pi");
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "No match");

    // Unknown inline filter shows an error instead of dropping the filter, and wraps at 60x20.
    press(&mut driver, " origin:bogus");
    assert_popup_shows(&driver, "Unknown origin");

    // Clear with C-u, type a plain query, and cycle filter chips with Tab + Right.
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    ));
    press(&mut driver, "deploy");
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Old deploy notes");

    // Clicking a filter chip cycles it immediately.
    click_on(&mut driver, "Project:all");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch {
                query,
                project_id: Some(project_id),
                ..
            } if query == "deploy" && project_id.as_str() == "docs"
        )
    });
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Project:docs");

    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Right); // Harness: claude
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch {
                harness: Some(harness),
                ..
            } if harness == "claude"
        )
    });
    wait_until_search_settled(&mut driver);
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Right); // Kind: UserMessage
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch { kinds, .. } if kinds == &[SearchItemKind::UserMessage]
        )
    });
    wait_until_search_settled(&mut driver);
    driver.key(KeyCode::Tab);
    driver.key(KeyCode::Right); // Origin: Live
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch {
                origin: Some(Origin::Live),
                ..
            }
        )
    });
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Origin:live");
}

#[test]
fn review_regressions_centered_snippet_chip_cycle_harness_case_and_wrapped_status() {
    let steady = a_steady();
    steady.upsert_index_record(
        "project",
        "docs",
        json!({ "path": "/work/docs", "title": "docs" }),
    );
    steady.upsert_index_record(
        "thread",
        "pi_thread",
        json!({
            "cwd": "/work/stead",
            "title": "Pi helper",
            "profile": "pi",
            "harness": "pi",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-23T10:00:00.000Z",
        }),
    );
    let centered_snippet = format!(
        "…{} RETRY_BACKOFF {}…",
        "leading context ".repeat(6),
        "trailing context ".repeat(6)
    );
    let long_file_path = format!(
        "very/deeply/nested/directory/tree/{}/target_file.rs",
        "segment/".repeat(8)
    );
    let long_snippet_clone = centered_snippet.clone();
    let long_path_clone = long_file_path.clone();
    steady.respond_with(move |body, _| match body {
        RequestBody::ThreadSearch { query, .. } if query.eq_ignore_ascii_case("RETRY_BACKOFF") => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: vec![ThreadSearchHit {
                    thread_id: ThreadId::new("fix"),
                    thread_title: Some("Centered match".to_owned()),
                    project_id: Some(ProjectId::new("stead")),
                    archived: false,
                    item_id: ItemId::new("itm_mid"),
                    scope: None,
                    kind: SearchItemKind::AssistantMessage,
                    origin: Origin::Live,
                    harness: Some("claude".to_owned()),
                    snippet: long_snippet_clone.clone(),
                }],
                truncated: false,
            }))
        }
        RequestBody::ThreadSearch { .. } => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: Vec::new(),
                truncated: false,
            }))
        }
        RequestBody::FileSearch { .. } => Some(Outcome::Result(ResponseBody::FileSearchResults {
            matches: vec![FileSearchMatch {
                path: long_path_clone.clone(),
                score: 100,
            }],
            truncated: false,
        })),
        _ => None,
    });

    let mut driver = start(&steady);
    // 1. 200-char centered snippet keeps the matched term visible at 120x40, 80x24, and 60x20.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "retry_backoff");
    wait_until_search_settled(&mut driver);
    for size in [
        ratatui::layout::Size::new(120, 40),
        ratatui::layout::Size::new(80, 24),
        ratatui::layout::Size::new(60, 20),
    ] {
        driver.resize(size);
        assert_popup_shows(&driver, "RETRY_BACKOFF");
    }

    // 2. Narrow-width `Unknown kind` wraps without clipping `tool)`.
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    ));
    press(&mut driver, "deploy kind:bogus");
    assert_popup_shows(&driver, "Unknown kind");
    assert_popup_shows(&driver, "tool)");

    // 3. Inline `harness:` resolves case-insensitively to lowercase harness id.
    driver.resize(ratatui::layout::Size::new(120, 40));
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    ));
    press(&mut driver, "deploy harness:Claude");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch {
                query,
                harness: Some(harness),
                ..
            } if query == "deploy" && harness == "claude"
        )
    });
    wait_until_search_settled(&mut driver);

    // 4a. Cycling a chip after an inline token advances from the inline value (not from `None`).
    click_on(&mut driver, "Harness:claude");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch {
                query,
                harness: Some(harness),
                ..
            } if query == "deploy" && harness == "pi"
        )
    });
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Harness:pi");

    // 4b. Cycling `Origin:migrated` forward clears back to `Origin:all`; `Left` on `Kind:user` clears to `Kind:all`.
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    ));
    driver.key(KeyCode::Esc);
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "deploy kind:user origin:migrated");
    wait_until_search_settled(&mut driver);
    click_on(&mut driver, "Origin:migrated");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch {
                query,
                kinds,
                origin: None,
                ..
            } if query == "deploy kind:user" || (query == "deploy" && kinds == &[SearchItemKind::UserMessage])
        )
    });
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Origin:all");
    driver.key(KeyCode::BackTab); // Origin -> Kind
    driver.key(KeyCode::Left); // Kind:user -> Kind:all
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Kind:all");

    // 4c. Inline-only token stays in Thread search mode after stripping into empty query.
    driver.key(KeyCode::Esc);
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "origin:migrated");
    click_on(&mut driver, "Origin:migrated");
    assert_popup_shows(&driver, "Origin:all");
    assert_popup_shows(&driver, "Type to search matching Threads");
    assert_popup_hides(&driver, "Rename Thread");
    // Backspace on empty query in search mode exits back to commands.
    driver.key(KeyCode::Backspace);
    assert_popup_shows(&driver, "Rename Thread");

    // 4d. Stripping inline token before `>` or `@` stays in Thread search mode.
    driver.key(KeyCode::Esc);
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "project:stead @foo");
    click_on(&mut driver, "Project:stead");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch {
                query,
                project_id: None,
                ..
            } if query == "@foo"
        )
    });
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Project:all");
    assert_popup_hides(&driver, "Attach file…");

    // Same for stripping an inline token before `>`.
    driver.key(KeyCode::Esc);
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "project:stead >foo");
    click_on(&mut driver, "Project:stead");
    steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::ThreadSearch {
                query,
                project_id: None,
                ..
            } if query == ">foo"
        )
    });
    wait_until_search_settled(&mut driver);
    assert_popup_shows(&driver, "Project:all");
    assert_popup_hides(&driver, "Rename Thread");

    // 5. Long file picker path without `:line` leaves 1 column of padding before right border.
    driver.key(KeyCode::Esc);
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    ));
    driver.key(KeyCode::Char('F'));
    wait_until_files_settled(&mut driver);
    assert_popup_shows(&driver, "target_file.rs │");

    // 6. Rename prefill sanitizes newlines/control characters.
    driver.key(KeyCode::Esc);
    steady.upsert_index_record(
        "thread",
        "fix",
        json!({
            "cwd": "/work/stead",
            "title": "Line1\nLine2\u{1b}[31m",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T11:00:00.000Z",
        }),
    );
    driver.wait_for(|event| matches!(event, ClientEvent::EnvironmentIndexChange { .. }));
    click_on(&mut driver, "Command Palette");
    press(&mut driver, ">rename");
    driver.key(KeyCode::Enter);
    let rename_screen = driver.screen();
    assert!(rename_screen.contains("Line1 Line2"), "{rename_screen}");
    assert!(!rename_screen.contains('\u{1b}'));
}

fn entry(
    seq: u64,
    item_id: &str,
    turn_id: Option<&str>,
    scope: Option<&str>,
    kind: ItemKind,
) -> Entry {
    Entry {
        seq,
        timestamp: "2026-12-24T11:00:00.000Z".parse().unwrap(),
        turn_id: turn_id.map(TurnId::new),
        body: EntryBody::Create {
            item: Item {
                id: ItemId::new(item_id),
                turn_id: turn_id.map(TurnId::new),
                scope: scope.map(SubagentId::new),
                session_index: 0,
                anchor: None,
                origin: Origin::Live,
                kind,
                resolution: None,
                rewound_by: None,
            },
        },
    }
}

#[test]
fn selecting_a_search_hit_opens_the_thread_and_reveals_the_matching_item() {
    let steady = a_steady();
    steady.upsert_index_record(
        "project",
        "docs",
        json!({ "path": "/work/docs", "title": "docs" }),
    );
    let other_id = ThreadId::new("other");
    let other_entries = vec![
        entry(
            1,
            "u1",
            Some("t1"),
            None,
            ItemKind::UserMessage {
                text: "First question".to_owned(),
                attachments: Vec::new(),
                withdrawn: false,
                sender: None,
            },
        ),
        entry(
            2,
            "call_1",
            Some("t1"),
            None,
            ItemKind::ToolCall {
                call_id: ToolCallId::new("c1"),
                tool_name: "bash".to_owned(),
                tool_kind: ToolKind::Command,
                title: "Check retry policy".to_owned(),
                input: json!({ "cmd": "rg backoff" }),
                output: "retry_backoff_ms=500".to_owned(),
                attachments: Vec::new(),
                status: ItemStatus::Completed,
            },
        ),
        entry(
            3,
            "a1",
            Some("t1"),
            None,
            ItemKind::AssistantMessage {
                text: "Done checking.".to_owned(),
            },
        ),
        entry(
            4,
            "end_1",
            Some("t1"),
            None,
            ItemKind::TurnFinished {
                outcome: TurnOutcome::Completed,
            },
        ),
        entry(
            5,
            "u2",
            Some("t2"),
            None,
            ItemKind::UserMessage {
                text: "Second question".to_owned(),
                attachments: Vec::new(),
                withdrawn: false,
                sender: None,
            },
        ),
        entry(
            6,
            "a2",
            Some("t2"),
            None,
            ItemKind::AssistantMessage {
                text: "Final reply.".to_owned(),
            },
        ),
        entry(
            7,
            "end_2",
            Some("t2"),
            None,
            ItemKind::TurnFinished {
                outcome: TurnOutcome::Completed,
            },
        ),
    ];
    steady.append_thread_log(&other_id, other_entries);
    steady.upsert_index_record(
        "thread",
        "other",
        json!({
            "cwd": "/work/docs",
            "title": "Docs retry investigation",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "docs",
            "updated_at": "2026-12-24T10:30:00.000Z",
        }),
    );

    steady.respond_with(|body, _| match body {
        RequestBody::ThreadSearch { query, .. } if query == "backoff" => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: vec![ThreadSearchHit {
                    thread_id: ThreadId::new("other"),
                    thread_title: Some("Docs retry investigation".to_owned()),
                    project_id: Some(ProjectId::new("docs")),
                    archived: false,
                    item_id: ItemId::new("call_1"),
                    scope: None,
                    kind: SearchItemKind::ToolCall,
                    origin: Origin::Live,
                    harness: Some("claude".to_owned()),
                    snippet: "rg backoff".to_owned(),
                }],
                truncated: false,
            }))
        }
        RequestBody::ThreadSearch { query, .. } if query == "first" => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: vec![ThreadSearchHit {
                    thread_id: ThreadId::new("other"),
                    thread_title: Some("Docs retry investigation".to_owned()),
                    project_id: Some(ProjectId::new("docs")),
                    archived: false,
                    item_id: ItemId::new("u1"),
                    scope: None,
                    kind: SearchItemKind::UserMessage,
                    origin: Origin::Live,
                    harness: Some("claude".to_owned()),
                    snippet: "First question".to_owned(),
                }],
                truncated: false,
            }))
        }
        RequestBody::ThreadSearch { query, .. } if query == "ghost" => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: vec![ThreadSearchHit {
                    thread_id: ThreadId::new("missing"),
                    thread_title: Some("Missing thread".to_owned()),
                    project_id: None,
                    archived: false,
                    item_id: ItemId::new("nope"),
                    scope: None,
                    kind: SearchItemKind::UserMessage,
                    origin: Origin::Live,
                    harness: None,
                    snippet: "gone".to_owned(),
                }],
                truncated: false,
            }))
        }
        _ => None,
    });

    let mut driver = start(&steady);
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "backoff");
    wait_until_search_settled(&mut driver);
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    assert_shows(&driver, "docs / Docs retry investigation");
    // The folded Turn/ToolCall containing `call_1` is expanded and selected (`█`).
    assert_shows(&driver, "Worked ⌄");
    assert_shows(&driver, "✓ $ rg backoff");
    assert_shows(&driver, "retry_backoff_ms=500");
    assert_shows(&driver, "│█    ✓ $ rg backoff");
    assert_app_snapshots!(driver, "jumped");

    // Jumping to a hit inside the already-open Thread moves immediately without a new snapshot.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "first");
    wait_until_search_settled(&mut driver);
    driver.key(KeyCode::Enter);
    assert_popup_hides(&driver, "Command Palette");
    assert_shows(&driver, "First question");

    // A hit whose Thread isn't in the index explains why instead of doing nothing silently.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "ghost");
    wait_until_search_settled(&mut driver);
    driver.key(KeyCode::Enter);
    assert_shows(&driver, "That Thread isn't available");
}

#[test]
fn file_picker_opens_from_at_and_prefix_f_and_launches_editor_with_line() {
    let steady = a_steady();
    steady.respond_with(|body, _| match body {
        RequestBody::FileSearch { query, .. } if query == "a" => {
            Some(Outcome::Result(ResponseBody::FileSearchResults {
                matches: vec![FileSearchMatch {
                    path: "stale.rs".to_owned(),
                    score: 1,
                }],
                truncated: false,
            }))
        }
        RequestBody::FileSearch { query, .. } if query == "app" => {
            Some(Outcome::Result(ResponseBody::FileSearchResults {
                matches: vec![
                    FileSearchMatch {
                        path: "crates/stead-cli/src/app.rs".to_owned(),
                        score: 90,
                    },
                    FileSearchMatch {
                        path: "crates/stead-cli/src/app/popup.rs".to_owned(),
                        score: 80,
                    },
                ],
                truncated: true,
            }))
        }
        RequestBody::FileSearch { query, .. } if query.is_empty() => {
            Some(Outcome::Result(ResponseBody::FileSearchResults {
                matches: vec![FileSearchMatch {
                    path: "README.md".to_owned(),
                    score: 0,
                }],
                truncated: false,
            }))
        }
        RequestBody::FileSearch { .. } => Some(Outcome::Result(ResponseBody::FileSearchResults {
            matches: Vec::new(),
            truncated: false,
        })),
        RequestBody::TerminalOpen(_) => Some(Outcome::Result(ResponseBody::TerminalOpened {
            terminal_id: stead_protocol::terminal::TerminalId::new("trm_editor"),
        })),
        _ => None,
    });

    let mut driver = start(&steady);

    // `@` in the Command Palette switches immediately to the fuzzy file picker.
    click_on(&mut driver, "Command Palette");
    driver.key(KeyCode::Char('@'));
    assert_popup_shows(&driver, "Files");
    steady.wait_for_request(|body| {
        *body
            == RequestBody::FileSearch {
                project_id: Some(ProjectId::new("stead")),
                cwd: Some("/work/stead".to_owned()),
                query: String::new(),
                limit: None,
            }
    });
    wait_until_files_settled(&mut driver);
    assert_popup_shows(&driver, "README.md");

    // Stale responses are ignored and `:line` is stripped from the FileSearch query.
    press(&mut driver, "app:42");
    steady.wait_for_request(|body| {
        *body
            == RequestBody::FileSearch {
                project_id: Some(ProjectId::new("stead")),
                cwd: Some("/work/stead".to_owned()),
                query: "app".to_owned(),
                limit: None,
            }
    });
    wait_until_files_settled(&mut driver);
    assert_popup_hides(&driver, "stale.rs");
    assert_popup_shows(&driver, "crates/stead-cli/src/app.rs");
    assert_popup_shows(&driver, "line 42");
    assert_popup_shows(&driver, "More files");
    assert_app_snapshots!(driver, "files");

    driver.key(KeyCode::Enter);
    let opened = steady.wait_for_request(|body| matches!(body, RequestBody::TerminalOpen(_)));
    let RequestBody::TerminalOpen(open) = opened.body else {
        unreachable!();
    };
    assert_eq!(open.thread_id, Some(ThreadId::new("fix")));
    assert_eq!(open.on_exit, TerminalOnExit::Close);
    assert!(matches!(
        open.placement,
        Some(TerminalOpenPlacement::NewTab { .. })
    ));
    let command = open.command.expect("editor command");
    assert!(command.contains("EDITOR:-vi"), "{command}");
    assert!(command.contains("'+42'"), "{command}");
    assert!(
        command.contains("'crates/stead-cli/src/app.rs'"),
        "{command}"
    );

    // `prefix F` (C-Space F in vim) opens the file picker directly.
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    ));
    driver.key(KeyCode::Char('F'));
    assert_popup_shows(&driver, "Files");
    wait_until_files_settled(&mut driver);
    driver.key(KeyCode::Enter);
    let opened_plain = steady.wait_for_request(|body| {
        matches!(
            body,
            RequestBody::TerminalOpen(open)
                if open.command.as_deref().is_some_and(|cmd| cmd.contains("'README.md'"))
        )
    });
    let RequestBody::TerminalOpen(open) = opened_plain.body else {
        unreachable!();
    };
    assert_eq!(open.on_exit, TerminalOnExit::Close);
    assert!(!open.command.unwrap_or_default().contains("'+"));
}

#[test]
fn archived_thread_shows_unarchive_and_errors_and_missing_thread_are_shown() {
    let steady = a_steady();
    steady.append_thread_log(&ThreadId::new("old"), []);
    steady.upsert_index_record(
        "thread",
        "old",
        json!({
            "cwd": "/work/stead",
            "title": "Old archived thread",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "archived": true,
            "updated_at": "2026-12-20T11:00:00.000Z",
        }),
    );
    steady.respond_with(|body, _| match body {
        RequestBody::ThreadSearch { .. } => {
            Some(Outcome::Error(stead_protocol::request::RequestError {
                code: stead_protocol::request::ErrorCode::UnknownRequest,
                message: "search index busy".to_owned(),
                details: None,
            }))
        }
        RequestBody::FileSearch { .. } => {
            Some(Outcome::Error(stead_protocol::request::RequestError {
                code: stead_protocol::request::ErrorCode::InvalidCwd,
                message: "directory missing".to_owned(),
                details: None,
            }))
        }
        _ => None,
    });

    let mut driver = start(&steady);
    click_on(&mut driver, "Archived");
    click_on(&mut driver, "Old archived thread");
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    click_on(&mut driver, "Command Palette");
    press(&mut driver, ">archive");
    assert_popup_shows(&driver, "Unarchive Thread");
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| {
        *body
            == RequestBody::ThreadUnarchive {
                thread_id: ThreadId::new("old"),
            }
    });

    // ThreadSearch error surfaces inside the popup.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "boom");
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(error),
                ..
            } if error.message == "search index busy"
        )
    });
    for _ in 0..10 {
        if !popup_text(&driver).contains("Searching…") {
            break;
        }
        // bare-response-wait: the loop looks at the popup again.
        driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));
    }
    assert_popup_shows(&driver, "search index busy");
    driver.key(KeyCode::Esc);

    // FileSearch error surfaces inside the popup.
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    ));
    driver.key(KeyCode::Char('F'));
    driver.wait_for(|event| {
        matches!(
            event,
            ClientEvent::Response {
                outcome: Outcome::Error(error),
                ..
            } if error.message == "directory missing"
        )
    });
    assert_popup_shows(&driver, "directory missing");
    driver.key(KeyCode::Esc);

    // On Needs you (no open Thread), `prefix F` explains why.
    click_on(&mut driver, "Needs you");
    driver.key(ratatui::crossterm::event::KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    ));
    driver.key(KeyCode::Char('F'));
    assert_shows(&driver, "No Thread is open");
}

#[test]
fn jumping_to_a_subagent_hit_opens_the_subagent_view_and_loads_older_pages() {
    let steady = a_steady();
    let sub_id = SubagentId::new("sub_1");
    let entries = vec![
        entry(
            1,
            "u1",
            Some("t1"),
            None,
            ItemKind::UserMessage {
                text: "Start helper".to_owned(),
                attachments: Vec::new(),
                withdrawn: false,
                sender: None,
            },
        ),
        entry(
            2,
            "sub_start",
            Some("t1"),
            None,
            ItemKind::SubagentStarted {
                subagent_id: sub_id.clone(),
                harness_ids: Vec::new(),
                description: "Audit logs".to_owned(),
                model: None,
                prompt: Some("Inspect retry logs".to_owned()),
                status: ItemStatus::Completed,
            },
        ),
        entry(
            3,
            "sub_early",
            Some("t1"),
            Some("sub_1"),
            ItemKind::AssistantMessage {
                text: "Found early needle in subagent".to_owned(),
            },
        ),
        entry(
            4,
            "sub_last",
            Some("t1"),
            Some("sub_1"),
            ItemKind::AssistantMessage {
                text: "Summary reply from subagent".to_owned(),
            },
        ),
        entry(
            5,
            "end_1",
            Some("t1"),
            None,
            ItemKind::TurnFinished {
                outcome: TurnOutcome::Completed,
            },
        ),
    ];
    steady.append_thread_log(&ThreadId::new("sub_thread"), entries);
    steady.upsert_index_record(
        "thread",
        "sub_thread",
        json!({
            "cwd": "/work/stead",
            "title": "Subagent search thread",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T10:00:00.000Z",
        }),
    );

    // Seed a Thread with more than TAIL (200) items so item #1 requires ThreadLogPage.
    let mut long_entries = Vec::with_capacity(205);
    long_entries.push(entry(
        1,
        "oldest_hit",
        Some("t_old"),
        None,
        ItemKind::UserMessage {
            text: "Ancient breadcrumb".to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        },
    ));
    for seq in 2..=205u64 {
        long_entries.push(entry(
            seq,
            &format!("m_{seq}"),
            Some("t_new"),
            None,
            ItemKind::AssistantMessage {
                text: format!("Filler message {seq}"),
            },
        ));
    }
    steady.append_thread_log(&ThreadId::new("long_thread"), long_entries);
    steady.upsert_index_record(
        "thread",
        "long_thread",
        json!({
            "cwd": "/work/stead",
            "title": "Long history thread",
            "profile": "claude",
            "harness": "claude",
            "state": "idle",
            "project_id": "stead",
            "updated_at": "2026-12-24T09:00:00.000Z",
        }),
    );

    steady.respond_with(|body, _| match body {
        RequestBody::ThreadSearch { query, .. } if query == "needle" => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: vec![ThreadSearchHit {
                    thread_id: ThreadId::new("sub_thread"),
                    thread_title: Some("Subagent search thread".to_owned()),
                    project_id: Some(ProjectId::new("stead")),
                    archived: false,
                    item_id: ItemId::new("sub_early"),
                    scope: Some(SubagentId::new("sub_1")),
                    kind: SearchItemKind::AssistantMessage,
                    origin: Origin::Live,
                    harness: Some("claude".to_owned()),
                    snippet: "Found early needle in subagent".to_owned(),
                }],
                truncated: false,
            }))
        }
        RequestBody::ThreadSearch { query, .. } if query == "breadcrumb" => {
            Some(Outcome::Result(ResponseBody::ThreadSearchResults {
                hits: vec![ThreadSearchHit {
                    thread_id: ThreadId::new("long_thread"),
                    thread_title: Some("Long history thread".to_owned()),
                    project_id: Some(ProjectId::new("stead")),
                    archived: false,
                    item_id: ItemId::new("oldest_hit"),
                    scope: None,
                    kind: SearchItemKind::UserMessage,
                    origin: Origin::Live,
                    harness: Some("claude".to_owned()),
                    snippet: "Ancient breadcrumb".to_owned(),
                }],
                truncated: false,
            }))
        }
        _ => None,
    });

    let mut driver = start(&steady);
    // Jumping to a non-last item inside a Subagent opens the Subagent View on that item.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "needle");
    wait_until_search_settled(&mut driver);
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    assert_shows(&driver, "Found early needle in subagent");
    assert_shows(&driver, "Audit logs");
    assert_shows(&driver, "│█  Found early needle in subagent");

    // Jumping to a hit older than TAIL triggers ThreadLogPage and lands on the item.
    click_on(&mut driver, "Command Palette");
    press(&mut driver, "breadcrumb");
    wait_until_search_settled(&mut driver);
    driver.key(KeyCode::Enter);
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    steady.wait_for_request(|body| matches!(body, RequestBody::ThreadLogPage { .. }));
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogPage { .. }));
    assert_shows(&driver, "Ancient breadcrumb");
}
