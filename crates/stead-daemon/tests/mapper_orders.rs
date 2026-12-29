//! Generated-order tests for how the Harness event mapper matches `ModelChanged` and
//! `ModelOptionsChanged` events to `SetModel`, `SetEffort`, and `SetModelOption` commands.
//!
//! A small simulated Harness follows the contract in `crates/stead-harness/src/event.rs` and knows
//! which command each event answers and whether it was refused. Every sequence of up to four
//! commands is enumerated across refusal patterns, read-ahead / interleaving schedules, starting
//! states, and option layouts across models, plus fixed-seed arbitrary interleavings and
//! unsolicited Harness events.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use stead_daemon::mapper::{AskedOption, MappingState, ModelOptionsUpdate, ModelUpdate, map_event};
use stead_daemon::model_options::{self, Chosen, SetBackBy, Situation};
use stead_harness::{
    CommandBody, Event, EventKind, ModelOption, ModelOptionValue, ReportedModelOption,
};
use stead_protocol::Ulid;
use stead_protocol::thread::ModelOptionValue as WireValue;

/// Three distinct models the Thread can switch among.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Model {
    /// The model the process starts on.
    M0,
    /// Another model.
    M1,
    /// A second other model.
    M2,
}

impl Model {
    fn asked_name(self) -> &'static str {
        match self {
            Self::M0 => "m0",
            Self::M1 => "m1",
            Self::M2 => "m2",
        }
    }

    fn reported_name(self, aliased: bool) -> &'static str {
        if aliased {
            match self {
                Self::M0 => "claude-m0",
                Self::M1 => "claude-m1",
                Self::M2 => "claude-m2",
            }
        } else {
            self.asked_name()
        }
    }

    fn next(self) -> Self {
        match self {
            Self::M0 => Self::M1,
            Self::M1 => Self::M2,
            Self::M2 => Self::M0,
        }
    }
}

/// Which options each of the three models offers and their default values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionLayout {
    /// All three models offer `fast` (speed, starts on) and `deep` (starts off).
    Same,
    /// `M0` lacks `deep`, `M1` offers both, `M2` lacks `fast`.
    Disjoint,
    /// All three offer `fast` and `deep`, with per-model defaults (`M1` starts with `deep` on;
    /// `M2` starts with `fast` off).
    DifferentDefaults,
}

impl OptionLayout {
    const ALL: [Self; 3] = [Self::Same, Self::Disjoint, Self::DifferentDefaults];

    fn defaults(self, model: Model) -> Vec<(&'static str, bool)> {
        match (self, model) {
            (Self::Same, _) => vec![("fast", true), ("deep", false)],
            (Self::Disjoint, Model::M0) => vec![("fast", true)],
            (Self::Disjoint, Model::M1) => vec![("fast", true), ("deep", false)],
            (Self::Disjoint, Model::M2) => vec![("deep", false)],
            (Self::DifferentDefaults, Model::M0) => vec![("fast", true), ("deep", false)],
            (Self::DifferentDefaults, Model::M1) => vec![("fast", true), ("deep", true)],
            (Self::DifferentDefaults, Model::M2) => vec![("fast", false), ("deep", false)],
        }
    }
}

/// One command in a generated sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmd {
    SetModel(Model),
    SetEffort,
    /// Sets `fast` to `false` (clearing the speed back to standard).
    ClearFast,
    /// Sets `fast` to `true` (enabling the speed).
    EnableFast,
    /// Sets `deep` to `true`.
    EnableDeep,
}

impl Cmd {
    const ALL: [Self; 7] = [
        Self::SetModel(Model::M0),
        Self::SetModel(Model::M1),
        Self::SetModel(Model::M2),
        Self::SetEffort,
        Self::ClearFast,
        Self::EnableFast,
        Self::EnableDeep,
    ];

    /// Compact alphabet used for exhaustive 4-command enumeration across all refusal masks.
    const CORE: [Self; 6] = [
        Self::SetModel(Model::M0),
        Self::SetModel(Model::M1),
        Self::SetModel(Model::M2),
        Self::SetEffort,
        Self::ClearFast,
        Self::EnableDeep,
    ];

    fn option_change(self) -> Option<(&'static str, bool)> {
        match self {
            Self::ClearFast => Some(("fast", false)),
            Self::EnableFast => Some(("fast", true)),
            Self::EnableDeep => Some(("deep", true)),
            Self::SetModel(_) | Self::SetEffort => None,
        }
    }

    fn is_model_or_effort(self) -> bool {
        matches!(self, Self::SetModel(_) | Self::SetEffort)
    }

    fn body(self, effort_value: &str) -> CommandBody {
        if let Some((option, value)) = self.option_change() {
            return CommandBody::SetModelOption {
                option: option.to_owned(),
                value: ModelOptionValue::Switch(value),
            };
        }
        match self {
            Self::SetModel(model) => CommandBody::SetModel {
                model: model.asked_name().to_owned(),
            },
            Self::SetEffort => CommandBody::SetEffort {
                effort: effort_value.to_owned(),
            },
            Self::ClearFast | Self::EnableFast | Self::EnableDeep => unreachable!(),
        }
    }
}

/// One prepared command together with its effort string, outcome, and queued `AskedOption`.
#[derive(Debug, Clone)]
struct PreparedCommand {
    index: usize,
    cmd: Cmd,
    effort_value: String,
    carry_out: bool,
    asked: Option<AskedOption>,
}

/// How the simulated Harness pipelines command reads and event emissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Schedule {
    /// Reads and answers each command one at a time, in order.
    OneByOne,
    /// Reads ahead across commands (within the event contract) before emitting the first answer,
    /// so an earlier answer already carries a later model and its options.
    ReadAhead,
    /// Reads ahead and emits pending option answers before pending `SetModel` / `SetEffort`
    /// answers (matching adapters where option changes complete before `get_settings`).
    OptionsBeforeModels,
    /// Reads two commands before answering the first, then alternates read and emit.
    WindowTwo,
    /// Chooses arbitrarily among all legal read and emit steps using a fixed seed.
    Seeded(u64),
}

impl Schedule {
    const DETERMINISTIC: [Self; 4] = [
        Self::OneByOne,
        Self::ReadAhead,
        Self::OptionsBeforeModels,
        Self::WindowTwo,
    ];
}

/// One transition in the seeded arbitrary-interleaving scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeededStep {
    Read,
    EmitModel,
    EmitOption,
}

/// One transition in the seeded dynamic-arrival + unsolicited-event scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterleavedStep {
    Queue,
    Read,
    EmitModel,
    EmitOption,
    UnsolicitedModel,
    UnsolicitedEffort,
    UnsolicitedOption,
}

/// How the process started before the command sequence was queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartMode {
    /// Initial `ModelChanged(M0, low)` and `ModelOptionsChanged(M0)` already arrived.
    ModelAndOptions,
    /// Only initial `ModelOptionsChanged(M0)` arrived (no `ModelChanged` yet).
    OptionsOnly,
    /// Commands are queued before the first `ModelOptionsChanged` arrives; the first report
    /// arrives before any command answer.
    CommandsBeforeFirstReport { awaits_report: bool },
}

