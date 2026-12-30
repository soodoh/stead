//! Plays generated orders of what Subagents do through [`AgyAdapter`], and compares what it reports
//! with a small reference model.
//!
//! An order is a list of [`Action`]s. [`Truth`] works out how each run ends from that list alone. A
//! history is the same order with the steps in which Stead learns of it: live output, transcript
//! lines and polls come at any point after the action, each in its own order. Everything is
//! enumerated or drawn from a fixed seed, so each run plays the same histories.
//!
//! A failure prints its history as a call of [`play`], to paste into a test here. A history that
//! runs into a known defect isn't played: the rules that record a [`Defect`] find it. To fix one,
//! remove what records it and make the tests pass.
//!
//! The model does what agy 1.6.4 was seen to do with nested Subagents (#822):
//!
//! - A stop of a Subagent also stops the ones below it.
//! - The session's own agent can't kill a nested Subagent.
//! - A Subagent works again when one that it started answers it.
//! - Once a nested Subagent is stopped, a message from the session's own agent doesn't start it. After
//!   an interrupt, one from the Subagent that started it does. After a kill, nothing does.
//!
//! Every call has arguments of its own. With equal ones, nothing could tell which of two calls live
//! output left out.

#[allow(dead_code)]
#[path = "agy_reader/home.rs"]
mod home;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::agy::{AgyAdapter, AgyReader};
use stead_harness::command::{Command, CommandBody, CommandId};
use stead_harness::event::{Event, EventKind, SubagentOutcome};
use stead_harness::launch::HeadlessSession;

use Action::{Answer, Interrupt, Kill, KillAll, Message, Prompt, Start};
use Actor::{Child, Deep, Nested, Parent};
use Step::{Do, LeaveOut, Live, Poll, Write};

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
}

/// One step of a history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The action happens. What tells Stead, or agy if it is the user's, comes in later steps.
    Do(Action),
    /// Live output reports the next call that it hasn't yet, or Stead sends the prompt or interrupt.
    Live,
    /// Live output leaves out the next call, and shows text from after it.
    LeaveOut,
    /// Agy writes the next [`Line`].
    Write,
    /// Stead polls, and carries the adapter over to a new one through its saved state.
    Poll,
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

