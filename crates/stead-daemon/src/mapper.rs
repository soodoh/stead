//! The Harness event mapper: M1 [`Event`]s in, Thread log entries out.
//!
//! It is pure apart from logging what it doesn't recognize. Everything it remembers between
//! events is in [`MappingState`], which serializes, so the ingest transaction can commit it
//! with the entries it produced, the adapter's state and the spool cursor. The entries have
//! no seq or timestamp: the ingest transaction assigns both.
//!
//! The requests that send and interrupt change the state too, through
//! [`MappingState::user_message_accepted`] and [`MappingState::user_interrupted`]. A copy held
//! across transactions would overwrite what they saved.
//!
//! [`process_ended`] settles what the Harness leaves open when its process ends.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use stead_harness::{
    Anchor, Attachment, Capabilities, Command, CommandId, ContentBlock, Event, EventKind,
    MessageId, NativeSessionId, NoticeLevel, ReasoningId, SessionEvent, SubagentScope, SwitchCause,
    ToolCallId, ToolCallStatus, ToolKind, TurnCause, TurnOutcome,
};
use stead_protocol::thread_log::limit::{TextBudget, cut_new_item};
use stead_protocol::thread_log::{
    self as log, EntryBody, HarnessAnchor, InterruptReason, Item, ItemId, ItemKind, ItemStatus,
    Origin, Patch, SubagentId, TurnId,
};
use stead_protocol::{Timestamp, Ulid};

/// What the mapper remembers about one Thread between events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MappingState {
    /// The index of the Thread's current Harness session, which every new item is stamped
    /// with.
    session_index: u32,
    /// The running Turn.
    turn_id: Option<TurnId>,
    /// The Subagent id given to each of the Harness's scope ids.
    scopes: BTreeMap<SubagentScope, SubagentId>,
    /// The assistant messages still streaming.
    messages: BTreeMap<MessageId, OpenText>,
    /// The reasoning blocks still streaming.
    reasoning: BTreeMap<ReasoningId, OpenText>,
    /// The `user_message` items Steady wrote whose echo hasn't arrived, by the command that
    /// sends each.
    accepted: BTreeMap<CommandId, ItemId>,
    /// The unscoped `user_message` items the Harness has echoed whose Turn hasn't started.
    echoed: Vec<ItemId>,
    /// Whether a message has been accepted, or echoed between Turns, since the last Turn
    /// started, so a Turn is due.
    turn_due: bool,
    /// Whether the user has asked to interrupt a Turn that is running or due.
    interrupt_requested: bool,
    /// The tool calls still running.
    tool_calls: BTreeMap<ToolCallId, OpenToolCall>,
    /// How many events the adapter didn't recognize.
    unrecognized: u64,
}

/// An assistant message or reasoning block that hasn't finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OpenText {
    item_id: ItemId,
    /// Whether the item was created with an anchor. A Harness may only know a streamed
    /// block's anchor once the block finishes.
    anchored: bool,
    /// How much more text fits in the item. Without one, as an older Steady left it, the item
    /// counts as empty.
    #[serde(default)]
    budget: TextBudget,
}

/// A tool call that hasn't finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OpenToolCall {
    item_id: ItemId,
    /// Whether any output has streamed in.
    has_output: bool,
    /// How much more output fits in the item, as in [`OpenText::budget`].
    #[serde(default)]
    budget: TextBudget,
}

impl OpenText {
    /// The change to the item that appends `text`, unless it has been cut short already.
    fn append(&mut self, text: &str) -> Option<EntryBody> {
        let text = self.budget.take(text)?.into_owned();
        Some(EntryBody::Patch {
            item_id: self.item_id.clone(),
            patch: Patch::AppendText { text },
        })
    }
}

impl OpenToolCall {
    /// The change to the item that appends `output`, unless it has been cut short already.
    fn append(&mut self, output: &str) -> Option<EntryBody> {
        self.has_output |= !output.is_empty();
        let output = self.budget.take(output)?.into_owned();
        Some(EntryBody::Patch {
            item_id: self.item_id.clone(),
            patch: Patch::AppendOutput { output },
        })
    }
}

