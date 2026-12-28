//! Stale queued `ClientEvent`s for an old subscription must never reach a new subscription that
//! reuses the same `SubscriptionId`.

mod common;

use common::ENVIRONMENT_ID;
use common::terminal_pane::{CWD, PANE, PROJECT, TAB, THREAD, record, size};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::Event;
use ratatui::layout::Size;
use serde_json::json;
use stead_cli::app::{App, AppInput, Effect, Topic};
use stead_cli::config::ClientState;
use stead_cli::connect::{EnvironmentEvent, EnvironmentName};
use stead_cli::render;
use stead_client::ClientEvent;
use stead_protocol::Timestamp;
use stead_protocol::Ulid;
use stead_protocol::environment_index::{IndexChange, IndexRecord, IndexRecords};
use stead_protocol::open_items::OpenItemsRecord;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, RequestBody, RequestError};
use stead_protocol::stream::{Cursor, Epoch, SubscriptionId};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{
    Entry, EntryBody, Item, ItemId, ItemKind, Items, Origin, ThreadId,
};

const SCREEN: Size = Size::new(120, 40);
const TERM_A: &str = "trm_a";
const TERM_B: &str = "trm_b";
const TERM_C: &str = "trm_c";
const THREAD_B: &str = "other";
const INDEX_SUB: SubscriptionId = 1;

struct Harness {
    app: App,
    next_id: SubscriptionId,
}

impl Harness {
    fn new() -> Self {
        let mut app = App::new(CWD.to_owned(), ClientState::default());
        app.handle(AppInput::Tty(Event::Resize(SCREEN.width, SCREEN.height)));
        let env_id: Ulid = ENVIRONMENT_ID.parse().unwrap();
        let effects = app.handle(env_event(ClientEvent::Connected {
            environment_id: env_id,
        }));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Subscribe(Topic::EnvironmentIndex)))
        );
        app.subscribed(&Topic::EnvironmentIndex, INDEX_SUB);
        Self { app, next_id: 2 }
    }

    fn feed(&mut self, event: ClientEvent) -> Vec<Effect> {
        self.app.handle(env_event(event))
    }

    fn seed_index(&mut self, records: IndexRecords) -> Vec<Effect> {
        self.feed(ClientEvent::EnvironmentIndexSnapshot {
            subscription_id: INDEX_SUB,
            cursor: cursor(1),
            records,
        })
    }

    fn subscribe_with(&mut self, effects: &[Effect], id: SubscriptionId) -> Vec<Topic> {
        let mut topics = Vec::new();
        for effect in effects {
            if let Effect::Subscribe(topic) = effect {
                self.app.subscribed(topic, id);
                topics.push(topic.clone());
            }
        }
        topics
    }

    fn subscribe_auto(&mut self, effects: &[Effect]) -> Vec<(Topic, SubscriptionId)> {
        let mut out = Vec::new();
        for effect in effects {
            if let Effect::Subscribe(topic) = effect {
                let id = self.next_id;
                self.next_id += 1;
                self.app.subscribed(topic, id);
                out.push((topic.clone(), id));
            }
        }
        out
    }

    fn screen(&self) -> String {
        let backend = TestBackend::new(SCREEN.width, SCREEN.height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render::draw(frame, &self.app.view()))
            .unwrap();
        terminal.backend().to_string()
    }
}

fn env_event(event: ClientEvent) -> AppInput {
    AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event,
    })
}

fn cursor(seq: u64) -> Cursor {
    Cursor {
        epoch: Epoch("01KCRT0000EP0CH00000000001".parse().unwrap()),
        seq,
    }
}

fn term_size() -> TerminalSize {
    size(86, 14)
}

