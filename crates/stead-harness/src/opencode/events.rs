//! opencode's messages as Harness events.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::Value;

use super::database::{Assistant, Body, Message, Part, Session, Shell, Tool, ToolState, V1End};
use crate::command::ContentBlock;
use crate::event::{
    Anchor, Event, EventKind, MessageId, ReasoningId, SubagentOutcome, SubagentScope, ToolCallId,
    ToolCallStatus, ToolKind, TurnCause, TurnOutcome,
};
use crate::reader::SessionEvent;
use crate::time::Timestamp;

/// A session and its messages.
pub(super) struct SessionMessages<'a> {
    pub(super) session: &'a Session,
    pub(super) messages: Vec<Message>,
    /// Whether opencode is still adding to it.
    pub(super) being_written: bool,
    /// For a fork, the place its copies end at or before.
    pub(super) copied_through: Option<i64>,
}

/// The events of one message.
pub(super) struct Record {
    pub(super) message_id: String,
    pub(super) session_id: String,
    pub(super) seq: i64,
    created: i64,
    pub(super) events: Vec<SessionEvent>,
}

/// Looks back from the end of `messages` for the last step or end of a run, which it gives with its
/// index, and for when the last of the prompts and reports after that was made.
fn look_back(messages: &[Message]) -> (Option<(usize, &Body)>, Option<i64>) {
    let mut waiting = None;
    for (index, message) in messages.iter().enumerate().rev() {
        match turn_part(message) {
            Some(body) if awaits_answer(body) => {
                waiting = waiting.max(Some(message.created));
            }
            Some(body) => return (Some((index, body)), waiting),
            None => {}
        }
    }
    (None, waiting)
}

/// Whether a message is a written non-overflow automatic compaction summary.
fn is_non_overflow_auto(body: &Body) -> bool {
    matches!(
        body,
        Body::SummaryInRun {
            non_overflow_auto: true,
            ..
        }
    )
}

/// Whether messages that hold no end-of-Turn marker end in the middle of a Turn.
pub(super) fn awaits_more(messages: &[Message]) -> bool {
    let (last, waiting) = look_back(messages);
    match last {
        Some((index, Body::Assistant(step))) => match stopped_at(step) {
            // What was sent before a step stopped opencode counts as unanswered until a step
            // follows it.
            Some(end) => waiting.is_some_and(|at| at >= end),
            None => {
                !is_answer(step)
                    || waiting.is_some()
                    || is_live_answer(step)
                        && messages[index + 1..]
                            .iter()
                            .any(|message| is_non_overflow_auto(&message.body))
            }
        },
        // Its run ended here, or at a compaction it did next, so only what came after it still
        // waits.
        Some((_, Body::CompactionEnd { .. })) | None => waiting.is_some(),
        Some(_) => true,
    }
}

/// What the Turn that runs when opencode does a compaction has got.
#[derive(Clone, Copy)]
pub(super) enum OpenTurn {
    /// An answer, which the run goes on from to the compaction, as a prompt joined it.
    Answered,
    /// No answer yet. `completes` says that a compaction which writes its summary completes the
    /// Turn: the run had not stopped, and no prompt or report came once its step (or an earlier
    /// summary) ended.
    Unanswered { completes: bool },
}

/// The Turn that the run of a compaction asked for at `asked_at` had going, if it had one, going
/// by the `messages` before its summary step, which the run took on the message `parent`. It did if
/// the run had not stopped (a step that called a tool with none turned down, or an overflowed step
/// whose compaction wrote its summary, even when the compaction was asked for after that step or
/// summary ended), if the run took the request while it was still going, or if a prompt or report
/// was left unanswered. Not one left by a run that was over when the compaction was asked for, nor
/// one sent during a step that failed or whose call the user turned down, as that ended its run,
/// unless that prompt or report is the `parent`: it then started this run.
pub(super) fn open_turn_at_compaction(
    messages: &[Message],
    asked_at: i64,
    parent: &str,
) -> Option<OpenTurn> {
    let unanswered = OpenTurn::Unanswered { completes: false };
    let (last, waiting) = look_back(messages);
    let Some((index, Body::Assistant(step))) = last else {
        return waiting.map(|_| unanswered);
    };
    // What the run did after the step, on its way to this compaction.
    let after = &messages[index + 1..];
    let overflowed = after
        .iter()
        .any(|message| matches!(message.body, Body::OverflowCompaction));
    // 2.x's import fills `time.completed` from `time_updated` even when 1.x recorded no end.
    let step_end = step
        .completed_at
        .filter(|_| !matches!(step.v1_end, Some(V1End::Unrecorded)));
    // A summary step after a prompt or report that came once the step had ended can be of the run
    // that one started, so it doesn't show that the step's run was still going.
    let mut continued_auto = false;
    let summarized = after
        .iter()
        .take_while(|message| {
            !(awaits_answer(&message.body) && step_end.is_some_and(|end| message.created >= end))
        })
        .filter_map(|message| match message.body {
            Body::SummaryInRun {
                ended_at,
                non_overflow_auto,
            } => {
                continued_auto |= non_overflow_auto;
                Some(ended_at)
            }
            _ => None,
        })
        .max();
    // When the run was last seen going: at the end of its step, or of a later summary step.
    let seen = step_end.map(|end| summarized.unwrap_or(end).max(end));
    let goes_on = step.goes_on_after_its_calls()
        || overflowed && step.ended_without_a_reason()
        || continued_auto && is_live_answer(step);
    if goes_on && let Some(seen) = seen {
        let completes = waiting.is_none_or(|sent| sent < seen);
        return Some(OpenTurn::Unanswered { completes });
    }
    let sent = waiting?;
    if is_answer(step) {
        if step_end.is_some_and(|end| sent >= end) {
            return Some(unanswered);
        }
        // A step that failed, or whose call the user turned down, ended its run.
        let ended_its_run = step.error.is_some() || step.turned_down_at.is_some();
        // So did one that recorded no end, as opencode died in it. A summary step taken after any
        // of these on a prompt or report is of a run that this one started, even if it is dated
        // before the step ended.
        let started_a_run = (ended_its_run || step_end.is_none())
            && after
                .iter()
                .any(|message| message.id == parent && awaits_answer(&message.body));
        if started_a_run {
            return Some(unanswered);
        }
        return (!ended_its_run).then_some(OpenTurn::Answered);
    }
    // The step stopped short of an answer. A prompt sent before its run was last seen was left
    // with it, unless the compaction was asked for while it still ran. One that recorded no end
    // was last seen when it was last written.
    let seen = seen.unwrap_or(messages[index].updated);
    (sent >= seen || asked_at < seen).then_some(unanswered)
}