/// A Thread log entry that has no seq or timestamp yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MappedEntry {
    /// The Turn the entry belongs to, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// What the entry does.
    pub body: EntryBody,
}

/// What a Harness session reported about itself when it started, to record on the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionUpdate {
    /// The Harness's own id for the session.
    pub native_session_id: NativeSessionId,
    /// The Harness's version, if it reported one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    /// What the live session supports.
    pub capabilities: Capabilities,
}

/// What one event, or the end of the process, maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapped {
    /// The mapping state after it.
    pub state: MappingState,
    /// The entries to append to the Thread log, in order.
    pub entries: Vec<MappedEntry>,
    /// The change to the current Harness session's metadata, if any.
    pub session: Option<SessionUpdate>,
}

/// A Thread log entry from external catch-up, with the timestamp the Harness recorded or the
/// catch-up time when none was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalEntry {
    /// When the Harness recorded the event, or the catch-up time.
    pub timestamp: Timestamp,
    /// The Turn the entry belongs to, if any.
    pub turn_id: Option<TurnId>,
    /// What the entry does.
    pub body: EntryBody,
}

/// What a batch of external [`SessionEvent`]s maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalMapped {
    /// The mapping state after the batch.
    pub state: MappingState,
    /// The entries to append to the Thread log, in order. Empty when the events produced no
    /// log items.
    pub entries: Vec<ExternalEntry>,
    /// The anchor of the last unscoped event in the batch, if any.
    pub last_anchor: Option<Anchor>,
}

impl MappingState {
    /// The state of a Thread whose current Harness session has this index and has sent
    /// nothing yet.
    pub fn new(session_index: u32) -> Self {
        Self {
            session_index,
            ..Self::default()
        }
    }

    /// The index of the Harness session it is for.
    pub fn session_index(&self) -> u32 {
        self.session_index
    }

    /// The `user_message` items whose echo hasn't arrived.
    pub fn accepted_items(&self) -> impl Iterator<Item = &ItemId> {
        self.accepted.values()
    }

    /// The state for the Thread's next Harness session, once the process of this one has ended.
    /// The messages that still wait go to that session.
    pub fn into_next_session(self) -> Self {
        Self {
            session_index: self.session_index + 1,
            accepted: self.accepted,
            turn_due: self.turn_due,
            interrupt_requested: self.interrupt_requested,
            ..Self::default()
        }
    }

    /// Whether nothing is left to come of what the Harness was given: no Turn runs, and every
    /// message without one is still `waiting` to be given to it.
    pub fn is_between_turns(&self, waiting: &[Command]) -> bool {
        let is_waiting = |id: &CommandId| waiting.iter().any(|command| command.id == *id);
        self.turn_id.is_none() && self.echoed.is_empty() && self.accepted.keys().all(is_waiting)
    }

    /// How many of the Harness's messages the adapter didn't recognize.
    pub fn unrecognized_count(&self) -> u64 {
        self.unrecognized
    }

    /// Records that Steady accepted a message, wrote its `user_message` item and will send
    /// it with this command, so that the Harness's echo anchors that item and gives it its
    /// Turn. Until then the message waits, over as many processes as it is kept for.
    pub fn user_message_accepted(&mut self, command_id: CommandId, item_id: ItemId) {
        self.turn_due = true;
        self.accepted.insert(command_id, item_id);
    }

    /// Records that the user asked to interrupt the Turn, so that the Harness reporting it
    /// interrupted gives the reason `user`. With no Turn running or due, there is nothing to
    /// interrupt and nothing is recorded.
    pub fn user_interrupted(&mut self) {
        self.interrupt_requested |= self.turn_id.is_some() || self.is_turn_due();
    }

    /// Whether a Turn is running.
    pub fn is_in_turn(&self) -> bool {
        self.turn_id.is_some()
    }

    /// Whether a Turn is running, or an unscoped message has no Turn yet.
    pub fn is_working(&self) -> bool {
        self.turn_id.is_some() || self.is_message_waiting()
    }

    /// Whether a message still has a Turn to come.
    fn is_turn_due(&self) -> bool {
        self.turn_due || self.is_message_waiting()
    }