fn base_records(visible_terminal: &str) -> IndexRecords {
    let mut records = IndexRecords::new();
    records.apply(IndexChange::Upsert {
        record: IndexRecord {
            kind: "project".to_owned(),
            key: PROJECT.to_owned(),
            value: json!({
                "id": PROJECT,
                "name": PROJECT,
                "path": CWD,
            }),
        },
    });
    records.apply(IndexChange::Upsert {
        record: IndexRecord {
            kind: "thread".to_owned(),
            key: THREAD.to_owned(),
            value: json!({
                "cwd": CWD,
                "title": "Fix the build",
                "profile": "claude",
                "state": "idle",
                "project_id": PROJECT,
                "updated_at": "2026-12-24T12:00:00.000Z",
            }),
        },
    });
    for id in [TERM_A, TERM_B, TERM_C, PANE] {
        records.apply(IndexChange::Upsert {
            record: IndexRecord {
                kind: "terminal".to_owned(),
                key: id.to_owned(),
                value: serde_json::to_value(record(id)).unwrap(),
            },
        });
    }
    let mut open_items = OpenItemsRecord::empty(ProjectId::new(PROJECT));
    let layout = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": { "terminal": visible_terminal, "visible": true },
        "tabs": [{ "id": TAB, "kind": "terminal", "name": null, "root": { "pane": PANE } }],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    records.apply(IndexChange::Upsert {
        record: IndexRecord {
            kind: "open_items".to_owned(),
            key: PROJECT.to_owned(),
            value: serde_json::to_value(open_items).unwrap(),
        },
    });
    records
}

fn layout_change(seq: u64, revision: u64, visible_terminal: &str) -> ClientEvent {
    let mut open_items = OpenItemsRecord::empty(ProjectId::new(PROJECT));
    let layout = serde_json::from_value(json!({
        "version": 1,
        "revision": revision,
        "conversation_pane": { "terminal": visible_terminal, "visible": true },
        "tabs": [{ "id": TAB, "kind": "terminal", "name": null, "root": { "pane": PANE } }],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    ClientEvent::EnvironmentIndexChange {
        subscription_id: INDEX_SUB,
        cursor: cursor(seq),
        change: IndexChange::Upsert {
            record: IndexRecord {
                kind: "open_items".to_owned(),
                key: PROJECT.to_owned(),
                value: serde_json::to_value(open_items).unwrap(),
            },
        },
    }
}

fn refused(message: &str) -> RequestError {
    RequestError {
        code: ErrorCode::TerminalNotAttachable,
        message: message.to_owned(),
    }
}

#[test]
fn stale_terminal_events_before_unsubscribed_do_not_reach_reused_id() {
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A));
    let subscribed = h.subscribe_auto(&effects);
    let term_a_sub = subscribed
        .iter()
        .find_map(|(topic, id)| {
            matches!(topic, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A)).then_some(*id)
        })
        .expect("TERM_A should subscribe");

    // Swap TERM_A out for TERM_B; simulate ClientSession reusing TERM_A's SubscriptionId.
    let effects = h.feed(layout_change(2, 2, TERM_B));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Unsubscribe(id) if *id == term_a_sub))
    );
    let topics = h.subscribe_with(&effects, term_a_sub);
    assert!(
        topics
            .iter()
            .any(|t| matches!(t, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_B)))
    );

    // Queued stale events for TERM_A arrive before Unsubscribed(term_a_sub).
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: term_size(),
        snapshot: b"STALE_A_ATTACH".to_vec(),
    });
    assert!(!h.screen().contains("STALE_A_ATTACH"));
    h.feed(ClientEvent::TerminalResync {
        subscription_id: term_a_sub,
        size: term_size(),
        snapshot: b"STALE_A_RESYNC".to_vec(),
    });
    assert!(!h.screen().contains("STALE_A_RESYNC"));
    h.feed(ClientEvent::TerminalOutput {
        subscription_id: term_a_sub,
        bytes: b"STALE_A_OUT".to_vec(),
    });
    assert!(!h.screen().contains("STALE_A_OUT"));
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: term_a_sub,
        error: refused("stale refusal for A"),
    });
    let screen = h.screen();
    assert!(!screen.contains("stale refusal for A"), "{screen}");

    // Ending event clears the stale guard; TERM_B receives its own events normally.
    h.feed(ClientEvent::Unsubscribed {
        subscription_id: term_a_sub,
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: term_size(),
        snapshot: b"FRESH_B_ATTACH ".to_vec(),
    });
    h.feed(ClientEvent::TerminalOutput {
        subscription_id: term_a_sub,
        bytes: b"FRESH_B_OUT".to_vec(),
    });
    let screen = h.screen();
    assert!(screen.contains("FRESH_B_ATTACH"), "{screen}");
    assert!(screen.contains("FRESH_B_OUT"), "{screen}");
}