/// When the last prompt among `messages` was sent.
pub(super) fn last_prompt(messages: &[Message]) -> Option<i64> {
    messages
        .iter()
        .filter(|message| is_prompt(&message.body))
        .map(|message| message.created)
        .max()
}

/// Whether the message counts as a prompt. A 1.x command that runs a Subagent does everywhere,
/// though it is told without a user message.
fn is_prompt(body: &Body) -> bool {
    matches!(body, Body::User(_) | Body::Subtask)
}

/// Whether a message is one that a run answers: a prompt or a report.
fn awaits_answer(body: &Body) -> bool {
    is_prompt(body) || matches!(body, Body::Report)
}

/// Whether a message is a prompt or a step of the answer to one.
fn is_in_turn(body: &Body) -> bool {
    is_prompt(body) || matches!(body, Body::Assistant(_))
}

/// The body of a message that belongs to a Turn, or says where one ends.
fn turn_part(message: &Message) -> Option<&Body> {
    let body = &message.body;
    let ends_a_run = matches!(body, Body::Idle(_) | Body::CompactionEnd { .. });
    (is_in_turn(body) || matches!(body, Body::Report) || ends_a_run).then_some(body)
}

/// Whether the model had nothing more to do after this step.
fn is_answer(step: &Assistant) -> bool {
    step.error.is_some()
        || step.turned_down_at.is_some()
        || step
            .finish
            .as_deref()
            .is_some_and(|finish| finish != "tool-calls")
}

/// Whether a step is an answer that did not end its run by failing, having a call turned down,
/// or being cut off.
fn is_live_answer(step: &Assistant) -> bool {
    is_answer(step) && step.error.is_none() && step.turned_down_at.is_none() && !step.cut_off
}

/// When a step that stopped opencode ended: one that failed, whose call the user turned down, or
/// that was cut off.
fn stopped_at(step: &Assistant) -> Option<i64> {
    step.completed_at
        .filter(|_| step.error.is_some() || step.turned_down_at.is_some() || step.cut_off)
}

/// Whether one of the reports that `later` starts with woke opencode after `step`, an answer.
fn is_woken<'a>(step: &Assistant, later: impl Iterator<Item = &'a Message>) -> bool {
    let Some(end) = step.completed_at else {
        return false;
    };
    let mut later = later.peekable();
    let mut reports = std::iter::from_fn(|| {
        let report = later.next_if(|next| matches!(next.body, Body::Report));
        report.map(|report| report.created)
    });
    if stopped_at(step).is_none() {
        // opencode goes on to answer a report that came during the step, and with it any after.
        return reports.next().is_some_and(|at| at >= end);
    }
    let reports: Vec<i64> = reports.collect();
    // A step that failed or was aborted ends its run, so a step right after the reports belongs
    // to a new one, even if they are dated before its end: 1.x frees its runner before an aborted
    // step records that end, and dates a report before the report joins or starts a run. A
    // rejected call without an error doesn't say as much, nor does a step that was cut off, as
    // 1.x may go on after either.
    reports.iter().any(|&at| at >= end)
        || !reports.is_empty()
            && step.error.is_some()
            && later
                .next()
                .is_some_and(|next| matches!(next.body, Body::Assistant(_)))
}

/// Whether no step follows a prompt sent at `sent`, which only joined the run of `stopped`, a step
/// that stopped opencode at `end`. `later` is what follows the prompt.
fn is_unanswered<'a>(
    stopped: &Assistant,
    end: i64,
    sent: i64,
    mut later: impl Iterator<Item = &'a Message>,
) -> bool {
    let is_step = |next: &Message| match next.body {
        Body::Assistant(_) => true,
        // A failed step ended its run, so a compaction after it is of one that the prompt started.
        Body::CompactionEnd { .. } => stopped.error.is_some(),
        _ => false,
    };
    let step_or_past = later.find(|next| is_step(next) || next.created >= end);
    sent < end && !step_or_past.is_some_and(is_step)
}

