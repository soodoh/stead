//! Plays generated orders of what Subagents do through [`AgyAdapter`], and compares what it reports
//! with a small reference model.
//!
//! An order is a list of [`Action`]s. [`Truth`] works out how each run ends from that list alone. A
//! history is the same order with the steps in which Stead learns of it: live output, transcript
//! lines and polls come at any point after the action, each in its own order. Everything is
//! enumerated or drawn from a fixed seed, so each run plays the same histories.
//!
//! A failure prints its history as a call of [`play`], to paste into a test here. A history that
//! runs into a known defect isn't played: each [`Rule`] finds some of those of one [`Defect`].
//! To fix one, remove its rules and make the tests pass.
//!
//! The model does what agy 1.6.4 was seen to do with nested Subagents (#822):
//!
//! - A stop of a Subagent also stops the ones below it.
//! - The session's own agent can't kill a nested Subagent.
//! - A Subagent works again when one that it started answers it.
//! - Once a nested Subagent is stopped, a message from the session's own agent doesn't start it. After
//!   an interrupt, one from the Subagent that started it does. After a kill, nothing does.
//!
//! `Step::DoCanceled` also models the `PLANNER_RESPONSE` `status: "CANCELED"` record handled by
//! `crates/stead-harness/src/agy/events.rs` (modeled alongside the post-interrupt `USER_INPUT` +
//! stop notice because real `agy` 1.6.1/1.6.4 fixtures only captured `GENERIC` `status: "CANCELED"`
//! and the stop notice).
//!
//! `Step::DoIdleAnswer` emits agy's plain-text `sender=system` idle report instead of a
//! `send_message` record (`sender=<id>`), exercising both completion forms and mixed runs across
//! wakes and messages.
//!
//! Every call has arguments of its own. With equal ones, nothing could tell which of two calls live
//! output left out.

#[allow(dead_code)]
#[path = "agy_reader/home.rs"]
mod home;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::num::NonZero;
use std::ops::{Index, IndexMut};
use std::path::Path;

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::agy::{AgyAdapter, AgyReader};
use stead_harness::command::{Command, CommandBody, CommandId};
use stead_harness::event::{Event, EventKind, SubagentOutcome};
use stead_harness::launch::HeadlessSession;

use Action::{Answer, Interrupt, Kill, KillAll, Message, Prompt, Start};
use Actor::{Child, Deep, Nested, Parent};
use Part::{Flush, One};
use Step::{Do, DoCanceled, DoIdleAnswer, LeaveOut, Live, Poll, Write};

/// A conversation. Each one starts the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Actor {
    /// The session's own agent.
    Parent,
    Child,
    Nested,
    Deep,
}

const SUBAGENTS: [Actor; 3] = [Child, Nested, Deep];

impl Actor {
    fn id(self) -> &'static str {
        ["parent", "child", "nested", "deep"][self as usize]
    }

    /// The one that started it.
    fn starter(self) -> Self {
        [Parent, Parent, Child, Nested][self as usize]
    }
}

/// Something that agy or the user does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// The Subagent is started, by the actor before it.
    Start(Actor),
    /// The first sends a message to the second.
    Message(Actor, Actor),
    /// The Subagent answers the one that started it, which ends its run.
    Answer(Actor),
    /// The first kills the second.
    Kill(Actor, Actor),
    /// The actor kills every Subagent below it.
    KillAll(Actor),
    /// The user interrupts the Turn.
    Interrupt,
    /// The user sends a prompt. It is a steer unless an interrupt came before it.
    Prompt,
}

impl Action {
    const ALL: [Self; 19] = [
        Start(Child),
        Start(Nested),
        Start(Deep),
        Message(Parent, Child),
        Message(Parent, Nested),
        Message(Parent, Deep),
        Message(Child, Nested),
        Message(Nested, Deep),
        Answer(Child),
        Answer(Nested),
        Answer(Deep),
        Kill(Parent, Child),
        Kill(Child, Nested),
        Kill(Nested, Deep),
        KillAll(Parent),
        KillAll(Child),
        KillAll(Nested),
        Interrupt,
        Prompt,
    ];

    /// Whether it ends a run of `who`.
    fn stops(self, who: Actor) -> bool {
        match self {
            Kill(_, target) => who >= target,
            KillAll(by) => who > by,
            Interrupt => true,
            _ => false,
        }
    }

    /// The Subagent that it makes work.
    fn begins(self) -> Option<Actor> {
        match self {
            Start(who) | Message(_, who) => Some(who),
            Answer(who) => Some(who.starter()).filter(|starter| *starter != Parent),
            _ => None,
        }
    }

    /// Whose call it is, if it is one.
    fn caller(self) -> Option<Actor> {
        match self {
            Start(who) => Some(who.starter()),
            Message(by, _) | Kill(by, _) | KillAll(by) => Some(by),
            Answer(_) | Interrupt | Prompt => None,
        }
    }

    /// The actor whose transcript holds the lifecycle record(s) of this action.
    fn transcript(self) -> Actor {
        match self {
            Start(who) | Answer(who) => who.starter(),
            Message(by, _) | Kill(by, _) | KillAll(by) => by,
            Interrupt | Prompt => Parent,
        }
    }
}

/// One step of a history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The action happens. What tells Stead, or agy if it is the user's, comes in later steps.
    Do(Action),
    /// An [`Interrupt`] happens and also writes a `PLANNER_RESPONSE` with `status: "CANCELED"` to
    /// `Parent`'s transcript.
    DoCanceled,
    /// An [`Action::Answer`] happens and writes agy's plain-text `sender=system` idle report to
    /// the starter's transcript instead of a `send_message` record.
    DoIdleAnswer(Actor),
    /// Live output reports the next call that it hasn't yet, or Stead sends the prompt or interrupt.
    Live,
    /// Live output leaves out the next call (showing text from after it) or the next interrupt.
    LeaveOut,
    /// Agy writes the next [`Line`] of this actor's transcript.
    Write(Actor),
    /// Stead polls, and carries the adapter over to a new one through its saved state.
    Poll,
}

impl Step {
    fn action(self) -> Option<Action> {
        match self {
            Do(action) => Some(action),
            DoCanceled => Some(Interrupt),
            DoIdleAnswer(who) => Some(Answer(who)),
            Live | LeaveOut | Write(_) | Poll => None,
        }
    }
}

/// What Steady is told of a Subagent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Report {
    Started,
    Completed(String),
    Stopped,
}

/// The reference model: what is true after some actions, whoever knows of it.
#[derive(Debug, Clone, Default)]
struct Truth {
    started: [bool; 4],
    running: [bool; 4],
    killed: [bool; 4],
    /// The nested ones that a message from the session's own agent doesn't start.
    cut_off: [bool; 4],
    /// Nothing works until the next prompt.
    is_interrupted: bool,
    /// What there is to tell of each Subagent.
    reports: [Vec<Report>; 4],
    answers: usize,
}

impl Truth {
    fn after(order: &[Action]) -> Self {
        let mut truth = Self::default();
        order.iter().for_each(|action| truth.apply(*action));
        truth
    }

    fn allows(&self, action: Action) -> bool {
        let is_working = match action.caller() {
            Some(Parent) => !self.is_interrupted,
            Some(by) => self.running[by as usize],
            None => true,
        };
        let is_there = |who: Actor| self.started[who as usize] && !self.killed[who as usize];
        is_working
            && match action {
                Start(who) => !self.started[who as usize],
                Message(Parent, to @ (Nested | Deep)) => self.started[to as usize],
                Message(_, to) | Kill(_, to) => is_there(to),
                Answer(who) => self.running[who as usize],
                KillAll(by) => SUBAGENTS.into_iter().any(|who| who > by && is_there(who)),
                Interrupt => !self.is_interrupted,
                Prompt => true,
            }
    }

    fn apply(&mut self, action: Action) {
        match action {
            Start(who) => {
                self.started[who as usize] = true;
                self.running[who as usize] = true;
                self.reports[who as usize].push(Report::Started);
            }
            Message(Parent, to) if self.cut_off[to as usize] => {}
            Message(_, to) => {
                self.running[to as usize] = true;
                self.cut_off[to as usize] = false;
            }
            Answer(who) => {
                self.answers += 1;
                self.running[who as usize] = false;
                let answer = Report::Completed(format!("Answer {}", self.answers));
                self.reports[who as usize].push(answer);
                self.running[who.starter() as usize] |= who.starter() != Parent;
            }
            Kill(..) | KillAll(_) | Interrupt => {
                for who in SUBAGENTS.into_iter().filter(|who| action.stops(*who)) {
                    let is_started = self.started[who as usize];
                    self.killed[who as usize] |= is_started && action != Interrupt;
                    self.cut_off[who as usize] |= is_started && who != Child;
                    if std::mem::take(&mut self.running[who as usize]) {
                        self.reports[who as usize].push(Report::Stopped);
                    }
                }
                self.is_interrupted |= action == Interrupt;
            }
            Prompt => self.is_interrupted = false,
        }
    }
}

/// A known defect or untellable order that makes some histories fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Defect {
    /// <https://github.com/soodoh/stead/issues/813>: a nested Subagent that the session's own agent
    /// messaged still counts as running after it answered. If one poll reads the message and an
    /// earlier answer, the new run counts as finished instead.
    MessagedNestedAnswer,
    /// A history whose events across transcripts or live output cannot be distinguished from
    /// another valid order with a different outcome:
    /// - one poll reads a nested Subagent's start, a message to it from the session's own agent
    ///   while it still worked, and its answer (accepted in #813), or reads the start and message
    ///   together ahead of a later poll's answer, or reads an answer in an earlier poll than a
    ///   preceding parent message;
    /// - a child-transcript kill of a nested Subagent and a root message to it cannot be ordered
    ///   across the two transcripts (either an idle kill with a later root message without a poll
    ///   between them, or a kill read before the preceding root message that started the run), or
    ///   any unread non-live stop of an idle nested Subagent is followed by a live root message
    ///   and a live stop before a poll reads the stop;
    /// - a poll reads a post-interrupt child-transcript `Start` or `Message` while the
    ///   transcripts and live output still match a pre-interrupt order: (1) `Nested` flushes
    ///   `Start(Deep)` or `Message(Nested, Deep)` while `Child` has not yet
    ///   flushed `Message(Child, Nested)` (and either `Child` has not flushed post-interrupt
    ///   `sender=parent` or `Parent` has not flushed the interrupt boundary) and the `Interrupt`
    ///   is known, so all four transcripts match `Message(Child, Nested)` and `Nested`'s record
    ///   happening before the `Interrupt`; or (2) `Child` flushes `Start(Nested)` or
    ///   `Message(Child, Nested)` after a live `Interrupt` whose `CANCELED` and `USER_INPUT`
    ///   records are both still unread on `Parent` and a `Message(Parent, Child)` that is neither
    ///   live-reported nor read on `Parent`, so `Parent` and `Child` match `Message(Parent,
    ///   Child)` and `Child`'s call happening before the live `Interrupt`;
    /// - a single run ended by a nested Subagent's answer received both a root `send_message` and
    ///   a starter `send_message` that was still unread before an ancestor stop (indistinguishable
    ///   from two runs where the root message arrived after the answer);
    /// - a starter's own answer and a child's answer that woke it are read without an earlier poll
    ///   reading the starter's answer first (unless a same-poll root message orders them), or an
    ///   earlier child answer is read in a later poll than the starter's own answer before a stop,
    ///   or a child's wake answer is read alongside a previously unread `Start`/`Message` from
    ///   before the starter's already-read answer under a known stop of the starter — whether that
    ///   known stop is the one that ended the woken run or a later stop of the same stopped
    ///   starter with no intervening starter resume (indistinguishable from the child answering
    ///   before the starter).
    UntellableOrder,
    /// After `Parent` has already flushed an `Interrupt`'s stop boundary (`CANCELED`, `USER_INPUT`,
    /// or `STOPPED_NOTICE`), a subagent transcript flushes a post-resume `Start` or `Message`
    /// ahead of the unread caller `send_message` (either `Child` ahead of a left-out/unread
    /// `Message(Parent, Child)`, or `Nested` ahead of an unread `Message(Child, Nested)` once
    /// `Child` has already flushed its post-interrupt `sender=parent` message). Even though FIFO
    /// transcript ordering and the incoming `sender=parent` / `sender=child` `SYSTEM_MESSAGE`
    /// prove the call is post-resume, `AgyAdapter` counts incoming starter messages for late
    /// transcript-only interrupts but does not yet use them to treat a call as post-resume once
    /// the stop boundary has already been read.
    UnreadResumeReadLate,
}

macro_rules! rules {
    ($($rule:ident => $defect:ident,)+) => {
        /// One condition under which a history runs into a [`Defect`]. Each tags exactly one
        /// `defects.insert` site, so that `every_defect_reproduces_a_failure` checks each site.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Rule {
            $($rule,)+
        }

        impl Rule {
            const ALL: &[Self] = &[$(Self::$rule),+];

            fn defect(self) -> Defect {
                match self {
                    $(Self::$rule => Defect::$defect,)+
                }
            }
        }
    };
}

// In the order of their sites.
rules! {
    StoppedRunWokenUntellably => UntellableOrder,
    ParentMessagedRunStoppedInChildTranscript => UntellableOrder,
    IdleStopAfterAnswersReadTogether => UntellableOrder,
    AnswerNotReadBeforeLaterParentMessage => MessagedNestedAnswer,
    IdleStopBeforeParentMessageAcrossTranscripts => UntellableOrder,
    LiveStopAfterUnreadIdleStop => UntellableOrder,
    LiveStopAfterAnswerToParentMessagedRun => MessagedNestedAnswer,
    ParentMessageUnorderedWithAnswer => UntellableOrder,
    AnswerReadWithParentMessageBeforeStop => MessagedNestedAnswer,
    StoppedAnswerWakeUntellable => UntellableOrder,
    AnswerWakeReadWithUnreadTask => UntellableOrder,
    ChildAnswerNotReadBeforeStarterAnswer => UntellableOrder,
    PostStopCallUnproven => UntellableOrder,
    PostStopCallBeforeUnreadResume => UnreadResumeReadLate,
    LateInterruptNestedCallUnproven => UntellableOrder,
    LateInterruptNestedCallBeforeUnreadResume => UnreadResumeReadLate,
}

/// How live output deals with an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveReport {
    /// Only a transcript tells of it.
    None,
    Waiting,
    Reported,
    LeftOut,
}

/// Per-actor line counts or read cursors, indexed by [`Actor`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Cursors([usize; 4]);

impl Index<Actor> for Cursors {
    type Output = usize;

    fn index(&self, actor: Actor) -> &usize {
        &self.0[actor as usize]
    }
}

impl IndexMut<Actor> for Cursors {
    fn index_mut(&mut self, actor: Actor) -> &mut usize {
        &mut self.0[actor as usize]
    }
}

/// An action that happened.
#[derive(Debug, Clone, Copy)]
struct Act {
    index: usize,
    action: Action,
    /// The actor whose transcript holds the lifecycle record(s) of `action`.
    transcript: Actor,
    /// The lines it adds to `transcript` (`start == end` for a plain [`Interrupt`]).
    start: usize,
    end: usize,
    /// Line count on the recipient's transcript right after this call's delivered `SYSTEM_MESSAGE`
    /// (0 when the action delivers no message to another actor's transcript).
    delivery_end: usize,
    /// Whether an [`Interrupt`] wrote a `PLANNER_RESPONSE` with `status: "CANCELED"`.
    canceled: bool,
    was_running: [bool; 4],
    live: LiveReport,
    /// Per-actor lines Stead had read when live output reported it.
    read_before: Cursors,
}

impl Act {
    /// [`Self::end`], for asking whether its lines were read. A plain [`Interrupt`] has none, so
    /// comparing its `end` would only tell whether the lines before it were read.
    fn last_line_end(self) -> usize {
        assert!(
            self.end > self.start,
            "{:?} (act {}) adds no transcript line: ask `is_stop_read`, `is_stop_newly_read` or \
             `read_before_stop`, which find the record that tells of the stop",
            self.action,
            self.index,
        );
        self.end
    }

    fn is_read(self, read: Cursors) -> bool {
        self.last_line_end() <= read[self.transcript]
    }

    fn is_unread(self, read: Cursors) -> bool {
        !self.is_read(read)
    }

    fn is_newly_read(self, before: Cursors, after: Cursors) -> bool {
        self.is_unread(before) && self.is_read(after)
    }

    /// Whether this action is a post-interrupt [`Prompt`] that wrote both `USER_INPUT` and
    /// `STOPPED_NOTICE`.
    fn has_stop_notice(self) -> bool {
        self.action == Prompt && self.end - self.start == 2
    }
}

/// A tool call emitted to a transcript and, for [`Parent`], live output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallKind {
    Start(Actor),
    Message(Actor),
    Kill(Actor),
    KillAll,
}

impl CallKind {
    fn name(self) -> &'static str {
        match self {
            Self::Start(_) => "invoke_subagent",
            Self::Message(_) => "send_message",
            Self::Kill(_) | Self::KillAll => "manage_subagents",
        }
    }

    fn args(self, index: usize) -> Value {
        let mut args = match self {
            Self::Start(who) => json!({ "Role": who.id(), "Prompt": "Go" }),
            Self::Message(to) => json!({ "Recipient": to.id(), "Message": "More" }),
            Self::Kill(target) => json!({ "Action": "kill", "ConversationIds": [target.id()] }),
            Self::KillAll => json!({ "Action": "kill_all" }),
        };
        args["toolSummary"] = json!(format!("Call {index}"));
        args
    }

    fn output(self) -> String {
        match self {
            Self::Start(who) => format!("Started {{\"conversationId\":\"{}\"}}.", who.id()),
            Self::Message(_) => "Sent.".to_owned(),
            Self::Kill(_) | Self::KillAll => "Killed.".to_owned(),
        }
    }
}

/// Compact descriptor for one transcript line, materialized to JSON only when read by [`Player`]
/// or `answer_form_coverage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineRecord {
    Call {
        kind: CallKind,
        index: usize,
    },
    Result(CallKind),
    Message {
        sender: Actor,
        text: &'static str,
    },
    Answer {
        who: Actor,
        number: usize,
        is_idle: bool,
    },
    Canceled,
    Prompt(usize),
    StopNotice,
}

impl LineRecord {
    fn to_json(self) -> Value {
        match self {
            Self::Call { kind, index } => {
                let calls = json!([{ "name": kind.name(), "args": kind.args(index) }]);
                json!({ "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": calls })
            }
            Self::Result(kind) => {
                json!({ "type": "GENERIC", "status": "DONE", "content": kind.output() })
            }
            Self::Message { sender, text } => message(sender.id(), text),
            Self::Answer {
                who,
                number,
                is_idle,
            } => {
                let text = format!("Answer {number}");
                if is_idle {
                    idle_report_message(who, &text)
                } else {
                    message(who.id(), &text)
                }
            }
            Self::Canceled => json!({
                "type": "PLANNER_RESPONSE",
                "status": "CANCELED",
                "content": "partial",
                "tool_calls": []
            }),
            Self::Prompt(number) => {
                let content = format!("<USER_REQUEST>\nPrompt {number}\n</USER_REQUEST>");
                json!({ "type": "USER_INPUT", "status": "DONE", "content": content })
            }
            Self::StopNotice => message("system", "All your subagents were stopped."),
        }
    }
}

/// Something that live output reports, or that Stead sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveItem {
    /// A call of the session's own agent.
    Call {
        kind: CallKind,
        /// The [`Act::index`] of this call, used for its unique `toolSummary`.
        index: usize,
        /// The transcript step of its result.
        result: usize,
    },
    Interrupt,
    Prompt(usize),
}

/// One record waiting to be written to an actor's transcript file.
#[derive(Debug, Clone, Copy)]
struct Line {
    record: LineRecord,
    /// How many prompts Stead must have sent before.
    prompts: usize,
    /// How many interrupts must have been delivered or left out before.
    interrupts: usize,
}

/// What has happened, and what of it has reached Stead.
#[derive(Debug, Clone, Default)]
struct World {
    truth: Truth,
    acts: Vec<Act>,
    live: VecDeque<LiveItem>,
    lines: [VecDeque<Line>; 4],
    /// How many lines each actor's transcript has had, including those still in `lines`.
    line_counts: Cursors,
    /// How many lines each actor's transcript has written to disk.
    written: Cursors,
    /// Per-actor lines read after each poll that waited for nothing.
    reads: Vec<Cursors>,
    prompts: usize,
    prompts_sent: usize,
    interrupts: usize,
    interrupts_resolved: usize,
    is_polled: bool,
    /// The rules for known defects that this history runs into.
    defects: BTreeSet<Rule>,
}

/// Transcript encoding variant for an [`Action`] recorded by [`World::act`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActKind {
    Normal,
    Canceled,
    IdleReport,
}

impl World {
    fn allows(&self, step: Step) -> bool {
        match step {
            Do(action) => self.truth.allows(action),
            DoCanceled => self.truth.allows(Interrupt),
            DoIdleAnswer(who) => self.truth.allows(Answer(who)),
            Live => !self.live.is_empty(),
            LeaveOut => matches!(
                self.live.front(),
                Some(LiveItem::Call { .. } | LiveItem::Interrupt)
            ),
            Write(of) => self.lines[of as usize].front().is_some_and(|line| {
                line.prompts <= self.prompts_sent && line.interrupts <= self.interrupts_resolved
            }),
            Poll => !self.is_polled,
        }
    }