#[test]
fn stale_terminal_events_before_unsubscribe_failed_do_not_reach_reused_id() {
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A));
    let subscribed = h.subscribe_auto(&effects);
    let term_a_sub = subscribed
        .iter()
        .find_map(|(topic, id)| {
            matches!(topic, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A)).then_some(*id)
        })
        .expect("TERM_A should subscribe");

    let effects = h.feed(layout_change(2, 2, TERM_B));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Unsubscribe(id) if *id == term_a_sub))
    );
    h.subscribe_with(&effects, term_a_sub);

    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: term_size(),
        snapshot: b"STALE_A_ATTACH".to_vec(),
    });
    assert!(!h.screen().contains("STALE_A_ATTACH"));

    h.feed(ClientEvent::UnsubscribeFailed {
        subscription_id: term_a_sub,
        error: RequestError {
            code: ErrorCode::UnknownSubscription,
            message: "not open".to_owned(),
        },
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: term_size(),
        snapshot: b"FRESH_B_ATTACH".to_vec(),
    });
    assert!(h.screen().contains("FRESH_B_ATTACH"));
}

fn user_item(id: &str, text: &str) -> Item {
    Item {
        id: ItemId::new(id),
        scope: None,
        turn_id: None,
        session_index: 0,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        anchor: None,
        kind: ItemKind::UserMessage {
            text: text.to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        },
    }
}

fn thread_entry(seq: u64, id: &str, text: &str) -> Entry {
    Entry {
        seq,
        timestamp: Timestamp::from_unix_millis(1_766_577_600_000).unwrap(),
        turn_id: None,
        body: EntryBody::Create {
            item: user_item(id, text),
        },
    }
}

fn add_thread_change(seq: u64, id: &str, title: &str) -> ClientEvent {
    ClientEvent::EnvironmentIndexChange {
        subscription_id: INDEX_SUB,
        cursor: cursor(seq),
        change: IndexChange::Upsert {
            record: IndexRecord {
                kind: "thread".to_owned(),
                key: id.to_owned(),
                value: json!({
                    "cwd": CWD,
                    "title": title,
                    "profile": "claude",
                    "state": "idle",
                    "project_id": PROJECT,
                    "updated_at": "2026-12-24T12:00:01.000Z",
                }),
            },
        },
    }
}