/// Whether `message` is a prompt, or a command that runs a Subagent, that 1.x got while it wrote
/// `step`, an answer. The same run goes on to it, unless the step failed or a call of it was
/// turned down. `has_later_step` is whether a step was made after `step`.
fn joins_run(message: &Message, step: &Assistant, has_later_step: bool) -> bool {
    message.by_v1
        && is_prompt(&message.body)
        && step.error.is_none()
        && step.turned_down_at.is_none()
        && match step.v1_end {
            Some(V1End::Recorded) => step.completed_at.is_some_and(|end| message.created < end),
            // A step can record why it finished before it records that it ended, which it does
            // before 1.x makes another step. With one after it, opencode died instead.
            Some(V1End::Unrecorded) => !has_later_step,
            None => false,
        }
}

/// How a Turn with no end-of-Turn marker ended, going by its last step.
fn outcome_of(step: Option<&Assistant>) -> TurnOutcome {
    let Some(step) = step else {
        return TurnOutcome::Interrupted;
    };
    match (&step.error, step.finish.as_deref()) {
        (Some(error), _) if !error.aborted => TurnOutcome::Failed {
            error: error.message.clone(),
        },
        (None, Some("stop" | "length")) if step.turned_down_at.is_none() => TurnOutcome::Completed,
        _ => TurnOutcome::Interrupted,
    }
}

/// When the next step (or compaction summary step) after the current message was created.
fn next_step_after(messages: &[Message]) -> Option<i64> {
    messages
        .iter()
        .find(|message| {
            matches!(
                message.body,
                Body::Assistant(_) | Body::CompactionEnd { .. }
            )
        })
        .map(|message| message.created)
}

/// Evidence of when 1.x was still working during an abandoned step.
#[derive(Clone, Copy, Default)]
struct LastActivity {
    /// Latest immutable timestamp (`time_created`, `step.completed_at`, or `SummaryInRun.ended_at`)
    /// of a message belonging to a running `task` call's Subagent tree, which fork, import and
    /// pruning never rewrite.
    immutable: Option<i64>,
    /// Latest mutable `time_updated` of the abandoned step itself or of an unfinished Subagent
    /// step, when not rewritten after its bounding message.
    updated: Option<i64>,
}

impl LastActivity {
    fn record_max(slot: &mut Option<i64>, at: i64) {
        *slot = Some(slot.map_or(at, |cur| cur.max(at)));
    }

    fn record_immutable(&mut self, at: i64) {
        Self::record_max(&mut self.immutable, at);
    }

    fn record_updated(&mut self, at: i64) {
        Self::record_max(&mut self.updated, at);
    }

    fn merge(&mut self, other: Self) {
        if let Some(at) = other.immutable {
            self.record_immutable(at);
        }
        if let Some(at) = other.updated {
            self.record_updated(at);
        }
    }

    /// Whether any recorded activity shows opencode was still working after `next`.
    fn after(self, next: &Message) -> bool {
        self.immutable.is_some_and(|at| next.created < at)
            || self
                .updated
                .is_some_and(|at| next.created.max(next.updated) < at)
    }
}

/// What `SubagentWalk::call_activity` has seen so far in one `task` call's run.
#[derive(Clone, Copy)]
enum RunPhase {
    /// Before the call's prompt or any step of its run.
    BeforePrompt,
    /// Inside the call's run.
    Running,
    /// After `Body::OverflowCompaction`, waiting for its `Body::SummaryInRun`.
    AfterOverflow,
    /// Immediately after an overflow compaction's `Body::SummaryInRun`, where 1.x may replay the
    /// call's prompt once instead of writing a synthetic continuation (`Body::Quiet`).
    ExpectReplay,
}

/// Traversal state for walking running, waited-for `task` calls in 1.x Subagent sessions.
struct SubagentWalk<'a> {
    messages: &'a BTreeMap<&'a str, &'a [Message]>,
    seen: BTreeSet<&'a str>,
}

impl<'a> SubagentWalk<'a> {
    fn new(root: &'a str, messages: &'a BTreeMap<&'a str, &'a [Message]>) -> Self {
        Self {
            messages,
            seen: BTreeSet::from([root]),
        }
    }

    /// Subagent work started by running, waited-for `task` calls in `parts`, bounded by
    /// `upper_bound`.
    fn parts_activity(&mut self, parts: &[Part], upper_bound: Option<i64>) -> LastActivity {
        let mut activity = LastActivity::default();
        for part in parts {
            let Part::Tool(tool) = part else {
                continue;
            };
            let Some(child) = tool.child.as_ref().filter(|child| child.waited_for) else {
                continue;
            };
            if !matches!(tool.state, ToolState::Open) {
                continue;
            }
            let Some(call_start) = tool.started else {
                continue;
            };
            let Some((&id, &messages)) = self.messages.get_key_value(child.id.as_str()) else {
                continue;
            };
            if !self.seen.insert(id) {
                continue;
            }
            let expected_prompt = tool.input["prompt"].as_str();
            activity.merge(self.call_activity(messages, call_start, expected_prompt, upper_bound));
            self.seen.remove(id);
        }
        activity
    }