    /// How many runs of `who` a stop came after, of those since the answer that is its report number
    /// `report`, with the run which that answer ended.
    fn runs_stopped_since(&self, who: Actor, report: usize) -> usize {
        let reports = &self.truth.reports[who as usize][..report];
        let is_answer = |report: &&Report| matches!(report, Report::Completed(_));
        let earlier = reports.iter().filter(is_answer).count();
        let mut acts = self.acts.iter();
        acts.by_ref()
            .filter(|act| act.action == Answer(who))
            .nth(earlier);
        let stops = acts.filter(|act| act.action.stops(who));
        let runs = stops.filter_map(|stop| self.last_run(who, stop));
        runs.map(|run| run.index).collect::<BTreeSet<_>>().len()
    }

    /// Whether no live item or transcript line is waiting to be delivered.
    fn is_drained(&self) -> bool {
        self.live.is_empty() && self.lines.iter().all(VecDeque::is_empty)
    }

    /// Whether the latest [`Interrupt`] was left out of live output with no `CANCELED` record and
    /// no subsequent [`Prompt`] has generated its stop notice yet.
    fn is_awaiting_stop_notice(&self) -> bool {
        self.truth.is_interrupted
            && self
                .acts
                .iter()
                .rfind(|act| act.action == Interrupt)
                .is_some_and(|act| act.live == LiveReport::LeftOut && !act.canceled)
    }

    /// Whether nothing is on its way to Stead (including a transcript-only plain interrupt's
    /// follow-up prompt notice).
    fn is_settled(&self) -> bool {
        self.is_drained() && !self.is_awaiting_stop_notice()
    }

    /// Moves on by a `step`, and returns what it delivers.
    fn step(&mut self, step: Step) -> (Option<LiveItem>, Option<(Actor, Line)>) {
        assert!(self.allows(step), "{step:?} can't come here");
        self.is_polled = step == Poll;
        let (mut item, mut line) = (None, None);
        let mut defects = BTreeSet::new();
        match step {
            Do(action) => self.act(action, ActKind::Normal),
            DoCanceled => self.act(Interrupt, ActKind::Canceled),
            DoIdleAnswer(who) => self.act(Answer(who), ActKind::IdleReport),
            Live | LeaveOut => {
                item = self.live.pop_front();
                self.prompts_sent += usize::from(matches!(item, Some(LiveItem::Prompt(_))));
                self.interrupts_resolved += usize::from(matches!(item, Some(LiveItem::Interrupt)));
                let read = self.read();
                let mut acts = self.acts.iter_mut();
                let act = acts.find(|act| act.live == LiveReport::Waiting).unwrap();
                if step == Live {
                    act.live = LiveReport::Reported;
                    act.read_before = read;
                    let act = *act;
                    self.defects_of_stop(&act, read, true, &mut defects);
                } else {
                    act.live = LiveReport::LeftOut;
                }
            }
            Write(of) => {
                let popped = self.lines[of as usize].pop_front().unwrap();
                self.written[of] += 1;
                line = Some((of, popped));
            }
            Poll if self.can_read() => {
                let before = self.read();
                let mut next_read = before;
                next_read[Parent] = self.written[Parent];
                for who in SUBAGENTS {
                    let starter = who.starter();
                    if has(&self.acts, Start(who), |act| next_read[starter] >= act.end) {
                        next_read[who] = self.written[who];
                    }
                }
                self.reads.push(next_read);
                self.defects_of_poll(before, &mut defects);
            }
            Poll => {}
        }
        self.defects.extend(defects);
        (item, line)
    }

    fn read(&self) -> Cursors {
        self.reads.last().copied().unwrap_or_default()
    }

    /// Whether a poll reads anything. It doesn't while the parent's transcript has a call without
    /// its result, or one that live output has yet to report.
    fn can_read(&self) -> bool {
        let parent_written = self.written[Parent];
        !self.acts.iter().any(|act| {
            act.action.caller() == Some(Parent)
                && parent_written > act.start
                && (parent_written < act.end || act.live == LiveReport::Waiting)
        })
    }

    /// The first [`Prompt`] after `interrupt`, which writes `USER_INPUT` + `STOPPED_NOTICE`.
    fn stop_notice_prompt(&self, interrupt: &Act) -> Option<&Act> {
        self.acts[interrupt.index + 1..]
            .iter()
            .find(|later| later.action == Prompt)
    }

    fn stop_matches(&self, stop: &Act, matches_record: impl Fn(&Act) -> bool) -> bool {
        if stop.action == Interrupt {
            (stop.canceled && matches_record(stop))
                || self.stop_notice_prompt(stop).is_some_and(matches_record)
        } else {
            matches_record(stop)
        }
    }

    /// Whether Stead has read `stop` from its transcript (via `CANCELED` or its follow-up prompt's
    /// stop notice for an [`Interrupt`]).
    fn is_stop_read(&self, stop: &Act, read: Cursors) -> bool {
        self.stop_matches(stop, |act| act.is_read(read))
    }

    /// Whether Stead learned of `stop` from a transcript in the poll advancing `before` to `after`.
    fn is_stop_newly_read(&self, stop: &Act, before: Cursors, after: Cursors) -> bool {
        self.stop_matches(stop, |act| act.is_newly_read(before, after))
    }

    /// Whether Stead knows of `stop` at `read`, either from live output or from its transcript.
    fn is_stop_known(&self, stop: &Act, read: Cursors) -> bool {
        stop.live == LiveReport::Reported || self.is_stop_read(stop, read)
    }

    /// What began the last run of `who` before `act`.
    fn last_run(&self, who: Actor, act: &Act) -> Option<&Act> {
        let mut before = self.acts[..act.index].iter();
        before.rfind(|it| it.action.begins() == Some(who) && !it.was_running[who as usize])
    }

    /// Collects the rules for the defects that `stop` runs into when Stead learns of it, having
    /// read `read` lines per actor before.
    fn defects_of_stop(
        &self,
        stop: &Act,
        read: Cursors,
        is_live: bool,
        defects: &mut BTreeSet<Rule>,
    ) {
        let before = &self.acts[..stop.index];
        let by = stop.action.caller().unwrap_or(Parent);
        let stopped = SUBAGENTS.into_iter().filter(|who| stop.action.stops(*who));
        for who in stopped {
            let is_running = stop.was_running[who as usize];
            if is_running && let Some(wake) = self.last_run(who, stop) {
                if wake.is_read(read) && self.is_untellable_wake(who, wake) {
                    defects.insert(Rule::StoppedRunWokenUntellably);
                }
                if !is_live
                    && by != Parent
                    && wake.action == Message(Parent, who)
                    && wake.is_unread(self.read())
                    && (wake.live != LiveReport::Reported
                        || !has(before, Start(who), |start| start.is_read(wake.read_before)))
                {
                    defects.insert(Rule::ParentMessagedRunStoppedInChildTranscript);
                }
            }
            if !is_running
                && let Some(who_answer) = before.iter().rfind(|act| act.action == Answer(who))
                && SUBAGENTS.into_iter().any(|sub| {
                    sub.starter() == who
                        && has(&before[..who_answer.index], Answer(sub), |sub_answer| {
                            self.read_before(who_answer, sub_answer)
                        })
                })
            {
                defects.insert(Rule::IdleStopAfterAnswersReadTogether);
            }
            // This transcript also has the starts, messages and answers of `who`, in order,
            // though `Message(Parent, who)` is still in the parent's transcript.
            let is_direct_child_of_caller = by != Parent && who.starter() == by;
            let is_read = |action| has(before, action, |act| act.is_read(read));
            if who == Child {
                continue;
            }
            let starter = who.starter();
            // The parent's transcript is read first, so the answer seems to end the later run.
            let answers = || before.iter().filter(|act| act.action == Answer(who));
            if !is_live
                && has(before, Message(Parent, who), |sent| {
                    answers().any(|answer| {
                        answer.index < sent.index && self.not_read_before(answer, sent)
                    })
                })
            {
                defects.insert(Rule::AnswerNotReadBeforeLaterParentMessage);
            }
            // A child-transcript stop of an idle nested Subagent and a later root `send_message`
            // read without a poll in between cannot be ordered across the two transcripts (unless
            // a Parent stop of `who` intervened on Parent's own timeline). Likewise, a live stop
            // cannot know of an unread non-live stop ahead of a live root `send_message` (unless
            // Stead already knows of an intervening stop of `who`).
            if !is_running {
                let no_parent_stop_between = |from: usize, to: usize| {
                    !self.acts[from + 1..to].iter().any(|act| {
                        act.action.caller().unwrap_or(Parent) == Parent
                            && act.action.stops(who)
                            && self.is_stop_known(act, self.read())
                    })
                };
                if !is_live
                    && by != Parent
                    && has(&self.acts[stop.index + 1..], Message(Parent, who), |sent| {
                        let live_before_read =
                            sent.live == LiveReport::Reported && stop.is_unread(sent.read_before);
                        (self.not_read_before(stop, sent) || live_before_read)
                            && no_parent_stop_between(stop.index, sent.index)
                    })
                {
                    defects.insert(Rule::IdleStopBeforeParentMessageAcrossTranscripts);
                }
                if is_live
                    && is_read(Start(who))
                    && before.iter().any(|prior_stop| {
                        prior_stop.action.stops(who)
                            && !prior_stop.was_running[who as usize]
                            && !self.is_stop_known(prior_stop, read)
                            && has(
                                &before[prior_stop.index + 1..],
                                Message(Parent, who),
                                |sent| {
                                    sent.live == LiveReport::Reported
                                        && !self.acts[prior_stop.index + 1..sent.index].iter().any(
                                            |act| {
                                                act.action.stops(who)
                                                    && self.is_stop_known(act, read)
                                            },
                                        )
                                },
                            )
                    })
                {
                    defects.insert(Rule::LiveStopAfterUnreadIdleStop);
                }
                if let Some(answer) = answers().next_back() {
                    // The session's own agent messaged it in the run that its last answer ended.
                    let earlier = &before[..answer.index];
                    let last_stop = earlier.iter().rposition(|act| act.action.stops(who));
                    let since = &earlier[last_stop.unwrap_or_default()..];
                    if is_live && has(since, Message(Parent, who), |_| true) {
                        defects.insert(Rule::LiveStopAfterAnswerToParentMessagedRun);
                    }
                    let same_run = self
                        .last_run(who, answer)
                        .map_or(since, |run_start| &earlier[run_start.index..]);
                    if has(since, Message(Parent, who), |sent| {
                        self.read_before(answer, sent)
                            || (sent.was_running[who as usize]
                                && has(before, Start(who), |start| {
                                    self.not_read_before(start, answer)
                                        || self.not_read_before(start, sent)
                                }))
                    }) || (!is_live
                        && !is_direct_child_of_caller
                        && has(same_run, Message(Parent, who), |sent| {
                            sent.is_read(self.read())
                        })
                        && has(same_run, Message(starter, who), |msg| msg.is_unread(read)))
                    {
                        defects.insert(Rule::ParentMessageUnorderedWithAnswer);
                    }
                }
            }
        }
    }

    /// Whether no poll read `first` before `second` was read (so `second` was read in the same
    /// poll as `first`, or earlier).
    fn not_read_before(&self, first: &Act, second: &Act) -> bool {
        !self.read_before(first, second)
    }

    /// Whether some poll read `first` while `second` was still unread.
    fn read_before(&self, first: &Act, second: &Act) -> bool {
        // Rejects a plain interrupt even if there is no poll to ask it about.
        let _ = (first.last_line_end(), second.last_line_end());
        self.reads
            .iter()
            .any(|read| first.is_read(*read) && second.is_unread(*read))
    }

    /// Whether some poll read `act` while no record that tells of `stop` was read.
    fn read_before_stop(&self, act: &Act, stop: &Act) -> bool {
        self.reads
            .iter()
            .any(|read| act.is_read(*read) && !self.is_stop_read(stop, *read))
    }

    /// Whether `Parent` has read at least the interrupt boundary of `stop` (`CANCELED` or the
    /// follow-up `Prompt`'s `USER_INPUT` / `STOPPED_NOTICE`), proving no earlier `send_message`
    /// can appear before it in `Parent`'s FIFO transcript.
    fn parent_stop_boundary_read(&self, stop: &Act, read: Cursors) -> bool {
        (stop.canceled && stop.is_read(read))
            || self
                .stop_notice_prompt(stop)
                .is_some_and(|p| read[Parent] > p.start)
    }

    /// Whether `Parent` has read `stop`'s boundary AND `Child` has already read a post-interrupt
    /// `sender=parent` delivery line before `before_idx`, proving any unread `Message(Child,
    /// Nested)` could not have preceded `stop` in `Child`'s FIFO transcript.
    fn child_proves_nested_post_stop(&self, stop: &Act, before_idx: usize, read: Cursors) -> bool {
        self.parent_stop_boundary_read(stop, read)
            && self.acts[stop.index + 1..before_idx].iter().any(|it| {
                it.action == Message(Parent, Child)
                    && it.delivery_end > 0
                    && read[Child] >= it.delivery_end
            })
    }

    /// Whether `wake` (`Answer(sub)`) woke `who` without a poll reading `who`'s preceding
    /// `Answer(who)` first, and without a root `Message(Parent, sub)` in `parent`'s transcript
    /// proving `sub` answered after `who` in the same poll. Must only be called once `self.reads`
    /// has reached `wake.end`.
    fn is_untellable_wake(&self, who: Actor, wake: &Act) -> bool {
        let Answer(sub) = wake.action else {
            return false;
        };
        let Some(prev_answer) = self.acts[..wake.index]
            .iter()
            .rfind(|act| act.action == Answer(who))
        else {
            return false;
        };
        if self.read_before(prev_answer, wake) {
            return false;
        }
        let ordered_by_parent_message = who == Child
            && prev_answer.is_read(self.read())
            && self.acts[prev_answer.index + 1..wake.index]
                .iter()
                .any(|act| act.action == Message(Parent, sub) && !act.was_running[sub as usize]);
        !ordered_by_parent_message
    }

    /// Collects the rules for the defects that a poll runs into that read on from `before`.
    fn defects_of_poll(&self, before: Cursors, defects: &mut BTreeSet<Rule>) {
        let read = self.read();
        for act in &self.acts {
            if let Answer(who) = act.action
                && act.is_newly_read(before, read)
                && who != Child
                && self.acts[act.index + 1..].iter().any(|sent| {
                    sent.action == Message(Parent, who)
                        && self.not_read_before(act, sent)
                        && self.acts[sent.index + 1..]
                            .iter()
                            .any(|stop| stop.action.stops(who))
                })
            {
                defects.insert(Rule::AnswerReadWithParentMessageBeforeStop);
            }
            if let Answer(sub) = act.action
                && act.is_newly_read(before, read)
                && sub.starter() != Parent
            {
                let who = sub.starter();
                if let Some(first_stop) = self.acts[act.index + 1..].iter().find(|stop| {
                    stop.action.stops(who)
                        && stop.was_running[who as usize]
                        && self
                            .last_run(who, stop)
                            .is_some_and(|wake| wake.index == act.index)
                }) {
                    if self.is_untellable_wake(who, act) {
                        defects.insert(Rule::StoppedAnswerWakeUntellable);
                    }
                    // When an earlier poll already read `Answer(who)` and a stop of `who` is known
                    // (either `first_stop` itself, or a later stop of `who` before any starter
                    // resume, such as `KillAll(Parent)` read ahead of an unread `KillAll(Child)`),
                    // `AgyAdapter` has already recorded `who` as `stopped_while_idle`. Reading
                    // `Start(sub)`/`Message(who, sub)` and `Answer(sub)` together in this poll
                    // produces the exact same live events, per-actor transcripts (up to arbitrary
                    // answer text), and poll boundaries as `Answer(sub)` happening before
                    // `Answer(who)` (where `who` stayed idle at the stop). `AgyAdapter` breaks
                    // that tie in favor of no false `Stopped`, so the wake order is untellable.
                    let stop_known = self.acts[first_stop.index..]
                        .iter()
                        .take_while(|later| !is_starter_resume(later.action, who))
                        .any(|stop| stop.action.stops(who) && self.is_stop_known(stop, read));
                    if stop_known
                        && has(&self.acts[..act.index], Answer(who), |prev| {
                            prev.is_read(before)
                        })
                        && self.acts[..act.index].iter().any(|pre| {
                            (pre.action == Start(sub) || pre.action == Message(who, sub))
                                && pre.is_unread(before)
                        })
                    {
                        defects.insert(Rule::AnswerWakeReadWithUnreadTask);
                    }
                }
                if let Some(who_answer) = self.acts[act.index + 1..]
                    .iter()
                    .find(|later| later.action == Answer(who))
                    && who_answer.is_read(before)
                    && self.acts[who_answer.index + 1..].iter().any(|stop| {
                        stop.action.stops(who)
                            && !stop.was_running[who as usize]
                            && !self.acts[who_answer.index + 1..stop.index]
                                .iter()
                                .any(|mid| mid.action.begins() == Some(who))
                    })
                {
                    defects.insert(Rule::ChildAnswerNotReadBeforeStarterAnswer);
                }
            }
            if let Some(by) = act.action.caller().filter(|by| *by != Parent)
                && let Start(target) | Message(_, target) = act.action
                && act.is_newly_read(before, read)
            {
                let earlier = &self.acts[..act.index];
                if let Some(stop_idx) = earlier
                    .iter()
                    .rposition(|it| it.action.stops(by) && self.is_stop_known(it, read))
                {
                    let stop = &earlier[stop_idx];
                    let resume_known = earlier[stop_idx + 1..].iter().any(|it| {
                        is_starter_resume(it.action, by)
                            && (it.live == LiveReport::Reported || it.is_read(read))
                    });
                    if !resume_known {
                        let is_untellable = if by == Nested {
                            !self.child_proves_nested_post_stop(stop, act.index, read)
                        } else {
                            !self.parent_stop_boundary_read(stop, read)
                        };
                        if is_untellable {
                            // Untellable because every read file and live call still fits an
                            // alternate order where the resume and `act` happened before `stop`:
                            // - for `by == Nested`, `Child` has not flushed `Message(Child,
                            //   Nested)` (nor proved it is post-stop via a flushed post-interrupt
                            //   `sender=parent` delivery after `Parent`'s stop boundary), so
                            //   `Nested`'s `[msgCN, act]` matches pre-interrupt `Message(Child,
                            //   Nested)` + `act`;
                            // - for `by == Child` with a live `Interrupt` whose `CANCELED` and
                            //   `USER_INPUT` records are still unread on `Parent`, `Parent` has
                            //   flushed neither the stop boundary nor the un-reported
                            //   `Message(Parent, Child)`, so `Child`'s `[msgPC, act]` matches
                            //   pre-interrupt `Message(Parent, Child)` + `act`.
                            defects.insert(Rule::PostStopCallUnproven);
                        } else {
                            let answered_by_read = self.acts[act.index + 1..]
                                .iter()
                                .any(|end| end.action == Answer(target) && end.is_read(read));
                            let stopped_by_read = self.acts[act.index + 1..].iter().any(|end| {
                                end.action.stops(target) && self.is_stop_known(end, read)
                            });
                            let fails_this_poll = !(answered_by_read || stopped_by_read)
                                || (answered_by_read
                                    && (stop.was_running[target as usize]
                                        || (!stop.was_running[by as usize]
                                            && matches!(act.action, Message(..)))));
                            if fails_this_poll {
                                // `Parent` already flushed `stop`'s boundary (and for `by ==
                                // Nested`, `Child` already flushed its post-interrupt
                                // `sender=parent` delivery), so FIFO order plus the incoming
                                // `SYSTEM_MESSAGE` proves `act` is post-resume; `AgyAdapter`
                                // counts incoming starter messages for late transcript-only
                                // interrupts but does not yet use them to treat a call as
                                // post-resume once the stop boundary has been read.
                                defects.insert(Rule::PostStopCallBeforeUnreadResume);
                            }
                        }
                    }
                }
            }
            if act.action == Interrupt
                && act.live == LiveReport::LeftOut
                && self.is_stop_newly_read(act, before, read)
            {
                for later in &self.acts[act.index + 1..] {
                    let (Start(_) | Message(..)) = later.action else {
                        continue;
                    };
                    let by = later.transcript;
                    if by == Parent || !later.is_read(before) {
                        continue;
                    }
                    let resume_unread_on_child = by == Nested
                        && !self.acts[act.index + 1..later.index]
                            .iter()
                            .any(|it| is_starter_resume(it.action, Nested) && it.is_read(read));
                    if resume_unread_on_child {
                        if !self.child_proves_nested_post_stop(act, later.index, read) {
                            // `Child` still has not flushed `Message(Child, Nested)` (nor
                            // post-interrupt `sender=parent`), so all four transcripts
                            // match `Message(Child, Nested)` and `later` before `act`.
                            defects.insert(Rule::LateInterruptNestedCallUnproven);
                        } else {
                            defects.insert(Rule::LateInterruptNestedCallBeforeUnreadResume);
                        }
                    }
                }
            }
            if matches!(act.live, LiveReport::None | LiveReport::LeftOut)
                && self.is_stop_newly_read(act, before, read)
            {
                self.defects_of_stop(act, before, false, defects);
            }
        }
    }