#[test]
fn stale_thread_log_events_before_ending_do_not_reach_reused_id() {
    for failed_unsubscribe in [false, true] {
        let mut h = Harness::new();
        let effects = h.seed_index(base_records(TERM_A));
        let subscribed = h.subscribe_auto(&effects);
        let thread_a_sub = subscribed
            .iter()
            .find_map(|(topic, id)| {
                matches!(topic, Topic::ThreadLog(t) if t == &ThreadId::new(THREAD)).then_some(*id)
            })
            .expect("THREAD should subscribe");

        h.feed(add_thread_change(2, THREAD_B, "Other thread"));

        // Switch from THREAD to THREAD_B via NextThread (`prefix j`).
        h.app.handle(AppInput::Tty(Event::Key(key_ctrl(' '))));
        let effects = h.app.handle(AppInput::Tty(Event::Key(key_char('j'))));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::Unsubscribe(id) if *id == thread_a_sub)),
            "leaving THREAD should unsubscribe {thread_a_sub}: {effects:?}"
        );
        let topics = h.subscribe_with(&effects, thread_a_sub);
        assert!(
            topics
                .iter()
                .any(|t| matches!(t, Topic::ThreadLog(t) if t == &ThreadId::new(THREAD_B))),
            "THREAD_B should subscribe: {topics:?}"
        );

        // All stale ThreadLog events + SubscribeFailed before the ending event must be dropped.
        let stale_items: Items = [user_item("m_stale", "STALE_SNAPSHOT")]
            .into_iter()
            .collect();
        h.feed(ClientEvent::ThreadLogSnapshot {
            subscription_id: thread_a_sub,
            cursor: cursor(1),
            items: stale_items,
        });
        assert!(!h.screen().contains("STALE_SNAPSHOT"));

        let stale_page: Items = [user_item("m_page", "STALE_PAGE")].into_iter().collect();
        h.feed(ClientEvent::ThreadLogPage {
            subscription_id: thread_a_sub,
            items: stale_page,
            has_older: false,
        });
        assert!(!h.screen().contains("STALE_PAGE"));

        h.feed(ClientEvent::ThreadLogPageFailed {
            subscription_id: thread_a_sub,
            error: RequestError {
                code: ErrorCode::UnknownThread,
                message: "STALE_PAGE_FAILED".to_owned(),
            },
        });
        assert!(!h.screen().contains("STALE_PAGE_FAILED"));

        h.feed(ClientEvent::ThreadLogEntry {
            subscription_id: thread_a_sub,
            cursor: cursor(2),
            entry: Box::new(thread_entry(2, "m_entry", "STALE_ENTRY")),
        });
        assert!(!h.screen().contains("STALE_ENTRY"));

        h.feed(ClientEvent::SubscribeFailed {
            subscription_id: thread_a_sub,
            error: RequestError {
                code: ErrorCode::UnknownThread,
                message: "STALE_THREAD_REFUSAL".to_owned(),
            },
        });
        let screen = h.screen();
        assert!(!screen.contains("STALE_THREAD_REFUSAL"), "{screen}");
        assert!(screen.contains("Other thread"), "{screen}");

        // Deliver the ending event; THREAD_B's own snapshot and entry now apply normally.
        h.feed(if failed_unsubscribe {
            ClientEvent::UnsubscribeFailed {
                subscription_id: thread_a_sub,
                error: RequestError {
                    code: ErrorCode::UnknownSubscription,
                    message: "not open".to_owned(),
                },
            }
        } else {
            ClientEvent::Unsubscribed {
                subscription_id: thread_a_sub,
            }
        });
        let fresh_items: Items = [user_item("m_fresh", "FRESH_B_SNAPSHOT")]
            .into_iter()
            .collect();
        h.feed(ClientEvent::ThreadLogSnapshot {
            subscription_id: thread_a_sub,
            cursor: cursor(1),
            items: fresh_items,
        });
        h.feed(ClientEvent::ThreadLogEntry {
            subscription_id: thread_a_sub,
            cursor: cursor(2),
            entry: Box::new(thread_entry(2, "m_fresh_entry", "FRESH_B_ENTRY")),
        });
        let screen = h.screen();
        assert!(screen.contains("FRESH_B_SNAPSHOT"), "{screen}");
        assert!(screen.contains("FRESH_B_ENTRY"), "{screen}");
    }
}