    /// Work in one Subagent session that belongs to a single `task` call started at `call_start`,
    /// bounded by `upper_bound` (and any message in this session that starts another run).
    fn call_activity(
        &mut self,
        messages: &'a [Message],
        call_start: i64,
        expected_prompt: Option<&str>,
        upper_bound: Option<i64>,
    ) -> LastActivity {
        let start = messages.partition_point(|message| message.created < call_start);
        let mut end = messages.len();
        let mut bound = upper_bound;
        let mut phase = RunPhase::BeforePrompt;
        for (offset, message) in messages[start..].iter().enumerate() {
            if upper_bound.is_some_and(|at| message.created >= at) {
                end = start + offset;
                break;
            }
            match &message.body {
                Body::User(blocks)
                    if matches!(phase, RunPhase::BeforePrompt | RunPhase::ExpectReplay)
                        && expected_prompt.is_some_and(|prompt| {
                            blocks.iter().find_map(|block| match block {
                                ContentBlock::Text { text } => Some(text.as_str()),
                                _ => None,
                            }) == Some(prompt)
                        }) =>
                {
                    phase = RunPhase::Running;
                }
                Body::User(_)
                | Body::Subtask
                | Body::Shell(_)
                | Body::ManualCompaction
                | Body::CompactionEnd { .. } => {
                    end = start + offset;
                    bound = Some(bound.map_or(message.created, |cur| cur.min(message.created)));
                    break;
                }
                Body::Assistant(_) => {
                    phase = RunPhase::Running;
                }
                Body::OverflowCompaction => {
                    phase = RunPhase::AfterOverflow;
                }
                Body::SummaryInRun { .. } => {
                    phase = match phase {
                        RunPhase::AfterOverflow => RunPhase::ExpectReplay,
                        RunPhase::BeforePrompt => RunPhase::BeforePrompt,
                        RunPhase::Running | RunPhase::ExpectReplay => RunPhase::Running,
                    };
                }
                Body::Quiet => {
                    if matches!(phase, RunPhase::AfterOverflow | RunPhase::ExpectReplay) {
                        phase = RunPhase::Running;
                    }
                }
                Body::Report
                | Body::ModelSwitched { .. }
                | Body::Idle(_)
                | Body::Unknown { .. } => {}
            }
        }
        let run = &messages[start..end];
        let mut activity = LastActivity::default();
        for (index, message) in run.iter().enumerate() {
            let counts = matches!(
                message.body,
                Body::User(_)
                    | Body::Assistant(_)
                    | Body::OverflowCompaction
                    | Body::SummaryInRun { .. }
                    | Body::Report
            );
            if !counts {
                continue;
            }
            activity.record_immutable(message.created);
            match &message.body {
                Body::SummaryInRun { ended_at, .. } => {
                    activity.record_immutable(*ended_at);
                }
                Body::Assistant(step) => match step.completed_at {
                    Some(ended_at) => {
                        activity.record_immutable(ended_at);
                    }
                    None => {
                        let next_step = next_step_after(&run[index + 1..]);
                        let step_bound = match (bound, next_step) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        };
                        if step_bound.is_none_or(|at| message.updated <= at) {
                            activity.record_updated(message.updated);
                        }
                        activity.merge(self.parts_activity(&step.parts, step_bound));
                    }
                },
                _ => {}
            }
        }
        activity
    }
}

/// The Subagents that tool calls named, each with when the last such call showed it to be over.
type Called = BTreeMap<String, Option<i64>>;

/// The records a read of a session holds, in the order their messages were made: its own, and
/// its Subagents', which only tell that one started or finished. `nested` holds deeper 1.x
/// Subagents used to tell whether a running `task` call kept working. `prompted` is when the last
/// prompt in the session or one above it was sent.
pub(super) fn records<'a>(
    own: &'a SessionMessages<'a>,
    subagents: &'a [SessionMessages<'a>],
    nested: &'a BTreeMap<&'a str, Vec<Message>>,
    prompted: Option<i64>,
) -> Vec<Record> {
    let session = own.session;
    let scope = session
        .parent_id
        .is_some()
        .then(|| SubagentScope::new(&session.id));
    let subagent_messages: BTreeMap<&str, &[Message]> = if session.is_v1 && scope.is_none() {
        subagents
            .iter()
            .filter(|child| child.session.is_v1)
            .map(|child| (child.session.id.as_str(), child.messages.as_slice()))
            .chain(
                nested
                    .iter()
                    .map(|(&id, messages)| (id, messages.as_slice())),
            )
            .collect()
    } else {
        BTreeMap::new()
    };
    let empty_subagents = BTreeMap::new();
    let mut called = Called::new();
    let teller = Teller {
        source: own,
        telling: Telling::Read,
        scope: scope.clone(),
        children: subagents.iter().map(|child| child.session).collect(),
        subagent_messages: &subagent_messages,
        unstarted: false,
        may_go_on: own.being_written,
    };
    let mut told = vec![teller.tell(&mut called)];
    for source in subagents {
        let subagent = SubagentScope::new(&source.session.id);
        let teller = Teller {
            source,
            telling: Telling::Subagent {
                parent: scope.clone(),
                prompted,
                over: called.get(&source.session.id).copied().flatten(),
            },
            scope: Some(subagent.clone()),
            children: Vec::new(),
            subagent_messages: &empty_subagents,
            unstarted: !called.contains_key(&source.session.id),
            may_go_on: source.being_written,
        };
        let mut records = teller.tell(&mut called);
        for record in &mut records {
            record.events.retain(|told| {
                matches!(
                    &told.event.kind,
                    EventKind::SubagentStarted { subagent: of, .. }
                    | EventKind::SubagentFinished { subagent: of, .. } if *of == subagent
                )
            });
        }
        // Records left without events stay, so that reading on from them still works.
        told.push(records);
    }

    // Each session's messages stay in their own order.
    let mut records = Vec::new();
    while let Some(next) = told
        .iter_mut()
        .filter(|queue| !queue.is_empty())
        .min_by_key(|queue| queue[0].created)
    {
        records.extend(next.pop_front());
    }
    records
}