    /// Whether an unscoped message has no Turn yet, which the Thread log shows too.
    fn is_message_waiting(&self) -> bool {
        !self.accepted.is_empty() || !self.echoed.is_empty()
    }
}

/// Maps one Harness event. `new_id` supplies the Turn, item and Subagent ids Steady assigns.
pub fn map_event(state: MappingState, event: &Event, new_id: impl FnMut() -> Ulid) -> Mapped {
    let mut mapper = Mapper {
        state,
        event,
        origin: Origin::Live,
        new_id,
        entries: Vec::new(),
        session: None,
    };
    mapper.map();
    Mapped {
        state: mapper.state,
        entries: mapper.entries,
        session: mapper.session,
    }
}

/// Maps a batch of Harness events read from storage during external catch-up.
///
/// The Thread must be between Turns. Every created item gets [`Origin::External`], preceded by
/// one [`ItemKind::ExternalCatchUp`] divider item (with [`Origin::Live`]) if the batch produces
/// any log entries. Pending accepted messages and interrupt state on `state` are left untouched,
/// any `TurnFinished` arriving while no Turn is open is dropped, a `UserMessage` or assistant
/// activity without `TurnStarted` opens a Turn, `SessionSwitched` is ignored, and any Turn or
/// item left open at the end of the batch is settled so the Thread never stays working.
pub fn map_external_events(
    mut state: MappingState,
    events: &[SessionEvent],
    fallback_time: Timestamp,
    mut new_id: impl FnMut() -> Ulid,
) -> ExternalMapped {
    let marker_id = ItemId::new(new_id().to_string());
    let mut ext_state = MappingState {
        session_index: state.session_index,
        scopes: std::mem::take(&mut state.scopes),
        unrecognized: state.unrecognized,
        ..MappingState::default()
    };
    let mut entries = Vec::new();
    let mut last_anchor = None;

    for session_event in events {
        let event = &session_event.event;
        if event.scope.is_none()
            && let Some(anchor) = &event.anchor
        {
            last_anchor = Some(anchor.clone());
        }
        let timestamp = session_event
            .timestamp
            .and_then(|ts| Timestamp::from_unix_millis(ts.unix_millis()))
            .unwrap_or(fallback_time);
        let mut mapper = Mapper {
            state: ext_state,
            event,
            origin: Origin::External,
            new_id: &mut new_id,
            entries: Vec::new(),
            session: None,
        };
        mapper.map_external();
        ext_state = mapper.state;
        entries.extend(mapper.entries.into_iter().map(|entry| ExternalEntry {
            timestamp,
            turn_id: entry.turn_id,
            body: entry.body,
        }));
    }

    if ext_state.turn_id.is_some()
        || !ext_state.messages.is_empty()
        || !ext_state.reasoning.is_empty()
        || !ext_state.tool_calls.is_empty()
    {
        let dummy = Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        });
        let mut mapper = Mapper {
            state: ext_state,
            event: &dummy,
            origin: Origin::External,
            new_id: &mut new_id,
            entries: Vec::new(),
            session: None,
        };
        mapper.close_open_items();
        if mapper.state.turn_id.is_some() {
            mapper.finish_turn(log::TurnOutcome::Failed);
        }
        ext_state = mapper.state;
        entries.extend(mapper.entries.into_iter().map(|entry| ExternalEntry {
            timestamp: fallback_time,
            turn_id: entry.turn_id,
            body: entry.body,
        }));
    }

    if !entries.is_empty() {
        let marker = Item {
            id: marker_id,
            turn_id: None,
            scope: None,
            session_index: state.session_index,
            anchor: None,
            origin: Origin::Live,
            rewound_by: None,
            resolution: None,
            kind: ItemKind::ExternalCatchUp,
        };
        entries.insert(
            0,
            ExternalEntry {
                timestamp: fallback_time,
                turn_id: None,
                body: EntryBody::Create { item: marker },
            },
        );
    }

    state.scopes = ext_state.scopes;
    state.unrecognized = ext_state.unrecognized;
    ExternalMapped {
        state,
        entries,
        last_anchor,
    }
}