fn split_tab_layout_change(seq: u64, revision: u64) -> ClientEvent {
    let mut open_items = OpenItemsRecord::empty(ProjectId::new(PROJECT));
    let layout = serde_json::from_value(json!({
        "version": 1,
        "revision": revision,
        "conversation_pane": { "terminal": TERM_A, "visible": true },
        "tabs": [{
            "id": TAB,
            "kind": "terminal",
            "name": null,
            "root": {
                "split": "beside",
                "children": [
                    { "weight": 1.0, "node": { "pane": TERM_A } },
                    { "weight": 1.0, "node": { "pane": TERM_B } },
                ],
            }
        }],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    ClientEvent::EnvironmentIndexChange {
        subscription_id: INDEX_SUB,
        cursor: cursor(seq),
        change: IndexChange::Upsert {
            record: IndexRecord {
                kind: "open_items".to_owned(),
                key: PROJECT.to_owned(),
                value: serde_json::to_value(open_items).unwrap(),
            },
        },
    }
}

fn tab_records() -> IndexRecords {
    let mut records = base_records(TERM_A);
    let mut open_items = OpenItemsRecord::empty(ProjectId::new(PROJECT));
    let layout = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": { "terminal": TERM_A, "visible": true },
        "tabs": [{ "id": TAB, "kind": "terminal", "name": null, "root": { "pane": TERM_A } }],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    records.apply(IndexChange::Upsert {
        record: IndexRecord {
            kind: "open_items".to_owned(),
            key: PROJECT.to_owned(),
            value: serde_json::to_value(open_items).unwrap(),
        },
    });
    records
}

fn key_ctrl(c: char) -> ratatui::crossterm::event::KeyEvent {
    ratatui::crossterm::event::KeyEvent::new(
        ratatui::crossterm::event::KeyCode::Char(c),
        ratatui::crossterm::event::KeyModifiers::CONTROL,
    )
}

fn key_char(c: char) -> ratatui::crossterm::event::KeyEvent {
    ratatui::crossterm::event::KeyEvent::new(
        ratatui::crossterm::event::KeyCode::Char(c),
        ratatui::crossterm::event::KeyModifiers::NONE,
    )
}

#[test]
fn subscribe_failed_collision_retires_old_terminal_before_routing_to_new() {
    let mut h = Harness::new();
    let effects = h.seed_index(tab_records());
    let subscribed = h.subscribe_auto(&effects);
    let term_a_sub = subscribed
        .iter()
        .find_map(|(topic, id)| {
            matches!(topic, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A)).then_some(*id)
        })
        .expect("TERM_A should subscribe");

    // Switch to the terminal tab showing TERM_A (still subscribed under term_a_sub).
    h.app.handle(AppInput::Tty(Event::Key(key_ctrl(' '))));
    h.app.handle(AppInput::Tty(Event::Key(key_char('2'))));

    // Split the tab to add TERM_B without unsubscribing TERM_A; simulate worker having freed
    // term_a_sub on a queued SubscribeFailed so TERM_B reuses term_a_sub.
    let effects = h.feed(split_tab_layout_change(2, 2));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::Unsubscribe(id) if *id == term_a_sub)),
        "TERM_A stayed shown: {effects:?}"
    );
    let topics = h.subscribe_with(&effects, term_a_sub);
    assert!(
        topics
            .iter()
            .any(|t| matches!(t, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_B))),
        "TERM_B should subscribe: {topics:?}"
    );

    // Stale events for TERM_A before its queued SubscribeFailed must be dropped.
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: size(43, 36),
        snapshot: b"STALE_A_ATTACH".to_vec(),
    });
    h.feed(ClientEvent::TerminalResync {
        subscription_id: term_a_sub,
        size: size(43, 36),
        snapshot: b"STALE_A_RESYNC".to_vec(),
    });
    h.feed(ClientEvent::TerminalOutput {
        subscription_id: term_a_sub,
        bytes: b"STALE_A_OUT".to_vec(),
    });
    let screen = h.screen();
    assert!(!screen.contains("STALE_A_ATTACH"), "{screen}");
    assert!(!screen.contains("STALE_A_RESYNC"), "{screen}");
    assert!(!screen.contains("STALE_A_OUT"), "{screen}");

    // TERM_A's queued SubscribeFailed marks TERM_A refused, not TERM_B.
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: term_a_sub,
        error: refused("refused A"),
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: size(43, 36),
        snapshot: b"FRESH_B_ATTACH ".to_vec(),
    });
    h.feed(ClientEvent::TerminalOutput {
        subscription_id: term_a_sub,
        bytes: b"FRESH_B_OUT".to_vec(),
    });
    let screen = h.screen();
    assert!(screen.contains("refused A"), "{screen}");
    assert!(screen.contains("FRESH_B_ATTACH"), "{screen}");
    assert!(screen.contains("FRESH_B_OUT"), "{screen}");
}

