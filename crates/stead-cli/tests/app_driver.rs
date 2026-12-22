//! The headless app driver, driving a small probe app over the scripted fake Steady.

mod common;

use common::FakeSteady;
use common::app_driver::{AppDriver, assert_app_snapshots};
use common::fake_steady::fixture_thread_log;
use common::probe_app::ProbeApp;
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use stead_client::ClientEvent;
use stead_protocol::request::RequestBody;

#[test]
fn keys_mouse_ticks_and_a_streamed_thread_reach_the_screen_at_every_size() {
    let steady = FakeSteady::new();
    let (thread_id, mut entries) = fixture_thread_log("resume/no_cursor");
    let live = entries.split_off(3);
    steady.append_thread_log(&thread_id, entries);

    let mut driver = AppDriver::new(ProbeApp::new(Some(thread_id.clone())), steady.client());
    driver.wait_for(|event| matches!(event, ClientEvent::ThreadLogSnapshot { .. }));
    steady.append_thread_log(&thread_id, live);
    driver.wait_for(
        |event| matches!(event, ClientEvent::ThreadLogEntry { cursor, .. } if cursor.seq == 4),
    );
    driver.key(KeyCode::Char('h'));
    driver.key(KeyCode::Char('i'));
    driver.mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 7,
        row: 3,
        modifiers: KeyModifiers::NONE,
    });
    driver.tick();

    assert_app_snapshots!(driver, "streamed_thread");
}

#[test]
fn a_key_that_sends_a_request_is_seen_by_the_fake_steady() {
    let steady = FakeSteady::new();
    let mut driver = AppDriver::new(ProbeApp::new(None), steady.client());
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    driver.key(KeyCode::Enter);
    steady.wait_for_request(|body| *body == RequestBody::TestIncrement);
}

#[test]
fn an_injected_client_event_reaches_the_app() {
    let steady = FakeSteady::new();
    let mut driver = AppDriver::new(ProbeApp::new(None), steady.client());
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    driver.client_event(ClientEvent::Disconnected);
    assert!(
        driver.screen().contains("reconnecting"),
        "{}",
        driver.screen()
    );
}
