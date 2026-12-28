//! Stale queued `ClientEvent`s for an old subscription must never reach a new subscription that
//! reuses the same `SubscriptionId`.

mod common;

use common::ENVIRONMENT_ID;
use common::open_thread::control;
use common::terminal_pane::{CWD, PANE, PROJECT, TAB, THREAD, record, size};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Size;
use serde_json::{Value, json};
use stead_cli::app::{App, AppInput, Effect, Topic};
use stead_cli::config::ClientState;
use stead_cli::connect::{EnvironmentEvent, EnvironmentName};
use stead_cli::render;
use stead_client::ClientEvent;
use stead_protocol::environment_index::{IndexChange, IndexRecord, IndexRecords};
use stead_protocol::open_items::OpenItemsRecord;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, RequestBody, RequestError};
use stead_protocol::stream::{Cursor, Epoch, SubscriptionId};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{
    Entry, EntryBody, Item, ItemId, ItemKind, Items, Origin, ThreadId,
};
use stead_protocol::{Timestamp, Ulid};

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

    fn key(&mut self, key: KeyEvent) -> Vec<Effect> {
        self.app.handle(AppInput::Tty(Event::Key(key)))
    }

    fn prefix(&mut self, ch: char) -> Vec<Effect> {
        self.key(control(' '));
        self.key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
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

fn split_size() -> TerminalSize {
    size(43, 36)
}

fn terminal_sub(subscribed: &[(Topic, SubscriptionId)], terminal: &str) -> SubscriptionId {
    subscribed
        .iter()
        .find_map(|(topic, id)| {
            matches!(topic, Topic::Terminal(t, _) if t == &TerminalId::new(terminal)).then_some(*id)
        })
        .unwrap_or_else(|| panic!("{terminal} should subscribe"))
}

fn has_terminal_topic(topics: &[Topic], terminal: &str) -> bool {
    topics
        .iter()
        .any(|t| matches!(t, Topic::Terminal(t, _) if t == &TerminalId::new(terminal)))
}

fn project_record() -> IndexRecord {
    IndexRecord {
        kind: "project".to_owned(),
        key: PROJECT.to_owned(),
        value: json!({ "id": PROJECT, "name": PROJECT, "path": CWD }),
    }
}

fn thread_record(id: &str, title: &str, updated_at: &str) -> IndexRecord {
    IndexRecord {
        kind: "thread".to_owned(),
        key: id.to_owned(),
        value: json!({
            "cwd": CWD,
            "title": title,
            "profile": "claude",
            "state": "idle",
            "project_id": PROJECT,
            "updated_at": updated_at,
        }),
    }
}

fn open_items_record(revision: u64, conversation_terminal: &str, tab_root: Value) -> IndexRecord {
    let mut open_items = OpenItemsRecord::empty(ProjectId::new(PROJECT));
    let layout = serde_json::from_value(json!({
        "version": 1,
        "revision": revision,
        "conversation_pane": { "terminal": conversation_terminal, "visible": true },
        "tabs": [{ "id": TAB, "kind": "terminal", "name": null, "root": tab_root }],
    }))
    .unwrap();
    open_items.layouts.insert(ThreadId::new(THREAD), layout);
    IndexRecord {
        kind: "open_items".to_owned(),
        key: PROJECT.to_owned(),
        value: serde_json::to_value(open_items).unwrap(),
    }
}

fn upsert_event(subscription_id: SubscriptionId, seq: u64, record: IndexRecord) -> ClientEvent {
    ClientEvent::EnvironmentIndexChange {
        subscription_id,
        cursor: cursor(seq),
        change: IndexChange::Upsert { record },
    }
}

fn split_root(left: &str, right: &str) -> Value {
    json!({
        "split": "beside",
        "children": [
            { "weight": 1.0, "node": { "pane": left } },
            { "weight": 1.0, "node": { "pane": right } },
        ],
    })
}

fn base_records(visible_terminal: &str, tab_root: Value) -> IndexRecords {
    let mut records = IndexRecords::new();
    records.apply(IndexChange::Upsert {
        record: project_record(),
    });
    records.apply(IndexChange::Upsert {
        record: thread_record(THREAD, "Fix the build", "2026-12-24T12:00:00.000Z"),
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
    records.apply(IndexChange::Upsert {
        record: open_items_record(1, visible_terminal, tab_root),
    });
    records
}

fn add_thread_change(seq: u64, id: &str, title: &str) -> ClientEvent {
    upsert_event(
        INDEX_SUB,
        seq,
        thread_record(id, title, "2026-12-24T12:00:01.000Z"),
    )
}

fn refused(message: &str) -> RequestError {
    RequestError {
        code: ErrorCode::TerminalNotAttachable,
        message: message.to_owned(),
    }
}

fn unknown_subscription() -> RequestError {
    RequestError {
        code: ErrorCode::UnknownSubscription,
        message: "not open".to_owned(),
    }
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

fn index_with_single_thread(id: &str, title: &str) -> IndexRecords {
    let mut records = IndexRecords::new();
    records.apply(IndexChange::Upsert {
        record: project_record(),
    });
    records.apply(IndexChange::Upsert {
        record: thread_record(id, title, "2026-12-24T12:00:00.000Z"),
    });
    records
}

#[test]
fn stale_terminal_events_before_unsubscribed_do_not_reach_reused_id() {
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A, json!({ "pane": PANE })));
    let term_a_sub = terminal_sub(&h.subscribe_auto(&effects), TERM_A);

    let effects = h.feed(upsert_event(
        INDEX_SUB,
        2,
        open_items_record(2, TERM_B, json!({ "pane": PANE })),
    ));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Unsubscribe(id) if *id == term_a_sub))
    );
    let topics = h.subscribe_with(&effects, term_a_sub);
    assert!(has_terminal_topic(&topics, TERM_B));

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
    assert!(!h.screen().contains("stale refusal for A"));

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
    let effects = h.seed_index(base_records(TERM_A, json!({ "pane": PANE })));
    let term_a_sub = terminal_sub(&h.subscribe_auto(&effects), TERM_A);

    let effects = h.feed(upsert_event(
        INDEX_SUB,
        2,
        open_items_record(2, TERM_B, json!({ "pane": PANE })),
    ));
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
        error: unknown_subscription(),
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: term_size(),
        snapshot: b"FRESH_B_ATTACH".to_vec(),
    });
    assert!(h.screen().contains("FRESH_B_ATTACH"));
}