/// What a session's messages are told for.
enum Telling {
    /// A read of the session itself.
    Read,
    /// A read of the session that started it, whose events have the scope `parent`.
    Subagent {
        parent: Option<SubagentScope>,
        /// When the last prompt above it was sent.
        prompted: Option<i64>,
        /// When the last tool call that named it showed it to be over.
        over: Option<i64>,
    },
}

struct Teller<'a> {
    source: &'a SessionMessages<'a>,
    telling: Telling,
    /// The scope of its events: its own session id, if it is a Subagent's.
    scope: Option<SubagentScope>,
    children: Vec<&'a Session>,
    /// Messages of 1.x Subagents (direct and nested) for checking whether a killed `task` call
    /// kept working.
    subagent_messages: &'a BTreeMap<&'a str, &'a [Message]>,
    /// Whether it is a Subagent whose start no tool call told.
    unstarted: bool,
    /// Whether opencode can still go on with the messages being told: it is adding to the session,
    /// and no revert took back what followed them.
    may_go_on: bool,
}

/// The events of the message being told.
struct Told {
    anchor: Anchor,
    timestamp: Timestamp,
    scope: Option<SubagentScope>,
    events: Vec<SessionEvent>,
}

impl Told {
    fn push(&mut self, kind: EventKind) {
        self.push_in(self.scope.clone(), kind);
    }

    fn push_in(&mut self, scope: Option<SubagentScope>, kind: EventKind) {
        let mut event = Event::new(kind).with_anchor(self.anchor.clone());
        event.scope = scope;
        self.events.push(SessionEvent {
            timestamp: Some(self.timestamp),
            event,
        });
    }
}