/// One event emitted by the simulated Harness, annotated with ground truth.
#[derive(Debug, Clone)]
struct Emitted {
    kind: EventKind,
    /// If this event answers a `SetModelOption` command, the `AskedOption` it answered.
    answers_option: Option<AskedOption>,
    /// If this event answers a refused option change, that option's id.
    refused_option: Option<String>,
    /// Whether this event is the `ModelOptionsChanged` report that follows a `SetModel`'s
    /// `ModelChanged`.
    is_model_report: bool,
    /// Human-readable description for failure diagnostics.
    why: String,
}

#[derive(Debug, Clone)]
struct PendingModelAnswer {
    cmd_index: usize,
    is_model: bool,
}

#[derive(Debug, Clone)]
struct PendingOptionAnswer {
    cmd_index: usize,
    asked: AskedOption,
    refused: bool,
}

/// Tiny deterministic PRNG (SplitMix64) so seeded schedules replay identically every run.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick(&mut self, len: usize) -> usize {
        (self.next_u64() as usize) % len
    }
}

/// Simulated Harness that follows the contract in `crates/stead-harness/src/event.rs` and tracks
/// which command each event answers.
struct SimHarness {
    layout: OptionLayout,
    aliased: bool,
    model: Model,
    effort: String,
    /// Option values set by carried-out `SetModelOption` commands, applied to any model that
    /// offers that option (matching `stead-fake-harness`).
    overrides: BTreeMap<&'static str, bool>,
    /// Optional extra option (`loud`) flipped only by unsolicited Harness changes.
    extra_loud: Option<bool>,
    pending_model: VecDeque<PendingModelAnswer>,
    pending_options: VecDeque<PendingOptionAnswer>,
    /// Whether the Harness has emitted its initial `ModelOptionsChanged`.
    sent_initial_options: bool,
}

impl SimHarness {
    fn new(layout: OptionLayout, aliased: bool, sent_initial_options: bool) -> Self {
        Self {
            layout,
            aliased,
            model: Model::M0,
            effort: "low".to_owned(),
            overrides: BTreeMap::new(),
            extra_loud: None,
            pending_model: VecDeque::new(),
            pending_options: VecDeque::new(),
            sent_initial_options,
        }
    }

    fn with_extra_loud(mut self) -> Self {
        self.extra_loud = Some(false);
        self
    }

    fn current_pairs(&self) -> Vec<(&'static str, bool)> {
        let mut pairs: Vec<_> = self
            .layout
            .defaults(self.model)
            .into_iter()
            .map(|(id, default)| (id, self.overrides.get(id).copied().unwrap_or(default)))
            .collect();
        if let Some(loud) = self.extra_loud {
            pairs.push(("loud", loud));
        }
        pairs
    }

    fn current_options(&self) -> Vec<ReportedModelOption> {
        self.current_pairs()
            .into_iter()
            .map(|(id, val)| reported_switch(id, val))
            .collect()
    }

    fn model_changed_event(&self) -> EventKind {
        EventKind::ModelChanged {
            model: self.model.reported_name(self.aliased).to_owned(),
            effort: Some(self.effort.clone()),
        }
    }

    fn options_changed_event(&self) -> EventKind {
        EventKind::ModelOptionsChanged {
            options: self.current_options(),
        }
    }

    fn has_pending_model(&self) -> bool {
        !self.pending_model.is_empty()
    }

    fn has_pending_options(&self) -> bool {
        !self.pending_options.is_empty()
    }

    fn in_flight(&self) -> usize {
        self.pending_model.len() + self.pending_options.len()
    }

    /// Whether reading `next` now would violate the `ModelOptionsChanged` contract rule that,
    /// while no `SetModel` is unanswered, a report answering a `SetModelOption` must not change
    /// only other options while leaving the answered option as it was.
    fn can_read(&self, next: &PreparedCommand, steady_awaits_model: bool) -> bool {
        if steady_awaits_model {
            return true;
        }
        let Some((next_opt, next_val)) = next.cmd.option_change() else {
            return true;
        };
        if !next.carry_out {
            return true;
        }
        let next_changes_state = self
            .current_pairs()
            .into_iter()
            .any(|(id, val)| id == next_opt && val != next_val);
        if !next_changes_state {
            return true;
        }
        !self
            .pending_options
            .iter()
            .any(|p| p.refused || p.asked.option != next_opt)
    }

    fn apply(&mut self, prepared: &PreparedCommand) {
        match prepared.cmd {
            Cmd::SetModel(target) => {
                if prepared.carry_out {
                    self.model = target;
                }
                self.pending_model.push_back(PendingModelAnswer {
                    cmd_index: prepared.index,
                    is_model: true,
                });
            }
            Cmd::SetEffort => {
                if prepared.carry_out {
                    self.effort.clone_from(&prepared.effort_value);
                }
                self.pending_model.push_back(PendingModelAnswer {
                    cmd_index: prepared.index,
                    is_model: false,
                });
            }
            Cmd::ClearFast | Cmd::EnableFast | Cmd::EnableDeep => {
                let (id, target_val) = prepared.cmd.option_change().unwrap();
                let current = self
                    .current_pairs()
                    .into_iter()
                    .find(|&(opt, _)| opt == id)
                    .map(|(_, val)| val);
                let refused = match current {
                    Some(_) if prepared.carry_out => {
                        self.overrides.insert(id, target_val);
                        false
                    }
                    _ => true,
                };
                self.pending_options.push_back(PendingOptionAnswer {
                    cmd_index: prepared.index,
                    asked: prepared.asked.clone().unwrap(),
                    refused,
                });
            }
        }
    }

    fn emit_initial_options(&mut self) -> Emitted {
        self.sent_initial_options = true;
        Emitted {
            kind: self.options_changed_event(),
            answers_option: None,
            refused_option: None,
            is_model_report: false,
            why: "initial ModelOptionsChanged".to_owned(),
        }
    }

    /// Emits the next pending `SetModel` (both `ModelChanged` and its model report) or `SetEffort`
    /// (`ModelChanged` only), returning `Some(is_model)` if one was pending.
    fn emit_next_model(&mut self, out: &mut Vec<Emitted>) -> Option<bool> {
        let next = self.pending_model.pop_front()?;
        let label = if next.is_model {
            "SetModel"
        } else {
            "SetEffort"
        };
        out.push(Emitted {
            kind: self.model_changed_event(),
            answers_option: None,
            refused_option: None,
            is_model_report: false,
            why: format!("ModelChanged answering cmd #{} ({label})", next.cmd_index),
        });
        if next.is_model {
            out.push(Emitted {
                kind: self.options_changed_event(),
                answers_option: None,
                refused_option: None,
                is_model_report: true,
                why: format!(
                    "ModelOptionsChanged model report for cmd #{} (SetModel)",
                    next.cmd_index
                ),
            });
        }
        Some(next.is_model)
    }

    /// Emits only the `ModelChanged` part of the next pending model/effort answer, returning
    /// `(cmd_index, is_model)` so callers that interleave command arrivals between `ModelChanged`
    /// and its model report can emit the model report separately via [`emit_model_report`].
    fn emit_next_model_changed(&mut self) -> Option<(usize, bool, EventKind)> {
        let next = self.pending_model.pop_front()?;
        Some((next.cmd_index, next.is_model, self.model_changed_event()))
    }