#[test]
fn stale_thread_log_events_before_ending_do_not_reach_reused_id() {
    for failed_unsubscribe in [false, true] {
        let mut h = Harness::new();
        let effects = h.seed_index(base_records(TERM_A, json!({ "pane": PANE })));
        let subscribed = h.subscribe_auto(&effects);
        let thread_a_sub = subscribed
            .iter()
            .find_map(|(topic, id)| {
                matches!(topic, Topic::ThreadLog(t) if t == &ThreadId::new(THREAD)).then_some(*id)
            })
            .expect("THREAD should subscribe");

        h.feed(add_thread_change(2, THREAD_B, "Other thread"));
        let effects = h.prefix('j');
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
                .any(|t| matches!(t, Topic::ThreadLog(t) if t == &ThreadId::new(THREAD_B)))
        );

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

        h.feed(if failed_unsubscribe {
            ClientEvent::UnsubscribeFailed {
                subscription_id: thread_a_sub,
                error: unknown_subscription(),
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

#[test]
fn subscribe_failed_collision_retires_old_terminal_before_routing_to_new() {
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A, json!({ "pane": TERM_A })));
    let term_a_sub = terminal_sub(&h.subscribe_auto(&effects), TERM_A);
    h.prefix('2');

    let effects = h.feed(upsert_event(
        INDEX_SUB,
        2,
        open_items_record(2, TERM_A, split_root(TERM_A, TERM_B)),
    ));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::Unsubscribe(id) if *id == term_a_sub))
    );
    let topics = h.subscribe_with(&effects, term_a_sub);
    assert!(has_terminal_topic(&topics, TERM_B));

    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: split_size(),
        snapshot: b"STALE_A_ATTACH".to_vec(),
    });
    assert!(!h.screen().contains("STALE_A_ATTACH"));
    h.feed(ClientEvent::TerminalResync {
        subscription_id: term_a_sub,
        size: split_size(),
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
        error: refused("refused A"),
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: term_a_sub,
        size: split_size(),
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
    let effects = h.seed_index(base_records(TERM_A, json!({ "pane": PANE })));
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

    h.feed(ClientEvent::EnvironmentIndexSnapshot {
        subscription_id: INDEX_SUB,
        cursor: cursor(2),
        records: index_with_single_thread("stale_idx_snap", "STALE_INDEX_SNAPSHOT"),
    });
    assert!(!h.screen().contains("STALE_INDEX_SNAPSHOT"));
    h.feed(add_thread_change(3, "stale_idx_thread", "STALE_INDEX_ITEM"));
    assert!(!h.screen().contains("STALE_INDEX_ITEM"));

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
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A, json!({ "pane": PANE })));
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
    h.feed(ClientEvent::ThreadLogEntry {
        subscription_id: 2,
        cursor: cursor(1),
        entry: Box::new(thread_entry(1, "m_stale", "STALE_THREAD_ITEM")),
    });
    assert!(!h.screen().contains("STALE_THREAD_ITEM"));
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: 2,
        error: RequestError {
            code: ErrorCode::UnknownThread,
            message: "thread vanished".to_owned(),
        },
    });
    let screen = h.screen();
    assert!(screen.contains("Needs you"), "{screen}");
    assert!(screen.contains("thread vanished"), "{screen}");

    // Switched away before SubscribeFailed drained: stays on THREAD_B.
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A, json!({ "pane": PANE })));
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
    let effects = h.prefix('j');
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
    let effects = h.seed_index(base_records(TERM_A, json!({ "pane": TERM_A })));
    let reused_id = terminal_sub(&h.subscribe_auto(&effects), TERM_A);
    h.prefix('2');

    // Step 1: TERM_B collides with TERM_A (PendingEnd::SubscribeFailed(TERM_A)).
    let effects = h.feed(upsert_event(
        INDEX_SUB,
        2,
        open_items_record(2, TERM_A, split_root(TERM_A, TERM_B)),
    ));
    assert!(has_terminal_topic(
        &h.subscribe_with(&effects, reused_id),
        TERM_B
    ));

    // Step 2: TERM_B is unsubscribed and TERM_C reuses the same id (PendingEnd::Unsubscribe).
    let effects = h.feed(upsert_event(
        INDEX_SUB,
        3,
        open_items_record(3, TERM_A, split_root(TERM_A, TERM_C)),
    ));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Unsubscribe(id) if *id == reused_id))
    );
    assert!(has_terminal_topic(
        &h.subscribe_with(&effects, reused_id),
        TERM_C
    ));

    h.feed(ClientEvent::TerminalOutput {
        subscription_id: reused_id,
        bytes: b"STALE_A".to_vec(),
    });
    assert!(!h.screen().contains("STALE_A"));

    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: reused_id,
        error: refused("refused A"),
    });
    assert!(h.screen().contains("refused A"));

    h.feed(ClientEvent::TerminalAttached {
        subscription_id: reused_id,
        size: split_size(),
        snapshot: b"STALE_B".to_vec(),
    });
    assert!(!h.screen().contains("STALE_B"));
    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: reused_id,
        error: refused("refused B"),
    });
    assert!(!h.screen().contains("refused B"));

    h.feed(ClientEvent::Unsubscribed {
        subscription_id: reused_id,
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: reused_id,
        size: split_size(),
        snapshot: b"FRESH_C".to_vec(),
    });
    let screen = h.screen();
    assert!(screen.contains("refused A"), "{screen}");
    assert!(screen.contains("FRESH_C"), "{screen}");
}