#[test]
fn subscribe_failed_collision_for_environment_index_falls_back_to_thread_list() {
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A));
    // Reassign INDEX_SUB to TERM_A as if EnvironmentIndex had a queued SubscribeFailed.
    for effect in &effects {
        if let Effect::Subscribe(topic) = effect {
            match topic {
                Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A) => {
                    h.app.subscribed(topic, INDEX_SUB);
                }
                _ => h.app.subscribed(topic, 2),
            }
        }
    }

    // Stale index change before SubscribeFailed is dropped.
    h.feed(add_thread_change(2, "stale_idx_thread", "STALE_INDEX_ITEM"));
    assert!(!h.screen().contains("STALE_INDEX_ITEM"));

    // Queued SubscribeFailed retires the index and falls back to ThreadList without refusing TERM_A.
    let effects = h.feed(ClientEvent::SubscribeFailed {
        subscription_id: INDEX_SUB,
        error: RequestError {
            code: ErrorCode::UnknownStream,
            message: "no index".to_owned(),
        },
    });
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Request(RequestBody::ThreadList))),
        "expected ThreadList fallback: {effects:?}"
    );
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: INDEX_SUB,
        size: term_size(),
        snapshot: b"TERM_A_ALIVE".to_vec(),
    });
    let screen = h.screen();
    assert!(screen.contains("TERM_A_ALIVE"), "{screen}");
    assert!(!screen.contains("no index"), "{screen}");
}

#[test]
fn subscribe_failed_collision_for_thread_log_leaves_only_when_still_open() {
    // Still open: queued SubscribeFailed takes the user to Needs you with its error.
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A));
    let thread_a_sub = 2;
    let term_a_sub = 2;
    for effect in &effects {
        if let Effect::Subscribe(topic) = effect {
            match topic {
                Topic::ThreadLog(_) => h.app.subscribed(topic, thread_a_sub),
                Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A) => {
                    h.app.subscribed(topic, term_a_sub);
                }
                _ => {}
            }
        }
    }
    h.feed(ClientEvent::ThreadLogEntry {
        subscription_id: thread_a_sub,
        cursor: cursor(1),
        entry: Box::new(thread_entry(1, "m_stale", "STALE_THREAD_ITEM")),
    });
    assert!(!h.screen().contains("STALE_THREAD_ITEM"));
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: thread_a_sub,
        error: RequestError {
            code: ErrorCode::UnknownThread,
            message: "thread vanished".to_owned(),
        },
    });
    let screen = h.screen();
    assert!(screen.contains("Needs you"), "{screen}");
    assert!(screen.contains("thread vanished"), "{screen}");

    // Switched to another thread before SubscribeFailed drained: stays on THREAD_B.
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A));
    for effect in &effects {
        if let Effect::Subscribe(topic) = effect {
            match topic {
                Topic::ThreadLog(_) => h.app.subscribed(topic, 2),
                Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A) => {
                    h.app.subscribed(topic, 2);
                }
                _ => {}
            }
        }
    }
    h.feed(add_thread_change(2, THREAD_B, "Other thread"));
    h.app.handle(AppInput::Tty(Event::Key(key_ctrl(' '))));
    let effects = h.app.handle(AppInput::Tty(Event::Key(key_char('j'))));
    h.subscribe_with(&effects, 3);
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: 2,
        error: RequestError {
            code: ErrorCode::UnknownThread,
            message: "old thread vanished".to_owned(),
        },
    });
    let screen = h.screen();
    assert!(!screen.contains("old thread vanished"), "{screen}");
    assert!(screen.contains("stead / Other thread"), "{screen}");
}