    fn emit_model_report(&self) -> EventKind {
        self.options_changed_event()
    }

    fn emit_next_option(&mut self, out: &mut Vec<Emitted>) -> bool {
        let Some(next) = self.pending_options.pop_front() else {
            return false;
        };
        out.push(Emitted {
            kind: self.options_changed_event(),
            answers_option: Some(next.asked.clone()),
            refused_option: next.refused.then(|| next.asked.option.clone()),
            is_model_report: false,
            why: format!(
                "ModelOptionsChanged answering cmd #{} ({}={}, refused={})",
                next.cmd_index,
                next.asked.option,
                show_val(&next.asked.value),
                next.refused
            ),
        });
        true
    }

    fn pop_next_option_event(&mut self) -> Option<Emitted> {
        let mut buf = Vec::with_capacity(1);
        self.emit_next_option(&mut buf).then(|| buf.pop().unwrap())
    }

    /// Performs an unsolicited switch to another model and returns its `ModelChanged` event.
    fn switch_model_unsolicited(&mut self) -> EventKind {
        self.model = self.model.next();
        self.model_changed_event()
    }

    /// Performs an unsolicited effort-only change on the current model and returns its
    /// `ModelChanged` event.
    fn change_effort_unsolicited(&mut self, effort: String) -> EventKind {
        self.effort = effort;
        self.model_changed_event()
    }

    /// Flips the unrelated `loud` option and returns the resulting unsolicited
    /// `ModelOptionsChanged` event.
    fn flip_extra_loud(&mut self) -> EventKind {
        let loud = self.extra_loud.as_mut().expect("extra_loud enabled");
        *loud = !*loud;
        self.options_changed_event()
    }
}

fn reported_switch(id: &str, value: bool) -> ReportedModelOption {
    ReportedModelOption {
        option: ModelOption {
            id: id.to_owned(),
            name: id.to_owned(),
            description: String::new(),
            category: (id == "fast").then(|| "speed".to_owned()),
            choices: Vec::new(),
        },
        value: ModelOptionValue::Switch(value),
        held_back: None,
    }
}

fn show_val(value: &ModelOptionValue) -> &'static str {
    match value {
        ModelOptionValue::Switch(true) => "true",
        ModelOptionValue::Switch(false) => "false",
        ModelOptionValue::Choice(_) => "choice",
    }
}

fn sequential_ids() -> impl FnMut() -> Ulid {
    let mut id = 0u128;
    move || {
        id += 1;
        Ulid::from_u128(id)
    }
}

fn feed(
    state: MappingState,
    kind: EventKind,
) -> (MappingState, stead_daemon::mapper::StateUpdates) {
    let mapped = map_event(state, &Event::new(kind), sequential_ids());
    (mapped.state, mapped.updates)
}

/// Steady's side of a simulated run: mapping state, Thread option choices, and live per-option
/// refusal truth tracked alongside the simulated Harness.
struct SteadySide {
    layout: OptionLayout,
    state: MappingState,
    chosen: Chosen,
    runs_with: Chosen,
    effort_seq: usize,
    refused_now: BTreeSet<String>,
    any_fast_refused: bool,
    fast_overridden: bool,
}

impl SteadySide {
    fn new(layout: OptionLayout, starts_with_chosen_fast: bool) -> Self {
        let mut chosen = BTreeMap::new();
        let mut runs_with = BTreeMap::new();
        if starts_with_chosen_fast {
            chosen.insert("fast".to_owned(), WireValue::Switch(true));
            runs_with.insert("fast".to_owned(), WireValue::Switch(true));
        }
        Self {
            layout,
            state: MappingState::new(0),
            chosen,
            runs_with,
            effort_seq: 0,
            refused_now: BTreeSet::new(),
            any_fast_refused: false,
            fast_overridden: false,
        }
    }

    fn feed(&mut self, kind: EventKind) -> stead_daemon::mapper::StateUpdates {
        let state = std::mem::take(&mut self.state);
        let (next, updates) = feed(state, kind);
        self.state = next;
        updates
    }

    fn next_effort(&mut self, prefix: &str) -> String {
        self.effort_seq += 1;
        format!("{prefix}{}", self.effort_seq)
    }

    /// Queues one command into Steady and returns its [`PreparedCommand`].
    fn queue_command(
        &mut self,
        index: usize,
        cmd: Cmd,
        carry_out: bool,
        clear_fast_as_set_back: bool,
    ) -> PreparedCommand {
        let effort_value = if cmd == Cmd::SetEffort {
            self.next_effort("effort-")
        } else {
            String::new()
        };
        let asked = if let Some((opt, val)) = cmd.option_change() {
            if cmd == Cmd::ClearFast {
                self.chosen.remove(opt);
                self.runs_with.remove(opt);
            } else {
                self.chosen.insert(opt.to_owned(), WireValue::Switch(val));
                self.runs_with
                    .insert(opt.to_owned(), WireValue::Switch(val));
            }
            let instead_of = (cmd == Cmd::ClearFast && clear_fast_as_set_back)
                .then_some(ModelOptionValue::Switch(true));
            let asked = AskedOption {
                option: opt.to_owned(),
                value: ModelOptionValue::Switch(val),
                instead_of,
            };
            if cmd == Cmd::ClearFast && clear_fast_as_set_back {
                self.state.options_mut().ask(asked.clone());
            } else {
                self.state.expect_change(&cmd.body(&effort_value));
            }
            Some(asked)
        } else {
            self.state.expect_change(&cmd.body(&effort_value));
            None
        };
        PreparedCommand {
            index,
            cmd,
            effort_value,
            carry_out,
            asked,
        }
    }

    /// Updates live per-option refusal truth when the simulated Harness answers an option command.
    fn record_option_answer(&mut self, asked: &AskedOption, refused_option: Option<&str>) {
        if let Some(opt) = refused_option {
            self.refused_now.insert(opt.to_owned());
            if opt == "fast" {
                self.any_fast_refused = true;
            }
        } else {
            self.refused_now.remove(&asked.option);
            if asked.option == "fast" {
                self.fast_overridden = true;
            }
        }
    }