/// Maps the end of the Harness's process, after everything it reported. It finishes what is
/// still open, with `outcome` for a running Turn.
///
/// `kept` are the commands the next process will be sent. An accepted message that isn't one
/// of them, or one echoed since the last Turn, gets no Turn from the Harness any more. So all
/// of these get one here, which names each of them and ends at once with the same outcome. A
/// message that is kept gets no entry. `problem` says why there was no process at all, and the
/// Thread log tells the user.
pub fn process_ended(
    state: MappingState,
    outcome: log::TurnOutcome,
    kept: &BTreeSet<CommandId>,
    problem: Option<&str>,
    new_id: impl FnMut() -> Ulid,
) -> Mapped {
    let mut mapper = Mapper {
        state,
        // The Turn boundaries it writes are the Thread's own, with no scope or anchor.
        event: &Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }),
        origin: Origin::Live,
        new_id,
        entries: Vec::new(),
        session: None,
    };
    mapper.end_process(outcome, kept, problem);
    Mapped {
        state: mapper.state,
        entries: mapper.entries,
        session: None,
    }
}

/// The mapping of one event while it is being built.
struct Mapper<'a, F> {
    state: MappingState,
    event: &'a Event,
    origin: Origin,
    new_id: F,
    entries: Vec<MappedEntry>,
    session: Option<SessionUpdate>,
}