#[test]
fn chained_reuse_drains_collision_and_unsubscribe_endings_in_fifo_order() {
    let mut h = Harness::new();
    let effects = h.seed_index(tab_records());
    let subscribed = h.subscribe_auto(&effects);
    let reused_id = subscribed
        .iter()
        .find_map(|(topic, id)| {
            matches!(topic, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A)).then_some(*id)
        })
        .expect("TERM_A should subscribe");

    h.app.handle(AppInput::Tty(Event::Key(key_ctrl(' '))));
    h.app.handle(AppInput::Tty(Event::Key(key_char('2'))));

    // Step 1: TERM_B collides with TERM_A (PendingEnd::SubscribeFailed(TERM_A)).
    let effects = h.feed(split_tab_layout_change(2, 2));
    let topics = h.subscribe_with(&effects, reused_id);
    assert!(
        topics
            .iter()
            .any(|t| matches!(t, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_B)))
    );

    // Step 2: TERM_B is unsubscribed and TERM_C reuses the same id (PendingEnd::Unsubscribe).
    let mut open_items = OpenItemsRecord::empty(ProjectId::new(PROJECT));
    let layout = serde_json::from_value(json!({
        "version": 1,
        "revision": 3,
        "conversation_pane": { "terminal": TERM_A, "visible": true },
        "tabs": [{
            "id": TAB,
            "kind": "terminal",
            "name": null,
            "root": {
                "split": "beside",
                "children": [
                    { "weight": 1.0, "node": { "pane": TERM_A } },
                    { "weight": 1.0, "node": { "pane": TERM_C } },
                ],
            }
        }],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    let effects = h.feed(ClientEvent::EnvironmentIndexChange {
        subscription_id: INDEX_SUB,
        cursor: cursor(3),
        change: IndexChange::Upsert {
            record: IndexRecord {
                kind: "open_items".to_owned(),
                key: PROJECT.to_owned(),
                value: serde_json::to_value(open_items).unwrap(),
            },
        },
    });
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Unsubscribe(id) if *id == reused_id))
    );
    let topics = h.subscribe_with(&effects, reused_id);
    assert!(
        topics
            .iter()
            .any(|t| matches!(t, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_C)))
    );

    // Drain queued events in exact worker order:
    // 1. Stale output for TERM_A -> dropped.
    h.feed(ClientEvent::TerminalOutput {
        subscription_id: reused_id,
        bytes: b"STALE_A".to_vec(),
    });
    assert!(!h.screen().contains("STALE_A"));

    // 2. TERM_A's SubscribeFailed -> pops SubscribeFailed(TERM_A) and refuses TERM_A.
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: reused_id,
        error: refused("refused A"),
    });
    assert!(h.screen().contains("refused A"));

    // 3. Stale attach and SubscribeFailed for TERM_B -> dropped (Unsubscribe still pending).
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: reused_id,
        size: size(43, 36),
        snapshot: b"STALE_B".to_vec(),
    });
    assert!(!h.screen().contains("STALE_B"));
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: reused_id,
        error: refused("refused B"),
    });
    assert!(!h.screen().contains("refused B"));

    // 4. TERM_B's Unsubscribed -> pops Unsubscribe; TERM_C's events now apply.
    h.feed(ClientEvent::Unsubscribed {
        subscription_id: reused_id,
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: reused_id,
        size: size(43, 36),
        snapshot: b"FRESH_C".to_vec(),
    });
    let screen = h.screen();
    assert!(screen.contains("refused A"), "{screen}");
    assert!(screen.contains("FRESH_C"), "{screen}");
}