    fn act(&mut self, action: Action, kind: ActKind) {
        let canceled = kind == ActKind::Canceled;
        let is_first_after_stop = self.truth.is_interrupted;
        let was_running = self.truth.running;
        let transcript = action.transcript();
        let start = self.line_counts[transcript];
        self.truth.apply(action);
        let mut delivery_end = 0;
        match action {
            Start(who) => {
                let task = (
                    who,
                    LineRecord::Message {
                        sender: who.starter(),
                        text: "Go",
                    },
                );
                delivery_end = self.call(who.starter(), CallKind::Start(who), Some(task));
            }
            Message(by, to) => {
                let received = (
                    to,
                    LineRecord::Message {
                        sender: by,
                        text: "More",
                    },
                );
                let received = self.truth.running[to as usize].then_some(received);
                delivery_end = self.call(by, CallKind::Message(to), received);
            }
            Answer(who) => {
                let record = LineRecord::Answer {
                    who,
                    number: self.truth.answers,
                    is_idle: kind == ActKind::IdleReport,
                };
                self.line(who.starter(), record);
            }
            Kill(by, target) => {
                self.call(by, CallKind::Kill(target), None);
            }
            KillAll(by) => {
                self.call(by, CallKind::KillAll, None);
            }
            Interrupt => {
                self.interrupts += 1;
                if canceled {
                    self.line(Parent, LineRecord::Canceled);
                }
                self.live.push_back(LiveItem::Interrupt);
            }
            Prompt => {
                self.prompts += 1;
                self.line(Parent, LineRecord::Prompt(self.prompts));
                if is_first_after_stop {
                    self.line(Parent, LineRecord::StopNotice);
                }
                self.live.push_back(LiveItem::Prompt(self.prompts));
            }
        }
        let is_live = action.caller() == Some(Parent) || matches!(action, Interrupt | Prompt);
        let act = Act {
            index: self.acts.len(),
            action,
            transcript,
            start,
            end: self.line_counts[transcript],
            delivery_end,
            canceled,
            was_running,
            live: if is_live {
                LiveReport::Waiting
            } else {
                LiveReport::None
            },
            read_before: Cursors::default(),
        };
        self.acts.push(act);
    }

    fn line(&mut self, of: Actor, record: LineRecord) {
        self.line_counts[of] += 1;
        self.lines[of as usize].push_back(Line {
            record,
            prompts: self.prompts,
            interrupts: self.interrupts,
        });
    }

    /// `delivery` is the message appended to another actor's transcript for this call.
    fn call(&mut self, by: Actor, kind: CallKind, delivery: Option<(Actor, LineRecord)>) -> usize {
        let index = self.acts.len();
        if by == Parent {
            let result = self.line_counts[Parent] + 1;
            self.live.push_back(LiveItem::Call {
                kind,
                index,
                result,
            });
        }
        self.line(by, LineRecord::Call { kind, index });
        self.line(by, LineRecord::Result(kind));
        if let Some((to, record)) = delivery {
            self.line(to, record);
            self.line_counts[to]
        } else {
            0
        }
    }
}

/// Whether `action` starts `by` or messages `by` from `by`'s own starter (excluding cut-off
/// `Message(Parent, Nested|Deep)` and child-answer wakes).
fn is_starter_resume(action: Action, by: Actor) -> bool {
    action == Start(by) || action == Message(by.starter(), by)
}

/// Whether `acts` have an `action` that `is_match` accepts.
fn has(acts: &[Act], action: Action, is_match: impl Fn(&Act) -> bool) -> bool {
    acts.iter().any(|act| act.action == action && is_match(act))
}

fn message(sender: &str, text: &str) -> Value {
    let content =
        format!("<SYSTEM_MESSAGE>[Message] sender={sender} content={text}</SYSTEM_MESSAGE>");
    json!({ "type": "SYSTEM_MESSAGE", "status": "DONE", "content": content })
}

fn idle_report_message(who: Actor, text: &str) -> Value {
    let text = format!(
        "Subagent {} has gone idle. This was the subagent's most recent response: {text}",
        who.id()
    );
    message("system", &text)
}

/// An adapter with an open session in which no prompt was sent yet.
fn open_session() -> AgyAdapter {
    let session = HeadlessSession::New { session_id: None };
    let mut adapter = AgyAdapter::new(Path::new("/work"), session).unwrap();
    for result in [
        json!({
            "protocolVersion": 1,
            "agentCapabilities": { "loadSession": true },
            "agentInfo": { "name": "Antigravity ACP Server", "version": "1.6.4" },
            "authMethods": []
        }),
        json!({ "sessionId": "parent" }),
    ] {
        let id = drain(&mut adapter).1[0]["id"].clone();
        feed(&mut adapter, &json!({ "id": id, "result": result }));
    }
    let _ = drain(&mut adapter);
    adapter
}

fn feed(adapter: &mut AgyAdapter, message: &Value) {
    let mut message = message.clone();
    message["jsonrpc"] = json!("2.0");
    adapter.feed_output(OutputStream::Stdout, format!("{message}\n").as_bytes());
}

fn feed_update(adapter: &mut AgyAdapter, update: &Value) {
    let params = json!({ "sessionId": "parent", "update": update });
    feed(
        adapter,
        &json!({ "method": "session/update", "params": params }),
    );
}

/// The events that the adapter has ready, and the messages it sends to agy.
fn drain(adapter: &mut AgyAdapter) -> (Vec<Event>, Vec<Value>) {
    let (mut events, mut sent) = (Vec::new(), Vec::new());
    while let Some(output) = adapter.poll_output() {
        match output {
            AdapterOutput::Event { event } => events.push(event),
            AdapterOutput::WriteBytes(write) => {
                sent.push(serde_json::from_slice(&write.bytes).unwrap());
            }
            _ => {}
        }
    }
    (events, sent)
}

/// Plays a history through an adapter.
struct Player {
    home: home::Home,
    reader: AgyReader,
    adapter: AgyAdapter,
    world: World,
    open_prompts: Vec<Value>,
    /// How many of the reports in [`Truth::reports`] Steady was told of.
    told: [usize; 4],
    /// How often Steady was told that a Subagent stopped before it was told of an earlier answer.
    early_stops: [usize; 4],
    /// How often Steady was told that a Subagent stopped.
    stops_told: [usize; 4],
}

impl Player {
    fn new() -> Self {
        let home = home::Home::empty();
        for who in [Parent, Child, Nested, Deep] {
            let path = home.transcript(who.id());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        Self {
            reader: home.reader(),
            home,
            adapter: open_session(),
            world: World::default(),
            open_prompts: Vec::new(),
            told: [0; 4],
            early_stops: [0; 4],
            stops_told: [0; 4],
        }
    }

    fn step(&mut self, step: Step) -> Result<(), String> {
        let (item, line) = self.world.step(step);
        if let Some(item) = item {
            self.live(item, step == LeaveOut);
            let (events, _) = drain(&mut self.adapter);
            self.check(&events)?;
        }
        if let Some((of, line)) = line {
            self.write(of, line.record.to_json());
        }
        if step == Poll {
            let events = self.adapter.poll_child_work(&self.reader).unwrap();
            let blob = self.adapter.save_state().unwrap();
            self.adapter = AgyAdapter::restore_state(&blob).unwrap();
            self.check(&events)?;
            if self.world.is_settled() {
                self.check_settled()?;
            }
        }
        Ok(())
    }

    fn live(&mut self, item: LiveItem, is_left_out: bool) {
        let adapter = &mut self.adapter;
        match item {
            LiveItem::Call { result, .. } if is_left_out => feed_update(
                adapter,
                &json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Text." },
                    "messageId": format!("step-{}", result + 1)
                }),
            ),
            LiveItem::Call {
                kind,
                index,
                result,
            } => {
                let name = kind.name();
                let args = kind.args(index);
                let id = format!("call-{result}");
                feed_update(
                    adapter,
                    &json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "name": name,
                        "kind": "other",
                        "status": "in_progress",
                        "title": name,
                        "rawInput": args
                    }),
                );
                feed_update(
                    adapter,
                    &json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": "completed",
                        "rawOutput": { "output": "" }
                    }),
                );
            }
            LiveItem::Interrupt if is_left_out => {}
            LiveItem::Interrupt => {
                let id = CommandId::new(format!("interrupt-{}", self.world.prompts_sent));
                adapter.handle_command(Command::new(id, CommandBody::Interrupt));
                for prompt in self.open_prompts.drain(..) {
                    let result = json!({ "stopReason": "cancelled" });
                    feed(adapter, &json!({ "id": prompt, "result": result }));
                }
            }
            LiveItem::Prompt(number) => {
                let text = format!("Prompt {number}");
                let id = CommandId::new(text.clone());
                adapter.handle_command(Command::prompt_text(id, text));
                let (_, sent) = drain(adapter);
                self.open_prompts.push(sent[0]["id"].clone());
            }
        }
    }

    fn write(&mut self, of: Actor, mut record: Value) {
        record["step_index"] = json!(self.world.written[of] - 1);
        let path = self.home.transcript(of.id());
        let mut options = OpenOptions::new();
        let mut file = options.create(true).append(true).open(path).unwrap();
        file.write_all(format!("{record}\n").as_bytes()).unwrap();
    }

    /// Checks that each report is the next one there is to tell.
    fn check(&mut self, events: &[Event]) -> Result<(), String> {
        for event in events {
            let (subagent, report) = match &event.kind {
                EventKind::SubagentStarted { subagent, .. } => (subagent, Report::Started),
                EventKind::SubagentFinished {
                    subagent,
                    outcome,
                    result,
                } => {
                    let report = match outcome {
                        SubagentOutcome::Completed => {
                            Report::Completed(result.clone().unwrap_or_default())
                        }
                        SubagentOutcome::Stopped => Report::Stopped,
                        other => return Err(format!("{subagent} is {other:?}")),
                    };
                    (subagent, report)
                }
                _ => continue,
            };
            let mut subagents = SUBAGENTS.into_iter();
            let who = subagents.find(|who| who.id() == subagent.as_str());
            let who = who.unwrap();
            if report == Report::Stopped {
                self.stops_told[who as usize] += 1;
            } else {
                self.skip_stops(who);
            }
            let told = &mut self.told[who as usize];
            let next = self.world.truth.reports[who as usize].get(*told);
            let early_stops = &mut self.early_stops[who as usize];
            // Steady shows a stop at once, and an answer from before it then replaces it.
            if report == Report::Stopped
                && matches!(next, Some(Report::Completed(_)))
                && *early_stops < self.world.runs_stopped_since(who, *told)
            {
                *early_stops += 1;
                continue;
            }
            *early_stops = 0;
            if next != Some(&report) {
                return Err(format!("{who:?} is {report:?} instead of {next:?}"));
            }
            *told += 1;
        }
        Ok(())
    }

    /// Checks that nothing is left to tell.
    fn check_settled(&mut self) -> Result<(), String> {
        for who in SUBAGENTS {
            self.skip_stops(who);
            let told = self.told[who as usize];
            if let Some(next) = self.world.truth.reports[who as usize].get(told) {
                return Err(format!("nothing says that {who:?} is {next:?}"));
            }
        }
        Ok(())
    }

    /// Passes the stops right after one that Steady was told of. If it learns of the later run's
    /// stop first, it isn't told of the earlier one anymore, which would change nothing.
    fn skip_stops(&mut self, who: Actor) {
        let reports = &self.world.truth.reports[who as usize];
        let told = &mut self.told[who as usize];
        while *told > 0 && reports[*told - 1] == Report::Stopped {
            if reports.get(*told) != Some(&Report::Stopped) {
                break;
            }
            *told += 1;
        }
    }
}

/// Plays `history` in a session whose first Turn is open, and panics at the first step after which
/// a report is wrong or missing.
fn play(history: &[Step]) {
    if let Err(Failure { steps, reason }) = try_play(history) {
        let history = &history[..steps];
        panic!("{reason} after the last step of this history:\n\nplay(&{history:?});\n");
    }
}

/// Part of a history in which each actor's transcript catches up at once.
#[derive(Debug, Clone, Copy)]
enum Part {
    One(Step),
    /// Agy writes every line of this actor's transcript that it can by now.
    Flush(Actor),
}

/// The history that `parts` make, or `None` if a step can't come there or if it runs into a known
/// defect.
fn history_of(parts: &[Part]) -> Option<Vec<Step>> {
    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    let mut history = Vec::new();
    for part in parts {
        match *part {
            // A poll right after another reads nothing.
            One(Poll) if world.is_polled => {}
            One(step) => {
                if !world.allows(step) {
                    return None;
                }
                world.step(step);
                history.push(step);
            }
            Flush(of) => {
                while world.allows(Write(of)) {
                    world.step(Write(of));
                    history.push(Write(of));
                }
            }
        }
    }
    world.defects.is_empty().then_some(history)
}

/// `parts` with `Deep` in the place of `Nested`, which starts it and is messaged by `Child` whenever
/// it has to work again.
fn one_level_down(parts: &[Part]) -> Vec<Part> {
    let mut deeper = Vec::new();
    let mut is_nested_stopped = false;
    for part in parts {
        match *part {
            Flush(Nested) => deeper.extend([Flush(Nested), Flush(Deep)]),
            One(Do(Start(Nested))) => {
                deeper.extend([One(Do(Start(Nested))), One(Do(Start(Deep)))]);
                is_nested_stopped = false;
            }
            One(Do(Message(Child, Nested))) => {
                if is_nested_stopped {
                    deeper.push(One(Do(Message(Child, Nested))));
                }
                deeper.push(One(Do(Message(Nested, Deep))));
                is_nested_stopped = false;
            }
            One(Do(Answer(Nested))) => deeper.push(One(Do(Answer(Deep)))),
            One(Do(Message(Parent, Nested))) => deeper.push(One(Do(Message(Parent, Deep)))),
            part => {
                is_nested_stopped |= matches!(part, One(Do(Message(Parent, Child))));
                deeper.push(part);
            }
        }
    }
    deeper
}

/// Plays each of `cases` that [`history_of`] accepts, and the same [`one_level_down`], and returns
/// how many it played.
fn play_cases(cases: &[Vec<Part>]) -> usize {
    let histories: Vec<Vec<Step>> = cases
        .iter()
        .flat_map(|parts| [history_of(parts), history_of(&one_level_down(parts))])
        .flatten()
        .collect();
    let threads = std::thread::available_parallelism().map_or(1, NonZero::get);
    let failed = std::thread::scope(|scope| {
        let workers: Vec<_> = histories
            .chunks(histories.len().div_ceil(threads))
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .filter(|history| try_play(history).is_err())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    if let Some(shortest) = failed.iter().min_by_key(|history| history.len()) {
        println!("{} fail, and this is the shortest:", failed.len());
        play(shortest);
    }
    histories.len()
}

/// Plays `history` like [`play`], and returns how often Steady was told that `who` stopped.
/// [`Player::skip_stops`] accepts one report for several stops in a row, so a history that must
/// report each of them has to count.
fn play_and_count_stops(history: &[Step], who: Actor) -> usize {
    play(history);
    let mut player = Player::new();
    for step in FIRST_PROMPT.iter().chain(history) {
        player.step(*step).unwrap();
    }
    player.stops_told[who as usize]
}

/// How many steps a history took to fail, and why it did.
struct Failure {
    steps: usize,
    reason: String,
}

fn try_play(history: &[Step]) -> Result<(), Failure> {
    let mut player = Player::new();
    for step in FIRST_PROMPT {
        player.step(step).unwrap();
    }
    for (index, step) in history.iter().enumerate() {
        let _guard = PrintOnPanic(&history[..=index]);
        player.step(*step).map_err(|reason| Failure {
            steps: index + 1,
            reason,
        })?;
    }
    Ok(())
}

/// Prints a history if the adapter panics or returns an error at its last step.
struct PrintOnPanic<'a>(&'a [Step]);

impl Drop for PrintOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            println!(
                "panicked at the last step of this history:\n\nplay(&{:?});\n",
                self.0
            );
        }
    }
}

/// What comes before every history.
const FIRST_PROMPT: [Step; 3] = [Do(Prompt), Live, Write(Parent)];

/// Numbers that are the same in each run (SplitMix64).
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, end: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((mixed ^ (mixed >> 31)) >> 33).unwrap() % end
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

/// Every order that begins with `first` and has `more` actions after it.
fn every_order(first: &[Action], more: usize) -> Vec<Vec<Action>> {
    let mut orders = vec![first.to_vec()];
    for _ in 0..more {
        let longer = |order: Vec<Action>| {
            let truth = Truth::after(&order);
            let next = Action::ALL.into_iter().filter(move |it| truth.allows(*it));
            next.map(move |action| [order.as_slice(), &[action]].concat())
        };
        orders = orders.into_iter().flat_map(longer).collect();
    }
    orders
}

/// An order of `len` actions with fewer stops and prompts than others.
fn some_order(len: usize, numbers: &mut Numbers) -> Vec<Action> {
    some_order_from(
        &[],
        len,
        |_, action| {
            // Nothing much can come after this one.
            if action == KillAll(Parent) {
                0
            } else if matches!(action, Start(_) | Message(..) | Answer(_)) {
                3
            } else {
                1
            }
        },
        numbers,
    )
}

/// An order starting with `first` and `more` actions after it, choosing allowed actions by
/// `weight`.
fn some_order_from(
    first: &[Action],
    more: usize,
    weight: impl Fn(&Truth, Action) -> usize,
    numbers: &mut Numbers,
) -> Vec<Action> {
    let mut order = first.to_vec();
    for _ in 0..more {
        let truth = Truth::after(&order);
        let next: Vec<Action> = Action::ALL
            .into_iter()
            .filter(|action| truth.allows(*action))
            .flat_map(|action| vec![action; weight(&truth, action)])
            .collect();
        order.push(numbers.pick(&next));
    }
    order
}

/// How often Stead polls while an order plays out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pacing {
    /// Stead knows of everything before the next action.
    KeepsUp,
    /// Polls are interleaved freely with other steps.
    Interleaved,
    /// Settles and polls once before the first interrupt, then not again until the end.
    PollBeforeInterrupt,
    /// No poll until the order is done and everything is settled.
    PollAtEnd,
}

impl Pacing {
    /// Alternates frequent and delayed modes so `histories: 2` pairs one of each per order.
    const ALL: [Self; 4] = [
        Self::KeepsUp,
        Self::PollBeforeInterrupt,
        Self::Interleaved,
        Self::PollAtEnd,
    ];
}

/// A history in which `order` happens, and every known defect that it runs into.
fn some_history(
    order: &[Action],
    pacing: Pacing,
    numbers: &mut Numbers,
) -> (Vec<Step>, BTreeSet<Rule>) {
    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    let mut history = Vec::new();
    let mut order = order.iter().peekable();
    let mut polled_before_interrupt = false;
    while order.peek().is_some() || !world.is_drained() || !world.is_polled {
        let has_more = order.peek().is_some() || !world.is_drained();
        let before_first_interrupt = order.peek() == Some(&&Interrupt) && !polled_before_interrupt;
        let hold_for_poll = match pacing {
            Pacing::KeepsUp => !(world.is_drained() && (world.is_polled || history.is_empty())),
            Pacing::PollBeforeInterrupt => before_first_interrupt,
            Pacing::Interleaved | Pacing::PollAtEnd => false,
        };
        let allow_poll = match pacing {
            Pacing::KeepsUp | Pacing::Interleaved => true,
            Pacing::PollBeforeInterrupt => {
                !has_more || (before_first_interrupt && world.is_drained())
            }
            Pacing::PollAtEnd => !has_more,
        };
        let allow_leave_out = match world.live.front() {
            Some(LiveItem::Call { .. }) => true,
            Some(LiveItem::Interrupt) => {
                let act = world
                    .acts
                    .iter()
                    .find(|act| act.live == LiveReport::Waiting)
                    .unwrap();
                act.canceled
                    || world.acts[act.index + 1..]
                        .iter()
                        .any(|later| later.action == Prompt)
                    || order.clone().any(|&action| action == Prompt)
            }
            _ => false,
        };
        let next = order.peek().filter(|_| !hold_for_poll);
        let candidates = [
            Live,
            LeaveOut,
            Write(Parent),
            Write(Child),
            Write(Nested),
            Write(Deep),
            Poll,
        ];
        let steps: Vec<Step> = candidates
            .into_iter()
            .filter(|step| {
                world.allows(*step)
                    && (*step != Poll || allow_poll)
                    && (*step != LeaveOut || allow_leave_out)
            })
            .chain(next.map(|action| Do(**action)))
            .collect();
        let mut step = numbers.pick(&steps);
        if step == Do(Interrupt) && numbers.below(2) == 1 {
            step = DoCanceled;
        } else if let Do(Answer(who)) = step
            && numbers.below(2) == 1
        {
            step = DoIdleAnswer(who);
        }
        if step.action().is_some() {
            order.next();
        }
        if pacing == Pacing::PollBeforeInterrupt && step == Poll && before_first_interrupt {
            polled_before_interrupt = true;
        }
        world.step(step);
        history.push(step);
    }
    (history, world.defects)
}

/// How often to look for another history of an order when one runs into a known defect.
const TRIES: usize = 20;

struct Suite {
    orders: Vec<Vec<Action>>,
    histories: usize,
}