impl Teller<'_> {
    fn tell(mut self, called: &mut Called) -> VecDeque<Record> {
        let mut records = VecDeque::new();
        // A revert ends the run it cuts short, so nothing after it says how that run went on.
        let source = self.source;
        for messages in source.messages.split_inclusive(|last| last.reverted_after) {
            let is_cut_short = messages.last().is_some_and(|last| last.reverted_after);
            self.may_go_on = source.being_written && !is_cut_short;
            self.tell_stretch(messages, called, &mut records);
        }
        records
    }

    /// Tells messages that no revert took anything back between.
    fn tell_stretch(
        &mut self,
        messages: &[Message],
        called: &mut Called,
        records: &mut VecDeque<Record>,
    ) {
        let mut open = false;
        // The running Turn's last step, when 1.x was last seen working in it (or a running
        // `task` call's Subagent tree), the last text it wrote, and whether a written non-overflow
        // automatic compaction kept the Turn open past an answer step.
        let mut last_step = None;
        let mut last_step_activity = LastActivity::default();
        let mut last_text = None;
        let mut continued_by_summary = false;
        for (index, message) in messages.iter().enumerate() {
            let mut told = Told {
                anchor: Anchor::opencode_message_id(&message.id),
                timestamp: Timestamp::from_unix_millis(message.created),
                scope: self.scope.clone(),
                events: Vec::new(),
            };
            if std::mem::take(&mut self.unstarted)
                && let Telling::Subagent { parent, .. } = &self.telling
            {
                let session = self.source.session;
                let kind = EventKind::SubagentStarted {
                    subagent: SubagentScope::new(&session.id),
                    call_id: None,
                    description: session.title.clone().unwrap_or_default(),
                    agent_type: None,
                    prompt: None,
                };
                told.push_in(parent.clone(), kind);
            }
            if is_in_turn(&message.body) && !open {
                open = true;
                last_step = None;
                last_step_activity = LastActivity::default();
                last_text = None;
                continued_by_summary = false;
                // A Subagent has no Turns.
                if self.scope.is_none() {
                    told.push(EventKind::TurnStarted {
                        cause: TurnCause::Message,
                    });
                }
            }
            // A compaction's summary step is one that opencode made too.
            let next_step = next_step_after(&messages[index + 1..]);
            let abandoned = matches!(&message.body, Body::Assistant(step)
                if self.is_abandoned(step, next_step));
            let mut ended = None;
            match &message.body {
                Body::User(content) => told.push(EventKind::UserMessage {
                    command_id: None,
                    content: content.clone(),
                }),
                Body::Assistant(step) => {
                    last_step = Some(step);
                    last_step_activity = LastActivity::default();
                    continued_by_summary = false;
                    if let Some(updated) = self.last_written(message, next_step) {
                        last_step_activity.record_updated(updated);
                    }
                    if self.source.session.is_v1 && self.is_abandoned(step, next_step) {
                        let mut walk =
                            SubagentWalk::new(&self.source.session.id, self.subagent_messages);
                        last_step_activity.merge(walk.parts_activity(&step.parts, next_step));
                    }
                    for (number, part) in step.parts.iter().enumerate() {
                        match part {
                            Part::Text(text) if !text.is_empty() => {
                                last_text = Some(text.clone());
                                let message_id = MessageId::new(&message.id);
                                told.push(EventKind::AssistantMessageStarted {
                                    message_id: message_id.clone(),
                                });
                                told.push(EventKind::AssistantTextDelta {
                                    message_id: message_id.clone(),
                                    delta: text.clone(),
                                });
                                told.push(EventKind::AssistantMessageFinished { message_id });
                            }
                            Part::Reasoning(text) if !text.is_empty() => {
                                let reasoning_id =
                                    ReasoningId::new(format!("{}:{number}", message.id));
                                told.push(EventKind::ReasoningStarted {
                                    reasoning_id: reasoning_id.clone(),
                                });
                                told.push(EventKind::ReasoningDelta {
                                    reasoning_id: reasoning_id.clone(),
                                    delta: text.clone(),
                                });
                                told.push(EventKind::ReasoningFinished { reasoning_id });
                            }
                            // Encrypted reasoning leaves a block with nothing to show.
                            Part::Text(_) | Part::Reasoning(_) => {}
                            Part::Tool(tool) => {
                                self.tool(&mut told, tool, abandoned, next_step, called);
                            }
                            Part::Unknown { wire_type, raw } => {
                                told.push(EventKind::Unrecognized {
                                    wire_type: wire_type.clone(),
                                    raw: raw.clone(),
                                });
                            }
                        }
                    }
                }
                Body::Shell(shell) => self.shell(&mut told, shell),
                Body::ModelSwitched { model, effort } => told.push(EventKind::ModelChanged {
                    model: model.clone(),
                    effort: effort.clone(),
                }),
                Body::Idle(outcome) => ended = open.then(|| outcome.clone()),
                Body::CompactionEnd { completes } => {
                    ended = open.then(|| {
                        if *completes {
                            // The user didn't stop the run, which waits for them now.
                            TurnOutcome::Completed
                        } else {
                            outcome_of(last_step)
                        }
                    });
                }
                Body::Report
                | Body::Subtask
                | Body::OverflowCompaction
                | Body::ManualCompaction
                | Body::SummaryInRun { .. }
                | Body::Quiet => {}
                Body::Unknown { wire_type, raw } => told.push(EventKind::Unrecognized {
                    wire_type: wire_type.clone(),
                    raw: raw.clone(),
                }),
            }
            // A Turn that a fork copied is over where the copies end, and one that a revert cut
            // short where that took back the rest.
            let ends_the_copies = self.source.copied_through.is_some_and(|last| {
                message.seq <= last && messages.get(index + 1).is_none_or(|next| next.seq > last)
            });
            if open && (ends_the_copies || message.reverted_after) && ended.is_none() {
                ended = Some(outcome_of(last_step));
            }
            // A Turn without a marker ends where the model answered, or opencode died, and the user
            // spoke next. A 1.x step that opencode died in shows that it still worked when it was
            // last written, or when a running `task` call's Subagent tree wrote messages for that
            // call, so a prompt from before then waits in its Turn. A Subagent's report that woke opencode after the model answered starts a
            // Turn of its own, while one that came during a step says nothing about where the Turn
            // ends, unless the step failed or was aborted, which ends its run, and the next one
            // answers the report. A prompt that 1.x got while it wrote an answer joins that run,
            // which goes on to it. The answer then doesn't end the Turn, and if the messages end
            // at the prompt, it ends the Turn as the answer would have.
            // After a call the user turned down, a prompt from before the call ended was sent while
            // opencode worked, so only a later one ends the Turn. A prompt that nothing answers,
            // sent before a 1.x step ended that stopped opencode, only joined its run: the Turn
            // ends after it, at a later prompt or at a report that woke opencode. Where the
            // messages end, only an answer, such a prompt or a step that was cut off ends it, or
            // for a Subagent the call that waited for it or a later prompt above it: opencode may
            // still be working on anything else. A written non-overflow automatic compaction after
            // an answer holds the Turn open the same way until the run's next step or until the
            // session stops being written. The summary step of a compaction the user asked
            // for ends the Turn itself where the run ended at it.
            let after_live_answer = last_step.is_some_and(is_live_answer);
            let continued_here =
                open && ended.is_none() && after_live_answer && is_non_overflow_auto(&message.body);
            if continued_here {
                continued_by_summary = true;
            }
            if open && ended.is_none() && (is_in_turn(&message.body) || continued_here) {
                let mut later = messages[index + 1..].iter().filter(|message| {
                    turn_part(message).is_some()
                        || after_live_answer && is_non_overflow_auto(&message.body)
                });
                let answer = match &message.body {
                    Body::Assistant(step) if is_answer(step) => Some(step),
                    _ => None,
                };
                // If this message is a prompt that joined an answer's run, that answer.
                let joined = last_step.filter(|step| {
                    is_answer(step) && joins_run(message, step, next_step.is_some())
                });
                let run = answer.or(joined);
                let stopped_step = || last_step.filter(|step| stopped_at(step).is_some());
                let woken = answer
                    .or_else(stopped_step)
                    .is_some_and(|step| is_woken(step, later.clone()));
                let next_in_turn = later.find(|message| !matches!(message.body, Body::Report));
                // Whether opencode died during the last step, with no sign that it still worked when
                // the next message came. A fork and `opencode import` write every row again in
                // message order, so the next message's row is then no older than the step's (while
                // a Subagent message's `time_created` is unchanged).
                let died_before_next = next_in_turn.is_some_and(|next| {
                    last_step.is_some_and(|step| self.is_abandoned(step, next_step))
                        && !last_step_activity.after(next)
                });
                // When the last step ended, if it stopped a 1.x run that prompts can join. For
                // an imported step without 1.x's row, that is when its call was turned down.
                let run_end = last_step.and_then(|step| {
                    if self.source.session.is_v1 {
                        stopped_at(step)
                    } else {
                        step.imported_stop_at()
                    }
                });
                // Whether this is a prompt sent before the run ended that no step has followed.
                let unanswered =
                    is_prompt(&message.body) && run_end.is_some_and(|end| message.created < end);
                let ends = woken
                    || match next_in_turn {
                        Some(next) if is_prompt(&next.body) => {
                            let next_unanswered =
                                last_step.zip(run_end).is_some_and(|(step, end)| {
                                    is_unanswered(step, end, next.created, later.clone())
                                });
                            // A prompt sent after the user turned a call down starts a Turn of
                            // its own, even before the step ended, if a step answers it.
                            match last_step.and_then(|step| step.turned_down_at) {
                                Some(stopped) => next.created >= stopped && !next_unanswered,
                                // An answer, or a prompt that joined its run, ends the Turn
                                // here, unless the next prompt joins that run too. Nor does it if
                                // the next prompt only joined the run of a step that failed and
                                // nothing answers it. A step that opencode died in ends the Turn
                                // at the first prompt sent after it last wrote. The last clause
                                // ends a Turn whose last step was cut off, or that kept a prompt
                                // nothing answers.
                                None => {
                                    let next_joins = run.is_some_and(|step| {
                                        joins_run(next, step, next_step.is_some())
                                    });
                                    !next_joins
                                        && (died_before_next
                                            || run.is_some() && !next_unanswered
                                            || continued_by_summary && !next.by_v1)
                                        || run_end.is_some_and(|end| next.created >= end)
                                }
                            }
                        }
                        // The import writes no marker, so one after an imported message or a step
                        // that stopped opencode, or after a prompt that went unanswered in such a
                        // run, is from a later run of 2.x's that added no prompt or step, such as
                        // a manual compaction.
                        Some(next) if matches!(next.body, Body::Idle(_)) => {
                            let imported_stop = matches!(&message.body,
                                Body::Assistant(step) if step.imported_stop_at().is_some());
                            // 1.x's row tells an imported message from 2.x's own, which its marker
                            // ends.
                            message.by_v1 || unanswered || imported_stop
                        }
                        Some(_) => false,
                        None => {
                            let cut_off = last_step.is_some_and(|step| step.cut_off);
                            self.is_over()
                                || !self.may_go_on
                                    && (run.is_some()
                                        || continued_by_summary
                                        || unanswered
                                        || cut_off
                                        || self.is_prompted_past())
                        }
                    };
                if ends {
                    ended = Some(outcome_of(last_step));
                }
            }
            if let Some(outcome) = ended {
                open = false;
                self.end(&mut told, outcome, last_text.take());
            }
            records.push_back(Record {
                message_id: message.id.clone(),
                session_id: self.source.session.id.clone(),
                seq: message.seq,
                created: message.created,
                events: told.events,
            });
        }
    }

    /// Whether opencode's process died during a step, going by when the next one was made. A step
    /// that is still running has no other after it, though it can have a queued prompt. A step
    /// that 1.x wrote in a session that 2.x has imported is never running, as 1.x runs none of
    /// them once 2.x has imported its session, even before 2.x writes the first step of its run.
    fn is_abandoned(&self, step: &Assistant, next_step: Option<i64>) -> bool {
        let imported_from_1x = !self.source.session.is_v1 && step.v1_end.is_some();
        step.completed_at.is_none() && (!self.may_go_on || next_step.is_some() || imported_from_1x)
    }

    /// When 1.x last wrote `message`, a step, or one of its parts. `None` if that says nothing
    /// about its run: 2.x imported the rows, or something wrote them again after `next_step` was
    /// made, as pruning does.
    fn last_written(&self, message: &Message, next_step: Option<i64>) -> Option<i64> {
        let of_the_run =
            self.source.session.is_v1 && next_step.is_none_or(|at| message.updated <= at);
        of_the_run.then_some(message.updated)
    }

    /// Whether it is a Subagent that a tool call showed to be over, and hasn't gone on since.
    fn is_over(&self) -> bool {
        let Telling::Subagent { over, .. } = &self.telling else {
            return false;
        };
        let last = self.source.messages.last();
        last.is_some_and(|last| over.is_some_and(|over| last.created <= over))
    }

    /// Whether it is a Subagent, and a prompt above it came after its last message.
    fn is_prompted_past(&self) -> bool {
        let Telling::Subagent { prompted, .. } = &self.telling else {
            return false;
        };
        let last = self.source.messages.last();
        last.is_some_and(|last| prompted.is_some_and(|prompted| prompted > last.created))
    }

    /// Ends the Turn, or tells the parent's read that the Subagent finished.
    fn end(&self, told: &mut Told, outcome: TurnOutcome, result: Option<String>) {
        let parent = match &self.telling {
            Telling::Subagent { parent, .. } => parent,
            // A Subagent's session has no Turn to end.
            Telling::Read if self.scope.is_some() => return,
            Telling::Read => return told.push(EventKind::TurnFinished { outcome }),
        };
        let outcome = match outcome {
            TurnOutcome::Completed => SubagentOutcome::Completed,
            TurnOutcome::Failed { error } => SubagentOutcome::Failed { error },
            TurnOutcome::Interrupted => SubagentOutcome::Stopped,
        };
        let kind = EventKind::SubagentFinished {
            subagent: SubagentScope::new(&self.source.session.id),
            outcome,
            result,
        };
        told.push_in(parent.clone(), kind);
    }

    /// Tells a tool call. One with no result from an `abandoned` step never gets one.
    /// `next_step` is when the step after the call's was made.
    fn tool(
        &self,
        told: &mut Told,
        tool: &Tool,
        abandoned: bool,
        next_step: Option<i64>,
        called: &mut Called,
    ) {
        let call_id = ToolCallId::new(&tool.call_id);
        told.push(EventKind::ToolCallStarted {
            call_id: call_id.clone(),
            tool_name: tool.name.clone(),
            tool_kind: kind(&tool.name),
            input: tool.input.clone(),
            title: title(&tool.name, &tool.input),
        });
        // A fork's copy of a call names a Subagent that is the original's.
        let named = tool.child.as_ref().and_then(|named| {
            let child = self.children.iter().find(|child| child.id == named.id)?;
            Some((child, named.waited_for))
        });
        if let Some((child, waited_for)) = named {
            let over = match tool.state {
                // The Subagent died with the process that waited for it.
                ToolState::Open => next_step.filter(|_| abandoned),
                ToolState::Completed(_) | ToolState::Failed(_) => tool.ended,
            };
            let over = over.filter(|_| waited_for);
            let is_first = called.insert(child.id.clone(), over).is_none();
            if is_first {
                let text = |field: &str| tool.input[field].as_str().map(str::to_owned);
                told.push(EventKind::SubagentStarted {
                    subagent: SubagentScope::new(&child.id),
                    call_id: Some(call_id.clone()),
                    description: text("description")
                        .or_else(|| child.title.clone())
                        .unwrap_or_default(),
                    agent_type: text("agent").or_else(|| text("subagent_type")),
                    prompt: text("prompt"),
                });
            }
        }
        let (status, result) = match &tool.state {
            ToolState::Completed(output) => (ToolCallStatus::Completed, Some(output)),
            ToolState::Failed(error) => (ToolCallStatus::Failed, Some(error)),
            ToolState::Open if self.may_go_on && !abandoned => return,
            ToolState::Open => (ToolCallStatus::Failed, None),
        };
        told.push(EventKind::ToolCallFinished {
            call_id,
            status,
            result: result.map(|result| Value::String(result.clone())),
            images: Vec::new(),
        });
    }

    /// A command the user ran, told as a tool call.
    fn shell(&self, told: &mut Told, shell: &Shell) {
        let call_id = ToolCallId::new(&shell.id);
        told.push(EventKind::ToolCallStarted {
            call_id: call_id.clone(),
            tool_name: "shell".to_owned(),
            tool_kind: ToolKind::Command,
            input: serde_json::json!({ "command": shell.command }),
            title: shell.command.lines().next().unwrap_or_default().to_owned(),
        });
        let status = match shell.succeeded {
            Some(true) => ToolCallStatus::Completed,
            None if self.may_go_on => return,
            _ => ToolCallStatus::Failed,
        };
        told.push(EventKind::ToolCallFinished {
            call_id,
            status,
            result: shell.output.clone().map(Value::String),
            images: Vec::new(),
        });
    }
}

/// The coarse category of a tool, by its 1.x or 2.x name.
fn kind(name: &str) -> ToolKind {
    match name {
        "bash" | "shell" => ToolKind::Command,
        "apply_patch" | "edit" | "multiedit" | "patch" | "write" => ToolKind::Edit,
        "list_mcp_resources" | "read" | "read_mcp_resource" | "webfetch" => ToolKind::Read,
        "codesearch" | "glob" | "grep" | "list" | "session_search" | "websearch" => {
            ToolKind::Search
        }
        _ => ToolKind::Other,
    }
}

/// A one-line title: what the call's input says it is about, or else the tool's name.
fn title(name: &str, input: &Value) -> String {
    /// Fields of opencode's built-in tools, the most descriptive first.
    const FIELDS: &[&str] = &[
        "description",
        "path",
        "filePath",
        "pattern",
        "query",
        "url",
        "command",
    ];
    FIELDS
        .iter()
        .filter_map(|field| input.get(field)?.as_str()?.trim().lines().next())
        .find(|title| !title.is_empty())
        .unwrap_or(name)
        .to_owned()
}
