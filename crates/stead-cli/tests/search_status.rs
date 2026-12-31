//! Seam 1 of every search status, against the scripted fake Steady: a query longer than the screen
//! leaves its end, the caret, the match count and a notice in sight.

mod common;

use std::cell::Cell;

use common::app_driver::{AppDriver, SIZES, SteadTui};
use common::fake_steady::FakeSteady;
use common::open_thread::{control, user};
use common::terminal_pane::*;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Size;
use serde_json::json;
use stead_client::ClientEvent;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::terminal::{TerminalId, TerminalKind, TerminalRecord};
use stead_protocol::thread_log::ThreadId;

type Driver = AppDriver<SteadTui>;

/// Longer than the widest of [`SIZES`]. The conversation and every Terminal show it once.
const QUERY: &str = "the build still asks for the old name of the feature, which was renamed last \
                     week in the workspace, so every crate that asks for it fails at its very END";

/// The last characters of [`QUERY`]. The narrowest status has room for no more of it.
const QUERY_END: &str = "END";

/// The start of the notice. The narrowest header has room for no more of it.
const NOTICE: &str = "Earlier";

/// A place that shows what is being searched for.
struct Surface {
    name: &'static str,
    /// Goes there from the composer of a Thread whose Pane is attached.
    go_to: fn(&FakeSteady, &mut Driver),
    /// Starts a search there.
    search: fn(&mut Driver),
    /// What is in front of the query, while connected and while reconnecting.
    lead: [&'static str; 2],
}

/// A row for each caller of `copy_mode::status` and of `find_status`: a new caller needs one too.
const SURFACES: [Surface; 5] = [
    Surface {
        name: "conversation find",
        go_to: |_, driver| {
            driver.key(KeyCode::Esc);
            driver.key(KeyCode::Esc);
        },
        search: |driver| driver.key(KeyCode::Char('/')),
        lead: ["/", "reconnecting · /"],
    },
    Surface {
        name: "copy mode on the conversation",
        go_to: |_, _| {},
        search: search_in_copy_mode,
        lead: ["copy mode · ", "reconnecting · copy mode · "],
    },
    Surface {
        name: "copy mode on a Pane",
        go_to: go_to_pane,
        search: search_in_copy_mode,
        // On its border, which leaves saying that to the bottom bar.
        lead: ["━ copy mode · ", "━ copy mode · "],
    },
    Surface {
        name: "copy mode on a popup",
        go_to: open_popup,
        search: search_in_copy_mode,
        lead: ["copy mode · ", "reconnecting  copy mode · "],
    },
    Surface {
        name: "copy mode in the full-screen Terminal View",
        go_to: open_full_screen,
        search: search_in_copy_mode,
        lead: ["copy mode · ", "reconnecting  copy mode · "],
    },
];

fn search_in_copy_mode(driver: &mut Driver) {
    prefix(driver, '[');
    driver.key(KeyCode::Char('/'));
}

/// Moves the focus past the conversation and the sidebar to the Pane.
fn go_to_pane(_: &FakeSteady, driver: &mut Driver) {
    driver.key(KeyCode::Esc);
    driver.key(KeyCode::Esc);
    for _ in 0..2 {
        driver.key(control('w'));
        driver.key(KeyCode::Char('w'));
    }
}

/// Has Steady show a Terminal that is in no layout, and waits until the index tells of it.
fn list(steady: &FakeSteady, driver: &mut Driver, record: &TerminalRecord) {
    steady.seed_terminal(&record.id, size(80, 24), QUERY);
    put(steady, record);
    driver.wait_for(is_change);
}

fn open_popup(steady: &FakeSteady, driver: &mut Driver) {
    let popup = TerminalRecord {
        kind: TerminalKind::Command,
        ephemeral: true,
        ..record("trm_popup")
    };
    list(steady, driver, &popup);
    let terminal_id = popup.id;
    steady.respond_with(move |body, _| match body {
        RequestBody::TerminalOpen(_) => Some(Outcome::Result(ResponseBody::TerminalOpened {
            terminal_id: terminal_id.clone(),
        })),
        _ => None,
    });
    driver.save_config("[[keys.command]]\nkey = \"prefix g\"\ncommand = \"lazygit\"\n");
    prefix(driver, 'g');
    driver.wait_for(is_attached);
}

fn open_full_screen(steady: &FakeSteady, driver: &mut Driver) {
    let sign_in = TerminalRecord {
        project_id: None,
        thread_id: None,
        kind: TerminalKind::SignIn,
        ephemeral: true,
        ..record("trm_sign_in")
    };
    list(steady, driver, &sign_in);
    driver.open_full_screen_terminal(&TerminalId::new("trm_sign_in"), "Sign in to claude");
    driver.wait_for(is_attached);
}

/// `stead` with the composer of a Thread focused and its Pane attached, and what raises a notice.
fn open(steady: &FakeSteady) -> (Driver, impl Fn(&mut Driver)) {
    let entry = json!({
        "seq": 1,
        "timestamp": "2026-12-24T11:55:00.000Z",
        "turn_id": null,
        "body": user("m1", QUERY),
    });
    let entry = serde_json::from_value(entry).unwrap();
    steady.append_thread_log(&ThreadId::new(THREAD), [entry]);
    let mut driver = AppDriver::new(SteadTui::new(CWD), steady.client());
    driver.tick();
    let (subscription, attached) = (Cell::new(None), Cell::new(false));
    driver.wait_for(|event| {
        match event {
            ClientEvent::ThreadLogSnapshot {
                subscription_id, ..
            } => subscription.set(Some(*subscription_id)),
            ClientEvent::TerminalAttached { .. } => attached.set(true),
            _ => {}
        }
        subscription.get().is_some() && attached.get()
    });
    let subscription_id = subscription.get().unwrap();
    let raise = move |driver: &mut Driver| {
        driver.client_event(ClientEvent::ThreadLogPageFailed {
            subscription_id,
            error: RequestError {
                code: ErrorCode::UnknownThread,
                message: "the Thread log is gone from the disk of this Environment".to_owned(),
                details: None,
            },
        });
    };
    (driver, raise)
}

/// Searches for [`QUERY`] on this surface, and checks what it shows while the query is typed and
/// after Enter.
fn check(surface: &Surface, screen: Size, is_connected: bool) {
    let steady = a_steady(QUERY);
    let (mut driver, raise_notice) = open(&steady);
    (surface.go_to)(&steady, &mut driver);
    driver.resize(screen);
    if !is_connected {
        driver.client_event(ClientEvent::Disconnected);
    }
    (surface.search)(&mut driver);
    driver.paste(QUERY);

    let lead = surface.lead[usize::from(!is_connected)];
    for (phase, caret, count) in [("typing", "█", "1 match"), ("after Enter", "", "1 of 1")] {
        if phase == "after Enter" {
            driver.key(KeyCode::Enter);
        }
        let connection = if is_connected {
            "connected"
        } else {
            "reconnecting"
        };
        let case = format!("{} at {screen}, {connection}, {phase}", surface.name);
        let start = format!("{lead}…");
        let end = format!("{QUERY_END}{caret}  {count}");
        let assert_shows = |driver: &Driver, what: &str| {
            let shown = driver.screen();
            assert!(shown.contains(what), "{case}: no {what:?} in\n{shown}");
        };
        assert_shows(&driver, &start);
        assert_shows(&driver, &end);
        // The bottom bar says it where the status doesn't.
        if !is_connected {
            assert_shows(&driver, "reconnecting");
        }
        // While reconnecting, the narrowest header has no room for both.
        if is_connected || screen != SIZES[2] {
            raise_notice(&mut driver);
            assert_shows(&driver, NOTICE);
            assert_shows(&driver, &start);
            assert_shows(&driver, &end);
        }
    }
}

#[test]
fn every_search_status_shows_the_caret_the_count_and_a_notice() {
    assert!(QUERY.len() > usize::from(SIZES[0].width));
    for surface in &SURFACES {
        for screen in SIZES {
            for is_connected in [true, false] {
                check(surface, screen, is_connected);
            }
        }
    }
}