fn for_each_case(
    suite: &Suite,
    mut visit: impl FnMut(&[Action], &[Action], Pacing, &mut Numbers) -> bool,
) {
    for (index, order) in suite.orders.iter().enumerate() {
        // A stop at the end shows what the adapter believes to be running.
        let mut stopped = order.clone();
        if Truth::after(order).allows(KillAll(Parent)) {
            stopped.push(KillAll(Parent));
        }
        for number in 0..suite.histories {
            let pacing = Pacing::ALL[(index + number) % Pacing::ALL.len()];
            // Its own numbers keep a history the same when a rule for another one is removed.
            let mut numbers = Numbers((index * suite.histories + number) as u64);
            if !visit(order, &stopped, pacing, &mut numbers) {
                return;
            }
        }
    }
}

/// Draws up to `TRIES` histories of `order`, calling `on_defect` for each defective one.
fn find_history(
    order: &[Action],
    pacing: Pacing,
    numbers: &mut Numbers,
    on_defect: &mut impl FnMut(&[Step], &BTreeSet<Rule>),
) -> Result<Vec<Step>, Defect> {
    let mut defect = None;
    for _ in 0..TRIES {
        let (history, defects) = some_history(order, pacing, numbers);
        let Some(first) = defects.iter().map(|rule| rule.defect()).min() else {
            return Ok(history);
        };
        on_defect(&history, &defects);
        defect = Some(first);
    }
    Err(defect.unwrap())
}

/// Draws up to `TRIES` histories for `stopped`, falling back to `order` when every try fails.
fn find_case_history<'a>(
    order: &'a [Action],
    stopped: &'a [Action],
    pacing: Pacing,
    numbers: &mut Numbers,
    on_defect: &mut impl FnMut(&[Step], &BTreeSet<Rule>),
) -> Result<(&'a [Action], Vec<Step>), Defect> {
    find_history(stopped, pacing, numbers, on_defect)
        .map(|history| (stopped, history))
        .or_else(|_| {
            find_history(order, pacing, numbers, on_defect).map(|history| (order, history))
        })
}
/// Plays each order in `suite` across all [`Pacing`] modes.
fn play_orders(suite: &Suite) {
    let mut played = 0;
    let mut left_out: BTreeMap<Defect, usize> = BTreeMap::new();
    // Played, but only without the stop at the end.
    let mut without_stop: BTreeMap<Defect, usize> = BTreeMap::new();
    let mut failures = Vec::new();
    for_each_case(suite, |order, stopped, pacing, numbers| {
        let mut ignore = |_: &[Step], _: &BTreeSet<Rule>| {};
        let history = find_history(stopped, pacing, numbers, &mut ignore).or_else(|defect| {
            let history = find_history(order, pacing, numbers, &mut ignore)?;
            if stopped.len() > order.len() {
                *without_stop.entry(defect).or_default() += 1;
            }
            Ok(history)
        });
        let history = match history {
            Ok(history) => history,
            Err(defect) => {
                *left_out.entry(defect).or_default() += 1;
                return true;
            }
        };
        played += 1;
        if let Err(Failure { steps, .. }) = try_play(&history) {
            failures.push(history[..steps].to_vec());
        }
        true
    });
    println!("played {played} histories, left out {left_out:?}");
    println!("played only without the stop at the end: {without_stop:?}");
    if let Some(shortest) = failures.iter().min_by_key(|history| history.len()) {
        println!("{} fail, and this is the shortest:", failures.len());
        play(shortest);
    }
    let left_out: usize = left_out.values().sum();
    assert!(played > left_out, "the known defects leave out too much");
}

fn orders_after_a_start() -> Suite {
    Suite {
        orders: every_order(&[Start(Child)], 3),
        histories: 4,
    }
}

fn orders_after_two_starts() -> Suite {
    Suite {
        orders: every_order(&[Start(Child), Start(Nested)], 2),
        histories: 8,
    }
}

fn orders_after_three_starts() -> Suite {
    Suite {
        orders: every_order(&[Start(Child), Start(Nested), Start(Deep)], 2),
        histories: 4,
    }
}

fn orders_after_a_message_to_a_nested_subagent() -> Suite {
    let first = [Start(Child), Start(Nested), Message(Parent, Nested)];
    Suite {
        orders: every_order(&first, 3),
        histories: 1,
    }
}

fn orders_after_an_interrupt() -> Suite {
    let first = [
        Start(Child),
        Start(Nested),
        Message(Parent, Nested),
        Interrupt,
    ];
    Suite {
        orders: every_order(&first, 3),
        histories: 16,
    }
}

fn orders_after_interrupt_and_resume() -> Suite {
    let prefixes: [&[Action]; 4] = [
        &[
            Start(Child),
            Start(Nested),
            Interrupt,
            Prompt,
            Message(Parent, Child),
            Message(Child, Nested),
        ],
        &[
            Start(Child),
            Start(Nested),
            Message(Parent, Nested),
            Interrupt,
            Prompt,
            Message(Parent, Child),
            Message(Child, Nested),
        ],
        &[
            Start(Child),
            Start(Nested),
            Answer(Nested),
            Interrupt,
            Prompt,
            Message(Parent, Child),
            Message(Child, Nested),
        ],
        &[
            Start(Child),
            Start(Nested),
            Answer(Nested),
            Message(Parent, Nested),
            Interrupt,
            Prompt,
            Message(Parent, Child),
            Message(Child, Nested),
        ],
    ];
    let orders = prefixes
        .into_iter()
        .flat_map(|prefix| every_order(prefix, 2))
        .collect();
    Suite {
        orders,
        histories: 2,
    }
}

fn orders_after_a_nested_wake() -> Suite {
    let orders = every_order(
        &[
            Start(Child),
            Start(Nested),
            Start(Deep),
            Answer(Nested),
            Answer(Deep),
        ],
        1,
    );
    Suite {
        orders,
        histories: 16,
    }
}

fn post_interrupt_nested_orders() -> Suite {
    // Fixed seed distinct from the other suites.
    let mut numbers = Numbers(859);
    let active = [Start(Child), Start(Nested)];
    let idle = [Start(Child), Start(Nested), Answer(Nested)];
    let weight = |_: &Truth, action| match action {
        // Nothing much can come after this one; `for_each_case` appends it anyway.
        KillAll(Parent) => 0,
        Interrupt => 4,
        Start(_) | Message(..) | Answer(_) => 3,
        _ => 1,
    };
    let mut orders: Vec<_> = (0..150)
        .map(|_| some_order_from(&active, 10, weight, &mut numbers))
        .collect();
    orders.extend((0..150).map(|_| some_order_from(&idle, 10, weight, &mut numbers)));
    Suite {
        orders,
        histories: 2,
    }
}

fn orders_of_six_actions() -> Suite {
    let mut numbers = Numbers(6);
    let orders = (0..400).map(|_| some_order(6, &mut numbers)).collect();
    Suite {
        orders,
        histories: 2,
    }
}

fn orders_of_ten_actions() -> Suite {
    let mut numbers = Numbers(10);
    let orders = (0..300).map(|_| some_order(10, &mut numbers)).collect();
    Suite {
        orders,
        histories: 2,
    }
}

#[test]
fn every_order_of_three_actions_after_a_start() {
    play_orders(&orders_after_a_start());
}

#[test]
fn every_order_of_two_actions_after_two_starts() {
    play_orders(&orders_after_two_starts());
}

#[test]
fn every_order_of_two_actions_after_three_starts() {
    play_orders(&orders_after_three_starts());
}

/// The session's own agent has messaged `nested`, which the adapter then counts as one of its own
/// Subagents too.
#[test]
fn every_order_of_three_actions_after_a_message_to_a_nested_subagent() {
    play_orders(&orders_after_a_message_to_a_nested_subagent());
}

/// The interrupt ends the run that such a message was for.
#[test]
fn every_order_of_three_actions_after_an_interrupt() {
    play_orders(&orders_after_an_interrupt());
}

#[test]
fn every_order_of_two_actions_after_interrupt_and_resume() {
    play_orders(&orders_after_interrupt_and_resume());
}

#[test]
fn every_order_of_one_action_after_a_nested_wake() {
    play_orders(&orders_after_a_nested_wake());
}

#[test]
fn some_post_interrupt_nested_orders() {
    play_orders(&post_interrupt_nested_orders());
}

#[test]
fn some_orders_of_six_actions() {
    play_orders(&orders_of_six_actions());
}

#[test]
fn some_orders_of_ten_actions() {
    play_orders(&orders_of_ten_actions());
}

const SUITES: &[fn() -> Suite] = &[
    orders_after_a_start,
    orders_after_two_starts,
    orders_after_three_starts,
    orders_after_a_message_to_a_nested_subagent,
    orders_after_an_interrupt,
    orders_after_interrupt_and_resume,
    orders_after_a_nested_wake,
    post_interrupt_nested_orders,
    orders_of_six_actions,
    orders_of_ten_actions,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumePhase {
    Idle,
    Interrupted,
    Prompted,
    ChildWoken,
    NestedResumed,
    Answered,
}

impl ResumePhase {
    fn advance(self, action: Action) -> Self {
        if matches!(
            self,
            Self::Interrupted | Self::Prompted | Self::ChildWoken | Self::NestedResumed
        ) && action.stops(Nested)
        {
            return if action == Interrupt {
                Self::Interrupted
            } else {
                Self::Idle
            };
        }
        match (self, action) {
            (Self::Idle, Interrupt) => Self::Interrupted,
            (Self::Interrupted, Prompt) => Self::Prompted,
            (Self::Prompted, Message(Parent, Child)) => Self::ChildWoken,
            (Self::ChildWoken, Message(Child, Nested)) => Self::NestedResumed,
            (Self::NestedResumed, Answer(Nested)) => Self::Answered,
            _ => self,
        }
    }
}

fn resumed_nested_answer(order: &[Action]) -> (bool, bool) {
    let mut phase = ResumePhase::Idle;
    let mut from_idle = false;
    let mut answered = false;
    let mut answered_from_idle = false;
    for (index, &action) in order.iter().enumerate() {
        let next = phase.advance(action);
        if next == ResumePhase::Interrupted && action == Interrupt {
            let before = Truth::after(&order[..index]);
            from_idle = before.started[Nested as usize]
                && !before.running[Nested as usize]
                && order[..index].contains(&Answer(Nested));
        }
        phase = next;
        if phase == ResumePhase::Answered {
            answered = true;
            answered_from_idle |= from_idle;
            phase = ResumePhase::Idle;
        }
    }
    (answered, answered_from_idle)
}

fn has_single_poll_resumed_nested_answer(history: &[Step]) -> bool {
    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    let mut phase = ResumePhase::Idle;
    let mut answer_end = None;
    for &step in history {
        world.step(step);
        if let Some(action) = step.action() {
            let next = phase.advance(action);
            if next == ResumePhase::Answered && phase != ResumePhase::Answered {
                answer_end = Some(world.line_counts[Child]);
            } else if next == ResumePhase::Idle || next == ResumePhase::Interrupted {
                answer_end = None;
            }
            phase = next;
        } else if step == Poll {
            if phase == ResumePhase::Answered
                && answer_end.is_some_and(|end| world.read()[Child] >= end)
            {
                return true;
            }
            phase = ResumePhase::Idle;
            answer_end = None;
        }
    }
    false
}

#[test]
fn suites_cover_post_interrupt_resumes_multiple_interrupts_and_delayed_polls() {
    let mut saw_resumed_answer = false;
    let mut saw_resumed_answer_from_idle = false;
    let mut saw_post_interrupt_parent_message = false;
    let mut saw_two_interrupts = false;
    let mut saw_single_poll_resume = false;
    let mut post_interrupt_two_interrupts = false;
    let mut post_interrupt_parent_message = false;
    for (suite, is_new_post_interrupt) in [
        (orders_after_interrupt_and_resume as fn() -> Suite, true),
        (post_interrupt_nested_orders as fn() -> Suite, true),
        (orders_after_an_interrupt as fn() -> Suite, false),
        (orders_of_ten_actions as fn() -> Suite, false),
        (orders_of_six_actions as fn() -> Suite, false),
    ] {
        for_each_case(&suite(), |order, stopped, pacing, numbers| {
            let mut ignore = |_: &[Step], _: &BTreeSet<Rule>| {};
            let Ok((played_order, history)) =
                find_case_history(order, stopped, pacing, numbers, &mut ignore)
            else {
                return true;
            };
            let (resumed_answer, resumed_from_idle) = resumed_nested_answer(played_order);
            let has_post_interrupt_parent_message = played_order
                .iter()
                .position(|&action| action == Interrupt)
                .is_some_and(|at| played_order[at + 1..].contains(&Message(Parent, Nested)));
            let has_two_interrupts = played_order
                .iter()
                .filter(|&&action| action == Interrupt)
                .count()
                >= 2;
            saw_resumed_answer |= resumed_answer;
            saw_resumed_answer_from_idle |= resumed_from_idle;
            saw_post_interrupt_parent_message |= has_post_interrupt_parent_message;
            saw_two_interrupts |= has_two_interrupts;
            saw_single_poll_resume |= has_single_poll_resumed_nested_answer(&history);
            if is_new_post_interrupt {
                post_interrupt_two_interrupts |= has_two_interrupts;
                post_interrupt_parent_message |= has_post_interrupt_parent_message;
            }
            !(saw_resumed_answer
                && saw_resumed_answer_from_idle
                && saw_post_interrupt_parent_message
                && saw_two_interrupts
                && saw_single_poll_resume
                && post_interrupt_two_interrupts
                && post_interrupt_parent_message)
        });
    }
    assert!(
        saw_resumed_answer,
        "no played order has a resumed Nested answering after Interrupt -> Prompt -> Message(Parent, Child) -> Message(Child, Nested)"
    );
    assert!(
        saw_resumed_answer_from_idle,
        "no played order has an already-answered idle Nested resuming and answering after an interrupt"
    );
    assert!(
        saw_post_interrupt_parent_message && post_interrupt_parent_message,
        "post-interrupt suites did not play an order with Message(Parent, Nested) after an Interrupt"
    );
    assert!(
        saw_two_interrupts && post_interrupt_two_interrupts,
        "post-interrupt suites did not play an order with at least two Interrupt actions"
    );
    assert!(
        saw_single_poll_resume,
        "no played history has a single Poll spanning Interrupt -> Prompt -> Message(Parent, Child) -> Message(Child, Nested) -> Answer(Nested)"
    );
}

#[derive(Default)]
struct InterleavingCoverage {
    child_polled_before_prompt_stop_notice: bool,
    canceled_before_prompt_stop_notice: bool,
    transcript_only_plain_interrupt: bool,
    transcript_only_canceled_interrupt: bool,
}

impl InterleavingCoverage {
    fn merge(&mut self, other: Self) {
        self.child_polled_before_prompt_stop_notice |= other.child_polled_before_prompt_stop_notice;
        self.canceled_before_prompt_stop_notice |= other.canceled_before_prompt_stop_notice;
        self.transcript_only_plain_interrupt |= other.transcript_only_plain_interrupt;
        self.transcript_only_canceled_interrupt |= other.transcript_only_canceled_interrupt;
    }

    fn is_complete(&self) -> bool {
        self.child_polled_before_prompt_stop_notice
            && self.canceled_before_prompt_stop_notice
            && self.transcript_only_plain_interrupt
            && self.transcript_only_canceled_interrupt
    }
}

fn interleaving_coverage(history: &[Step]) -> InterleavingCoverage {
    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    let mut cov = InterleavingCoverage::default();
    for &step in history {
        let before = world.read();
        let reads_before = world.reads.len();
        world.step(step);
        if step == Poll && world.reads.len() > reads_before {
            let read = world.read();
            let has_child_ahead_of_prompt_notice = world.acts.iter().any(|prompt| {
                prompt.has_stop_notice()
                    && read[Parent] <= prompt.start
                    && world.acts[prompt.index + 1..].iter().any(|child_act| {
                        child_act.transcript != Parent && child_act.is_newly_read(before, read)
                    })
            });
            cov.child_polled_before_prompt_stop_notice |= has_child_ahead_of_prompt_notice;
        }
    }
    let read = world.read();
    for act in &world.acts {
        if act.action != Interrupt {
            continue;
        }
        let has_notice_prompt = world
            .stop_notice_prompt(act)
            .is_some_and(|prompt| prompt.has_stop_notice() && prompt.is_read(read));
        if act.canceled && act.is_read(read) && has_notice_prompt {
            cov.canceled_before_prompt_stop_notice = true;
        }
        let stopped_a_subagent = SUBAGENTS
            .into_iter()
            .any(|who| act.was_running[who as usize]);
        if act.live == LiveReport::LeftOut && stopped_a_subagent && world.is_stop_read(act, read) {
            if act.canceled && has_notice_prompt {
                cov.transcript_only_canceled_interrupt = true;
            } else if !act.canceled {
                cov.transcript_only_plain_interrupt = true;
            }
        }
    }
    cov
}

#[test]
fn suites_cover_per_transcript_flushes_canceled_and_transcript_only_interrupts() {
    let mut covered = InterleavingCoverage::default();
    for suite in [
        orders_after_interrupt_and_resume as fn() -> Suite,
        post_interrupt_nested_orders as fn() -> Suite,
        orders_after_an_interrupt as fn() -> Suite,
        orders_of_ten_actions as fn() -> Suite,
        orders_of_six_actions as fn() -> Suite,
    ] {
        for_each_case(&suite(), |order, stopped, pacing, numbers| {
            let mut ignore = |_: &[Step], _: &BTreeSet<Rule>| {};
            let Ok((_, history)) = find_case_history(order, stopped, pacing, numbers, &mut ignore)
            else {
                return true;
            };
            covered.merge(interleaving_coverage(&history));
            !covered.is_complete()
        });
    }
    assert!(
        covered.child_polled_before_prompt_stop_notice,
        "no played history flushed and polled a post-Prompt child transcript record ahead of Parent's USER_INPUT + STOPPED_NOTICE"
    );
    assert!(
        covered.canceled_before_prompt_stop_notice,
        "no played history wrote and read a PLANNER_RESPONSE status=\"CANCELED\" interrupt record followed by USER_INPUT + STOPPED_NOTICE"
    );
    assert!(
        covered.transcript_only_plain_interrupt,
        "no played history exercised a genuinely transcript-only plain Interrupt (no live Interrupt) stopping a running Subagent"
    );
    assert!(
        covered.transcript_only_canceled_interrupt,
        "no played history exercised a transcript-only Interrupt with CANCELED followed by USER_INPUT + STOPPED_NOTICE"
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerForm {
    SendMessage,
    IdleReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeTrigger {
    Message,
    Wake,
}

// Kept independent of `idle_report_message` to check against `events.rs::idle_report`'s format.
fn answer_form(who: Actor, record: &Value) -> AnswerForm {
    let content = record["content"].as_str().expect("system message content");
    let rest = content
        .strip_prefix("<SYSTEM_MESSAGE>[Message] ")
        .and_then(|rest| rest.strip_suffix("</SYSTEM_MESSAGE>"))
        .unwrap_or_else(|| panic!("unexpected answer wrapper for {who:?}: {record}"));
    let send_prefix = format!("sender={} content=Answer ", who.id());
    let idle_prefix = format!(
        "sender=system content=Subagent {} has gone idle. This was the subagent's most recent response: Answer ",
        who.id()
    );
    if rest.starts_with(&send_prefix) {
        AnswerForm::SendMessage
    } else if rest.starts_with(&idle_prefix) {
        AnswerForm::IdleReport
    } else {
        panic!("unexpected answer transcript record for {who:?}: {record}");
    }
}

#[derive(Default)]
struct AnswerFormCoverage {
    send_message: bool,
    idle_only: bool,
    mixed_send_wake_idle: [bool; 4],
    mixed_send_message_idle: [bool; 4],
}

impl AnswerFormCoverage {
    fn merge(&mut self, other: Self) {
        self.send_message |= other.send_message;
        self.idle_only |= other.idle_only;
        for who in [Child, Nested] {
            let idx = who as usize;
            self.mixed_send_wake_idle[idx] |= other.mixed_send_wake_idle[idx];
            self.mixed_send_message_idle[idx] |= other.mixed_send_message_idle[idx];
        }
    }

    fn is_complete(&self) -> bool {
        self.send_message
            && self.idle_only
            && [Child, Nested].into_iter().all(|who| {
                let idx = who as usize;
                self.mixed_send_wake_idle[idx] && self.mixed_send_message_idle[idx]
            })
    }
}

fn answer_form_coverage(history: &[Step]) -> AnswerFormCoverage {
    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    let mut forms = BTreeMap::new();
    for &step in history {
        let (_, line) = world.step(step);
        if let Some((of, popped)) = line {
            let end = world.written[of];
            if let Some(act) = world.acts.iter().find(|act| {
                act.transcript == of && act.end == end && matches!(act.action, Answer(_))
            }) && let Answer(who) = act.action
            {
                forms.insert(act.index, answer_form(who, &popped.record.to_json()));
            }
        }
    }
    let read = world.read();
    let answers: Vec<_> = world
        .acts
        .iter()
        .filter(|act| matches!(act.action, Answer(_)))
        .collect();
    let mut cov = AnswerFormCoverage {
        send_message: answers.iter().any(|act| {
            act.is_read(read) && forms.get(&act.index) == Some(&AnswerForm::SendMessage)
        }),
        idle_only: !answers.is_empty()
            && answers.iter().all(|act| {
                act.is_read(read) && forms.get(&act.index) == Some(&AnswerForm::IdleReport)
            }),
        ..AnswerFormCoverage::default()
    };
    for who in [Child, Nested] {
        let idx = who as usize;
        let mut pending_send = false;
        let mut resumed_via = None;
        for act in &world.acts {
            if act.action.stops(who) {
                pending_send = false;
                resumed_via = None;
            } else if matches!(act.action, Message(_, target) if target == who) && pending_send {
                resumed_via.get_or_insert(ResumeTrigger::Message);
            } else if let Answer(sub) = act.action
                && sub.starter() == who
                && pending_send
            {
                resumed_via.get_or_insert(ResumeTrigger::Wake);
            } else if act.action == Answer(who) {
                if act.is_read(read)
                    && let Some(&form) = forms.get(&act.index)
                {
                    match form {
                        AnswerForm::SendMessage => {
                            pending_send = true;
                            resumed_via = None;
                        }
                        AnswerForm::IdleReport => {
                            if pending_send && let Some(trigger) = resumed_via {
                                match trigger {
                                    ResumeTrigger::Wake => {
                                        cov.mixed_send_wake_idle[idx] = true;
                                    }
                                    ResumeTrigger::Message => {
                                        cov.mixed_send_message_idle[idx] = true;
                                    }
                                }
                            }
                            pending_send = false;
                            resumed_via = None;
                        }
                    }
                } else {
                    pending_send = false;
                    resumed_via = None;
                }
            }
        }
    }
    cov
}

#[test]
fn suites_cover_idle_reports_and_mixed_completion_forms() {
    let mut covered = AnswerFormCoverage::default();
    for suite in SUITES {
        for_each_case(&suite(), |order, stopped, pacing, numbers| {
            let mut ignore = |_: &[Step], _: &BTreeSet<Rule>| {};
            let Ok((_, history)) = find_case_history(order, stopped, pacing, numbers, &mut ignore)
            else {
                return true;
            };
            covered.merge(answer_form_coverage(&history));
            !covered.is_complete()
        });
        if covered.is_complete() {
            break;
        }
    }
    assert!(
        covered.send_message,
        "no played history read a send_message completion record"
    );
    assert!(
        covered.idle_only,
        "no played history exercised pure sender=system idle-report completions"
    );
    for who in [Child, Nested] {
        let idx = who as usize;
        assert!(
            covered.mixed_send_wake_idle[idx],
            "no played history exercised run 1 send_message -> child answer wake -> run 2 sender=system idle report for {who:?}"
        );
        assert!(
            covered.mixed_send_message_idle[idx],
            "no played history exercised run 1 send_message -> message -> run 2 sender=system idle report for {who:?}"
        );
    }
}

#[test]
fn the_line_read_helpers_reject_a_plain_interrupt() {
    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    world.step(Do(Interrupt));
    let (prompt, interrupt) = (world.acts[0], world.acts[1]);
    let read = Cursors::default();
    let calls: [(&str, &dyn Fn() -> bool); 7] = [
        ("is_read", &|| interrupt.is_read(read)),
        ("is_unread", &|| interrupt.is_unread(read)),
        ("is_newly_read", &|| interrupt.is_newly_read(read, read)),
        ("read_before, first", &|| {
            world.read_before(&interrupt, &prompt)
        }),
        ("read_before, second", &|| {
            world.read_before(&prompt, &interrupt)
        }),
        ("not_read_before, first", &|| {
            world.not_read_before(&interrupt, &prompt)
        }),
        ("not_read_before, second", &|| {
            world.not_read_before(&prompt, &interrupt)
        }),
    ];
    for (helper, call) in calls {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)).expect_err(helper);
        let message = panic.downcast_ref::<String>().expect(helper);
        assert!(message.contains("`is_stop_read`"), "{helper}: {message}");
    }
}

#[test]
fn a_plain_interrupt_is_read_with_its_prompts_stop_notice() {
    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    let history = [
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Do(Interrupt),
        LeaveOut,
        Poll,
    ];
    for step in history {
        world.step(step);
    }
    let (start, interrupt) = (world.acts[1], world.acts[2]);
    // The poll read every line from before the interrupt, but nothing that tells of it.
    assert!(world.read_before_stop(&start, &interrupt));

    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    let history = [
        Do(Start(Child)),
        Live,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ];
    for step in history {
        world.step(step);
    }
    let (start, interrupt) = (world.acts[1], world.acts[2]);
    assert!(!world.read_before_stop(&start, &interrupt));
}

#[test]
fn answer_wake_read_with_unread_task_matches_later_known_ancestor_stop() {
    let defects_of = |history: &[Step]| {
        let mut world = World::default();
        for step in FIRST_PROMPT.iter().chain(history) {
            world.step(*step);
        }
        world.defects
    };

    // `Nested` answers, `Deep` answers (waking `Nested`), `Child` runs `KillAll(Child)` (stopping
    // `Nested`, unread until the final poll), and `Parent` runs `KillAll(Parent)` (read in an
    // earlier poll while `Start(Deep)` is still unread). The wake poll then reads `Start(Deep)`
    // and `Answer(Deep)` together under the already-known `KillAll(Parent)`, which is
    // indistinguishable from `Deep` answering before `Nested`.
    let later_known_ancestor_stop = [
        Do(Start(Child)),
        Write(Parent),
        Write(Parent),
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Poll,
        Write(Deep),
        Write(Child),
        Live,
        Do(Answer(Deep)),
        Do(KillAll(Child)),
        Write(Nested),
        Poll,
        Do(KillAll(Parent)),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Child),
        Write(Child),
        LeaveOut,
        Write(Child),
        Write(Nested),
        Poll,
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Child),
        Poll,
    ];
    assert_eq!(
        defects_of(&later_known_ancestor_stop),
        BTreeSet::from([Rule::AnswerWakeReadWithUnreadTask])
    );

    // Opposite-truth twin (`Deep` answers before `Nested`, so `Nested` is idle at both kills)
    // produces the same live events and transcript visibility at every poll and passes under
    // `AgyAdapter`'s no-false-`Stopped` tie-breaker.
    let deep_answered_first = [
        Do(Start(Child)),
        Write(Parent),
        Write(Parent),
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Deep)),
        Do(Answer(Nested)),
        Poll,
        Write(Deep),
        Write(Child),
        Live,
        Do(KillAll(Child)),
        Write(Nested),
        Poll,
        Do(KillAll(Parent)),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Child),
        Write(Child),
        LeaveOut,
        Write(Child),
        Write(Nested),
        Poll,
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Child),
        Poll,
    ];
    assert!(try_play(&deep_answered_first).is_ok());

    // Negative control: when neither `KillAll(Child)` nor `KillAll(Parent)` is known at the wake
    // poll (both are flushed only for the final poll), `Nested` is not yet idle-stopped when
    // `Answer(Deep)` is read, so `Answer(Deep)` wakes `Nested` into `running_nested` and the final
    // poll reports `Nested Stopped`.
    let stop_known_only_after_wake_poll = [
        Do(Start(Child)),
        Write(Parent),
        Write(Parent),
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Poll,
        Write(Deep),
        Write(Child),
        Live,
        Do(Answer(Deep)),
        Do(KillAll(Child)),
        Write(Nested),
        Poll,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Nested),
        Write(Nested),
        Poll,
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
    ];
    assert!(defects_of(&stop_known_only_after_wake_poll).is_empty());
    play(&stop_known_only_after_wake_poll);

    // Narrowing check: a later known stop *after* an intervening starter resume of `who` does not
    // make an unread earlier `first_stop` count as known for `AnswerWakeReadWithUnreadTask`.
    let stop_after_starter_resume = [
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Answer(Deep)),
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Interrupt),
        Live,
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
    ];
    assert!(!defects_of(&stop_after_starter_resume).contains(&Rule::AnswerWakeReadWithUnreadTask));
}