#[test]
fn retired_terminal_that_retries_before_subscribe_failed_keeps_new_subscription() {
    let mut h = Harness::new();
    let effects = h.seed_index(base_records(TERM_A, json!({ "pane": TERM_A })));
    let reused_id = terminal_sub(&h.subscribe_auto(&effects), TERM_A);
    h.prefix('2');

    let effects = h.feed(upsert_event(
        INDEX_SUB,
        2,
        open_items_record(2, TERM_A, split_root(TERM_A, TERM_B)),
    ));
    h.subscribe_with(&effects, reused_id);

    let effects = h.feed(upsert_event(
        INDEX_SUB,
        3,
        IndexRecord {
            kind: "terminal".to_owned(),
            key: TERM_A.to_owned(),
            value: serde_json::to_value(record(TERM_A)).unwrap(),
        },
    ));
    let new_a_id = 9;
    assert!(has_terminal_topic(
        &h.subscribe_with(&effects, new_a_id),
        TERM_A
    ));

    h.feed(ClientEvent::SubscribeFailed {
        subscription_id: reused_id,
        error: refused("old refusal"),
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: new_a_id,
        size: split_size(),
        snapshot: b"RETRIED_A".to_vec(),
    });
    h.feed(ClientEvent::TerminalAttached {
        subscription_id: reused_id,
        size: split_size(),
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
    h.seed_index(base_records(TERM_A, json!({ "pane": PANE })));
    assert!(h.screen().contains("Fix the build"));

    let wrong_id = INDEX_SUB + 99;
    h.feed(ClientEvent::EnvironmentIndexSnapshot {
        subscription_id: wrong_id,
        cursor: cursor(2),
        records: index_with_single_thread("wrong_thread", "WRONG SNAPSHOT"),
    });
    h.feed(upsert_event(
        wrong_id,
        3,
        thread_record("wrong_change", "WRONG CHANGE", "2026-12-24T12:00:00.000Z"),
    ));
    let screen = h.screen();
    assert!(screen.contains("Fix the build"), "{screen}");
    assert!(!screen.contains("WRONG SNAPSHOT"), "{screen}");
    assert!(!screen.contains("WRONG CHANGE"), "{screen}");
}