impl<F: FnMut() -> Ulid> Mapper<'_, F> {
    fn map(&mut self) {
        match &self.event.kind {
            EventKind::SessionStarted {
                session_id,
                harness_version,
                capabilities,
            } => {
                self.session = Some(SessionUpdate {
                    native_session_id: session_id.clone(),
                    harness_version: harness_version.clone(),
                    capabilities: capabilities.clone(),
                });
            }
            EventKind::TurnStarted { .. } => self.start_turn(),
            EventKind::TurnFinished { outcome } => {
                let outcome = self.outcome(outcome);
                // A request this Turn didn't use may still stop the one that is due.
                if matches!(outcome, log::TurnOutcome::Interrupted { .. })
                    || !self.state.is_turn_due()
                {
                    self.state.interrupt_requested = false;
                }
                self.finish_turn(outcome);
            }
            EventKind::UserMessage {
                command_id,
                content,
            } => self.user_message(command_id.as_ref(), content),
            EventKind::AssistantMessageStarted { message_id } => {
                let open = self.open_text(ItemKind::AssistantMessage {
                    text: String::new(),
                });
                self.state.messages.insert(message_id.clone(), open);
            }
            EventKind::AssistantTextDelta { message_id, delta } => {
                let open = self.state.messages.get_mut(message_id);
                let patch = open.and_then(|open| open.append(delta));
                self.push_if_any(patch);
            }
            EventKind::AssistantMessageFinished { message_id } => {
                let open = self.state.messages.remove(message_id);
                self.finish_text(open);
            }
            EventKind::ReasoningStarted { reasoning_id } => {
                let open = self.open_text(ItemKind::Reasoning {
                    text: String::new(),
                });
                self.state.reasoning.insert(reasoning_id.clone(), open);
            }
            EventKind::ReasoningDelta {
                reasoning_id,
                delta,
            } => {
                let open = self.state.reasoning.get_mut(reasoning_id);
                let patch = open.and_then(|open| open.append(delta));
                self.push_if_any(patch);
            }
            EventKind::ReasoningFinished { reasoning_id } => {
                let open = self.state.reasoning.remove(reasoning_id);
                self.finish_text(open);
            }
            EventKind::ToolCallStarted {
                call_id,
                tool_name,
                tool_kind,
                input,
                title,
            } => {
                let (item_id, budget) = self.create_open(ItemKind::ToolCall {
                    call_id: log::ToolCallId::new(call_id.as_str()),
                    tool_name: tool_name.clone(),
                    tool_kind: log_tool_kind(*tool_kind),
                    input: input.clone(),
                    title: title.clone(),
                    output: String::new(),
                    status: ItemStatus::InProgress,
                });
                let open = OpenToolCall {
                    item_id,
                    has_output: false,
                    budget,
                };
                self.state.tool_calls.insert(call_id.clone(), open);
            }
            EventKind::ToolOutputDelta { call_id, delta } => {
                let open = self.state.tool_calls.get_mut(call_id);
                let patch = open.and_then(|open| open.append(delta));
                self.push_if_any(patch);
            }
            EventKind::ToolCallFinished {
                call_id,
                status,
                result,
            } => {
                if let Some(mut open) = self.state.tool_calls.remove(call_id) {
                    // The log keeps a call's result as its output, which streaming has
                    // already filled.
                    if !open.has_output
                        && let Some(result) = result
                        && !result.is_null()
                    {
                        let patch = match result {
                            Value::String(text) => open.append(text),
                            other => open.append(&other.to_string()),
                        };
                        self.push_if_any(patch);
                    } else if let Some(result) = result
                        && *status != ToolCallStatus::Completed
                    {
                        // It may say why the call failed, which the streamed output may not.
                        tracing::debug!(%result, "left a failed tool call's result out of the log");
                    }
                    let status = match status {
                        ToolCallStatus::Completed => ItemStatus::Completed,
                        _ => ItemStatus::Failed,
                    };
                    self.complete(open.item_id, status);
                }
            }
            EventKind::Notice { level, text } => {
                self.create(ItemKind::Notice {
                    level: log_notice_level(*level),
                    text: text.clone(),
                });
            }
            // The session a Fork starts in is the one the Thread has already.
            EventKind::SessionSwitched {
                cause: SwitchCause::Fork,
                ..
            } => {}
            EventKind::SessionSwitched { .. } => self.state.session_index += 1,
            EventKind::Unrecognized { wire_type, raw } => {
                self.state.unrecognized += 1;
                tracing::warn!(?wire_type, "unrecognized Harness message");
                tracing::debug!(%raw, "the unrecognized Harness message");
            }
            // Expected in every session, but nothing keeps them yet.
            kind @ (EventKind::ModeChanged { .. }
            | EventKind::ModelChanged { .. }
            | EventKind::CommandsChanged { .. }
            | EventKind::BackgroundWorkChanged { .. }
            | EventKind::ContextUsage { .. }
            | EventKind::TurnUsage { .. }) => {
                tracing::debug!(?kind, "left out a change to the Harness session");
            }
            kind => {
                tracing::warn!("a Harness event with no mapping");
                tracing::debug!(?kind, "the Harness event with no mapping");
            }
        }
    }

    fn map_external(&mut self) {
        match &self.event.kind {
            // Never change session metadata or follow a session switch from external storage.
            EventKind::SessionStarted { .. } | EventKind::SessionSwitched { .. } => {}
            EventKind::TurnStarted { .. } => {
                if self.state.turn_id.is_some() {
                    self.close_open_items();
                    self.finish_synthetic_turn(log::TurnOutcome::Failed);
                }
                self.start_turn();
            }
            EventKind::TurnFinished { outcome } => {
                if self.state.turn_id.is_none() {
                    return;
                }
                self.close_open_items();
                let outcome = match outcome {
                    TurnOutcome::Completed => log::TurnOutcome::Completed,
                    _ => log::TurnOutcome::Failed,
                };
                self.finish_turn(outcome);
            }
            EventKind::UserMessage { content, .. } => {
                if self.event.scope.is_none() && self.state.turn_id.is_none() {
                    self.start_turn();
                }
                self.user_message(None, content);
            }
            EventKind::AssistantMessageStarted { .. }
            | EventKind::ReasoningStarted { .. }
            | EventKind::ToolCallStarted { .. } => {
                if self.event.scope.is_none() && self.state.turn_id.is_none() {
                    self.start_turn();
                }
                self.map();
            }
            _ => self.map(),
        }
    }

    fn close_open_items(&mut self) {
        let messages = std::mem::take(&mut self.state.messages).into_values();
        let reasoning = std::mem::take(&mut self.state.reasoning).into_values();
        for open in messages.chain(reasoning) {
            self.complete(open.item_id, ItemStatus::Completed);
        }
        for open in std::mem::take(&mut self.state.tool_calls).into_values() {
            self.complete(open.item_id, ItemStatus::Failed);
        }
    }

    fn start_turn(&mut self) {
        self.state.turn_due = false;
        self.state.turn_id = Some(TurnId::new(self.id()));
        self.create(ItemKind::TurnStarted);
        for item_id in std::mem::take(&mut self.state.echoed) {
            self.set_turn(item_id);
        }
    }

    fn finish_turn(&mut self, outcome: log::TurnOutcome) {
        self.create(ItemKind::TurnFinished { outcome });
        self.state.turn_id = None;
    }

    /// Closes an unclosed Turn with no scope or anchor so an incoming event's anchor isn't
    /// stamped onto the previous Turn's synthetic end.
    fn finish_synthetic_turn(&mut self, outcome: log::TurnOutcome) {
        let item = Item {
            id: ItemId::new(self.id()),
            turn_id: None,
            scope: None,
            session_index: self.state.session_index,
            anchor: None,
            origin: self.origin,
            rewound_by: None,
            resolution: None,
            kind: ItemKind::TurnFinished { outcome },
        };
        let (item, _) = cut_new_item(item);
        self.push(EntryBody::Create { item });
        self.state.turn_id = None;
    }

    fn end_process(
        &mut self,
        outcome: log::TurnOutcome,
        kept: &BTreeSet<CommandId>,
        problem: Option<&str>,
    ) {
        self.close_open_items();
        if self.state.turn_id.is_some() {
            self.finish_turn(outcome);
        }
        let (waiting, dropped): (BTreeMap<_, _>, BTreeMap<_, _>) =
            std::mem::take(&mut self.state.accepted)
                .into_iter()
                .partition(|(id, _)| kept.contains(id));
        self.state.accepted = waiting;
        // The dropped messages get their Turn as if the Harness had echoed them.
        self.state.echoed.extend(dropped.into_values());
        let has_failed = !self.state.echoed.is_empty();
        if has_failed {
            self.start_turn();
        }
        if let Some(problem) = problem {
            self.create(ItemKind::Notice {
                level: log::NoticeLevel::Error,
                text: problem.to_owned(),
            });
        }
        if has_failed {
            self.finish_turn(outcome);
        }
        self.state.turn_due = !self.state.accepted.is_empty();
        self.state.interrupt_requested &= self.state.turn_due;
    }

    /// The Thread log's form of how a Turn ended.
    fn outcome(&self, outcome: &TurnOutcome) -> log::TurnOutcome {
        match outcome {
            TurnOutcome::Completed => log::TurnOutcome::Completed,
            TurnOutcome::Interrupted if self.state.interrupt_requested => {
                log::TurnOutcome::Interrupted {
                    reason: InterruptReason::User,
                }
            }
            // The log has no reason for an interruption nobody asked for, so it is an error.
            outcome => {
                tracing::warn!(?outcome, "the Turn failed");
                log::TurnOutcome::Failed
            }
        }
    }

    /// Anchors the item Steady wrote for this message, or writes one if it wrote none. The
    /// message's Turn is the running one, or else the next.
    fn user_message(&mut self, command_id: Option<&CommandId>, content: &[ContentBlock]) {
        if let Some(item_id) = command_id.and_then(|id| self.state.accepted.remove(id)) {
            // Echoed between Turns, the message is about to get its own.
            self.state.turn_due |= self.state.turn_id.is_none();
            self.anchor(item_id.clone());
            if self.state.turn_id.is_some() {
                self.set_turn(item_id);
            } else {
                self.state.echoed.push(item_id);
            }
            return;
        }
        let mut texts = Vec::new();
        let mut attachments = Vec::new();
        for block in content {
            match block {
                ContentBlock::Text { text } => texts.push(text.as_str()),
                ContentBlock::Attachment {
                    attachment: Attachment::Path { path, .. },
                } => attachments.push(log::Attachment::Path {
                    path: path.to_string_lossy().into_owned(),
                }),
                // Inline content would have to be stored before the log could refer to it.
                _ => tracing::warn!("left a block out of an echoed user message"),
            }
        }
        let item_id = self.create(ItemKind::UserMessage {
            text: texts.join("\n"),
            attachments,
        });
        // A Subagent's message doesn't start the Thread's Turn.
        if self.state.turn_id.is_none() && self.event.scope.is_none() {
            self.state.echoed.push(item_id);
        }
    }

    fn id(&mut self) -> String {
        (self.new_id)().to_string()
    }

    /// Adds a new item of this kind, in the event's scope and with its anchor.
    fn create(&mut self, kind: ItemKind) -> ItemId {
        self.create_open(kind).0
    }

    /// Does what [`create`](Self::create) does, for an item that text will stream into, and
    /// returns how much of it fits.
    fn create_open(&mut self, kind: ItemKind) -> (ItemId, TextBudget) {
        let scope = self.event.scope.as_ref().map(|scope| self.subagent(scope));
        let item_id = ItemId::new(self.id());
        let item = Item {
            id: item_id.clone(),
            turn_id: None,
            scope,
            session_index: self.state.session_index,
            anchor: self.event.anchor.as_ref().map(harness_anchor),
            origin: self.origin,
            rewound_by: None,
            resolution: None,
            kind,
        };
        let (item, budget) = cut_new_item(item);
        self.push(EntryBody::Create { item });
        (item_id, budget)
    }

    fn patch(&mut self, item_id: ItemId, patch: Patch) {
        self.push(EntryBody::Patch { item_id, patch });
    }

    /// Adds a new item whose text will stream in.
    fn open_text(&mut self, kind: ItemKind) -> OpenText {
        let (item_id, budget) = self.create_open(kind);
        OpenText {
            item_id,
            anchored: self.event.anchor.is_some(),
            budget,
        }
    }

    /// Completes an item whose text streamed in, if it is still open, and anchors it if it
    /// has no anchor yet.
    fn finish_text(&mut self, open: Option<OpenText>) {
        let Some(open) = open else { return };
        if !open.anchored {
            self.anchor(open.item_id.clone());
        }
        self.complete(open.item_id, ItemStatus::Completed);
    }

    /// Copies the event's anchor, if it has one, onto an existing item.
    fn anchor(&mut self, item_id: ItemId) {
        if let Some(anchor) = &self.event.anchor {
            let anchor = harness_anchor(anchor);
            self.patch(item_id, Patch::SetAnchor { anchor });
        }
    }

    /// Records that the running Turn takes a message.
    fn set_turn(&mut self, item_id: ItemId) {
        if let Some(turn_id) = self.state.turn_id.clone() {
            self.patch(item_id, Patch::SetTurn { turn_id });
        }
    }

    fn complete(&mut self, item_id: ItemId, status: ItemStatus) {
        self.patch(item_id, Patch::SetStatus { status });
    }

    /// Adds the entry for a change, if there is one.
    fn push_if_any(&mut self, body: Option<EntryBody>) {
        if let Some(body) = body {
            self.push(body);
        }
    }

    fn push(&mut self, body: EntryBody) {
        self.entries.push(MappedEntry {
            turn_id: self.state.turn_id.clone(),
            body,
        });
    }

    /// The Subagent id of a Harness scope, assigned when the scope is first seen.
    fn subagent(&mut self, scope: &SubagentScope) -> SubagentId {
        if let Some(id) = self.state.scopes.get(scope) {
            return id.clone();
        }
        let id = SubagentId::new(self.id());
        self.state.scopes.insert(scope.clone(), id.clone());
        id
    }
}

fn log_tool_kind(kind: ToolKind) -> log::ToolKind {
    match kind {
        ToolKind::Command => log::ToolKind::Command,
        ToolKind::Edit => log::ToolKind::Edit,
        ToolKind::Read => log::ToolKind::Read,
        ToolKind::Search => log::ToolKind::Search,
        ToolKind::Mcp => log::ToolKind::Mcp,
        ToolKind::Other => log::ToolKind::Other,
    }
}

fn log_notice_level(level: NoticeLevel) -> log::NoticeLevel {
    match level {
        NoticeLevel::Info => log::NoticeLevel::Info,
        NoticeLevel::Error => log::NoticeLevel::Error,
        _ => log::NoticeLevel::Warning,
    }
}

fn harness_anchor(anchor: &Anchor) -> HarnessAnchor {
    HarnessAnchor::new(anchor.value.clone())
}