#[test]
fn world_materializes_expected_records_for_every_action() {
    let next_record =
        |world: &mut World, of: Actor| world.step(Write(of)).1.unwrap().1.record.to_json();
    let assert_live_call =
        |world: &mut World, expected_name: &str, expected_result: usize, expected_args: Value| {
            match world.step(Live).0.unwrap() {
                LiveItem::Call {
                    kind,
                    index,
                    result,
                } => {
                    assert_eq!(kind.name(), expected_name);
                    assert_eq!(result, expected_result);
                    assert_eq!(kind.args(index), expected_args);
                }
                other => panic!("expected LiveItem::Call, got {other:?}"),
            }
        };

    let mut world = World::default();

    // Prompt 1 (no stop notice)
    assert!(matches!(world.step(Do(Prompt)), (None, None)));
    assert_eq!(world.step(Live).0, Some(LiveItem::Prompt(1)));
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "USER_INPUT",
            "status": "DONE",
            "content": "<USER_REQUEST>\nPrompt 1\n</USER_REQUEST>"
        })
    );

    // Start(Child) (act index 1)
    world.step(Do(Start(Child)));
    assert_live_call(
        &mut world,
        "invoke_subagent",
        2,
        json!({ "Role": "child", "Prompt": "Go", "toolSummary": "Call 1" }),
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{
                "name": "invoke_subagent",
                "args": { "Role": "child", "Prompt": "Go", "toolSummary": "Call 1" }
            }]
        })
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "GENERIC",
            "status": "DONE",
            "content": "Started {\"conversationId\":\"child\"}."
        })
    );
    assert_eq!(
        next_record(&mut world, Child),
        json!({
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>[Message] sender=parent content=Go</SYSTEM_MESSAGE>"
        })
    );

    // Start(Nested) (act index 2, no live item)
    world.step(Do(Start(Nested)));
    assert_eq!(
        next_record(&mut world, Child),
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{
                "name": "invoke_subagent",
                "args": { "Role": "nested", "Prompt": "Go", "toolSummary": "Call 2" }
            }]
        })
    );
    assert_eq!(
        next_record(&mut world, Child),
        json!({
            "type": "GENERIC",
            "status": "DONE",
            "content": "Started {\"conversationId\":\"nested\"}."
        })
    );
    assert_eq!(
        next_record(&mut world, Nested),
        json!({
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>[Message] sender=child content=Go</SYSTEM_MESSAGE>"
        })
    );

    // Message(Parent, Child) delivered (act index 3)
    world.step(Do(Message(Parent, Child)));
    assert_eq!(world.acts[3].delivery_end, 4);
    assert_live_call(
        &mut world,
        "send_message",
        4,
        json!({ "Recipient": "child", "Message": "More", "toolSummary": "Call 3" }),
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{
                "name": "send_message",
                "args": { "Recipient": "child", "Message": "More", "toolSummary": "Call 3" }
            }]
        })
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({ "type": "GENERIC", "status": "DONE", "content": "Sent." })
    );
    assert_eq!(
        next_record(&mut world, Child),
        json!({
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>[Message] sender=parent content=More</SYSTEM_MESSAGE>"
        })
    );

    // Answer(Nested) normal (act index 4) and DoIdleAnswer(Child) (act index 5)
    world.step(Do(Answer(Nested)));
    assert_eq!(
        next_record(&mut world, Child),
        json!({
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>[Message] sender=nested content=Answer 1</SYSTEM_MESSAGE>"
        })
    );
    world.step(DoIdleAnswer(Child));
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>[Message] sender=system content=Subagent child has gone idle. This was the subagent's most recent response: Answer 2</SYSTEM_MESSAGE>"
        })
    );

    // DoCanceled (act index 6), then Prompt 2 with stop notice (act index 7)
    world.step(DoCanceled);
    assert_eq!(world.step(Live).0, Some(LiveItem::Interrupt));
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "CANCELED",
            "content": "partial",
            "tool_calls": []
        })
    );
    world.step(Do(Prompt));
    assert_eq!(world.step(Live).0, Some(LiveItem::Prompt(2)));
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "USER_INPUT",
            "status": "DONE",
            "content": "<USER_REQUEST>\nPrompt 2\n</USER_REQUEST>"
        })
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>[Message] sender=system content=All your subagents were stopped.</SYSTEM_MESSAGE>"
        })
    );

    // Message(Parent, Nested) cut off (act index 8): delivery_end == 0, no line on Nested
    world.step(Do(Message(Parent, Nested)));
    assert_eq!(world.acts[8].delivery_end, 0);
    assert!(world.lines[Nested as usize].is_empty());
    world.step(Live);
    world.step(Write(Parent));
    world.step(Write(Parent));

    // Kill(Parent, Child) (act index 9)
    world.step(Do(Kill(Parent, Child)));
    assert_live_call(
        &mut world,
        "manage_subagents",
        12,
        json!({ "Action": "kill", "ConversationIds": ["child"], "toolSummary": "Call 9" }),
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{
                "name": "manage_subagents",
                "args": { "Action": "kill", "ConversationIds": ["child"], "toolSummary": "Call 9" }
            }]
        })
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({ "type": "GENERIC", "status": "DONE", "content": "Killed." })
    );

    // Plain Interrupt adds no transcript line; KillAll(Parent) on a fresh world.
    let mut world = World::default();
    world.step(Do(Prompt));
    world.step(Live);
    world.step(Write(Parent));
    world.step(Do(Start(Child)));
    world.step(Live);
    world.step(Write(Parent));
    world.step(Write(Parent));
    world.step(Write(Child));
    world.step(Do(KillAll(Parent)));
    assert_live_call(
        &mut world,
        "manage_subagents",
        4,
        json!({ "Action": "kill_all", "toolSummary": "Call 2" }),
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "tool_calls": [{
                "name": "manage_subagents",
                "args": { "Action": "kill_all", "toolSummary": "Call 2" }
            }]
        })
    );
    assert_eq!(
        next_record(&mut world, Parent),
        json!({ "type": "GENERIC", "status": "DONE", "content": "Killed." })
    );
    world.step(Do(Interrupt));
    assert!(world.lines[Parent as usize].is_empty());
    assert_eq!(world.step(Live).0, Some(LiveItem::Interrupt));
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Samples {
    passed: usize,
    failed: usize,
}

fn sample_histories<'a>(
    histories: impl IntoIterator<Item = &'a [Step]>,
    min_samples: usize,
    max_samples: usize,
    mut try_one: impl FnMut(&[Step]) -> bool,
) -> Samples {
    let mut samples = Samples::default();
    for history in histories.into_iter().take(max_samples) {
        if samples.failed > 0 && samples.passed + samples.failed >= min_samples {
            break;
        }
        if try_one(history) {
            samples.passed += 1;
        } else {
            samples.failed += 1;
        }
    }
    samples
}

#[test]
fn sample_histories_stops_on_first_failure_by_default_and_respects_bounds() {
    let histories: [&[Step]; 5] = [&[Poll], &[Poll], &[Poll], &[Poll], &[Poll]];

    let mut calls = 0;
    let first_fail = sample_histories(histories, 1, 10, |_| {
        calls += 1;
        false
    });
    assert_eq!(
        first_fail,
        Samples {
            passed: 0,
            failed: 1
        }
    );
    assert_eq!(calls, 1);

    let mut calls = 0;
    let pass_then_fail = sample_histories(histories, 1, 10, |_| {
        calls += 1;
        calls < 3
    });
    assert_eq!(
        pass_then_fail,
        Samples {
            passed: 2,
            failed: 1
        }
    );
    assert_eq!(calls, 3);

    let mut calls = 0;
    let with_min_samples = sample_histories(histories, 4, 10, |_| {
        calls += 1;
        !matches!(calls, 3 | 4)
    });
    assert_eq!(
        with_min_samples,
        Samples {
            passed: 2,
            failed: 2
        }
    );
    assert_eq!(calls, 4);

    let mut calls = 0;
    let all_pass = sample_histories(histories, 1, 3, |_| {
        calls += 1;
        true
    });
    assert_eq!(
        all_pass,
        Samples {
            passed: 3,
            failed: 0
        }
    );
    assert_eq!(calls, 3);

    let empty = sample_histories([], 1, 10, |_| panic!("should not be called"));
    assert_eq!(
        empty,
        Samples {
            passed: 0,
            failed: 0
        }
    );
}