macro_rules! defects {
    ($( $(#[$meta:meta])* $variant:ident ),+ $(,)?) => {
        /// A known defect or untellable order that makes some histories fail.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Defect {
            $( $(#[$meta])* $variant, )+
        }

        impl Defect {
            const ALL: &[Self] = &[$(Self::$variant),+];
        }
    };
}

defects! {
    /// <https://github.com/soodoh/stead/issues/813>: a nested Subagent that the session's own agent
    /// messaged still counts as running after it answered. If one poll reads the message and an
    /// earlier answer, the new run counts as finished instead.
    MessagedNestedAnswer,
    /// One poll reads a nested Subagent's start, a message to it from the session's own agent
    /// while it still worked, and its answer (accepted in #813); a child-transcript kill of a
    /// nested Subagent and a later message to it from the session's own agent occur without a poll
    /// reading the child kill in between, which looks identical to messaging it before the kill;
    /// or a poll runs while a live root message to a cut-off nested Subagent is already reported
    /// and the earlier starter message that cleared its cut-off is still unwritten, which looks
    /// identical to sending the root message before the starter resumed it; or one poll reads a
    /// starter's own answer and a child's answer that woke it without an intervening poll (or a
    /// root message in the parent transcript proving the child's answer came after the starter's),
    /// which looks identical to the child answering before the starter finished.
    UntellableOrder,
    /// Found with this test, and reported as "agy: a stop of a run that Stead reads only after it is
    /// lost or told twice".
    RunAfterStop,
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

/// An action that happened.
#[derive(Debug, Clone, Copy)]
struct Act {
    index: usize,
    action: Action,
    /// The lines it adds, counted over all transcripts.
    start: usize,
    end: usize,
    was_running: [bool; 4],
    live: LiveReport,
    /// How many lines Stead had read when live output reported it.
    read_before: usize,
}

/// Something that live output reports, or that Stead sends.
#[derive(Debug, Clone)]
enum LiveItem {
    /// A call of the session's own agent.
    Call {
        name: &'static str,
        args: Value,
        /// The transcript step of its result.
        result: usize,
    },
    Interrupt,
    Prompt(String),
}

/// What agy writes at once: a line of one transcript, and with it one of another in some cases.
#[derive(Debug, Clone)]
struct Line {
    records: Vec<(Actor, Value)>,
    /// How many prompts Stead must have sent before.
    prompts: usize,
}

/// What has happened, and what of it has reached Stead.
#[derive(Debug, Clone, Default)]
struct World {
    truth: Truth,
    acts: Vec<Act>,
    live: VecDeque<LiveItem>,
    lines: VecDeque<Line>,
    /// How many lines there have been, with those still in `lines`.
    line_count: usize,
    /// How many records those have for the parent's transcript.
    parent_len: usize,
    written: usize,
    /// How many lines had been read after each poll that waited for nothing.
    reads: Vec<usize>,
    prompts: usize,
    prompts_sent: usize,
    is_polled: bool,
    /// The known defects that this history runs into.
    defects: BTreeSet<Defect>,
}

impl World {
    fn allows(&self, step: Step) -> bool {
        match step {
            Do(action) => self.truth.allows(action),
            Live => !self.live.is_empty(),
            LeaveOut => matches!(self.live.front(), Some(LiveItem::Call { .. })),
            Write => {
                let line = self.lines.front();
                line.is_some_and(|line| line.prompts <= self.prompts_sent)
            }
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

    /// Whether nothing is on its way to Stead.
    fn is_settled(&self) -> bool {
        self.live.is_empty() && self.lines.is_empty()
    }

    /// Moves on by a `step`, and returns what it delivers.
    fn step(&mut self, step: Step) -> (Option<LiveItem>, Option<Line>) {
        assert!(self.allows(step), "{step:?} can't come here");
        self.is_polled = step == Poll;
        let (mut item, mut line) = (None, None);
        let mut defects = BTreeSet::new();
        match step {
            Do(action) => self.act(action),
            Live | LeaveOut => {
                item = self.live.pop_front();
                self.prompts_sent += usize::from(matches!(item, Some(LiveItem::Prompt(_))));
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
            Write => {
                line = self.lines.pop_front();
                self.written += 1;
            }
            Poll if self.can_read() => {
                let before = self.read();
                self.reads.push(self.written);
                self.defects_of_poll(before, &mut defects);
            }
            Poll => {}
        }
        self.defects.extend(defects);
        (item, line)
    }

    fn read(&self) -> usize {
        self.reads.last().copied().unwrap_or_default()
    }

    /// Whether a poll reads anything. It doesn't while the parent's transcript has a call without
    /// its result, or one that live output has yet to report.
    fn can_read(&self) -> bool {
        !self.acts.iter().any(|act| {
            act.action.caller() == Some(Parent)
                && self.written > act.start
                && (self.written < act.end || act.live == LiveReport::Waiting)
        })
    }

    /// What began the last run of `who` before `act`.
    fn last_run(&self, who: Actor, act: &Act) -> Option<&Act> {
        let mut before = self.acts[..act.index].iter();
        before.rfind(|it| it.action.begins() == Some(who) && !it.was_running[who as usize])
    }

    /// Collects the defects that `stop` runs into when Stead learns of it, having read `read` lines
    /// before.
    fn defects_of_stop(
        &self,
        stop: &Act,
        read: usize,
        is_live: bool,
        defects: &mut BTreeSet<Defect>,
    ) {
        let before = &self.acts[..stop.index];
        let by = stop.action.caller().unwrap_or(Parent);
        let stopped = SUBAGENTS.into_iter().filter(|who| stop.action.stops(*who));
        for who in stopped {
            let is_running = stop.was_running[who as usize];
            if is_running
                && let Some(wake) = self.last_run(who, stop)
                && wake.end <= read
                && self.is_untellable_wake(who, wake)
            {
                defects.insert(Defect::UntellableOrder);
            }
            // This transcript also has the starts, messages and answers of `who`, in order,
            // though `Message(Parent, who)` is still in the parent's transcript.
            let is_direct_child_of_caller = by != Parent && who.starter() == by;
            let is_read = |action| has(before, action, |act| act.end <= read);
            if who == Child {
                continue;
            }
            let starter = who.starter();
            if !is_direct_child_of_caller {
                // The message begins a run that the stop ends, or seems to begin one after it.
                if has(before, Message(starter, who), |sent| {
                    sent.end > read && !sent.was_running[who as usize]
                }) {
                    defects.insert(Defect::RunAfterStop);
                }
            }
            // The parent's transcript is read first, so the answer seems to end the later run.
            let answers = || before.iter().filter(|act| act.action == Answer(who));
            if !is_live
                && has(before, Message(Parent, who), |sent| {
                    answers().any(|answer| answer.index < sent.index && self.one_read(answer, sent))
                })
            {
                defects.insert(Defect::MessagedNestedAnswer);
            }
            // A child-transcript stop of an idle nested Subagent and a later root `send_message`
            // read without a poll in between cannot be ordered across the two transcripts (nor can
            // a live stop know of an unread child kill ahead of a live root `send_message`),
            // unless a Parent stop of `who` intervened on Parent's own timeline.
            if !is_running {
                let no_parent_stop_between = |from: usize, to: usize| {
                    !self.acts[from + 1..to].iter().any(|act| {
                        act.action.caller().unwrap_or(Parent) == Parent && act.action.stops(who)
                    })
                };
                if !is_live
                    && by != Parent
                    && has(&self.acts[stop.index + 1..], Message(Parent, who), |sent| {
                        let live_before_read =
                            sent.live == LiveReport::Reported && sent.read_before < stop.end;
                        (self.one_read(stop, sent) || live_before_read)
                            && no_parent_stop_between(stop.index, sent.index)
                    })
                {
                    defects.insert(Defect::UntellableOrder);
                }
                if is_live
                    && is_read(Start(who))
                    && before.iter().any(|child_stop| {
                        child_stop.action.caller().is_some_and(|by| by != Parent)
                            && child_stop.action.stops(who)
                            && !child_stop.was_running[who as usize]
                            && child_stop.end > read
                            && has(
                                &before[child_stop.index + 1..],
                                Message(Parent, who),
                                |sent| {
                                    sent.live == LiveReport::Reported
                                        && no_parent_stop_between(child_stop.index, sent.index)
                                },
                            )
                    })
                {
                    defects.insert(Defect::UntellableOrder);
                }
                if let Some(answer) = answers().next_back() {
                    // The session's own agent messaged it in the run that its last answer ended.
                    let earlier = &before[..answer.index];
                    let last_stop = earlier.iter().rposition(|act| act.action.stops(who));
                    let since = &earlier[last_stop.unwrap_or_default()..];
                    if is_live && has(since, Message(Parent, who), |_| true) {
                        defects.insert(Defect::MessagedNestedAnswer);
                    }
                    if has(since, Message(Parent, who), |sent| {
                        sent.was_running[who as usize]
                            && has(before, Start(who), |start| self.one_read(start, answer))
                    }) {
                        defects.insert(Defect::UntellableOrder);
                    }
                }
            }
        }
    }

    /// Whether the same poll read both, the first of which came earlier.
    fn one_read(&self, first: &Act, second: &Act) -> bool {
        let mut reads = self.reads.iter();
        !reads.any(|read| (first.end..second.end).contains(read))
    }

    /// Whether `wake` (`Answer(sub)`) woke `who` in the same poll that read `who`'s preceding
    /// `Answer(who)`, without a root `Message(Parent, sub)` in `parent`'s transcript proving `sub`
    /// answered after `who`. Must only be called once `self.reads` has reached `wake.end`.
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
        if !self.one_read(prev_answer, wake) {
            return false;
        }
        let ordered_by_parent_message = who == Child
            && self.acts[prev_answer.index + 1..wake.index]
                .iter()
                .any(|act| act.action == Message(Parent, sub) && !act.was_running[sub as usize]);
        !ordered_by_parent_message
    }

    /// Collects the defects that a poll runs into that read on from line `before`.
    fn defects_of_poll(&self, before: usize, defects: &mut BTreeSet<Defect>) {
        let read = self.read();
        let is_new = |act: &Act| act.end > before && act.end <= read;
        for act in &self.acts {
            if let Answer(sub) = act.action
                && is_new(act)
                && sub.starter() != Parent
            {
                let who = sub.starter();
                if self.acts[act.index + 1..].iter().any(|stop| {
                    stop.action.stops(who)
                        && stop.was_running[who as usize]
                        && self
                            .last_run(who, stop)
                            .is_some_and(|wake| wake.index == act.index)
                }) && self.is_untellable_wake(who, act)
                {
                    defects.insert(Defect::UntellableOrder);
                }
            }
            match (act.action, act.live) {
                (_, LiveReport::Reported) if act.start >= read => {
                    self.defects_of_overtaking(act, defects);
                }
                (_, LiveReport::None | LiveReport::LeftOut) if is_new(act) => {
                    self.defects_of_stop(act, before, false, defects);
                }
                _ => {}
            }
            if let Message(Parent, who @ (Nested | Deep)) = act.action
                && act.live == LiveReport::Reported
                && act.start >= read
            {
                let earlier = &self.acts[..act.index];
                if let Some(stop_idx) = earlier.iter().rposition(|it| it.action.stops(who))
                    && has(&earlier[..stop_idx], Start(who), |start| start.end <= read)
                    && (earlier[stop_idx].live == LiveReport::Reported
                        || earlier[stop_idx].end <= read)
                    && earlier[stop_idx + 1..]
                        .iter()
                        .any(|it| it.action == Message(who.starter(), who) && it.end > read)
                    && !earlier[stop_idx + 1..]
                        .iter()
                        .any(|it| it.action == Message(who.starter(), who) && it.end <= read)
                {
                    defects.insert(Defect::UntellableOrder);
                }
            }
            if act.live == LiveReport::Reported
                && act.end > before
                && SUBAGENTS.into_iter().any(|who| self.is_undone(act, who))
            {
                defects.insert(Defect::RunAfterStop);
            }
        }
    }

    /// Whether Stead hadn't read all that made `who` work when live output reported `stop`, and now
    /// knows of a later message that made it or one above it work again.
    fn is_undone(&self, stop: &Act, who: Actor) -> bool {
        let (before, after) = self.acts.split_at(stop.index);
        let is_unread = |act: &Act| act.live == LiveReport::None && act.end > stop.read_before;
        let is_known = |act: &Act| act.live == LiveReport::Reported || act.end <= self.read();
        stop.action.stops(who)
            && before
                .iter()
                .any(|act| act.action.begins() == Some(who) && is_unread(act))
            && after
                .iter()
                .any(|act| matches!(act.action, Message(Parent, to) if to <= who) && is_known(act))
    }

    /// Collects the defects that a poll runs into that has yet to read lines from before `stop`,
    /// which live output reported.
    fn defects_of_overtaking(&self, stop: &Act, defects: &mut BTreeSet<Defect>) {
        let before = &self.acts[..stop.index];
        let read = self.read();
        for who in SUBAGENTS.into_iter().filter(|who| stop.action.stops(*who)) {
            let is_started = has(before, Start(who), |act| act.end <= read);
            let is_unread = |action| has(before, action, |act| act.end > read);
            let is_interrupt = stop.action == Interrupt;
            // The adapter is done with an interrupt when it finds no unread call before it.
            let is_run_left_out = before.iter().any(|act| {
                act.end > read
                    && act.live == LiveReport::LeftOut
                    && act.action.begins() == Some(who)
            });
            // The message seems to begin another run, which the stop then ends too.
            let is_message_unread = who != Child && is_unread(Message(Parent, who));
            if is_interrupt && is_run_left_out || is_started && is_message_unread {
                defects.insert(Defect::RunAfterStop);
            }
        }
    }

    fn act(&mut self, action: Action) {
        let is_first_after_stop = self.truth.is_interrupted;
        let was_running = self.truth.running;
        let start = self.line_count;
        self.truth.apply(action);
        match action {
            Start(who) => {
                let args = json!({ "Role": who.id(), "Prompt": "Go" });
                let output = format!("Started {{\"conversationId\":\"{}\"}}.", who.id());
                let task = (who, message(who.starter().id(), "Go"));
                self.call(who.starter(), "invoke_subagent", args, &output, Some(task));
            }
            Message(by, to) => {
                let args = json!({ "Recipient": to.id(), "Message": "More" });
                let received = (to, message(by.id(), "More"));
                let received = self.truth.running[to as usize].then_some(received);
                self.call(by, "send_message", args, "Sent.", received);
            }
            Answer(who) => {
                let text = format!("Answer {}", self.truth.answers);
                self.line(vec![(who.starter(), message(who.id(), &text))]);
            }
            Kill(by, target) => {
                let args = json!({ "Action": "kill", "ConversationIds": [target.id()] });
                self.call(by, "manage_subagents", args, "Killed.", None);
            }
            KillAll(by) => {
                let args = json!({ "Action": "kill_all" });
                self.call(by, "manage_subagents", args, "Killed.", None);
            }
            Interrupt => self.live.push_back(LiveItem::Interrupt),
            Prompt => {
                self.prompts += 1;
                let text = format!("Prompt {}", self.prompts);
                let content = format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>");
                let record = json!({ "type": "USER_INPUT", "status": "DONE", "content": content });
                self.line(vec![(Parent, record)]);
                if is_first_after_stop {
                    let notice = message("system", "All your subagents were stopped.");
                    self.line(vec![(Parent, notice)]);
                }
                self.live.push_back(LiveItem::Prompt(text));
            }
        }
        let is_live = action.caller() == Some(Parent) || matches!(action, Interrupt | Prompt);
        let act = Act {
            index: self.acts.len(),
            action,
            start,
            end: self.line_count,
            was_running,
            live: if is_live {
                LiveReport::Waiting
            } else {
                LiveReport::None
            },
            read_before: 0,
        };
        self.acts.push(act);
    }

    fn line(&mut self, records: Vec<(Actor, Value)>) {
        self.line_count += 1;
        self.parent_len += records.iter().filter(|(of, _)| *of == Parent).count();
        self.lines.push_back(Line {
            records,
            prompts: self.prompts,
        });
    }

    /// `with_result` is what another transcript gets along with the result.
    fn call(
        &mut self,
        by: Actor,
        name: &'static str,
        mut args: Value,
        output: &str,
        with_result: Option<(Actor, Value)>,
    ) {
        args["toolSummary"] = json!(format!("Call {}", self.line_count));
        if by == Parent {
            let result = self.parent_len + 1;
            let args = args.clone();
            self.live.push_back(LiveItem::Call { name, args, result });
        }
        let calls = json!([{ "name": name, "args": args }]);
        let response = json!({ "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": calls });
        self.line(vec![(by, response)]);
        let result = json!({ "type": "GENERIC", "status": "DONE", "content": output });
        let mut records = vec![(by, result)];
        records.extend(with_result);
        self.line(records);
    }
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
    /// How many records each transcript has.
    written: [usize; 4],
    open_prompts: Vec<Value>,
    /// How many of the reports in [`Truth::reports`] Steady was told of.
    told: [usize; 4],
    /// How often Steady was told that a Subagent stopped before it was told of an earlier answer.
    early_stops: [usize; 4],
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
            written: [0; 4],
            open_prompts: Vec::new(),
            told: [0; 4],
            early_stops: [0; 4],
        }
    }

    fn step(&mut self, step: Step) -> Result<(), String> {
        let (item, line) = self.world.step(step);
        if let Some(item) = item {
            self.live(item, step == LeaveOut);
            let (events, _) = drain(&mut self.adapter);
            self.check(&events)?;
        }
        for (of, record) in line.into_iter().flat_map(|line| line.records) {
            self.write(of, record);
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
            LiveItem::Call { name, args, result } => {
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
            LiveItem::Interrupt => {
                let id = CommandId::new(format!("interrupt-{}", self.world.prompts_sent));
                adapter.handle_command(Command::new(id, CommandBody::Interrupt));
                for prompt in self.open_prompts.drain(..) {
                    let result = json!({ "stopReason": "cancelled" });
                    feed(adapter, &json!({ "id": prompt, "result": result }));
                }
            }
            LiveItem::Prompt(text) => {
                let id = CommandId::new(text.clone());
                adapter.handle_command(Command::prompt_text(id, text));
                let (_, sent) = drain(adapter);
                self.open_prompts.push(sent[0]["id"].clone());
            }
        }
    }

    fn write(&mut self, of: Actor, mut record: Value) {
        record["step_index"] = json!(self.written[of as usize]);
        self.written[of as usize] += 1;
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
            if report != Report::Stopped {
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
const FIRST_PROMPT: [Step; 3] = [Do(Prompt), Live, Write];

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
) -> (Vec<Step>, BTreeSet<Defect>) {
    let mut world = World::default();
    for step in FIRST_PROMPT {
        world.step(step);
    }
    let mut history = Vec::new();
    let mut order = order.iter().peekable();
    let mut polled_before_interrupt = false;
    while order.peek().is_some() || !world.is_settled() || !world.is_polled {
        let has_more = order.peek().is_some() || !world.is_settled();
        let before_first_interrupt = order.peek() == Some(&&Interrupt) && !polled_before_interrupt;
        let hold_for_poll = match pacing {
            Pacing::KeepsUp => !(world.is_settled() && (world.is_polled || history.is_empty())),
            Pacing::PollBeforeInterrupt => before_first_interrupt,
            Pacing::Interleaved | Pacing::PollAtEnd => false,
        };
        let allow_poll = match pacing {
            Pacing::KeepsUp | Pacing::Interleaved => true,
            Pacing::PollBeforeInterrupt => {
                !has_more || (before_first_interrupt && world.is_settled())
            }
            Pacing::PollAtEnd => !has_more,
        };
        let next = order.peek().filter(|_| !hold_for_poll);
        let steps: Vec<Step> = [Live, LeaveOut, Write, Poll]
            .into_iter()
            .filter(|step| world.allows(*step) && (*step != Poll || allow_poll))
            .chain(next.map(|action| Do(**action)))
            .collect();
        let step = numbers.pick(&steps);
        if matches!(step, Do(_)) {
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
    on_defect: &mut impl FnMut(&[Step], &BTreeSet<Defect>),
) -> Result<Vec<Step>, Defect> {
    let mut defect = None;
    for _ in 0..TRIES {
        let (history, defects) = some_history(order, pacing, numbers);
        let Some(first) = defects.first().copied() else {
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
    on_defect: &mut impl FnMut(&[Step], &BTreeSet<Defect>),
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
        let mut ignore = |_: &[Step], _: &BTreeSet<Defect>| {};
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
        match step {
            Do(action) => {
                let next = phase.advance(action);
                if next == ResumePhase::Answered && phase != ResumePhase::Answered {
                    answer_end = Some(world.line_count);
                } else if next == ResumePhase::Idle || next == ResumePhase::Interrupted {
                    answer_end = None;
                }
                phase = next;
            }
            Poll => {
                if phase == ResumePhase::Answered
                    && answer_end.is_some_and(|end| world.read() >= end)
                {
                    return true;
                }
                phase = ResumePhase::Idle;
                answer_end = None;
            }
            Live | LeaveOut | Write => {}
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
            let mut ignore = |_: &[Step], _: &BTreeSet<Defect>| {};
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

#[test]
fn every_defect_reproduces_a_failure() {
    /// How many sole-defect histories to run through `try_play` per variant before calling it stale.
    const MAX_SAMPLES: usize = 200;
    let mut reproduced = BTreeSet::new();
    let mut attempts: BTreeMap<Defect, usize> = BTreeMap::new();
    for suite in SUITES {
        for_each_case(&suite(), |order, stopped, pacing, numbers| {
            let mut record = |history: &[Step], defects: &BTreeSet<Defect>| {
                if reproduced.len() == Defect::ALL.len() || defects.len() != 1 {
                    return;
                }
                let defect = *defects.first().unwrap();
                if reproduced.contains(&defect) {
                    return;
                }
                let tried = attempts.entry(defect).or_default();
                if *tried >= MAX_SAMPLES {
                    return;
                }
                *tried += 1;
                if try_play(history).is_err() {
                    reproduced.insert(defect);
                }
            };
            let _ = find_case_history(order, stopped, pacing, numbers, &mut record);
            reproduced.len() < Defect::ALL.len()
        });
        if reproduced.len() == Defect::ALL.len() {
            break;
        }
    }
    println!("reproduced {reproduced:?}, attempts {attempts:?}");
    let stale: Vec<_> = Defect::ALL
        .iter()
        .copied()
        .filter(|defect| !reproduced.contains(defect))
        .map(|defect| {
            let tried = attempts.get(&defect).copied().unwrap_or(0);
            format!("{defect:?} (tried {tried} sole-defect histories)")
        })
        .collect();
    assert!(
        stale.is_empty(),
        "Defect rules that no longer reproduce a failing history: {}",
        stale.join(", ")
    );
}

#[test]
fn a_subagent_started_by_a_resumed_child_after_an_interrupt_can_resume_its_own_child() {
    play(&[
        Do(Start(Child)),
        Live,
        Write,
        Write,
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Live,
        Write,
        Write,
        Do(Message(Parent, Child)),
        Live,
        Write,
        Write,
        Do(Start(Nested)),
        Write,
        Write,
        Do(Start(Deep)),
        Write,
        Write,
        Do(Answer(Deep)),
        Write,
        Do(Message(Nested, Deep)),
        Write,
        Write,
        Poll,
        Do(KillAll(Parent)),
        Live,
        Write,
        Write,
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
        Write,
        Do(Start(Nested)),
        Do(Answer(Child)),
        Write,
        Do(Answer(Nested)),
        Do(KillAll(Child)),
        Do(Kill(Parent, Child)),
        LeaveOut,
        Write,
        Do(Interrupt),
        Poll,
        Write,
        Poll,
        Write,
        Live,
        Poll,
        Do(Prompt),
        Write,
        Live,
        Do(Interrupt),
        Do(Prompt),
        Do(Interrupt),
        Poll,
        Write,
        Live,
        Live,
        Live,
        Poll,
        Write,
        Write,
        Poll,
        Write,
        Poll,
        Write,
        Poll,
        Do(Prompt),
        Poll,
        Write,
        Poll,
        Live,
        Poll,
        Write,
        Write,
        Write,
        Poll,
        Write,
        Poll,
    ]);
}

#[test]
fn a_same_poll_root_message_after_child_answer_wakes_child_even_with_unread_start() {
    play(&[
        Do(Start(Child)),
        Do(Start(Nested)),
        Write,
        Write,
        Do(Start(Deep)),
        LeaveOut,
        Write,
        Write,
        Write,
        Write,
        Do(Answer(Child)),
        Write,
        Do(Answer(Nested)),
        Do(Answer(Child)),
        Write,
        Write,
        Do(Message(Parent, Nested)),
        Write,
        LeaveOut,
        Do(Answer(Nested)),
        Do(Message(Parent, Nested)),
        LeaveOut,
        Write,
        Write,
        Write,
        Write,
        Poll,
        Do(Interrupt),
        Live,
        Do(Prompt),
        Do(Message(Parent, Nested)),
        Do(Message(Parent, Nested)),
        Live,
        Live,
        LeaveOut,
        Write,
        Write,
        Write,
        Write,
        Write,
        Write,
        Poll,
    ]);
}

#[test]
fn a_left_out_parent_stop_after_child_answered_stops_nested_once() {
    play(&[
        Do(Start(Child)),
        Live,
        Write,
        Write,
        Poll,
        Do(Start(Nested)),
        Do(Answer(Child)),
        Write,
        Write,
        Do(KillAll(Parent)),
        LeaveOut,
        Write,
        Write,
        Write,
        Poll,
    ]);
    for stop in [KillAll(Parent), Kill(Parent, Child)] {
        play(&[
            Do(Start(Child)),
            Live,
            Write,
            Write,
            Poll,
            Do(Start(Nested)),
            Do(Answer(Child)),
            Write,
            Write,
            Write,
            Poll,
            Do(stop),
            LeaveOut,
            Write,
            Write,
            Poll,
        ]);
    }
}