    /// Settles `update` against `chosen`/`runs_with` and verifies that Steady reports an option as
    /// refused only when the simulated Harness actually refused it.
    fn settle_and_verify(
        &mut self,
        update: &mut ModelOptionsUpdate,
        answered_here: Option<&AskedOption>,
        refused_here: Option<&str>,
        context: impl FnOnce() -> String,
    ) {
        let model_name = self.state.reported_model().map(str::to_owned);
        let situation = Situation {
            harness: "Sim",
            model: model_name.as_deref(),
            set_back_by: SetBackBy::Command,
            chosen: &mut self.chosen,
            runs_with: &mut self.runs_with,
        };
        let settled = model_options::settle(update, self.state.options_mut(), situation);
        for (_, notice) in &settled.notices {
            let is_speed_refusal = notice.contains("didn't set the speed option");
            let is_option_refusal = notice.contains("didn't apply it");
            if !(is_speed_refusal || is_option_refusal) {
                continue;
            }
            let refused_id = if notice.contains("`fast`") {
                "fast"
            } else if notice.contains("`deep`") {
                "deep"
            } else {
                panic!("unexpected refusal notice {notice:?}\n{}", context());
            };
            if is_speed_refusal {
                assert_eq!(
                    refused_here,
                    Some(refused_id),
                    "Steady reported speed `{refused_id}` as refused ({notice:?}), but this event did not refuse it\n{}",
                    context()
                );
            } else if answered_here.is_some_and(|asked| asked.option == refused_id) {
                assert_eq!(
                    refused_here,
                    Some(refused_id),
                    "Steady reported `{refused_id}` as refused ({notice:?}) on a carried-out answer\n{}",
                    context()
                );
            } else {
                let default_mismatch = self.layout == OptionLayout::DifferentDefaults
                    && refused_id == "fast"
                    && !self.fast_overridden;
                assert!(
                    self.refused_now.contains(refused_id) || default_mismatch,
                    "Steady reported `{refused_id}` as refused ({notice:?}), but Harness is not refusing it\n{}",
                    context()
                );
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ScenarioConfig {
    layout: OptionLayout,
    aliased: bool,
    start: StartMode,
    schedule: Schedule,
    commands: Vec<(Cmd, bool)>,
    /// If true, any `ClearFast` command is queued as a Steady speed set-back (`instead_of: Some`).
    clear_fast_as_set_back: bool,
    /// If true, `options.refused` starts with `fast=true` (as after an earlier refused set-back
    /// on `M0`).
    starts_with_refused_fast: bool,
}

fn format_trace(config: &ScenarioConfig, events: &[Emitted], up_to: usize) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "layout={:?} aliased={} start={:?} schedule={:?} set_back={} starts_refused={}",
        config.layout,
        config.aliased,
        config.start,
        config.schedule,
        config.clear_fast_as_set_back,
        config.starts_with_refused_fast
    );
    let _ = writeln!(out, "commands:");
    for (idx, (cmd, carry_out)) in config.commands.iter().enumerate() {
        let outcome = if *carry_out { "carry_out" } else { "refuse" };
        let _ = writeln!(out, "  [{idx}] {cmd:?} ({outcome})");
    }
    let _ = writeln!(out, "events (up to #{up_to}):");
    for (idx, ev) in events.iter().take(up_to + 1).enumerate() {
        let _ = writeln!(out, "  ({idx}) {:?}  -- {}", ev.kind, ev.why);
    }
    out
}

/// Runs one generated sequence through `SimHarness`, `map_event`, and `model_options::settle`,
/// checking that Steady matches the Harness's answered options after every event, never falsely
/// reports a refusal, holds prompts while model reports are due, and leaves nothing pending or
/// held after the last answer.
fn run_scenario(config: &ScenarioConfig) {
    let mut steady = SteadySide::new(
        config.layout,
        !config.clear_fast_as_set_back && !config.starts_with_refused_fast,
    );
    let mut harness = SimHarness::new(
        config.layout,
        config.aliased,
        !matches!(config.start, StartMode::CommandsBeforeFirstReport { .. }),
    );

    match config.start {
        StartMode::ModelAndOptions => {
            steady.feed(harness.model_changed_event());
            steady.feed(harness.options_changed_event());
        }
        StartMode::OptionsOnly => {
            steady.feed(harness.options_changed_event());
        }
        StartMode::CommandsBeforeFirstReport { awaits_report } => {
            steady
                .state
                .options_mut()
                .launched(BTreeMap::new(), awaits_report);
        }
    }

    if config.starts_with_refused_fast {
        steady
            .state
            .options_mut()
            .refused
            .insert("fast".to_owned(), ModelOptionValue::Switch(true));
    }

    let prepared: Vec<PreparedCommand> = config
        .commands
        .iter()
        .enumerate()
        .map(|(idx, &(cmd, carry_out))| {
            steady.queue_command(idx, cmd, carry_out, config.clear_fast_as_set_back)
        })
        .collect();

    let mut events = Vec::new();
    if !harness.sent_initial_options {
        events.push(harness.emit_initial_options());
    }

    let total_models_in_seq = config
        .commands
        .iter()
        .filter(|(c, _)| matches!(c, Cmd::SetModel(_)))
        .count();
    let mut models_emitted = 0usize;

    match config.schedule {
        Schedule::OneByOne => {
            for item in &prepared {
                harness.apply(item);
                if item.cmd.is_model_or_effort() {
                    assert!(harness.emit_next_model(&mut events).is_some());
                } else {
                    assert!(harness.emit_next_option(&mut events));
                }
            }
        }
        Schedule::ReadAhead | Schedule::OptionsBeforeModels | Schedule::WindowTwo => {
            let mut next_read = 0usize;
            let mut model_or_option_order: VecDeque<bool> = VecDeque::new();
            let window = match config.schedule {
                Schedule::WindowTwo => 2,
                _ => prepared.len(),
            };
            while next_read < prepared.len() || harness.in_flight() > 0 {
                let steady_awaits_model = models_emitted < total_models_in_seq;
                if next_read < prepared.len()
                    && harness.in_flight() < window
                    && harness.can_read(&prepared[next_read], steady_awaits_model)
                {
                    let item = &prepared[next_read];
                    harness.apply(item);
                    model_or_option_order.push_back(item.cmd.is_model_or_effort());
                    next_read += 1;
                    continue;
                }
                match config.schedule {
                    Schedule::OptionsBeforeModels => {
                        if !harness.emit_next_option(&mut events)
                            && harness.emit_next_model(&mut events).unwrap()
                        {
                            models_emitted += 1;
                        }
                    }
                    Schedule::ReadAhead | Schedule::WindowTwo => {
                        let next_is_model = model_or_option_order.pop_front().unwrap();
                        if next_is_model {
                            if harness.emit_next_model(&mut events).unwrap() {
                                models_emitted += 1;
                            }
                        } else {
                            assert!(harness.emit_next_option(&mut events));
                        }
                    }
                    Schedule::OneByOne | Schedule::Seeded(_) => unreachable!(),
                }
            }
        }
        Schedule::Seeded(seed) => {
            let mut rng = Rng(seed);
            let mut next_read = 0usize;
            while next_read < prepared.len() || harness.in_flight() > 0 {
                let steady_awaits_model = models_emitted < total_models_in_seq;
                let mut choices = Vec::with_capacity(3);
                if next_read < prepared.len()
                    && harness.can_read(&prepared[next_read], steady_awaits_model)
                {
                    choices.push(SeededStep::Read);
                }
                if harness.has_pending_model() {
                    choices.push(SeededStep::EmitModel);
                }
                if harness.has_pending_options() {
                    choices.push(SeededStep::EmitOption);
                }
                match choices[rng.pick(choices.len())] {
                    SeededStep::Read => {
                        harness.apply(&prepared[next_read]);
                        next_read += 1;
                    }
                    SeededStep::EmitModel => {
                        if harness.emit_next_model(&mut events).unwrap() {
                            models_emitted += 1;
                        }
                    }
                    SeededStep::EmitOption => {
                        assert!(harness.emit_next_option(&mut events));
                    }
                }
            }
        }
    }

    let mut harness_answered_opts: Vec<AskedOption> = Vec::new();
    let mut steady_answered_opts: Vec<AskedOption> = Vec::new();
    let mut model_reports_remaining = total_models_in_seq;

    for (ev_idx, ev) in events.iter().enumerate() {
        let pending_before = steady.state.options().pending().to_vec();
        let updates = steady.feed(ev.kind.clone());
        let pending_after = steady.state.options().pending().to_vec();
        if ev.is_model_report {
            model_reports_remaining -= 1;
        }

        // Steady must drain exactly the option change(s) the simulated Harness answered on this
        // event, from the front of the pending queue.
        let drained_count = pending_before
            .len()
            .checked_sub(pending_after.len())
            .unwrap_or_else(|| {
                panic!(
                    "pending grew unexpectedly\n{}",
                    format_trace(config, &events, ev_idx)
                )
            });
        assert_eq!(
            &pending_before[drained_count..],
            pending_after.as_slice(),
            "pending did not drain from front\n{}",
            format_trace(config, &events, ev_idx)
        );
        let steady_drained: Vec<AskedOption> = pending_before[..drained_count].to_vec();
        steady_answered_opts.extend(steady_drained.iter().cloned());

        let expected_here: Vec<AskedOption> = ev.answers_option.iter().cloned().collect();
        harness_answered_opts.extend(expected_here.iter().cloned());

        if let Some(asked) = &ev.answers_option {
            steady.record_option_answer(asked, ev.refused_option.as_deref());
        }

        assert_eq!(
            steady_drained,
            expected_here,
            "Steady answered wrong options on event #{ev_idx}\n{}",
            format_trace(config, &events, ev_idx)
        );
        assert_eq!(
            steady_answered_opts,
            harness_answered_opts,
            "Cumulative answered options diverged at event #{ev_idx}\n{}",
            format_trace(config, &events, ev_idx)
        );

        // Once the process has reported options, prompts must stay held until every pending
        // SetModel's model report has arrived.
        if steady.state.options().has_report() && model_reports_remaining > 0 {
            assert!(
                steady.state.options().holds_prompts(),
                "prompts were not held while {model_reports_remaining} model report(s) remained due at event #{ev_idx}\n{}",
                format_trace(config, &events, ev_idx)
            );
        }

        if let Some(mut update) = updates.model_options {
            assert_eq!(
                update.answered,
                expected_here,
                "ModelOptionsUpdate.answered mismatch on event #{ev_idx}\n{}",
                format_trace(config, &events, ev_idx)
            );
            steady.settle_and_verify(
                &mut update,
                ev.answers_option.as_ref(),
                ev.refused_option.as_deref(),
                || format_trace(config, &events, ev_idx),
            );
        }
    }

    // After the last answer, nothing is pending and no prompt or steer is held.
    let last = events.len().saturating_sub(1);
    assert!(
        steady.state.options().pending().is_empty(),
        "options still pending after last answer: {:?}\n{}",
        steady.state.options().pending(),
        format_trace(config, &events, last)
    );
    assert!(
        !steady.state.options().holds_prompts(),
        "prompts still held after last answer\n{}",
        format_trace(config, &events, last)
    );
    assert!(
        !steady.state.options().holds_steers(),
        "steers still held after last answer\n{}",
        format_trace(config, &events, last)
    );

    // A refused speed remembered for M0 must be cleared once the process switches to another model
    // (unless `fast` was refused again).
    if config.starts_with_refused_fast && harness.model != Model::M0 && !steady.any_fast_refused {
        assert!(
            steady.state.options().refused.is_empty(),
            "refused speed from M0 was not cleared after switching to {:?}\n{}",
            harness.model,
            format_trace(config, &events, last)
        );
    }

    // Probe that no SetModel or SetEffort remains pending in `MappingState`.
    let (_, probe_updates) = feed(
        steady.state.clone(),
        EventKind::ModelChanged {
            model: "probe-model".to_owned(),
            effort: Some("probe-effort".to_owned()),
        },
    );
    let expected_probe = if steady.state.reported_model().is_some() {
        Some(ModelUpdate {
            model: Some("probe-model".to_owned()),
            effort: Some(Some("probe-effort".to_owned())),
        })
    } else {
        None
    };
    assert_eq!(
        probe_updates.model,
        expected_probe,
        "stale model/effort remained pending after last answer\n{}",
        format_trace(config, &events, last)
    );

    // Probe that no model-report flag remains armed.
    let probe_opts = EventKind::ModelOptionsChanged {
        options: vec![reported_switch("probe-opt", true)],
    };
    let (_, opt_probe_updates) = feed(steady.state, probe_opts);
    let opt_probe = opt_probe_updates.model_options.unwrap_or_else(|| {
        panic!(
            "stale awaits_model suppressed probe ModelOptionsChanged\n{}",
            format_trace(config, &events, last)
        )
    });
    assert!(
        !opt_probe.is_answer,
        "stale awaits_report or model-report flag remained armed after last answer\n{}",
        format_trace(config, &events, last)
    );
}

fn enumerate_commands(alphabet: &[Cmd], len: usize, out: &mut Vec<Vec<Cmd>>) {
    fn rec(alphabet: &[Cmd], len: usize, cur: &mut Vec<Cmd>, out: &mut Vec<Vec<Cmd>>) {
        if cur.len() == len {
            out.push(cur.clone());
            return;
        }
        for &cmd in alphabet {
            cur.push(cmd);
            rec(alphabet, len, cur, out);
            cur.pop();
        }
    }
    rec(alphabet, len, &mut Vec::new(), out);
}

/// Runs every sequence in `seqs` across every carry-out/refuse bitmask using `base` as template.
fn run_all_masks(seqs: &[Vec<Cmd>], base: &ScenarioConfig) {
    for seq in seqs {
        let masks = 1usize << seq.len();
        for mask in 0..masks {
            let commands = seq
                .iter()
                .enumerate()
                .map(|(i, &c)| (c, (mask & (1 << i)) != 0))
                .collect();
            run_scenario(&ScenarioConfig {
                commands,
                ..base.clone()
            });
        }
    }
}

fn run_four_command_layout(layout: OptionLayout) {
    let mut seqs = Vec::new();
    enumerate_commands(&Cmd::CORE, 4, &mut seqs);
    for schedule in Schedule::DETERMINISTIC {
        run_all_masks(
            &seqs,
            &ScenarioConfig {
                layout,
                aliased: false,
                start: StartMode::ModelAndOptions,
                schedule,
                commands: Vec::new(),
                clear_fast_as_set_back: false,
                starts_with_refused_fast: false,
            },
        );
    }
}

#[test]
fn every_sequence_up_to_three_commands_matches_simulated_harness() {
    let mut seqs = Vec::new();
    for len in 1..=3 {
        enumerate_commands(&Cmd::ALL, len, &mut seqs);
    }
    for layout in OptionLayout::ALL {
        for schedule in Schedule::DETERMINISTIC {
            run_all_masks(
                &seqs,
                &ScenarioConfig {
                    layout,
                    aliased: false,
                    start: StartMode::ModelAndOptions,
                    schedule,
                    commands: Vec::new(),
                    clear_fast_as_set_back: false,
                    starts_with_refused_fast: false,
                },
            );
        }
    }
}

#[test]
fn every_four_command_sequence_with_same_options_matches_simulated_harness() {
    run_four_command_layout(OptionLayout::Same);
}

#[test]
fn every_four_command_sequence_with_disjoint_options_matches_simulated_harness() {
    run_four_command_layout(OptionLayout::Disjoint);
}

#[test]
fn every_four_command_sequence_with_different_defaults_matches_simulated_harness() {
    run_four_command_layout(OptionLayout::DifferentDefaults);
}

#[test]
fn startup_modes_aliases_set_backs_and_refused_speeds_match_simulated_harness() {
    let mut seqs = Vec::new();
    for len in 1..=3 {
        enumerate_commands(&Cmd::CORE, len, &mut seqs);
    }

    for start in [
        StartMode::OptionsOnly,
        StartMode::CommandsBeforeFirstReport {
            awaits_report: true,
        },
        StartMode::CommandsBeforeFirstReport {
            awaits_report: false,
        },
    ] {
        for layout in OptionLayout::ALL {
            for schedule in [
                Schedule::OneByOne,
                Schedule::ReadAhead,
                Schedule::OptionsBeforeModels,
            ] {
                run_all_masks(
                    &seqs,
                    &ScenarioConfig {
                        layout,
                        aliased: false,
                        start,
                        schedule,
                        commands: Vec::new(),
                        clear_fast_as_set_back: false,
                        starts_with_refused_fast: false,
                    },
                );
            }
        }
    }

    // Cover model aliases, speed set-backs, and pre-existing refused speeds (including when the
    // process has not yet emitted a `ModelChanged` before switching models).
    for (start, aliased, clear_fast_as_set_back, starts_with_refused_fast) in [
        (StartMode::ModelAndOptions, true, false, false),
        (StartMode::ModelAndOptions, false, true, false),
        (StartMode::OptionsOnly, false, false, true),
        (StartMode::ModelAndOptions, false, false, true),
    ] {
        for layout in OptionLayout::ALL {
            for schedule in [Schedule::ReadAhead, Schedule::OptionsBeforeModels] {
                run_all_masks(
                    &seqs,
                    &ScenarioConfig {
                        layout,
                        aliased,
                        start,
                        schedule,
                        commands: Vec::new(),
                        clear_fast_as_set_back,
                        starts_with_refused_fast,
                    },
                );
            }
        }
    }
}

#[test]
fn seeded_arbitrary_interleavings_of_four_commands_match_simulated_harness() {
    let mut rng = Rng(0x5eed_0823_cafe_babe);
    for case in 0..8_000u64 {
        let len = 1 + rng.pick(4);
        let mut commands = Vec::with_capacity(len);
        for _ in 0..len {
            let cmd = Cmd::ALL[rng.pick(Cmd::ALL.len())];
            let carry_out = (rng.next_u64() & 1) == 1;
            commands.push((cmd, carry_out));
        }
        let layout = OptionLayout::ALL[rng.pick(OptionLayout::ALL.len())];
        let aliased = (rng.next_u64() & 1) == 1;
        let start = match rng.pick(4) {
            0 => StartMode::ModelAndOptions,
            1 => StartMode::OptionsOnly,
            2 => StartMode::CommandsBeforeFirstReport {
                awaits_report: true,
            },
            _ => StartMode::CommandsBeforeFirstReport {
                awaits_report: false,
            },
        };
        let clear_fast_as_set_back = (rng.next_u64() & 1) == 1;
        let starts_with_refused_fast =
            !matches!(start, StartMode::CommandsBeforeFirstReport { .. })
                && (rng.next_u64() & 3) == 0;
        run_scenario(&ScenarioConfig {
            layout,
            aliased,
            start,
            schedule: Schedule::Seeded(0xa11c_e000_0000_0000 ^ case),
            commands,
            clear_fast_as_set_back,
            starts_with_refused_fast,
        });
    }
}

#[test]
fn unsolicited_other_option_change_does_not_answer_pending_option_changes() {
    // While `[fast=false, deep=true]` (or `[fast=true, deep=true]` where `fast` is already `true`)
    // are pending and no model change is unanswered, an unsolicited report changing only other
    // options counts as the Harness's own (0 answers), leaving pending changes untouched.
    for (first_cmd, first_val) in [(Cmd::ClearFast, false), (Cmd::EnableFast, true)] {
        let (state, _) = feed(
            MappingState::new(0),
            EventKind::ModelChanged {
                model: "m0".to_owned(),
                effort: Some("low".to_owned()),
            },
        );
        let (mut state, _) = feed(
            state,
            EventKind::ModelOptionsChanged {
                options: vec![
                    reported_switch("fast", true),
                    reported_switch("deep", false),
                    reported_switch("loud", false),
                ],
            },
        );
        state.expect_change(&first_cmd.body(""));
        state.expect_change(&Cmd::EnableDeep.body(""));

        let unsolicited_deep = first_cmd == Cmd::ClearFast;
        let (state, updates) = feed(
            state,
            EventKind::ModelOptionsChanged {
                options: vec![
                    reported_switch("fast", true),
                    reported_switch("deep", unsolicited_deep),
                    reported_switch("loud", true),
                ],
            },
        );
        let update = updates.model_options.unwrap();
        assert!(!update.is_answer, "{first_cmd:?}");
        assert!(update.answered.is_empty(), "{first_cmd:?}");
        assert_eq!(state.options().pending().len(), 2, "{first_cmd:?}");
        assert_eq!(state.options().holds_prompts(), !first_val, "{first_cmd:?}");

        let (state, updates) = feed(
            state,
            EventKind::ModelOptionsChanged {
                options: vec![
                    reported_switch("fast", first_val),
                    reported_switch("deep", unsolicited_deep),
                    reported_switch("loud", true),
                ],
            },
        );
        let update = updates.model_options.unwrap();
        assert_eq!(update.answered.len(), 1, "{first_cmd:?}");
        assert_eq!(update.answered[0].option, "fast", "{first_cmd:?}");
        assert_eq!(state.options().pending().len(), 1, "{first_cmd:?}");

        let (state, updates) = feed(
            state,
            EventKind::ModelOptionsChanged {
                options: vec![
                    reported_switch("fast", first_val),
                    reported_switch("deep", true),
                    reported_switch("loud", true),
                ],
            },
        );
        let update = updates.model_options.unwrap();
        assert_eq!(update.answered.len(), 1, "{first_cmd:?}");
        assert_eq!(update.answered[0].option, "deep", "{first_cmd:?}");
        assert!(state.options().pending().is_empty(), "{first_cmd:?}");
        assert!(!state.options().holds_prompts(), "{first_cmd:?}");
    }
}

#[test]
fn seeded_interleaved_command_arrivals_and_unsolicited_events_match_simulated_harness() {
    // Interleaves dynamic command arrivals (including between a `ModelChanged` and its model
    // report), Harness reads and emissions, unsolicited model switches (with their immediately
    // following model report), unsolicited effort-only changes, and unsolicited flips of an
    // unrelated option `loud`, verifying answered options, prompt holds, and refusal notices.
    let mut rng = Rng(0x1e57_0823_0000_0001);
    for case in 0..4_000u64 {
        let layout = OptionLayout::ALL[rng.pick(OptionLayout::ALL.len())];
        let aliased = (rng.next_u64() & 1) == 1;
        let mut steady = SteadySide::new(layout, true);
        let mut harness = SimHarness::new(layout, aliased, true).with_extra_loud();

        steady.feed(harness.model_changed_event());
        steady.feed(harness.options_changed_event());

        let len = 1 + rng.pick(4);
        let mut planned: Vec<(Cmd, bool)> = Vec::with_capacity(len);
        for _ in 0..len {
            let cmd = Cmd::ALL[rng.pick(Cmd::ALL.len())];
            let carry_out = (rng.next_u64() & 1) == 1;
            planned.push((cmd, carry_out));
        }

        let mut queued = 0usize;
        let mut read = 0usize;
        let mut pending_model_in_steady = 0usize;
        let mut pending_effort_in_steady = 0usize;
        let mut prepared: Vec<PreparedCommand> = Vec::new();
        let mut trace = Vec::new();
        let mut unsolicited_left = 2usize;

        let enqueue_next = |queued: &mut usize,
                            pending_model_in_steady: &mut usize,
                            pending_effort_in_steady: &mut usize,
                            steady: &mut SteadySide,
                            prepared: &mut Vec<PreparedCommand>,
                            trace: &mut Vec<String>,
                            tag: &str| {
            let (cmd, carry_out) = planned[*queued];
            let item = steady.queue_command(*queued, cmd, carry_out, false);
            match cmd {
                Cmd::SetModel(_) => *pending_model_in_steady += 1,
                Cmd::SetEffort => *pending_effort_in_steady += 1,
                _ => {}
            }
            trace.push(format!(
                "{tag} [{}] {cmd:?} ({})",
                *queued,
                if carry_out { "carry_out" } else { "refuse" }
            ));
            prepared.push(item);
            *queued += 1;
        };

        while queued < len || read < queued || harness.in_flight() > 0 {
            let mut actions = Vec::with_capacity(7);
            if queued < len {
                actions.push(InterleavedStep::Queue);
            }
            if read < queued && harness.can_read(&prepared[read], pending_model_in_steady > 0) {
                actions.push(InterleavedStep::Read);
            }
            if harness.has_pending_model() {
                actions.push(InterleavedStep::EmitModel);
            }
            if harness.has_pending_options() {
                actions.push(InterleavedStep::EmitOption);
            }
            if unsolicited_left > 0
                && pending_model_in_steady == 0
                && pending_effort_in_steady == 0
                && !harness.has_pending_model()
            {
                actions.push(InterleavedStep::UnsolicitedModel);
                actions.push(InterleavedStep::UnsolicitedEffort);
            }
            if unsolicited_left > 0
                && pending_model_in_steady == 0
                && !harness.has_pending_options()
            {
                actions.push(InterleavedStep::UnsolicitedOption);
            }

            match actions[rng.pick(actions.len())] {
                InterleavedStep::Queue => enqueue_next(
                    &mut queued,
                    &mut pending_model_in_steady,
                    &mut pending_effort_in_steady,
                    &mut steady,
                    &mut prepared,
                    &mut trace,
                    "queue",
                ),
                InterleavedStep::Read => {
                    let item = &prepared[read];
                    harness.apply(item);
                    trace.push(format!("harness read [{}] {:?}", item.index, item.cmd));
                    read += 1;
                }
                InterleavedStep::EmitModel => {
                    let (cmd_index, is_model, ev_model) =
                        harness.emit_next_model_changed().unwrap();
                    let pending_before = steady.state.options().pending().to_vec();
                    steady.feed(ev_model.clone());
                    trace.push(format!("event {ev_model:?} (cmd #{cmd_index})"));
                    assert_eq!(
                        steady.state.options().pending(),
                        pending_before.as_slice(),
                        "case {case}: ModelChanged drained pending options\n{trace:#?}"
                    );
                    if is_model {
                        pending_model_in_steady -= 1;
                        assert!(
                            steady.state.options().holds_prompts(),
                            "case {case}: prompts not held between SetModel's ModelChanged and report\n{trace:#?}"
                        );
                        if queued < len && (rng.next_u64() & 1) == 1 {
                            enqueue_next(
                                &mut queued,
                                &mut pending_model_in_steady,
                                &mut pending_effort_in_steady,
                                &mut steady,
                                &mut prepared,
                                &mut trace,
                                "queue-mid",
                            );
                        }
                        let pending_before_rep = steady.state.options().pending().to_vec();
                        let ev_rep = harness.emit_model_report();
                        let updates = steady.feed(ev_rep.clone());
                        trace.push(format!("event {ev_rep:?} (model report cmd #{cmd_index})"));
                        assert_eq!(
                            steady.state.options().pending(),
                            pending_before_rep.as_slice(),
                            "case {case}: model report drained pending options\n{trace:#?}"
                        );
                        if let Some(mut update) = updates.model_options {
                            assert!(
                                update.answered.is_empty(),
                                "case {case}: model report claimed answered\n{trace:#?}"
                            );
                            steady.settle_and_verify(&mut update, None, None, || {
                                format!("case {case}\n{trace:#?}")
                            });
                        }
                    } else {
                        pending_effort_in_steady -= 1;
                    }
                }
                InterleavedStep::EmitOption => {
                    let ev = harness.pop_next_option_event().unwrap();
                    let asked = ev.answers_option.clone().unwrap();
                    let pending_before = steady.state.options().pending().to_vec();
                    let updates = steady.feed(ev.kind.clone());
                    trace.push(format!("event {:?} ({})", ev.kind, ev.why));
                    steady.record_option_answer(&asked, ev.refused_option.as_deref());
                    assert_eq!(
                        steady.state.options().pending(),
                        &pending_before[1..],
                        "case {case}: option answer drained wrong count\n{trace:#?}"
                    );
                    assert_eq!(
                        pending_before[0], asked,
                        "case {case}: drained option mismatch\n{trace:#?}"
                    );
                    if let Some(mut update) = updates.model_options {
                        assert_eq!(
                            update.answered,
                            vec![asked.clone()],
                            "case {case}: update.answered mismatch\n{trace:#?}"
                        );
                        steady.settle_and_verify(
                            &mut update,
                            Some(&asked),
                            ev.refused_option.as_deref(),
                            || format!("case {case}\n{trace:#?}"),
                        );
                    }
                }
                InterleavedStep::UnsolicitedModel => {
                    unsolicited_left -= 1;
                    let pending_before = steady.state.options().pending().to_vec();
                    let ev_model = harness.switch_model_unsolicited();
                    steady.feed(ev_model.clone());
                    trace.push(format!("unsolicited {ev_model:?}"));
                    assert_eq!(steady.state.options().pending(), pending_before.as_slice());
                    assert!(
                        steady.state.options().holds_prompts(),
                        "case {case}: prompts not held after unsolicited model switch\n{trace:#?}"
                    );
                    if queued < len && (rng.next_u64() & 1) == 1 {
                        enqueue_next(
                            &mut queued,
                            &mut pending_model_in_steady,
                            &mut pending_effort_in_steady,
                            &mut steady,
                            &mut prepared,
                            &mut trace,
                            "queue-mid-unsolicited",
                        );
                    }
                    let pending_before_rep = steady.state.options().pending().to_vec();
                    let ev_rep = harness.emit_model_report();
                    let updates = steady.feed(ev_rep.clone());
                    trace.push(format!("unsolicited model report {ev_rep:?}"));
                    assert_eq!(
                        steady.state.options().pending(),
                        pending_before_rep.as_slice(),
                        "case {case}: unsolicited model report drained pending options\n{trace:#?}"
                    );
                    if let Some(mut update) = updates.model_options {
                        assert!(update.is_answer && update.answered.is_empty());
                        steady.settle_and_verify(&mut update, None, None, || {
                            format!("case {case}\n{trace:#?}")
                        });
                    }
                }
                InterleavedStep::UnsolicitedOption => {
                    unsolicited_left -= 1;
                    let pending_before = steady.state.options().pending().to_vec();
                    let ev = harness.flip_extra_loud();
                    let updates = steady.feed(ev.clone());
                    trace.push(format!("unsolicited {ev:?}"));
                    assert_eq!(
                        steady.state.options().pending(),
                        pending_before.as_slice(),
                        "case {case}: unsolicited loud flip drained pending options\n{trace:#?}"
                    );
                    let mut update = updates.model_options.unwrap();
                    assert!(
                        !update.is_answer && update.answered.is_empty(),
                        "case {case}: unsolicited loud flip counted as answer\n{trace:#?}"
                    );
                    steady.settle_and_verify(&mut update, None, None, || {
                        format!("case {case}\n{trace:#?}")
                    });
                }
                InterleavedStep::UnsolicitedEffort => {
                    unsolicited_left -= 1;
                    let new_effort = steady.next_effort("own-e");
                    let pending_before = steady.state.options().pending().to_vec();
                    let holds_before = steady.state.options().holds_prompts();
                    let ev_model = harness.change_effort_unsolicited(new_effort.clone());
                    let updates = steady.feed(ev_model.clone());
                    trace.push(format!("unsolicited effort {ev_model:?}"));
                    assert_eq!(steady.state.options().pending(), pending_before.as_slice());
                    assert_eq!(steady.state.options().holds_prompts(), holds_before);
                    assert_eq!(
                        updates.model,
                        Some(ModelUpdate {
                            model: None,
                            effort: Some(Some(new_effort)),
                        })
                    );
                }
            }
        }

        assert!(
            steady.state.options().pending().is_empty(),
            "case {case}: options still pending\n{trace:#?}"
        );
        assert!(
            !steady.state.options().holds_prompts() && !steady.state.options().holds_steers(),
            "case {case}: prompt/steer still held\n{trace:#?}"
        );
    }
}

#[test]
fn unsolicited_model_change_followed_by_model_report_holds_prompts_and_preserves_pending_options() {
    // When the Harness switches to another model by itself (no `SetModel` or `SetEffort` pending),
    // the contract requires a `ModelOptionsChanged` right after `ModelChanged`, even when options
    // are unchanged. Until that report arrives, prompts wait; the report answers no pending option
    // change; and a subsequent option refusal or carry-out is answered normally.
    for (queue_before_switch, carry_out) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let (state, _) = feed(
            MappingState::new(0),
            EventKind::ModelChanged {
                model: "m0".to_owned(),
                effort: Some("low".to_owned()),
            },
        );
        let (mut state, _) = feed(
            state,
            EventKind::ModelOptionsChanged {
                options: vec![reported_switch("fast", true)],
            },
        );
        if queue_before_switch {
            state.expect_change(&Cmd::ClearFast.body(""));
        }

        let (state, updates) = feed(
            state,
            EventKind::ModelChanged {
                model: "m1".to_owned(),
                effort: Some("low".to_owned()),
            },
        );
        assert_eq!(
            updates.model,
            Some(ModelUpdate {
                model: Some("m1".to_owned()),
                effort: None,
            })
        );
        assert!(
            state.options().holds_prompts(),
            "prompts must wait for m1's options report (queue_before_switch={queue_before_switch})"
        );

        let (mut state, updates) = feed(
            state,
            EventKind::ModelOptionsChanged {
                options: vec![reported_switch("fast", true)],
            },
        );
        let update = updates.model_options.unwrap();
        assert!(update.is_answer);
        assert!(update.answered.is_empty());
        assert_eq!(
            state.options().pending().len(),
            usize::from(queue_before_switch)
        );
        assert_eq!(state.options().holds_prompts(), queue_before_switch);

        if !queue_before_switch {
            state.expect_change(&Cmd::ClearFast.body(""));
            assert!(state.options().holds_prompts());
        }

        let (state, updates) = feed(
            state,
            EventKind::ModelOptionsChanged {
                options: vec![reported_switch("fast", !carry_out)],
            },
        );
        let update = updates.model_options.unwrap();
        assert!(update.is_answer);
        assert_eq!(update.answered.len(), 1);
        assert_eq!(update.answered[0].option, "fast");
        assert!(state.options().pending().is_empty());
        assert!(!state.options().holds_prompts());
    }
}

#[test]
fn effort_answer_naming_another_model_without_pending_set_model_does_not_stall_or_drop_options() {
    // If an adapter puts the Harness's own model switch inside the answer to a `SetEffort` (with
    // no `SetModel` pending) and omits a repeated `ModelOptionsChanged` because options didn't
    // change, Steady clears `refused` for the new model without stalling prompts or losing the
    // next `SetModelOption` answer.
    let (state, _) = feed(
        MappingState::new(0),
        EventKind::ModelChanged {
            model: "m0".to_owned(),
            effort: Some("low".to_owned()),
        },
    );
    let (mut state, _) = feed(
        state,
        EventKind::ModelOptionsChanged {
            options: vec![reported_switch("fast", true)],
        },
    );
    state
        .options_mut()
        .refused
        .insert("fast".to_owned(), ModelOptionValue::Switch(true));
    state.expect_change(&Cmd::SetEffort.body("high"));

    let (mut state, updates) = feed(
        state,
        EventKind::ModelChanged {
            model: "m1".to_owned(),
            effort: Some("high".to_owned()),
        },
    );
    assert_eq!(
        updates.model,
        Some(ModelUpdate {
            model: Some("m1".to_owned()),
            effort: None,
        })
    );
    assert!(state.options().refused.is_empty());
    assert!(!state.options().holds_prompts());

    // A subsequent option refusal still counts as answered.
    state.expect_change(&Cmd::ClearFast.body(""));
    assert!(state.options().holds_prompts());
    let (state, updates) = feed(
        state,
        EventKind::ModelOptionsChanged {
            options: vec![reported_switch("fast", true)],
        },
    );
    let update = updates.model_options.unwrap();
    assert!(update.is_answer);
    assert_eq!(update.answered.len(), 1);
    assert_eq!(update.answered[0].option, "fast");
    assert!(state.options().pending().is_empty());
    assert!(!state.options().holds_prompts());
}