#[test]
fn every_defect_reproduces_a_failure() {
    /// How many histories to play per rule when `AGY_ORDERS_RULE_STATS=1` is set.
    const SAMPLES: usize = 200;
    /// How many to play before calling a rule stale. A broad one can pass hundreds in a row.
    const MAX_SAMPLES: usize = 2000;
    let min_samples = if std::env::var_os("AGY_ORDERS_RULE_STATS").is_some_and(|v| v == "1") {
        SAMPLES
    } else {
        1
    };
    let mut cases = Vec::new();
    for suite in SUITES {
        for_each_case(&suite(), |order, stopped, pacing, numbers| {
            cases.push((order.to_vec(), stopped.to_vec(), pacing, numbers.0));
            true
        });
    }
    let threads = std::thread::available_parallelism().map_or(1, NonZero::get);
    // Every try, though `play_orders` stops at the first that no rule leaves out. The later ones
    // have the only failing histories of some rules.
    let sole_rule_histories = |cases: &[(Vec<Action>, Vec<Action>, Pacing, u64)]| {
        let mut found = Vec::new();
        for (order, stopped, pacing, seed) in cases {
            let mut numbers = Numbers(*seed);
            for order in [stopped, order] {
                for _ in 0..TRIES {
                    let (history, rules) = some_history(order, *pacing, &mut numbers);
                    if let (Some(&rule), 1) = (rules.first(), rules.len()) {
                        found.push((rule, history));
                    }
                }
            }
        }
        found
    };
    // Joined in the order of the cases, so each run plays the same samples.
    let found: Vec<(Rule, Vec<Step>)> = std::thread::scope(|scope| {
        let workers: Vec<_> = cases
            .chunks(cases.len().div_ceil(threads))
            .map(|chunk| scope.spawn(move || sole_rule_histories(chunk)))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    let play_samples = |rule: Rule| {
        let of_rule = found
            .iter()
            .filter(|(of, _)| *of == rule)
            .map(|(_, history)| history.as_slice());
        sample_histories(of_rule, min_samples, MAX_SAMPLES, |history| {
            try_play(history).is_ok()
        })
    };
    let samples: Vec<(Rule, Samples)> = std::thread::scope(|scope| {
        let workers: Vec<_> = Rule::ALL
            .iter()
            .map(|&rule| (rule, scope.spawn(move || play_samples(rule))))
            .collect();
        workers
            .into_iter()
            .map(|(rule, worker)| (rule, worker.join().unwrap()))
            .collect()
    });
    for (rule, Samples { passed, failed }) in &samples {
        println!(
            "{:?}::{rule:?}: tried {}, passed {passed}, failed {failed}",
            rule.defect(),
            passed + failed
        );
    }
    let stale: Vec<_> = samples
        .iter()
        .filter(|(_, of_rule)| of_rule.failed == 0)
        .map(|(rule, of_rule)| format!("{rule:?} (tried {} sole-rule histories)", of_rule.passed))
        .collect();
    assert!(
        stale.is_empty(),
        "rules that no longer reproduce a failing history: {}",
        stale.join(", ")
    );
}

#[test]
fn a_subagent_started_by_a_resumed_child_after_an_interrupt_can_resume_its_own_child() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Answer(Deep)),
        Write(Nested),
        Do(Message(Nested, Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_direct_child_whose_live_stop_was_replaced_by_an_earlier_answer_still_stops_if_woken_before_the_stop()
 {
    play(&[
        Poll,
        Do(Start(Child)),
        LeaveOut,
        Write(Parent),
        Do(Start(Nested)),
        Do(Answer(Child)),
        Write(Parent),
        Write(Child),
        Do(Answer(Nested)),
        Do(KillAll(Child)),
        Do(Kill(Parent, Child)),
        LeaveOut,
        Write(Child),
        Do(Interrupt),
        Poll,
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Live,
        Poll,
        Do(Prompt),
        Write(Child),
        Live,
        Do(Interrupt),
        Do(Prompt),
        Do(Interrupt),
        Poll,
        Write(Child),
        Live,
        Live,
        Live,
        Poll,
        Write(Child),
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Do(Prompt),
        Poll,
        Write(Parent),
        Poll,
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_same_poll_root_message_after_child_answer_wakes_child_even_with_unread_start() {
    play(&[
        Do(Start(Child)),
        Do(Start(Nested)),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Deep)),
        LeaveOut,
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Answer(Child)),
        Write(Parent),
        Do(Answer(Nested)),
        Do(Answer(Child)),
        Write(Child),
        Write(Parent),
        Do(Message(Parent, Nested)),
        Write(Parent),
        LeaveOut,
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Write(Parent),
        Write(Nested),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Write(Nested),
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Do(Message(Parent, Nested)),
        Do(Message(Parent, Nested)),
        Live,
        Live,
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_left_out_parent_stop_after_child_answered_stops_nested_once() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Answer(Child)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
    for stop in [KillAll(Parent), Kill(Parent, Child)] {
        play(&[
            Do(Start(Child)),
            Live,
            Write(Parent),
            Write(Parent),
            Write(Child),
            Poll,
            Do(Start(Nested)),
            Do(Answer(Child)),
            Write(Child),
            Write(Child),
            Write(Nested),
            Write(Parent),
            Poll,
            Do(stop),
            LeaveOut,
            Write(Parent),
            Write(Parent),
            Poll,
        ]);
    }
}

#[test]
fn a_canceled_response_without_a_stop_notice_stops_a_running_subagent() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        DoCanceled,
        LeaveOut,
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_canceled_response_stops_the_nested_subagent_of_an_idle_child_whose_start_is_unread() {
    play(&[
        Do(Start(Child)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Nested),
        Write(Child),
        Do(Answer(Child)),
        DoCanceled,
        Write(Parent),
        LeaveOut,
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_canceled_response_stops_a_nested_subagent_whose_message_from_an_idle_child_is_unread() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Child, Nested)),
        Do(Answer(Child)),
        DoCanceled,
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn a_start_from_before_a_canceled_response_that_is_read_after_it_starts_a_stopped_subagent() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        DoCanceled,
        LeaveOut,
        Write(Parent),
        Poll,
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_message_from_before_a_canceled_response_that_is_read_after_it_leaves_its_recipient_stopped() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Child, Nested)),
        DoCanceled,
        LeaveOut,
        Write(Parent),
        Poll,
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_nested_answer_from_before_a_canceled_response_that_is_read_after_it_stops_the_woken_child() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Answer(Nested)),
        DoCanceled,
        LeaveOut,
        Write(Parent),
        Poll,
        Write(Child),
        Poll,
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_late_transcript_only_interrupt_does_not_stop_a_nested_subagent_started_after_it() {
    // Exact reproduction from #932 (plain transcript-only interrupt).
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // Same history with a `CANCELED` record before `Prompt` + `STOPPED_NOTICE`, both split and
    // combined with the follow-up prompt.
    for split_canceled in [false, true] {
        let mut history = vec![
            Do(Start(Child)),
            Live,
            Write(Parent),
            Write(Parent),
            Write(Child),
            Poll,
            DoCanceled,
            LeaveOut,
            Do(Prompt),
            Live,
            Do(Message(Parent, Child)),
            Live,
            Do(Start(Nested)),
            Write(Child),
            Write(Child),
            Write(Child),
            Write(Nested),
            Poll,
            Write(Parent),
        ];
        if split_canceled {
            history.push(Poll);
        }
        history.extend([
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Poll,
        ]);
        play(&history);
    }

    // Control case: a nested Subagent started *before* the transcript-only interrupt is still
    // reported `Stopped`.
    for interrupt in [Do(Interrupt), DoCanceled] {
        let mut history = vec![
            Do(Start(Child)),
            Live,
            Write(Parent),
            Write(Parent),
            Write(Child),
            Poll,
            Do(Start(Nested)),
            Write(Child),
            Write(Child),
            Write(Nested),
            interrupt,
            LeaveOut,
            Do(Prompt),
            Live,
            Do(Message(Parent, Child)),
            Live,
            Poll,
        ];
        if interrupt == DoCanceled {
            history.push(Write(Parent));
        }
        history.extend([
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Poll,
        ]);
        play(&history);
    }
}

#[test]
fn a_late_transcript_only_interrupt_does_not_stop_an_idle_nested_subagent_messaged_after_it() {
    for interrupt in [Do(Interrupt), DoCanceled] {
        let mut history = vec![
            Do(Start(Child)),
            Live,
            Write(Parent),
            Write(Parent),
            Write(Child),
            Do(Start(Nested)),
            Write(Child),
            Write(Child),
            Write(Nested),
            Do(Answer(Nested)),
            Write(Child),
            Poll,
            interrupt,
            LeaveOut,
            Do(Prompt),
            Live,
            Do(Message(Parent, Child)),
            Live,
            Do(Message(Child, Nested)),
            Write(Child),
            Write(Child),
            Write(Child),
            Write(Nested),
            Poll,
        ];
        if interrupt == DoCanceled {
            history.push(Write(Parent));
        }
        history.extend([
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Poll,
            // Answering and then messaging `nested` from `parent` proves the late interrupt
            // neither stopped `nested` nor left it cut off.
            Do(Answer(Nested)),
            Write(Child),
            Poll,
            Do(Message(Parent, Nested)),
            Live,
            Write(Parent),
            Write(Parent),
            Write(Nested),
            Poll,
            Do(KillAll(Parent)),
            Live,
            Write(Parent),
            Write(Parent),
            Poll,
        ]);
        play(&history);
    }
}

#[test]
fn a_late_transcript_only_interrupt_stops_pre_interrupt_run_of_a_resumed_nested_subagent_once() {
    // `nested` was running before the transcript-only interrupt, resumed by `child` after it,
    // and answered before `parent` flushed the stop notice and a later `kill_all`: `nested` must
    // report `Stopped` for its pre-interrupt run before `Completed` for its post-interrupt run.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        DoIdleAnswer(Nested),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_late_transcript_only_interrupt_with_live_parent_message_to_resumed_idle_nested_does_not_stop_it()
 {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        DoIdleAnswer(Nested),
        Write(Child),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Message(Child, Nested)),
        Do(Message(Parent, Nested)),
        Live,
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_late_transcript_only_interrupt_does_not_stop_a_deep_subagent_read_before_child_resume() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Message(Child, Nested)),
        Do(Start(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn held_answer_does_not_preserve_a_pre_answer_parent_message_run_after_a_steer() {
    // Idle `nested` receives `Message(Parent, Nested)`, then a steer `Prompt` +
    // `Message(Parent, Child)` + `Message(Child, Nested)` + `Answer(Nested)` (no interrupt).
    // Poll 2 holds `Answer(Nested)`; Poll 3 reads the pre-answer `Message(Parent, Nested)` and
    // releases `Answer(Nested)`, which must clear `nested`'s run so a later left-out `KillAll`
    // does not emit a false `Nested Stopped`.
    for send_nested_live in [true, false] {
        play(&[
            Do(Start(Child)),
            Live,
            Write(Parent),
            Write(Parent),
            Write(Child),
            Do(Start(Nested)),
            Write(Child),
            Write(Child),
            Write(Nested),
            Do(Answer(Nested)),
            Write(Child),
            Poll,
            Do(Message(Parent, Nested)),
            if send_nested_live { Live } else { LeaveOut },
            Do(Prompt),
            Live,
            Do(Message(Parent, Child)),
            Live,
            Do(Message(Child, Nested)),
            Do(Answer(Nested)),
            Write(Child),
            Write(Child),
            Write(Child),
            Write(Child),
            Write(Nested),
            Write(Nested),
            Poll,
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Write(Parent),
            Poll,
            Do(KillAll(Parent)),
            LeaveOut,
            Write(Parent),
            Write(Parent),
            Poll,
        ]);
    }
}

#[test]
fn a_late_transcript_only_interrupt_does_not_stop_an_idle_nested_woken_by_deep_before_child_resume()
{
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Start(Deep)),
        Do(Answer(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn a_late_transcript_only_interrupt_orders_deep_stopped_before_post_interrupt_answer_before_child_resume()
 {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Message(Nested, Deep)),
        Do(Answer(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn a_late_canceled_interrupt_does_not_stop_an_idle_child_woken_by_a_post_interrupt_nested_answer() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        DoCanceled,
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Answer(Nested)),
        Write(Child),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_late_transcript_only_interrupt_still_stops_a_direct_child_resumed_before_it_even_after_post_interrupt_wake()
 {
    // Plain interrupt (`USER_INPUT` + stop notice, `stop_parent_subagent` path).
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // `CANCELED` record (`apply_transcript_only_interrupt` path).
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        DoCanceled,
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // Control: when `Child` also finished its pre-interrupt message before the late `CANCELED`
    // interrupt, `Child` was idle again at the interrupt and must not emit a false `Stopped`.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Answer(Child)),
        DoCanceled,
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn nested_start_and_answer_read_at_parent_kill_all_still_stops_on_later_pre_stop_wake() {
    play(&[
        Poll,
        Do(Start(Child)),
        Do(Start(Nested)),
        Write(Nested),
        Live,
        Write(Child),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Start(Deep)),
        DoIdleAnswer(Nested),
        Write(Deep),
        Do(Answer(Deep)),
        Do(Kill(Nested, Deep)),
        Write(Child),
        Write(Child),
        Do(KillAll(Parent)),
        Write(Parent),
        Write(Parent),
        Poll,
        Live,
        Poll,
        Write(Nested),
        Poll,
        Write(Nested),
        Poll,
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn nested_start_and_answer_read_at_interrupt_stop_notice_still_stops_on_later_pre_stop_wake() {
    play(&[
        Do(Start(Child)),
        Do(Start(Nested)),
        Write(Child),
        Poll,
        Live,
        Write(Child),
        Do(Start(Deep)),
        Write(Child),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Write(Child),
        Write(Nested),
        Do(Interrupt),
        Live,
        Write(Deep),
        Poll,
        Write(Parent),
        Write(Nested),
        Poll,
        Write(Nested),
        Write(Parent),
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn nested_start_and_answer_read_at_canceled_interrupt_still_stops_on_later_pre_stop_wake() {
    play(&[
        Do(Start(Child)),
        Do(Start(Nested)),
        Write(Child),
        Poll,
        Live,
        Write(Child),
        Do(Start(Deep)),
        Write(Child),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Write(Child),
        Write(Nested),
        DoCanceled,
        Live,
        Write(Deep),
        Poll,
        Write(Parent),
        Write(Nested),
        Poll,
        Write(Nested),
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn nested_start_and_answer_read_after_live_only_interrupt_still_stops_on_later_pre_stop_wake() {
    play(&[
        Poll,
        Do(Start(Child)),
        Write(Child),
        LeaveOut,
        Do(Start(Nested)),
        Write(Nested),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Parent),
        Do(Start(Deep)),
        Write(Deep),
        Do(Answer(Nested)),
        Write(Nested),
        Write(Child),
        DoIdleAnswer(Deep),
        Do(Interrupt),
        Live,
        Poll,
        Write(Nested),
        Poll,
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn nested_start_and_answer_read_after_earlier_parent_kill_still_stops_on_later_pre_stop_wake() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(Kill(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn nested_start_and_answer_read_with_post_stop_root_message_still_stops_on_later_pre_stop_wake() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(KillAll(Parent)),
        Live,
        Do(Message(Parent, Nested)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn nested_start_under_idle_interrupted_child_stays_cut_off_ahead_of_later_live_interrupt() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Do(Interrupt),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn nested_start_messaged_from_parent_and_killed_by_child_still_stops_on_later_pre_stop_wake() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(Kill(Child, Nested)),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn nested_second_answer_and_pre_stop_starter_message_read_with_parent_kill_all_reports_stopped() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
    ]);
}

#[test]
fn nested_second_answer_before_next_poll_pre_stop_starter_message_reports_stopped() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
    ]);
}

#[test]
fn messaged_with_start_excess_answer_before_next_poll_starter_message_reports_stopped() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
    ]);
}

#[test]
fn a_live_interrupt_after_a_left_out_start_still_stops_child_when_read_later() {
    play(&[
        Do(Start(Child)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn a_live_interrupt_after_a_left_out_parent_message_still_stops_child_after_earlier_answer() {
    play(&[
        Poll,
        Do(Start(Child)),
        Do(Answer(Child)),
        Poll,
        Write(Child),
        Poll,
        Do(Message(Parent, Child)),
        Do(Interrupt),
        Live,
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Live,
        Poll,
        Write(Child),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn nested_second_answer_and_second_stop_before_pre_stop_starter_message_reports_stopped() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Do(Interrupt),
        Live,
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
    ]);
}

#[test]
fn messaged_with_start_pre_stop_starter_message_after_answer_still_stops_nested() {
    play(&[
        Do(Interrupt),
        Do(Prompt),
        LeaveOut,
        Live,
        Do(Start(Child)),
        LeaveOut,
        Do(Start(Nested)),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Do(Message(Child, Nested)),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Message(Parent, Child)),
        Live,
        Do(Kill(Parent, Child)),
        Write(Child),
        Do(Prompt),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Live,
        Write(Parent),
        Do(Message(Parent, Nested)),
        Live,
        Write(Parent),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn an_unread_nested_start_before_interrupt_is_still_stopped_after_child_resumes() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn a_post_interrupt_starter_message_and_answer_before_second_stop_preserves_first_interrupt_stop() {
    play(&[
        Do(Start(Child)),
        Write(Child),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Do(Start(Nested)),
        Write(Nested),
        Write(Child),
        Write(Child),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        Live,
        Write(Nested),
        LeaveOut,
        Write(Child),
        DoIdleAnswer(Nested),
        Write(Parent),
        Write(Parent),
        DoCanceled,
        Write(Child),
        LeaveOut,
        Write(Child),
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_post_interrupt_starter_message_and_answer_before_second_live_interrupt_does_not_emit_second_stop()
 {
    play(&[
        Do(Start(Child)),
        LeaveOut,
        Do(Start(Nested)),
        DoIdleAnswer(Nested),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Nested),
        Do(Message(Parent, Nested)),
        Write(Parent),
        Live,
        Write(Nested),
        Write(Child),
        Write(Child),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Interrupt),
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Do(Message(Child, Nested)),
        Write(Nested),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Do(Answer(Nested)),
        Write(Child),
        Write(Parent),
        Do(Interrupt),
        Write(Child),
        Write(Parent),
        Write(Child),
        Live,
        Poll,
    ]);
}

#[test]
fn an_unread_nested_start_before_interrupt_is_cut_off_even_when_child_resumes_in_same_poll() {
    play(&[
        Do(Start(Child)),
        Write(Child),
        Do(Start(Nested)),
        Write(Nested),
        Do(Message(Parent, Nested)),
        Write(Child),
        Live,
        Live,
        Do(Interrupt),
        Write(Parent),
        Live,
        Write(Parent),
        Write(Nested),
        Write(Child),
        Write(Parent),
        Do(Prompt),
        Do(Message(Parent, Nested)),
        Write(Parent),
        Live,
        Live,
        Do(Message(Parent, Child)),
        Write(Parent),
        LeaveOut,
        Write(Child),
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn a_pre_stop_starter_message_after_earlier_interrupt_clears_cut_off_for_later_parent_message() {
    play(&[
        Poll,
        Do(Start(Child)),
        Poll,
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Write(Child),
        Write(Parent),
        Write(Child),
        DoCanceled,
        Do(Prompt),
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        Write(Nested),
        Do(Answer(Nested)),
        Live,
        Live,
        Poll,
        Live,
        LeaveOut,
        Poll,
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Write(Parent),
        Do(KillAll(Parent)),
        Live,
        Poll,
        Write(Parent),
        Poll,
        Write(Child),
        Poll,
        Write(Child),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn an_unread_nested_start_before_interrupt_followed_by_child_resume_and_nested_resume_reports_stopped()
 {
    play(&[
        Poll,
        Do(Start(Child)),
        LeaveOut,
        Write(Child),
        Do(Start(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Write(Parent),
        Write(Parent),
        Live,
        Write(Nested),
        Poll,
        Write(Child),
        Write(Parent),
        Do(Message(Parent, Child)),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Do(Message(Child, Nested)),
        LeaveOut,
        Poll,
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn a_live_interrupt_after_a_left_out_nested_message_does_not_emit_a_second_stop() {
    play(&[
        Do(Start(Child)),
        Do(Start(Nested)),
        Write(Child),
        Poll,
        Live,
        Write(Child),
        Do(Message(Parent, Nested)),
        Write(Child),
        DoCanceled,
        Do(Prompt),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Live,
        Do(KillAll(Parent)),
        Write(Parent),
        Live,
        Live,
        LeaveOut,
        Poll,
        Write(Parent),
        Poll,
        Write(Nested),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Nested),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn child_kill_after_pre_stop_starter_message_in_later_epoch_does_not_duplicate_stop() {
    play(&[
        Poll,
        Do(Start(Child)),
        LeaveOut,
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Poll,
        Write(Child),
        Write(Nested),
        Write(Parent),
        Do(Message(Parent, Nested)),
        DoCanceled,
        Write(Nested),
        Do(Prompt),
        Do(Message(Parent, Child)),
        Poll,
        Do(Message(Child, Nested)),
        Write(Parent),
        Live,
        LeaveOut,
        Poll,
        Live,
        LeaveOut,
        Do(Kill(Child, Nested)),
        Write(Nested),
        Poll,
        Write(Child),
        DoIdleAnswer(Child),
        Poll,
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Write(Child),
        Write(Parent),
        Write(Child),
        Do(KillAll(Parent)),
        Live,
        Write(Child),
        Poll,
        Write(Child),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn post_interrupt_nested_start_of_deep_and_canceled_answer_does_not_duplicate_stop() {
    play(&[
        Poll,
        Do(Start(Child)),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Live,
        Do(Start(Nested)),
        DoIdleAnswer(Nested),
        Write(Child),
        Do(Message(Parent, Nested)),
        Live,
        Write(Child),
        Do(Start(Deep)),
        Write(Nested),
        Write(Child),
        Poll,
        Write(Nested),
        Do(Prompt),
        Live,
        Do(Interrupt),
        Write(Parent),
        Live,
        Write(Nested),
        Write(Parent),
        Write(Deep),
        Poll,
        Do(Prompt),
        Write(Parent),
        Poll,
        Live,
        Write(Parent),
        Poll,
        Write(Parent),
        Do(Message(Parent, Child)),
        Live,
        Poll,
        Write(Parent),
        Write(Child),
        Poll,
        Write(Parent),
        Do(Message(Child, Nested)),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Nested),
        DoCanceled,
        Poll,
        Write(Child),
        LeaveOut,
        Write(Parent),
        Write(Child),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn idle_answer_of_nested_in_later_epoch_before_second_stop_does_not_duplicate_stop() {
    play(&[
        Poll,
        Do(Start(Child)),
        Write(Parent),
        Poll,
        LeaveOut,
        Write(Child),
        Do(Start(Nested)),
        DoIdleAnswer(Nested),
        Poll,
        Write(Child),
        Write(Nested),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Message(Parent, Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Write(Child),
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        LeaveOut,
        DoIdleAnswer(Nested),
        Poll,
        DoCanceled,
        Poll,
        Write(Nested),
        Write(Parent),
        Write(Parent),
        Live,
        Poll,
        LeaveOut,
        Write(Parent),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Nested),
        Poll,
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Child),
        Poll,
    ]);
}

#[test]
fn live_interrupt_after_left_out_resume_and_canceled_does_not_duplicate_child_stop() {
    play(&[
        Do(Start(Child)),
        Poll,
        Do(Start(Nested)),
        Write(Parent),
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Nested),
        Live,
        DoIdleAnswer(Child),
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Child),
        Do(Interrupt),
        Live,
        Write(Child),
        Write(Child),
        Poll,
        Do(Prompt),
        Do(Message(Parent, Nested)),
        Write(Parent),
        Poll,
        Do(Message(Parent, Child)),
        Do(Message(Parent, Child)),
        Live,
        Live,
        Poll,
        Write(Parent),
        Write(Child),
        DoCanceled,
        LeaveOut,
        LeaveOut,
        LeaveOut,
        Poll,
        Write(Child),
        Poll,
        Do(Prompt),
        Poll,
        Write(Parent),
        Do(Interrupt),
        Live,
        Live,
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn post_canceled_child_resume_and_deep_start_before_parent_message_and_kill_all_reports_nested_stopped_once()
 {
    play(&[
        Poll,
        Do(Start(Child)),
        Write(Child),
        Live,
        Do(Start(Nested)),
        DoCanceled,
        Write(Child),
        Do(Prompt),
        Write(Child),
        Write(Nested),
        Poll,
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Live,
        Write(Parent),
        Do(Message(Parent, Child)),
        Live,
        Poll,
        Write(Parent),
        Write(Child),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Do(Message(Child, Nested)),
        Poll,
        Write(Nested),
        Write(Child),
        Do(Start(Deep)),
        Write(Deep),
        Write(Nested),
        Do(Message(Parent, Nested)),
        Live,
        Poll,
        Write(Nested),
        Do(KillAll(Parent)),
        Write(Child),
        Write(Nested),
        Live,
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn ticket_case_1_and_case_2_and_three_level_unread_starter_message_before_kill_all() {
    // Ticket #834 Case 1: `child` messages idle `nested`, and `kill_all` comes before a poll reads
    // the message.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // Ticket #834 Case 1 two levels down: `nested` messages idle `deep`, and `parent` kills
    // `child` before a poll reads the message (with and without an answer in the same poll).
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Answer(Deep)),
        Write(Nested),
        Poll,
        Do(Message(Nested, Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Kill(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Answer(Deep)),
        Write(Nested),
        Poll,
        Do(Message(Nested, Deep)),
        Do(Answer(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Write(Nested),
        Do(Kill(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // Ticket #834 Case 2: `parent` messages `nested`, then `kill_all`, before a poll reads
    // `Start(nested)`.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Nested),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // Excess `messaged_with_start` answer under a left-out `KillAll(Parent)` before a next-poll
    // pre-stop starter `send_message` still reports `Nested` stopped.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
    ]);
}

#[test]
fn an_unread_deep_start_before_interrupt_is_still_stopped_after_child_resumes() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn turn_2_starter_message_after_popped_interrupt_pre_stop_starter_message_reports_stopped() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(Interrupt),
        Live,
        Poll,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn two_popped_interrupts_still_stop_left_out_turn_2_direct_resume() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Interrupt),
        Live,
        Poll,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn post_stop_parent_message_after_answered_pre_stop_messaged_with_start_still_stops() {
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Answer(Nested)),
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn idle_nested_before_interrupt_cuts_off_and_stops_unread_deep_after_child_resumes() {
    // Finding 1.1a: idle nested + unread Deep before Interrupt/Prompt/Message(Parent, Child).
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
    ]);
}

#[test]
fn idle_nested_before_interrupt_stays_cut_off_after_child_resumes() {
    // Finding 1.1b: idle nested before Interrupt/Prompt/Message(Parent, Child) must stay cut off
    // so a subsequent root Message(Parent, Nested) + KillAll emits no spurious Nested Stopped.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn woken_nested_preserves_running_watermark_across_child_resume() {
    // Finding 1.2: Poll 2 reads Answer(Nested), Poll 3 reads Answer(Deep) (waking idle Nested)
    // before Child's More flushes in Poll 4; Nested must keep its epoch-0 running watermark so
    // crossing 0 -> 1 in Poll 4 reports Nested Stopped.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Answer(Deep)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Write(Nested),
        Poll,
        Write(Child),
        Poll,
    ]);
}

#[test]
fn pre_stop_child_start_before_more_flushes_is_cut_off_for_later_root_message() {
    // Finding 1.3a: Poll 2 reads Parent's Turn-2 Message(Parent, Child) and Child's epoch-0
    // Start(Nested) without More; live Message(Parent, Nested) is ignored by agy.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn pre_stop_child_start_flushed_with_root_message_before_more_is_cut_off() {
    // Finding 1.3b: Start(Nested) flushes in Poll 3 alongside Message(Parent, Nested) before More.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Child),
        Poll,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn crossing_stop_watermark_and_resuming_nested_still_cuts_off_deep_before_nested_flushes() {
    // Finding 1.4: Child crosses 0 -> 1 and immediately sends Message(Child, Nested) in Poll 3
    // before Nested flushes; already-read epoch-0 Deep must be settled and cut off so a subsequent
    // live Message(Parent, Deep) + KillAll(Parent) emits no phantom Deep Stopped.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Do(Message(Parent, Deep)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Nested),
        Poll,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn unfinalized_epoch_0_parent_stop_is_emitted_before_epoch_1_answers_and_survives_epoch_1_resume() {
    // Finding 2: epoch-0 Send_1(Parent, Nested) (LeaveOut) + Interrupt (Live) followed in the same
    // poll by epoch-1 Send(Parent, Child) + Send(Child, Nested) + Answer_2 + Send_2(Parent, Nested)
    // + Answer_3.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Answer(Nested)),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn answered_pre_interrupt_parent_message_with_same_poll_post_interrupt_clear_emits_no_spurious_stop()
 {
    // Finding 3a: epoch-0 Message(Parent, Nested) + Answer_2(Nested) + transcript-only Interrupt,
    // plus epoch-1 Prompt + Message(Parent, Child) + Message(Child, Nested) + Answer_3 in one poll.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Answer(Nested)),
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn answered_pre_interrupt_running_nested_with_same_poll_post_interrupt_clear_emits_no_spurious_stop()
 {
    // Finding 3b (sibling in preserve_watermarked_descendant): Nested still running in Poll 1,
    // answers before transcript-only Interrupt, then resumed by Child + Parent in same Poll 2.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Answer(Nested)),
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Answer(Nested)),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn pre_stop_starter_send_watermark_does_not_overstamp_earlier_unread_live_interrupt() {
    // Finding 4: Turn-2 Send(Child, Nested) at watermark 2 must not stamp Turn-1 Interrupt_1
    // (at live_sends == 1 < 2) with re_cut_off_watermark.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Child)),
        Live,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(KillAll(Parent)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn left_out_direct_resume_and_answer_under_popped_interrupt_still_stops_unread_nested() {
    // Finding 5: Poll 1 reads Start(Child) + Answer_1(Child); before Poll 2, left-out
    // Message(Parent, Child) + Start(Nested) + Answer_2(Child) + live Interrupt; Poll 3 flushes
    // Parent, Child, Nested.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Start(Nested)),
        Do(Answer(Child)),
        Do(Interrupt),
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn resolved_deep_start_dep_records_delivery_watermark_and_survives_child_stop_crossing() {
    // B1a: epoch-1 Deep started and idle before Child's Send(Child, Nested) flushes; resolving
    // `unresolved_start_deps` must record `delivery_watermarks[deep]` so crossing stop 0 does not
    // falsely cut off epoch-1 Deep.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Start(Deep)),
        Do(Answer(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Do(Message(Parent, Deep)),
        Live,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Deep),
        Poll,
    ]);
}

#[test]
fn resolved_deep_clear_dep_records_delivery_watermark_and_survives_child_stop_crossing() {
    // B1b: epoch-1 Message(Nested, Deep) + Answer(Deep) before Child's Send(Child, Nested)
    // flushes; resolving `unresolved_clear_deps` must record `delivery_watermarks[deep]` so
    // crossing stop 0 does not falsely cut off epoch-1 Deep.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Answer(Deep)),
        Write(Nested),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Message(Nested, Deep)),
        Do(Answer(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Do(Message(Parent, Deep)),
        Live,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Deep),
        Poll,
    ]);
}

#[test]
fn resolved_epoch_0_running_deep_populates_running_nested_watermark_for_stop_crossing() {
    // B1c: epoch-0 Deep started under an unresolved epoch-0 Send(Child, Nested); resolving the
    // start dep to w=0 must populate `running_nested_watermarks[deep] = 0` so crossing stop 0
    // stops Deep even when Child immediately resumes Nested in epoch 1.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(Start(Deep)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn behind_stop_start_after_parent_resume_does_not_leave_stale_awaiting_ancestor_resume() {
    // B2: Parent already read Send_1(Parent, Child) before Child flushed epoch-0 Start(Nested);
    // cutting off Nested must not insert stale `cut_off_awaiting_ancestor_resume` that later
    // blocks `maybe_flush_pending_clear_for_send`.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Child, Nested)),
        Do(Answer(Child)),
        Do(Answer(Nested)),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Child),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn prescanned_epoch_2_clear_does_not_overwrite_prior_poll_epoch_1_clear_watermark() {
    // B3: Poll 2 records clear_watermarks[nested] = 1; Poll 3 pre-scans epoch-2 Send(Child, Nested)
    // and must not overwrite/drop epoch-1 clear when Parent walks epoch-1 Send_1(Parent, Child)
    // and epoch-1 Send(Parent, Nested).
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn non_pre_stop_starter_send_stamps_later_unread_live_interrupt_re_cut_off_watermark() {
    // B4a: Turn-2 Send_2(Parent, Child) already in unread_live makes Turn-1 Send(Child, Nested)
    // `!is_pre_stop`; Interrupt_2 must still be stamped with re_cut_off_watermark so live
    // Message(Parent, Nested) stays cut off.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);
}

#[test]
fn starter_send_stamps_later_unread_live_stop_even_after_earlier_left_out_parent_send() {
    // B4b: Earlier Send_1(Parent, Child) was LeaveOut so unread_live only has Send_2; counting
    // backward from the live frontier must still stamp KillAll with re_cut_off_watermark.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(KillAll(Parent)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Do(Interrupt),
        Live,
    ]);
}

#[test]
fn split_poll_left_out_direct_resume_and_answer_before_popped_interrupt_preceding_prompt_stops_nested()
 {
    // B5: Left-out Message(Parent, Child) + Answer_2(Child) read in Poll 3 while PoppedInterrupt
    // still awaits preceding Prompt 1; Poll 4 consumes the interrupt and must still mark idle
    // Child in `stopped_while_idle` so unread Start(Nested) is stopped.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Start(Nested)),
        Do(Answer(Child)),
        Do(Prompt),
        Live,
        Do(Interrupt),
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn epoch_1_nested_start_followed_by_unread_live_interrupt_and_turn_2_resume_stays_cut_off() {
    // P2-B1a: Start(Nested) + Answer in epoch 1 while unread_live already holds
    // [Prompt_1, Send_1, Interrupt_2, Prompt_2, Send_2]; Interrupt_2 must cut off Nested and
    // clear_nested_stop must not attach cleared_cut_off_nested onto Send_2.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);
}

#[test]
fn resolved_deep_clear_dep_stamps_later_unread_live_interrupt_re_cut_off_watermark() {
    // P2-B1b: Deep resumed in epoch 1 ahead of Child's Send_1(Child, Nested); when Poll 3
    // resolves unresolved_clear_deps[deep] while Interrupt_2 + Prompt_2 + Send_2 are already in
    // unread_live, note_clear_watermark must stamp Interrupt_2.re_cut_off_watermark so live
    // Message(Parent, Deep) stays cut off.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Answer(Deep)),
        Write(Nested),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Message(Nested, Deep)),
        Do(Answer(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Write(Nested),
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
        Do(Message(Parent, Deep)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);
}

#[test]
fn earlier_turn_live_stop_does_not_bypass_hold_for_later_turn_answer_after_transcript_interrupt() {
    // P3-B1: Turn 0 live Interrupt_1 (told) + Turn 1 Send_1 (where cleared_cut_off_nested sits) +
    // Turn 1 left-out Message(Parent, Nested) + transcript-only Interrupt_2 + Turn 2 Send_2 +
    // Answer 2(Nested). `should_hold_post_watermark_answer` must still hold Answer 2 until Poll 3
    // emits Interrupt_2's Nested: Stopped first.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Child)),
        Live,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn popped_live_interrupt_settles_pre_run_watermark_and_does_not_attach_pre_interrupt_start() {
    // R2-B1(1a): Poll 2 reads both epoch-0 Start(Nested) and epoch-1 Send(Child, Nested) while
    // Interrupt is popped and Send(Parent, Child) is in unread_live; Poll 3 must settle epoch-0
    // Nested: Stopped via pre_run_watermarks instead of letting Send(Parent, Child) delete it.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Answer(Nested)),
        Write(Child),
        Poll,
    ]);

    // R2-B1(1a) without epoch-1 Send(Child, Nested): epoch-0 Start(Nested) under popped Interrupt
    // must NOT attach cleared_cut_off_nested onto epoch-1 Send(Parent, Child), so epoch-0 Nested
    // stops once and stays cut off in epoch 1.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);

    // R2-B1(1a) unpopped live Interrupt (preceded by unread live Send_1(Parent, Child)):
    // reach_live_step must settle epoch-1 pre_run_watermarks[Nested] when reaching Interrupt.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Message(Parent, Child)),
        Live,
        Do(Start(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Answer(Nested)),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn later_epoch_starter_clear_does_not_propagate_to_behind_stop_watermark_deep_start_or_send() {
    // R2-B1(2): Epoch-0 Start(Deep) behind stop_watermarks[Child]={0} must not inherit epoch-2
    // Send_2.cleared_cut_off_nested from Nested, so Deep stays cut off for later root messages.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Start(Deep)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Message(Parent, Deep)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);

    // R2-B1(2) sibling on ToolCallFinished(send_message): epoch-0 Message(Nested, Deep) behind
    // stop_watermarks[Child]={0} must not propagate epoch-2 starter clear onto Deep.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Do(Answer(Deep)),
        Write(Nested),
        Poll,
        Do(Message(Nested, Deep)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Deep),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Message(Parent, Deep)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);
}

#[test]
fn cross_stop_watermark_clears_stale_stopped_by_parent_when_later_epoch_kill_all_stopped_nested() {
    // R2-B2: Epoch-0 parent stop + epoch-1 Send(Child, Nested), Answer_2(Nested), Send_2(Parent,
    // Nested) (LeaveOut), KillAll(Parent) (LeaveOut) all flushed in Poll 2. Crossing 0 -> 1 must
    // clear stale stopped_by_parent[Nested] once epoch-0's deferred stop is finalized so epoch-1
    // Run 3 still emits Nested: Stopped.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Poll,
    ]);
}

#[test]
fn prescanned_epoch_1_clear_does_not_suppress_parent_walk_stop_or_begin_run_sites() {
    // R2-B3(1): stamp_unstamped_stopped_nested_under must ignore this poll's prescanned epoch-1
    // clear so epoch-0 stopped_nested_runs[Nested] gets stop_watermark=Some(0) and epoch-1 Run 3
    // preserves stopped_nested_tracking across epoch-0 Answer_1.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // R2-B3(2): begin_run must check cleared_after_parent_sends_from_prior_poll so an epoch-0
    // left-out Message(Parent, Nested) under a popped live interrupt still marks
    // interrupted_nested even when epoch-1 Send(Child, Nested) is pre-scanned in the same poll.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Poll,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
    ]);

    // R2-B3(3/4/5): end_resumed_under / stop_parent_subagent / apply_transcript_only_interrupt
    // must use cleared_after_parent_sends_from_prior_poll when epoch-1 Send(Child, Nested) is
    // only pre-scanned in the same poll as epoch-0 left-out Interrupt + epoch-0 running Nested.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Poll,
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn pre_stop_starter_send_stamps_popped_interrupt_re_cut_off_watermark_and_strips_stale_clear() {
    // R2-B4(1): Pre-stop Send(Child, Nested) at w=1 under popped live Interrupt 1 must stamp
    // popped_interrupts[*].re_cut_off_watermark (and keep it on a same-epoch second send) so live
    // Message(Parent, Nested) stays cut off.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Do(Prompt),
        Live,
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);

    // R2-B4(2): When Poll 2 attaches Send_2.cleared_cut_off_nested={Nested} behind a LeaveOut
    // Send_1(Parent, Child), Poll 3 reaching Send_1 must strip stale Nested from
    // Send_2.cleared_cut_off_nested and keep Nested cut off across Interrupt 1 and Send_2.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);

    // R2-B4(2) unpopped Interrupt 1 variant (preceded by an unread live Send_0(Parent, Child)):
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
    ]);
}

#[test]
fn split_poll_left_out_direct_resume_before_popped_interrupt_preceding_prompt_without_prompt_2() {
    // R2-B5: Same as split-poll preceding_prompts test without Prompt 2: Poll 4 drains
    // preceding_prompts=[Prompt 1] to empty, and settle_popped_interrupt(false) must re-record
    // idle Child in stopped_while_idle (when Start(Nested) flushes in Poll 4) and settle
    // running_nested (when Start(Nested) flushed in Poll 3).
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Start(Nested)),
        Do(Answer(Child)),
        Do(Prompt),
        Live,
        Do(Interrupt),
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
    ]);

    // Variant where Start(Nested) already flushed in Poll 3 before Poll 4 drains Prompt 1:
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Answer(Child)),
        Write(Parent),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Start(Nested)),
        Do(Answer(Child)),
        Do(Prompt),
        Live,
        Do(Interrupt),
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn replaced_early_live_stop_clears_stale_told_on_pre_stop_starter_send() {
    // Subagent Bug 1 (Item 1a): when an early live Stopped on an unpopped or popped Interrupt is
    // replaced by pre-stop Answer 1 and followed by pre-stop SendN_1 (entering clear_nested_stop),
    // clearing stale stopped/stopped_nested ensures Run 2's Stopped is still emitted (with or
    // without a post-interrupt SendN_2).
    // 1. Unpopped Interrupt 1 + post-interrupt SendN_2:
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Child)),
        Live,
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Answer(Nested)),
        Write(Child),
        Poll,
    ]);

    // 2. Popped Interrupt 1 (Send_0 LeaveOut) + post-interrupt SendN_2:
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Answer(Nested)),
        Write(Child),
        Poll,
    ]);

    // 3. Unpopped Interrupt 1 WITHOUT SendN_2 (settle_running_nested_matching path):
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Do(Message(Parent, Child)),
        Live,
        Do(Answer(Nested)),
        Do(Message(Child, Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn pre_stop_epoch_1_send_under_interrupt_2_preserves_epoch_0_pre_run_under_popped_interrupt_1() {
    // Subagent Bug 2 (Item 4a): when Interrupt 1 (epoch 0) is popped and Interrupt 2 (epoch 1)
    // makes epoch-1 SendN_1 have `is_pre_stop == true`, note_starter_send_watermark must still
    // record pre_run_watermarks[Nested]=0 and must not stamp epoch-0 Interrupt 1 with
    // re_cut_off_watermark.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Do(Interrupt),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn settle_popped_interrupt_before_boundary_leaves_stop_watermark_unstamped() {
    // Subagent Bug 3 (Item 5): settling running_nested in settle_popped_interrupt(false) ahead of
    // an unread LeaveOut Send_1(Parent, Child) + same-run SendN_2 must leave stop_watermark
    // unstamped so consume_popped_interrupt stamps Some(1) at the boundary without duplicating
    // Nested: Stopped.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Start(Nested)),
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Message(Child, Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Write(Nested),
        Poll,
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
    ]);
}

#[test]
fn epoch_0_left_out_parent_message_to_nested_survives_prior_poll_epoch_1_starter_send() {
    // Subagent Bug 4 (Item 3 sibling): when Poll 2 already read epoch-1 Send(Child, Nested)
    // (putting Nested in running_nested at w=1 and Send_1.cleared_cut_off_nested), Poll 3 reading
    // epoch-0 LeaveOut Message(Parent, Nested) ahead of a popped or unpopped live Interrupt must
    // still emit epoch-0 Nested: Stopped before epoch-1 Answer 2 (including when Answer 2 also
    // flushes in Poll 2).
    // 1. Popped live Interrupt 1, Answer 2 in Poll 4:
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Answer(Nested)),
        Write(Child),
        Poll,
    ]);

    // 2. Popped live Interrupt 1, Answer 2 ALSO flushed in Poll 2 (held until Poll 3):
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // 3. Unpopped live Interrupt 1 (preceded by unread live Send_0(Parent, Child)):
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Nested)),
        Write(Child),
        Poll,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Parent, Nested)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Do(Answer(Nested)),
        Write(Child),
        Poll,
    ]);
}

/// `Child` starts `Nested`, which answers, and Stead reads all of it.
const IDLE_NESTED: [Part; 10] = [
    One(Do(Start(Child))),
    One(Live),
    Flush(Parent),
    Flush(Child),
    One(Do(Start(Nested))),
    Flush(Child),
    Flush(Nested),
    One(Do(Answer(Nested))),
    Flush(Child),
    One(Poll),
];

/// A new Turn after an interrupt, in which live output reports that `Child` is messaged.
const RESUME_CHILD: [Part; 4] = [
    One(Do(Prompt)),
    One(Live),
    One(Do(Message(Parent, Child))),
    One(Live),
];

/// What Stead has read of `Nested`, working or idle, before the first stop of a case.
fn openings() -> Vec<Vec<Part>> {
    let start_child = &IDLE_NESTED[..4];
    let start_nested = [One(Do(Start(Nested))), Flush(Child), Flush(Nested)];
    let (start, answer) = (One(Do(Start(Nested))), One(Do(Answer(Nested))));
    let child_read = [One(Do(Start(Child))), One(Live), Flush(Parent), One(Poll)];
    vec![
        IDLE_NESTED.to_vec(),
        [start_child, &start_nested, &[One(Poll), answer]].concat(),
        vec![One(Do(Start(Child))), One(Live), start, answer],
        [&child_read[..], &[start, answer]].concat(),
        [start_child, &start_nested, &[One(Poll)]].concat(),
        [&child_read[..], &[start]].concat(),
        vec![One(Do(Start(Child))), One(Live), start],
    ]
}

/// Each way to read `Child`, `Nested` and `Parent` around a last live `stop`.
fn readings(stop: Action) -> [Vec<Part>; 3] {
    let stop = [One(Do(stop)), One(Live)];
    let subagents = [Flush(Child), Flush(Nested), One(Poll)];
    let parent = [Flush(Parent), One(Poll)];
    [
        [&stop[..], &subagents, &parent].concat(),
        [&subagents[..], &stop, &parent].concat(),
        [
            &stop[..],
            &[Flush(Child), One(Poll), Flush(Parent), One(Poll)],
            &[Flush(Nested), One(Poll)],
        ]
        .concat(),
    ]
}

#[test]
fn runs_before_and_after_an_interrupt_are_told_from_every_opening() {
    // A run of `Nested` from before `Interrupt 1`, whoever began it, and one from after it, before
    // another stop. What Stead has read by the first of them varies.
    let messages = [
        vec![One(Do(Message(Child, Nested)))],
        vec![
            One(Do(Message(Child, Nested))),
            One(Do(Answer(Nested))),
            One(Do(Message(Child, Nested))),
        ],
        vec![One(Do(Message(Parent, Nested))), One(Live)],
        vec![One(Do(Message(Parent, Nested))), One(LeaveOut)],
    ];
    let endings = [
        vec![],
        vec![One(Do(Answer(Nested)))],
        vec![One(Do(Answer(Nested))), One(Do(Message(Child, Nested)))],
        vec![
            One(Do(Answer(Nested))),
            One(Do(Message(Parent, Nested))),
            One(Live),
        ],
    ];
    let mut cases = Vec::new();
    for opening in openings() {
        for message in &messages {
            for interrupt in [Live, LeaveOut] {
                for ending in &endings {
                    for stop in [KillAll(Parent), Interrupt] {
                        for reading in readings(stop) {
                            cases.push(
                                [
                                    &opening[..],
                                    message,
                                    &[One(Do(Interrupt)), One(interrupt)],
                                    &RESUME_CHILD,
                                    &[One(Do(Message(Child, Nested)))],
                                    ending,
                                    &reading,
                                ]
                                .concat(),
                            );
                        }
                    }
                }
            }
        }
    }
    assert!(play_cases(&cases) > 1000);
}

#[test]
fn root_messages_between_two_interrupts_are_told_from_every_opening() {
    // `Interrupt 1` cuts `Nested` off, so the root message of the next Turn starts nothing until
    // `Child` messages it, or starts it, after one of the two interrupts.
    let mut cases = Vec::new();
    for opening in openings() {
        for first in [Live, LeaveOut] {
            for second in [Live, LeaveOut] {
                for root_message in [Live, LeaveOut] {
                    let interrupt = [One(Do(Interrupt)), One(first)];
                    let message = [One(Do(Message(Parent, Nested))), One(root_message)];
                    for reading in readings(KillAll(Parent)) {
                        // Before `Child` is messaged.
                        cases.push(
                            [
                                &opening[..],
                                &interrupt,
                                &[One(Do(Prompt)), One(Live)],
                                &message,
                                &[One(Do(Interrupt)), One(second)],
                                &RESUME_CHILD,
                                &[One(Do(Message(Child, Nested))), One(Do(Answer(Nested)))],
                                &reading,
                            ]
                            .concat(),
                        );
                        // After `Nested` worked again and answered.
                        cases.push(
                            [
                                &opening[..],
                                &interrupt,
                                &[One(Do(Prompt)), One(Live)],
                                &[One(Do(Message(Parent, Child))), One(second)],
                                &[One(Do(Message(Child, Nested))), One(Do(Answer(Nested)))],
                                &message,
                                &reading,
                            ]
                            .concat(),
                        );
                    }
                }
            }
        }
    }
    assert!(play_cases(&cases) > 300);
}

#[test]
fn pre_stop_starter_sends_of_two_epochs_in_one_poll_report_each_stopped_run() {
    // One poll reads a message to `Nested` from before `Interrupt 1` and one from after it, while
    // the stop that follows both is still unread. The second message begins its own run, and the
    // first one's stop must not be lost in it.
    for resumed_before in [false, true] {
        for second_stop in [KillAll(Parent), Interrupt] {
            for answers in [false, true] {
                let mut parts = IDLE_NESTED.to_vec();
                if resumed_before {
                    parts.extend([One(Do(Message(Parent, Child))), One(Live)]);
                }
                parts.extend([
                    One(Do(Message(Child, Nested))),
                    One(Do(Interrupt)),
                    One(Live),
                ]);
                parts.extend(RESUME_CHILD);
                parts.push(One(Do(Message(Child, Nested))));
                if answers {
                    parts.push(One(Do(Answer(Nested))));
                }
                parts.extend([
                    One(Do(second_stop)),
                    One(Live),
                    Flush(Child),
                    Flush(Nested),
                    One(Poll),
                    Flush(Parent),
                    One(Poll),
                ]);
                let stops = play_and_count_stops(&history_of(&parts).unwrap(), Nested);
                let expected = if answers { 1 } else { 2 };
                assert_eq!(
                    stops, expected,
                    "{resumed_before} {second_stop:?} {answers}"
                );
            }
        }
    }
}

#[test]
fn root_message_before_an_already_read_later_epoch_start_or_send_is_stopped_once() {
    // An earlier poll read the message that `Child` sent `Nested` after the interrupt. The root
    // message to `Nested` from before it must neither count as a run of the later epoch nor be
    // dropped, wherever the later stop comes.
    for interrupt in [Live, LeaveOut] {
        for root_message in [Live, LeaveOut] {
            for resumed_before in [false, true] {
                for second_stop in [KillAll(Parent), Interrupt] {
                    for stop_before_poll in [false, true] {
                        for answers in [false, true] {
                            let mut parts = IDLE_NESTED.to_vec();
                            if resumed_before {
                                parts.extend([One(Do(Message(Parent, Child))), One(Live)]);
                            }
                            parts.extend([
                                One(Do(Message(Parent, Nested))),
                                One(root_message),
                                One(Do(Interrupt)),
                                One(interrupt),
                            ]);
                            parts.extend(RESUME_CHILD);
                            parts.push(One(Do(Message(Child, Nested))));
                            if answers {
                                parts.push(One(Do(Answer(Nested))));
                            }
                            let stop = [One(Do(second_stop)), One(Live)];
                            let read = [Flush(Child), Flush(Nested), One(Poll)];
                            if stop_before_poll {
                                parts.extend(stop);
                                parts.extend(read);
                            } else {
                                parts.extend(read);
                                parts.extend(stop);
                            }
                            parts.extend([Flush(Parent), One(Poll)]);
                            let stops = play_and_count_stops(&history_of(&parts).unwrap(), Nested);
                            if !answers {
                                assert_eq!(
                                    stops, 2,
                                    "{interrupt:?} {root_message:?} {resumed_before} \
                                     {second_stop:?} {stop_before_poll}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn clear_reached_ahead_of_a_popped_interrupt_keeps_nested_cut_off() {
    // `Interrupt 1` cuts `Nested` off again after `Child`'s message, so the root message of the
    // next Turn starts nothing, even if the poll that reaches all of it has already scanned a
    // message of a still later Turn.
    play(&[
        Do(Start(Child)),
        Live,
        Do(Start(Nested)),
        Write(Child),
        Write(Parent),
        Do(Answer(Nested)),
        Write(Parent),
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        Write(Nested),
        Write(Child),
        Do(Answer(Nested)),
        LeaveOut,
        Write(Parent),
        Write(Nested),
        Write(Parent),
        Do(Interrupt),
        Do(Prompt),
        Poll,
        LeaveOut,
        Live,
        Write(Child),
        Write(Child),
        Do(Message(Parent, Nested)),
        Write(Child),
        Write(Child),
        DoCanceled,
        Write(Parent),
        Write(Parent),
        Do(Prompt),
        LeaveOut,
        Live,
        Live,
        Write(Child),
        Write(Child),
        Do(Message(Parent, Child)),
        Poll,
        Write(Parent),
        Write(Parent),
        Do(Message(Child, Nested)),
        Write(Nested),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Poll,
    ]);

    // The same without the answer before `Interrupt 1`, and without the last resume.
    play(&[
        Do(Start(Child)),
        LeaveOut,
        Write(Parent),
        Do(Start(Nested)),
        Write(Parent),
        Do(Answer(Nested)),
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        Write(Child),
        DoCanceled,
        Live,
        Do(Prompt),
        Write(Nested),
        Do(Message(Parent, Nested)),
        DoCanceled,
        Do(Prompt),
        Write(Nested),
        LeaveOut,
        Do(Message(Parent, Child)),
        Live,
        Live,
        Write(Child),
        LeaveOut,
        Poll,
        Write(Parent),
        Write(Child),
        Live,
        Write(Child),
        LeaveOut,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Parent),
        Poll,
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
    ]);
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Start(Nested)),
        Write(Nested),
        DoIdleAnswer(Nested),
        Poll,
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        Write(Parent),
        Do(Answer(Nested)),
        LeaveOut,
        Write(Nested),
        Write(Child),
        Write(Parent),
        Write(Child),
        DoCanceled,
        LeaveOut,
        Do(Prompt),
        Write(Parent),
        Live,
        Write(Child),
        Write(Child),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Write(Child),
        Write(Parent),
        Write(Child),
        Do(Interrupt),
        Write(Parent),
        Write(Child),
        Live,
        Poll,
        Write(Parent),
        Write(Parent),
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        Live,
        Do(Start(Nested)),
        Do(Answer(Nested)),
        Write(Nested),
        Do(Message(Parent, Child)),
        LeaveOut,
        Write(Child),
        Write(Parent),
        Write(Parent),
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Do(Interrupt),
        Do(Prompt),
        Do(Message(Parent, Nested)),
        Do(Interrupt),
        Do(Prompt),
        LeaveOut,
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        LeaveOut,
        Write(Child),
        LeaveOut,
        DoIdleAnswer(Nested),
        Write(Parent),
        Live,
        Write(Child),
        Write(Nested),
        Poll,
        Do(KillAll(Parent)),
        Write(Child),
        Write(Child),
        LeaveOut,
        Write(Child),
        Write(Child),
        LeaveOut,
        Poll,
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
}

#[test]
fn pre_stop_child_start_or_send_after_an_earlier_interrupt_accepts_root_messages() {
    // `Child` starts or messages a Subagent after `Interrupt 1`, which answers and gets a root
    // message, before a `kill_all` that is still unread when a poll reads `Child`. That the start
    // or message is from before the `kill_all` doesn't put it before `Interrupt 1`.
    for (interrupt, resume) in [(LeaveOut, Live), (Live, Live), (LeaveOut, LeaveOut)] {
        for was_started in [false, true] {
            let mut parts = if was_started {
                IDLE_NESTED.to_vec()
            } else {
                IDLE_NESTED[..4].to_vec()
            };
            let last = if was_started {
                Message(Child, Nested)
            } else {
                parts.push(One(Poll));
                Start(Nested)
            };
            parts.extend([
                One(Do(Interrupt)),
                One(interrupt),
                One(Do(Prompt)),
                One(Live),
                One(Do(Message(Parent, Child))),
                One(resume),
                One(Do(last)),
                One(Do(Answer(Nested))),
                One(Do(Message(Parent, Nested))),
                One(LeaveOut),
                One(Do(KillAll(Parent))),
                One(Live),
                Flush(Child),
                Flush(Nested),
                One(Poll),
                Flush(Parent),
                One(Poll),
            ]);
            play(&history_of(&parts).unwrap());
        }
    }
    // Three levels down, with `Child`'s own message to `Nested` still unread in the first poll.
    for root_message in [Live, LeaveOut] {
        for polls_between in [false, true] {
            let mut parts = IDLE_NESTED[..7].to_vec();
            parts.extend([One(Poll), One(Do(Interrupt)), One(LeaveOut)]);
            parts.extend(RESUME_CHILD);
            parts.extend([
                One(Do(Message(Child, Nested))),
                One(Do(Start(Deep))),
                One(Do(Answer(Deep))),
                One(Do(Message(Parent, Deep))),
                One(root_message),
                One(Do(KillAll(Parent))),
                One(Live),
                Flush(Nested),
                Flush(Deep),
                One(Poll),
                Flush(Child),
            ]);
            if polls_between {
                parts.push(One(Poll));
            }
            parts.extend([Flush(Parent), One(Poll)]);
            play(&history_of(&parts).unwrap());
        }
    }
    play(&[
        Do(Start(Child)),
        Write(Child),
        Write(Parent),
        Do(Start(Nested)),
        Write(Parent),
        LeaveOut,
        DoIdleAnswer(Nested),
        Do(Interrupt),
        Do(Prompt),
        Do(Message(Parent, Child)),
        Live,
        Write(Nested),
        Do(Message(Child, Nested)),
        Live,
        Write(Nested),
        LeaveOut,
        Write(Child),
        Write(Parent),
        DoIdleAnswer(Nested),
        Write(Parent),
        Do(Message(Parent, Nested)),
        Live,
        Do(KillAll(Parent)),
        Live,
        Write(Child),
        Write(Child),
        Write(Parent),
        Write(Nested),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        Write(Parent),
        LeaveOut,
        Write(Parent),
        Do(Start(Nested)),
        Write(Child),
        Do(Interrupt),
        Live,
        Do(Prompt),
        Write(Nested),
        Do(Message(Parent, Child)),
        Write(Child),
        Live,
        Write(Parent),
        Write(Parent),
        Live,
        Write(Parent),
        Do(Message(Child, Nested)),
        Write(Parent),
        Do(Answer(Nested)),
        Write(Nested),
        Write(Child),
        Poll,
        Write(Child),
        Write(Child),
        Do(Message(Parent, Nested)),
        DoCanceled,
        Write(Child),
        Write(Child),
        Poll,
        Live,
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Nested),
    ]);
}

#[test]
fn later_epoch_runs_read_across_polls_keep_earlier_stops() {
    // An answer of a run that began after a stop waits for that stop, even if `Nested` itself was
    // started after an earlier one.
    play(&[
        Do(Start(Child)),
        Write(Child),
        LeaveOut,
        Write(Parent),
        Do(Interrupt),
        Write(Parent),
        Live,
        Do(Prompt),
        Do(Message(Parent, Child)),
        Do(Start(Nested)),
        Live,
        Write(Child),
        DoCanceled,
        Live,
        Live,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        Live,
        Write(Child),
        Do(Answer(Nested)),
        Write(Nested),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Child),
        Write(Child),
        Write(Child),
        Do(KillAll(Parent)),
        Poll,
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
    ]);

    // An answer after the resume doesn't wake `Child` for the stop that found it idle.
    play(&[
        Do(Start(Child)),
        Live,
        Do(Start(Nested)),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Child),
        DoIdleAnswer(Child),
        Do(Message(Parent, Nested)),
        Do(Interrupt),
        Live,
        Do(Prompt),
        LeaveOut,
        Write(Nested),
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Live,
        Write(Nested),
        Live,
        Write(Child),
        Do(KillAll(Parent)),
        Live,
        Write(Child),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // The start of `Nested` and a root message to it, read together, are one run.
    play(&[
        Do(Start(Child)),
        Live,
        Do(Start(Nested)),
        Write(Child),
        Do(Message(Parent, Nested)),
        Write(Child),
        Live,
        Write(Child),
        Write(Nested),
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Nested),
        Write(Child),
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Nested),
        DoIdleAnswer(Nested),
        Write(Parent),
        Do(KillAll(Parent)),
        Write(Parent),
        Live,
        Write(Child),
        Write(Parent),
        Write(Parent),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        Do(Start(Nested)),
        Write(Nested),
        Live,
        Do(Message(Parent, Child)),
        LeaveOut,
        Write(Child),
        Do(Message(Parent, Nested)),
        Live,
        Write(Child),
        Write(Parent),
        Do(Interrupt),
        Live,
        Write(Nested),
        Write(Child),
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Child),
        Write(Child),
        Do(Message(Child, Nested)),
        Do(Answer(Nested)),
        Write(Parent),
        Write(Nested),
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Child),
        Do(KillAll(Parent)),
        Live,
        Poll,
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // A queued stop of the earlier run survives the answer of the later one.
    play(&[
        Do(Start(Child)),
        Do(Start(Nested)),
        DoIdleAnswer(Nested),
        Do(Message(Child, Nested)),
        Live,
        Write(Parent),
        Write(Nested),
        DoCanceled,
        Write(Child),
        Do(Prompt),
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Live,
        DoIdleAnswer(Nested),
        Write(Parent),
        LeaveOut,
        Write(Nested),
        Write(Child),
        Do(KillAll(Parent)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Poll,
        Write(Nested),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Child),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Do(Start(Nested)),
        DoIdleAnswer(Nested),
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        LeaveOut,
        Write(Nested),
        Write(Nested),
        Write(Parent),
        Write(Parent),
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Write(Child),
        Do(Message(Parent, Child)),
        Write(Child),
        Do(Message(Child, Nested)),
        Write(Parent),
        Do(Answer(Nested)),
        Do(KillAll(Parent)),
        Write(Child),
        Poll,
        Write(Child),
        Write(Child),
        Live,
        Write(Nested),
        LeaveOut,
        Write(Child),
        Live,
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Parent),
        Write(Child),
        Write(Parent),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Child),
        Write(Parent),
        Do(Start(Nested)),
        Write(Child),
        Do(Answer(Nested)),
        Write(Child),
        Do(Message(Parent, Child)),
        LeaveOut,
        Write(Nested),
        Do(Message(Parent, Nested)),
        Write(Child),
        Live,
        Write(Child),
        DoCanceled,
        Live,
        Write(Nested),
        Do(Prompt),
        Write(Parent),
        Do(Message(Parent, Child)),
        Do(Message(Child, Nested)),
        Live,
        Write(Child),
        Write(Child),
        Live,
        DoIdleAnswer(Nested),
        Write(Nested),
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Child),
        Write(Child),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);

    // The answer that woke `Child` is read before the message that `Nested` already got, so it
    // isn't held back behind `Child`'s own answer.
    play(&[
        Poll,
        Do(Start(Child)),
        Poll,
        Live,
        Write(Child),
        Poll,
        Write(Parent),
        Poll,
        Do(Start(Nested)),
        Poll,
        Write(Parent),
        Do(Answer(Nested)),
        Poll,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Do(Answer(Child)),
        Write(Child),
        Do(KillAll(Parent)),
        Live,
        Poll,
        Do(Interrupt),
        LeaveOut,
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Parent),
        Do(Prompt),
        Write(Parent),
        Live,
        Do(Message(Parent, Nested)),
        Live,
        Poll,
        Write(Parent),
        Poll,
        Do(Message(Parent, Nested)),
        Write(Child),
        Poll,
    ]);

    // `Deep` stays stopped once when `Child` works again, though its own starter doesn't.
    play(&[
        Do(Start(Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Do(Start(Nested)),
        Do(Start(Deep)),
        Do(Message(Parent, Deep)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Write(Child),
        Write(Child),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Poll,
        Do(Prompt),
        Live,
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Poll,
        Do(Interrupt),
        Live,
        Poll,
    ]);

    // `Deep`'s stop is reported in the order of `Nested`'s transcript, not of `Child`'s.
    play(&[
        Do(Start(Child)),
        Live,
        Do(Start(Nested)),
        Write(Child),
        Do(Start(Deep)),
        Do(Answer(Deep)),
        Write(Deep),
        Write(Child),
        Write(Parent),
        Write(Nested),
        Write(Parent),
        Write(Child),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Do(Message(Nested, Deep)),
        Write(Deep),
        Write(Nested),
        Write(Nested),
        Poll,
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Live,
        Write(Parent),
        Write(Parent),
        Do(Message(Parent, Child)),
        LeaveOut,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Write(Child),
        Do(Message(Nested, Deep)),
        Write(Nested),
        Write(Nested),
        Write(Parent),
        DoIdleAnswer(Deep),
        Write(Parent),
        Write(Nested),
        Do(KillAll(Parent)),
        LeaveOut,
        Write(Parent),
        Write(Deep),
        Write(Parent),
        Write(Nested),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        Live,
        Do(Start(Nested)),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Nested),
        Do(Start(Deep)),
        Write(Nested),
        Write(Deep),
        Write(Child),
        Write(Child),
        Write(Nested),
        Do(Answer(Deep)),
        Write(Nested),
        Do(Message(Parent, Deep)),
        LeaveOut,
        Do(Interrupt),
        Live,
        Poll,
        Do(Prompt),
        Write(Deep),
        Do(Message(Parent, Child)),
        Live,
        Do(Message(Child, Nested)),
        Write(Child),
        Write(Child),
        Live,
        Write(Child),
        Write(Nested),
        Do(Message(Nested, Deep)),
        Do(Answer(Deep)),
        Do(KillAll(Parent)),
        Write(Deep),
        Write(Nested),
        Write(Parent),
        Write(Nested),
        Write(Nested),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Write(Parent),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        LeaveOut,
        Write(Child),
        Do(Start(Nested)),
        Write(Nested),
        Write(Parent),
        Do(Start(Deep)),
        Write(Nested),
        Write(Parent),
        Write(Nested),
        Write(Child),
        DoIdleAnswer(Deep),
        Write(Deep),
        Write(Nested),
        DoIdleAnswer(Nested),
        Write(Child),
        Do(Message(Parent, Deep)),
        Write(Deep),
        Live,
        Do(Interrupt),
        Poll,
        Write(Parent),
        LeaveOut,
        Write(Parent),
        Do(Prompt),
        Do(Message(Parent, Child)),
        Live,
        Write(Parent),
        Do(Message(Child, Nested)),
        Live,
        Write(Parent),
        Write(Child),
        Write(Parent),
        Write(Nested),
        Write(Child),
        Do(Message(Nested, Deep)),
        DoIdleAnswer(Deep),
        Write(Child),
        Write(Nested),
        Write(Parent),
        Write(Child),
        Write(Nested),
        Write(Deep),
        Write(Nested),
        Poll,
    ]);
    play(&[
        Do(Start(Child)),
        Live,
        Write(Child),
        Do(Start(Nested)),
        Do(Start(Deep)),
        Write(Deep),
        Write(Parent),
        DoIdleAnswer(Deep),
        Write(Child),
        Write(Parent),
        Write(Child),
        Write(Nested),
        Do(Message(Nested, Deep)),
        Write(Nested),
        DoCanceled,
        Write(Nested),
        LeaveOut,
        Write(Parent),
        Do(Prompt),
        Write(Deep),
        Write(Nested),
        Live,
        Do(Message(Parent, Child)),
        Write(Child),
        Live,
        Do(Message(Child, Nested)),
        Do(Interrupt),
        LeaveOut,
        Do(Prompt),
        Do(Message(Parent, Child)),
        Write(Parent),
        Write(Nested),
        Live,
        Write(Parent),
        Write(Parent),
        Write(Nested),
        Do(Message(Child, Nested)),
        Write(Nested),
        LeaveOut,
        Write(Parent),
        Do(Message(Nested, Deep)),
        DoIdleAnswer(Deep),
        Write(Parent),
        Write(Parent),
        Do(KillAll(Parent)),
        Write(Nested),
        Write(Nested),
        Write(Nested),
        Live,
        Write(Nested),
        Write(Child),
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Poll,
        Write(Parent),
        Write(Parent),
        Write(Child),
        Write(Child),
        Write(Deep),
    ]);
}