#[test]
fn retired_terminal_that_retries_before_subscribe_failed_keeps_new_subscription() {
    let mut h = Harness::new();
    let effects = h.seed_index(tab_records());
    let subscribed = h.subscribe_auto(&effects);
    let reused_id = subscribed
        .iter()
        .find_map(|(topic, id)| {
            matches!(topic, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A)).then_some(*id)
        })
        .expect("TERM_A should subscribe");

    h.app.handle(AppInput::Tty(Event::Key(key_ctrl(' '))));
    h.app.handle(AppInput::Tty(Event::Key(key_char('2'))));

    // TERM_B collides with TERM_A on reused_id.
    let effects = h.feed(split_tab_layout_change(2, 2));
    h.subscribe_with(&effects, reused_id);

    // TERM_A's index record changes before its queued SubscribeFailed arrives; it retries on id 9.
    let effects = h.feed(ClientEvent::EnvironmentIndexChange {
        subscription_id: INDEX_SUB,
        cursor: cursor(3),
        change: IndexChange::Upsert {
            record: IndexRecord {
                kind: "terminal".to_owned(),
                key: TERM_A.to_owned(),
                value: serde_json::to_value(record(TERM_A)).unwrap(),
            },
        },
    });
    let new_a_id = 9;
    let topics = h.subscribe_with(&effects, new_a_id);
    assert!(
        topics
            .iter()
            .any(|t| matches!(t, Topic::Terminal(t, _) if t == &TerminalId::new(TERM_A))),
        "TERM_A should retry: {topics:?}"
    );

    // Old SubscribeFailed(reused_id) must not mark the retried TERM_A (or TERM_B) refused.
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: reused_id,
        error: refused("old refusal"),
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: new_a_id,
        size: size(43, 36),
        snapshot: b"RETRIED_A".to_vec(),
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: reused_id,
        size: size(43, 36),
        snapshot: b"FRESH_B".to_vec(),
    });
    let screen = h.screen();
    assert!(!screen.contains("old refusal"), "{screen}");
    assert!(screen.contains("RETRIED_A"), "{screen}");
    assert!(screen.contains("FRESH_B"), "{screen}");
}

#[test]
fn environment_index_events_for_another_subscription_id_are_ignored() {
    let mut h = Harness::new();
    h.seed_index(base_records(TERM_A));
    assert!(h.screen().contains("Fix the build"));

    let wrong_id = INDEX_SUB + 99;
    let mut bogus = IndexRecords::new();
    bogus.apply(IndexChange::Upsert {
        record: IndexRecord {
            kind: "project".to_owned(),
            key: PROJECT.to_owned(),
            value: json!({
                "id": PROJECT,
                "name": PROJECT,
                "path": CWD,
            }),
        },
    });
    bogus.apply(IndexChange::Upsert {
        record: IndexRecord {
            kind: "thread".to_owned(),
            key: "wrong_thread".to_owned(),
            value: json!({
                "cwd": CWD,
                "title": "WRONG SNAPSHOT",
                "profile": "claude",
                "state": "idle",
                "project_id": PROJECT,
                "updated_at": "2026-12-24T12:00:00.000Z",
            }),
        },
    });
    h.feed(ClientEvent::EnvironmentIndexSnapshot {
        subscription_id: wrong_id,
        cursor: cursor(2),
        records: bogus,
    });
    h.feed(ClientEvent::EnvironmentIndexChange {
        subscription_id: wrong_id,
        cursor: cursor(3),
        change: IndexChange::Upsert {
            record: IndexRecord {
                kind: "thread".to_owned(),
                key: "wrong_change".to_owned(),
                value: json!({
                    "cwd": CWD,
                    "title": "WRONG CHANGE",
                    "profile": "claude",
                    "state": "idle",
                    "project_id": PROJECT,
                    "updated_at": "2026-12-24T12:00:00.000Z",
                }),
            },
        },
    });
    let screen = h.screen();
    assert!(screen.contains("Fix the build"), "{screen}");
    assert!(!screen.contains("WRONG SNAPSHOT"), "{screen}");
    assert!(!screen.contains("WRONG CHANGE"), "{screen}");
}
