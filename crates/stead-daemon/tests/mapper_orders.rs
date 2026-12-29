//! Generated-order tests for how the Harness event mapper matches `ModelChanged` and
//! `ModelOptionsChanged` events to `SetModel`, `SetEffort`, and `SetModelOption` commands.
//!
//! A small simulated Harness follows the contract in `crates/stead-harness/src/event.rs` and knows
//! which command each event answers and whether it was refused. Every sequence of up to four
//! commands is enumerated across refusal patterns, read-ahead / interleaving schedules, starting
//! states, and option layouts across models, plus fixed-seed arbitrary interleavings and
//! unsolicited Harness events.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;

use stead_daemon::mapper::{AskedOption, MappingState, ModelUpdate, map_event};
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
}

/// Which options each of the three models offers and their default values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionLayout {
    /// All three models offer `fast` (speed, starts on) and `deep` (starts off).
    Same,
    /// `M0` lacks `deep`, `M1` offers both, `M2` lacks `fast`.
    Disjoint,
    /// All three offer `fast` and `deep`, but with different per-model defaults (`M1` has `deep`
    /// on by default; `M2` has `fast` off by default).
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
        match self {
            Self::SetModel(model) => CommandBody::SetModel {
                model: model.asked_name().to_owned(),
            },
            Self::SetEffort => CommandBody::SetEffort {
                effort: effort_value.to_owned(),
            },
            Self::ClearFast => CommandBody::SetModelOption {
                option: "fast".to_owned(),
                value: ModelOptionValue::Switch(false),
            },
            Self::EnableFast => CommandBody::SetModelOption {
                option: "fast".to_owned(),
                value: ModelOptionValue::Switch(true),
            },
            Self::EnableDeep => CommandBody::SetModelOption {
                option: "deep".to_owned(),
                value: ModelOptionValue::Switch(true),
            },
        }
    }
}

/// How the simulated Harness pipelines command reads and event emissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Schedule {
    /// Reads and answers each command one at a time, in order.
    OneByOne,
    /// Reads ahead across `SetModel` / `SetEffort` (and compatible options) before emitting the
    /// first answer, so an earlier answer already carries a later model and its options.
    ReadAhead,
    /// Reads ahead and emits pending option answers before pending `SetModel` / `SetEffort`
    /// answers (matching `FakeAdapter`, where `set_model_option` completes before `get_settings`).
    OptionsBeforeModels,
    /// Reads two commands before answering the first, then alternates read and emit.
    WindowTwo,
    /// Chooses arbitrarily among all legal read / emit / unsolicited steps using a fixed seed.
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
    /// If this event answers a `SetModelOption` command, its 0-based index in the command list
    /// and the `AskedOption` it answered.
    answers_option: Option<(usize, AskedOption)>,
    /// Whether this event answers a refused option change.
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
            pending_model: VecDeque::new(),
            pending_options: VecDeque::new(),
            sent_initial_options,
        }
    }

    fn current_pairs(&self) -> Vec<(&'static str, bool)> {
        self.layout
            .defaults(self.model)
            .into_iter()
            .map(|(id, default)| (id, self.overrides.get(id).copied().unwrap_or(default)))
            .collect()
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

    /// Whether reading `next_cmd` now would violate the `ModelOptionsChanged` contract rule that
    /// a refused option report on the same model must not change only other options.
    fn reading_would_violate_refusal_contract(
        &self,
        next_cmd: Cmd,
        next_carry_out: bool,
        steady_awaits_model: bool,
    ) -> bool {
        if steady_awaits_model {
            return false;
        }
        let Some((next_opt, next_val)) = next_cmd.option_change() else {
            return false;
        };
        if !next_carry_out {
            return false;
        }
        let next_changes_state = self
            .current_pairs()
            .into_iter()
            .any(|(id, val)| id == next_opt && val != next_val);
        if !next_changes_state {
            return false;
        }
        self.pending_options
            .iter()
            .any(|p| p.refused || p.asked.option != next_opt)
    }

    fn apply(
        &mut self,
        cmd_index: usize,
        cmd: Cmd,
        effort_value: &str,
        carry_out: bool,
        asked_option: Option<AskedOption>,
    ) {
        match cmd {
            Cmd::SetModel(target) => {
                if carry_out {
                    self.model = target;
                }
                self.pending_model.push_back(PendingModelAnswer {
                    cmd_index,
                    is_model: true,
                });
            }
            Cmd::SetEffort => {
                if carry_out {
                    self.effort = effort_value.to_owned();
                }
                self.pending_model.push_back(PendingModelAnswer {
                    cmd_index,
                    is_model: false,
                });
            }
            Cmd::ClearFast | Cmd::EnableFast | Cmd::EnableDeep => {
                let (id, target_val) = cmd.option_change().unwrap();
                let current = self
                    .current_pairs()
                    .into_iter()
                    .find(|&(opt, _)| opt == id)
                    .map(|(_, val)| val);
                let refused = match current {
                    Some(_) if carry_out => {
                        self.overrides.insert(id, target_val);
                        false
                    }
                    _ => true,
                };
                self.pending_options.push_back(PendingOptionAnswer {
                    cmd_index,
                    asked: asked_option.unwrap(),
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

    fn emit_next_model(&mut self, out: &mut Vec<Emitted>) -> bool {
        let Some(next) = self.pending_model.pop_front() else {
            return false;
        };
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
        true
    }

    fn emit_next_option(&mut self, out: &mut Vec<Emitted>) -> bool {
        let Some(next) = self.pending_options.pop_front() else {
            return false;
        };
        out.push(Emitted {
            kind: self.options_changed_event(),
            answers_option: Some((next.cmd_index, next.asked.clone())),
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
/// checking all acceptance-criteria invariants after every event and after the last answer.
fn run_scenario(config: &ScenarioConfig) {
    let mut state = MappingState::new(0);
    let mut harness = SimHarness::new(
        config.layout,
        config.aliased,
        !matches!(config.start, StartMode::CommandsBeforeFirstReport { .. }),
    );

    let mut chosen: Chosen = BTreeMap::new();
    let mut runs_with: Chosen = BTreeMap::new();
    if !config.clear_fast_as_set_back && !config.starts_with_refused_fast {
        chosen.insert("fast".to_owned(), WireValue::Switch(true));
        runs_with.insert("fast".to_owned(), WireValue::Switch(true));
    }

    match config.start {
        StartMode::ModelAndOptions => {
            (state, _) = feed(state, harness.model_changed_event());
            (state, _) = feed(state, harness.options_changed_event());
        }
        StartMode::OptionsOnly => {
            (state, _) = feed(state, harness.options_changed_event());
        }
        StartMode::CommandsBeforeFirstReport { awaits_report } => {
            state.options_mut().launched(BTreeMap::new(), awaits_report);
        }
    }

    if config.starts_with_refused_fast {
        state
            .options_mut()
            .refused
            .insert("fast".to_owned(), ModelOptionValue::Switch(true));
    }

    let mut effort_seq = 0usize;
    let mut prepared: Vec<(usize, Cmd, String, bool, Option<AskedOption>)> = Vec::new();
    for (idx, &(cmd, carry_out)) in config.commands.iter().enumerate() {
        let effort_value = if cmd == Cmd::SetEffort {
            effort_seq += 1;
            format!("effort-{effort_seq}")
        } else {
            String::new()
        };
        let asked_opt = match cmd {
            Cmd::ClearFast => {
                chosen.remove("fast");
                runs_with.remove("fast");
                let asked = AskedOption {
                    option: "fast".to_owned(),
                    value: ModelOptionValue::Switch(false),
                    instead_of: config
                        .clear_fast_as_set_back
                        .then_some(ModelOptionValue::Switch(true)),
                };
                if config.clear_fast_as_set_back {
                    state.options_mut().ask(asked.clone());
                } else {
                    state.expect_change(&cmd.body(&effort_value));
                }
                Some(asked)
            }
            Cmd::EnableFast => {
                chosen.insert("fast".to_owned(), WireValue::Switch(true));
                runs_with.insert("fast".to_owned(), WireValue::Switch(true));
                state.expect_change(&cmd.body(&effort_value));
                Some(AskedOption {
                    option: "fast".to_owned(),
                    value: ModelOptionValue::Switch(true),
                    instead_of: None,
                })
            }
            Cmd::EnableDeep => {
                chosen.insert("deep".to_owned(), WireValue::Switch(true));
                runs_with.insert("deep".to_owned(), WireValue::Switch(true));
                state.expect_change(&cmd.body(&effort_value));
                Some(AskedOption {
                    option: "deep".to_owned(),
                    value: ModelOptionValue::Switch(true),
                    instead_of: None,
                })
            }
            Cmd::SetModel(_) | Cmd::SetEffort => {
                state.expect_change(&cmd.body(&effort_value));
                None
            }
        };
        prepared.push((idx, cmd, effort_value, carry_out, asked_opt));
    }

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
            for (idx, cmd, effort_value, carry_out, asked_opt) in &prepared {
                harness.apply(*idx, *cmd, effort_value, *carry_out, asked_opt.clone());
                if cmd.is_model_or_effort() {
                    harness.emit_next_model(&mut events);
                } else {
                    harness.emit_next_option(&mut events);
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
            while next_read < prepared.len()
                || !harness.pending_model.is_empty()
                || !harness.pending_options.is_empty()
            {
                let in_flight = harness.pending_model.len() + harness.pending_options.len();
                let steady_awaits_model = models_emitted < total_models_in_seq;
                if next_read < prepared.len() && in_flight < window {
                    let (idx, cmd, effort_value, carry_out, asked_opt) = &prepared[next_read];
                    if !harness.reading_would_violate_refusal_contract(
                        *cmd,
                        *carry_out,
                        steady_awaits_model,
                    ) {
                        harness.apply(*idx, *cmd, effort_value, *carry_out, asked_opt.clone());
                        model_or_option_order.push_back(cmd.is_model_or_effort());
                        next_read += 1;
                        continue;
                    }
                }
                match config.schedule {
                    Schedule::OptionsBeforeModels => {
                        if !harness.emit_next_option(&mut events) {
                            let was_model =
                                harness.pending_model.front().is_some_and(|p| p.is_model);
                            assert!(harness.emit_next_model(&mut events));
                            if was_model {
                                models_emitted += 1;
                            }
                        }
                    }
                    Schedule::ReadAhead | Schedule::WindowTwo => {
                        let next_is_model = model_or_option_order.pop_front().unwrap();
                        if next_is_model {
                            let was_model =
                                harness.pending_model.front().is_some_and(|p| p.is_model);
                            assert!(harness.emit_next_model(&mut events));
                            if was_model {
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
            while next_read < prepared.len()
                || !harness.pending_model.is_empty()
                || !harness.pending_options.is_empty()
            {
                let steady_awaits_model = models_emitted < total_models_in_seq;
                let mut choices = Vec::with_capacity(3);
                if next_read < prepared.len() {
                    let (_, cmd, _, carry_out, _) = &prepared[next_read];
                    if !harness.reading_would_violate_refusal_contract(
                        *cmd,
                        *carry_out,
                        steady_awaits_model,
                    ) {
                        choices.push(0u8);
                    }
                }
                if !harness.pending_model.is_empty() {
                    choices.push(1u8);
                }
                if !harness.pending_options.is_empty() {
                    choices.push(2u8);
                }
                match choices[rng.pick(choices.len())] {
                    0 => {
                        let (idx, cmd, effort_value, carry_out, asked_opt) = &prepared[next_read];
                        harness.apply(*idx, *cmd, effort_value, *carry_out, asked_opt.clone());
                        next_read += 1;
                    }
                    1 => {
                        let was_model = harness.pending_model.front().is_some_and(|p| p.is_model);
                        assert!(harness.emit_next_model(&mut events));
                        if was_model {
                            models_emitted += 1;
                        }
                    }
                    2 => {
                        assert!(harness.emit_next_option(&mut events));
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    let mut harness_answered_opts: Vec<AskedOption> = Vec::new();
    let mut steady_answered_opts: Vec<AskedOption> = Vec::new();
    let mut harness_refused_opts: Vec<String> = Vec::new();
    let mut model_reports_remaining = total_models_in_seq;

    for (ev_idx, ev) in events.iter().enumerate() {
        let pending_before = state.options().pending().to_vec();
        let (next_state, updates) = feed(state, ev.kind.clone());
        state = next_state;
        let pending_after = state.options().pending().to_vec();
        if ev.is_model_report {
            model_reports_remaining -= 1;
        }

        // Criterion 1: After each event, the option changes that Steady counts as answered are
        // the ones that the simulated Harness has answered.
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

        let expected_here: Vec<AskedOption> = ev
            .answers_option
            .as_ref()
            .map(|(_, asked)| vec![asked.clone()])
            .unwrap_or_default();
        harness_answered_opts.extend(expected_here.iter().cloned());
        if let Some(opt) = &ev.refused_option {
            harness_refused_opts.push(opt.clone());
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
        if state.options().has_report() && model_reports_remaining > 0 {
            assert!(
                state.options().holds_prompts(),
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
            // Criterion 3: An option is reported as refused only if the simulated Harness refused
            // it.
            let model_name = state.reported_model().map(str::to_owned);
            let situation = Situation {
                harness: "Sim",
                model: model_name.as_deref(),
                set_back_by: SetBackBy::Command,
                chosen: &mut chosen,
                runs_with: &mut runs_with,
            };
            let settled = model_options::settle(&mut update, state.options_mut(), situation);
            for (_, notice) in &settled.notices {
                let is_speed_refusal = notice.contains("didn't set the speed option");
                let is_option_refusal = notice.contains("didn't apply it");
                if is_speed_refusal || is_option_refusal {
                    let refused_id = if notice.contains("`fast`") {
                        "fast"
                    } else if notice.contains("`deep`") {
                        "deep"
                    } else {
                        panic!(
                            "unexpected refusal notice {notice:?}\n{}",
                            format_trace(config, &events, ev_idx)
                        );
                    };
                    if is_speed_refusal {
                        assert!(
                            harness_refused_opts.iter().any(|r| r == refused_id),
                            "Steady reported speed `{refused_id}` as refused ({notice:?}), but Harness never refused it\n{}",
                            format_trace(config, &events, ev_idx)
                        );
                    } else {
                        let default_mismatch_on_model_switch = config.layout
                            == OptionLayout::DifferentDefaults
                            && refused_id == "fast"
                            && ev.answers_option.is_none();
                        if !default_mismatch_on_model_switch {
                            assert!(
                                harness_refused_opts.iter().any(|r| r == refused_id),
                                "Steady reported `{refused_id}` as refused ({notice:?}), but Harness never refused it\n{}",
                                format_trace(config, &events, ev_idx)
                            );
                        }
                    }
                }
            }
        }
    }

    // Criterion 2: After the last answer, nothing is pending and no prompt or steer is held.
    let last = events.len().saturating_sub(1);
    assert!(
        state.options().pending().is_empty(),
        "options still pending after last answer: {:?}\n{}",
        state.options().pending(),
        format_trace(config, &events, last)
    );
    assert!(
        !state.options().holds_prompts(),
        "prompts still held after last answer\n{}",
        format_trace(config, &events, last)
    );
    assert!(
        !state.options().holds_steers(),
        "steers still held after last answer\n{}",
        format_trace(config, &events, last)
    );

    // If the process started with a refused speed on M0 and moved to another model (without any
    // new refusal of `fast`), `refused` must have been cleared for the new model.
    if config.starts_with_refused_fast
        && harness.model != Model::M0
        && !harness_refused_opts.iter().any(|r| r == "fast")
    {
        assert!(
            state.options().refused.is_empty(),
            "refused speed from M0 was not cleared after switching to {:?}\n{}",
            harness.model,
            format_trace(config, &events, last)
        );
    }

    // Probe that no SetModel or SetEffort remains pending in `MappingState`.
    let (_, probe_updates) = feed(
        state.clone(),
        EventKind::ModelChanged {
            model: "probe-model".to_owned(),
            effort: Some("probe-effort".to_owned()),
        },
    );
    let expected_probe = if state.reported_model().is_some() {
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
    let (_, opt_probe_updates) = feed(state, probe_opts);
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

fn run_four_command_layout(layout: OptionLayout) {
    let mut seqs = Vec::new();
    enumerate_commands(&Cmd::CORE, 4, &mut seqs);
    let masks = 1usize << 4;
    for schedule in Schedule::DETERMINISTIC {
        for seq in &seqs {
            for mask in 0..masks {
                let commands = seq
                    .iter()
                    .enumerate()
                    .map(|(i, &c)| (c, (mask & (1 << i)) != 0))
                    .collect();
                run_scenario(&ScenarioConfig {
                    layout,
                    aliased: false,
                    start: StartMode::ModelAndOptions,
                    schedule,
                    commands,
                    clear_fast_as_set_back: false,
                    starts_with_refused_fast: false,
                });
            }
        }
    }
}

#[test]
fn every_sequence_up_to_three_commands_matches_simulated_harness() {
    for len in 1..=3 {
        let mut seqs = Vec::new();
        enumerate_commands(&Cmd::ALL, len, &mut seqs);
        let masks = 1usize << len;
        for layout in OptionLayout::ALL {
            for schedule in Schedule::DETERMINISTIC {
                for seq in &seqs {
                    for mask in 0..masks {
                        let commands = seq
                            .iter()
                            .enumerate()
                            .map(|(i, &c)| (c, (mask & (1 << i)) != 0))
                            .collect();
                        run_scenario(&ScenarioConfig {
                            layout,
                            aliased: false,
                            start: StartMode::ModelAndOptions,
                            schedule,
                            commands,
                            clear_fast_as_set_back: false,
                            starts_with_refused_fast: false,
                        });
                    }
                }
            }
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

    // Exercise all startup modes across all layouts and core schedules.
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
                for seq in &seqs {
                    let len = seq.len();
                    for mask in 0..(1usize << len) {
                        let commands = seq
                            .iter()
                            .enumerate()
                            .map(|(i, &c)| (c, (mask & (1 << i)) != 0))
                            .collect();
                        run_scenario(&ScenarioConfig {
                            layout,
                            aliased: false,
                            start,
                            schedule,
                            commands,
                            clear_fast_as_set_back: false,
                            starts_with_refused_fast: false,
                        });
                    }
                }
            }
        }
    }

    // Exercise model aliases, speed set-backs, and pre-existing refused speeds (including
    // `OptionsOnly`, which covers #807 review 3 case (2)).
    for (start, aliased, clear_fast_as_set_back, starts_with_refused_fast) in [
        (StartMode::ModelAndOptions, true, false, false),
        (StartMode::ModelAndOptions, false, true, false),
        (StartMode::OptionsOnly, false, false, true),
        (StartMode::ModelAndOptions, false, false, true),
    ] {
        for layout in OptionLayout::ALL {
            for schedule in [Schedule::ReadAhead, Schedule::OptionsBeforeModels] {
                for seq in &seqs {
                    let len = seq.len();
                    for mask in 0..(1usize << len) {
                        let commands = seq
                            .iter()
                            .enumerate()
                            .map(|(i, &c)| (c, (mask & (1 << i)) != 0))
                            .collect();
                        run_scenario(&ScenarioConfig {
                            layout,
                            aliased,
                            start,
                            schedule,
                            commands,
                            clear_fast_as_set_back,
                            starts_with_refused_fast,
                        });
                    }
                }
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
    // Regression check for `answers()`: while `[fast=false, deep=true]` (or `[fast=true,
    // deep=true]` where `fast` is already `true`) are pending, an unsolicited report changing only
    // another option must count as the Harness's own (0 answers), not answer `fast` or `deep`.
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

        // Harness toggles `loud` (and `deep` when testing `ClearFast`) by itself before answering.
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

        // Now the Harness answers the first command and `deep=true` in order.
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
    // Interleaves Steady queuing commands dynamically (including between a `ModelChanged` and its
    // model-report `ModelOptionsChanged`), Harness reading/emitting answers, unsolicited model
    // switches (with their immediately following model report per R4-1/R4-2), and unsolicited
    // changes to an unrelated option `loud`.
    let mut rng = Rng(0x1e57_0823_0000_0001);
    for case in 0..4_000u64 {
        let layout = OptionLayout::ALL[rng.pick(OptionLayout::ALL.len())];
        let aliased = (rng.next_u64() & 1) == 1;
        let mut state = MappingState::new(0);
        let mut harness = SimHarness::new(layout, aliased, true);
        let mut loud = false;
        let opts_with_loud = |harness: &SimHarness, loud: bool| {
            let mut opts = harness.current_options();
            opts.push(reported_switch("loud", loud));
            opts
        };

        (state, _) = feed(state, harness.model_changed_event());
        (state, _) = feed(
            state,
            EventKind::ModelOptionsChanged {
                options: opts_with_loud(&harness, loud),
            },
        );

        let len = 1 + rng.pick(4);
        let mut planned: Vec<(Cmd, bool)> = Vec::with_capacity(len);
        for _ in 0..len {
            let cmd = Cmd::ALL[rng.pick(Cmd::ALL.len())];
            let carry_out = (rng.next_u64() & 1) == 1;
            planned.push((cmd, carry_out));
        }

        let mut queued = 0usize;
        let mut read = 0usize;
        let mut effort_seq = 0usize;
        let mut pending_model_in_steady = 0usize;
        let mut pending_effort_in_steady = 0usize;
        let mut prepared: Vec<(usize, Cmd, String, bool, Option<AskedOption>)> = Vec::new();
        let mut trace = Vec::new();
        let mut unsolicited_left = 2usize;

        while queued < len
            || read < queued
            || !harness.pending_model.is_empty()
            || !harness.pending_options.is_empty()
        {
            let mut actions = Vec::with_capacity(5);
            if queued < len {
                actions.push(0u8); // Steady queues next command
            }
            if read < queued {
                let (_, cmd, _, carry_out, _) = &prepared[read];
                if !harness.reading_would_violate_refusal_contract(
                    *cmd,
                    *carry_out,
                    pending_model_in_steady > 0,
                ) {
                    actions.push(1u8); // Harness reads next queued command
                }
            }
            if !harness.pending_model.is_empty() {
                actions.push(2u8); // Harness emits next ModelChanged (+ report if SetModel)
            }
            if !harness.pending_options.is_empty() {
                actions.push(3u8); // Harness emits next option ModelOptionsChanged
            }
            if unsolicited_left > 0
                && pending_model_in_steady == 0
                && pending_effort_in_steady == 0
                && harness.pending_model.is_empty()
            {
                actions.push(4u8); // Unsolicited ModelChanged (other model) + model report (R4-1)
                actions.push(6u8); // Unsolicited effort-only ModelChanged (same model, no report)
            }
            if unsolicited_left > 0
                && pending_model_in_steady == 0
                && harness.pending_options.is_empty()
            {
                actions.push(5u8); // Unsolicited `loud` flip (when is_current and no applied option awaits emission)
            }

            match actions[rng.pick(actions.len())] {
                0 => {
                    let (cmd, carry_out) = planned[queued];
                    let effort_value = if cmd == Cmd::SetEffort {
                        effort_seq += 1;
                        format!("e{effort_seq}")
                    } else {
                        String::new()
                    };
                    state.expect_change(&cmd.body(&effort_value));
                    let asked = cmd.option_change().map(|(opt, val)| AskedOption {
                        option: opt.to_owned(),
                        value: ModelOptionValue::Switch(val),
                        instead_of: None,
                    });
                    match cmd {
                        Cmd::SetModel(_) => pending_model_in_steady += 1,
                        Cmd::SetEffort => pending_effort_in_steady += 1,
                        _ => {}
                    }
                    trace.push(format!(
                        "queue [{queued}] {cmd:?} ({})",
                        if carry_out { "carry_out" } else { "refuse" }
                    ));
                    prepared.push((queued, cmd, effort_value, carry_out, asked));
                    queued += 1;
                }
                1 => {
                    let (idx, cmd, effort_value, carry_out, asked) = &prepared[read];
                    harness.apply(*idx, *cmd, effort_value, *carry_out, asked.clone());
                    trace.push(format!("harness read [{idx}] {cmd:?}"));
                    read += 1;
                }
                2 => {
                    let next = harness.pending_model.pop_front().unwrap();
                    let ev_model = harness.model_changed_event();
                    let pending_before = state.options().pending().to_vec();
                    let (next_state, _) = feed(state, ev_model.clone());
                    state = next_state;
                    trace.push(format!("event {ev_model:?} (cmd #{})", next.cmd_index));
                    assert_eq!(
                        state.options().pending(),
                        pending_before.as_slice(),
                        "case {case}: ModelChanged drained pending options\n{trace:#?}"
                    );
                    if next.is_model {
                        pending_model_in_steady -= 1;
                        assert!(
                            state.options().holds_prompts(),
                            "case {case}: prompts not held between SetModel's ModelChanged and report\n{trace:#?}"
                        );
                        // Optionally let Steady queue a command between ModelChanged and its
                        // immediately following model report!
                        if queued < len && (rng.next_u64() & 1) == 1 {
                            let (cmd, carry_out) = planned[queued];
                            let effort_value = if cmd == Cmd::SetEffort {
                                effort_seq += 1;
                                format!("e{effort_seq}")
                            } else {
                                String::new()
                            };
                            state.expect_change(&cmd.body(&effort_value));
                            let asked = cmd.option_change().map(|(opt, val)| AskedOption {
                                option: opt.to_owned(),
                                value: ModelOptionValue::Switch(val),
                                instead_of: None,
                            });
                            match cmd {
                                Cmd::SetModel(_) => pending_model_in_steady += 1,
                                Cmd::SetEffort => pending_effort_in_steady += 1,
                                _ => {}
                            }
                            trace.push(format!("queue-mid [{queued}] {cmd:?}"));
                            prepared.push((queued, cmd, effort_value, carry_out, asked));
                            queued += 1;
                        }
                        let pending_before_rep = state.options().pending().to_vec();
                        let ev_rep = EventKind::ModelOptionsChanged {
                            options: opts_with_loud(&harness, loud),
                        };
                        let (next_state, updates) = feed(state, ev_rep.clone());
                        state = next_state;
                        trace.push(format!(
                            "event {ev_rep:?} (model report cmd #{})",
                            next.cmd_index
                        ));
                        assert_eq!(
                            state.options().pending(),
                            pending_before_rep.as_slice(),
                            "case {case}: model report drained pending options\n{trace:#?}"
                        );
                        if let Some(update) = updates.model_options {
                            assert!(
                                update.answered.is_empty(),
                                "case {case}: model report claimed answered\n{trace:#?}"
                            );
                        }
                    } else {
                        pending_effort_in_steady -= 1;
                    }
                }
                3 => {
                    let next = harness.pending_options.pop_front().unwrap();
                    let pending_before = state.options().pending().to_vec();
                    let ev = EventKind::ModelOptionsChanged {
                        options: opts_with_loud(&harness, loud),
                    };
                    let (next_state, updates) = feed(state, ev.clone());
                    state = next_state;
                    trace.push(format!(
                        "event {ev:?} (option cmd #{}, refused={})",
                        next.cmd_index, next.refused
                    ));
                    assert_eq!(
                        state.options().pending(),
                        &pending_before[1..],
                        "case {case}: option answer drained wrong count\n{trace:#?}"
                    );
                    assert_eq!(
                        pending_before[0], next.asked,
                        "case {case}: drained option mismatch\n{trace:#?}"
                    );
                    if let Some(update) = updates.model_options {
                        assert_eq!(
                            update.answered,
                            vec![next.asked],
                            "case {case}: update.answered mismatch\n{trace:#?}"
                        );
                    }
                }
                4 => {
                    unsolicited_left -= 1;
                    harness.model = match harness.model {
                        Model::M0 => Model::M1,
                        Model::M1 => Model::M2,
                        Model::M2 => Model::M0,
                    };
                    let pending_before = state.options().pending().to_vec();
                    let ev_model = harness.model_changed_event();
                    let (next_state, _) = feed(state, ev_model.clone());
                    state = next_state;
                    trace.push(format!("unsolicited {ev_model:?}"));
                    assert_eq!(state.options().pending(), pending_before.as_slice());
                    assert!(
                        state.options().holds_prompts(),
                        "case {case}: prompts not held after unsolicited model switch\n{trace:#?}"
                    );
                    // Optionally let Steady queue a command between unsolicited ModelChanged and
                    // its immediately following model report.
                    if queued < len && (rng.next_u64() & 1) == 1 {
                        let (cmd, carry_out) = planned[queued];
                        let effort_value = if cmd == Cmd::SetEffort {
                            effort_seq += 1;
                            format!("e{effort_seq}")
                        } else {
                            String::new()
                        };
                        state.expect_change(&cmd.body(&effort_value));
                        let asked = cmd.option_change().map(|(opt, val)| AskedOption {
                            option: opt.to_owned(),
                            value: ModelOptionValue::Switch(val),
                            instead_of: None,
                        });
                        match cmd {
                            Cmd::SetModel(_) => pending_model_in_steady += 1,
                            Cmd::SetEffort => pending_effort_in_steady += 1,
                            _ => {}
                        }
                        trace.push(format!("queue-mid-unsolicited [{queued}] {cmd:?}"));
                        prepared.push((queued, cmd, effort_value, carry_out, asked));
                        queued += 1;
                    }
                    let pending_before_rep = state.options().pending().to_vec();
                    let ev_rep = EventKind::ModelOptionsChanged {
                        options: opts_with_loud(&harness, loud),
                    };
                    let (next_state, updates) = feed(state, ev_rep.clone());
                    state = next_state;
                    trace.push(format!("unsolicited model report {ev_rep:?}"));
                    assert_eq!(
                        state.options().pending(),
                        pending_before_rep.as_slice(),
                        "case {case}: unsolicited model report drained pending options\n{trace:#?}"
                    );
                    if let Some(update) = updates.model_options {
                        assert!(update.is_answer && update.answered.is_empty());
                    }
                }
                5 => {
                    unsolicited_left -= 1;
                    loud = !loud;
                    let pending_before = state.options().pending().to_vec();
                    let ev = EventKind::ModelOptionsChanged {
                        options: opts_with_loud(&harness, loud),
                    };
                    let (next_state, updates) = feed(state, ev.clone());
                    state = next_state;
                    trace.push(format!("unsolicited loud={loud} {ev:?}"));
                    assert_eq!(
                        state.options().pending(),
                        pending_before.as_slice(),
                        "case {case}: unsolicited loud flip drained pending options\n{trace:#?}"
                    );
                    let update = updates.model_options.unwrap();
                    assert!(
                        !update.is_answer && update.answered.is_empty(),
                        "case {case}: unsolicited loud flip counted as answer\n{trace:#?}"
                    );
                }
                6 => {
                    unsolicited_left -= 1;
                    effort_seq += 1;
                    harness.effort = format!("own-e{effort_seq}");
                    let pending_before = state.options().pending().to_vec();
                    let holds_before = state.options().holds_prompts();
                    let ev_model = harness.model_changed_event();
                    let (next_state, updates) = feed(state, ev_model.clone());
                    state = next_state;
                    trace.push(format!("unsolicited effort {ev_model:?}"));
                    assert_eq!(state.options().pending(), pending_before.as_slice());
                    assert_eq!(state.options().holds_prompts(), holds_before);
                    assert_eq!(
                        updates.model,
                        Some(ModelUpdate {
                            model: None,
                            effort: Some(Some(harness.effort.clone())),
                        })
                    );
                }
                _ => unreachable!(),
            }
        }

        assert!(
            state.options().pending().is_empty(),
            "case {case}: options still pending\n{trace:#?}"
        );
        assert!(
            !state.options().holds_prompts() && !state.options().holds_steers(),
            "case {case}: prompt/steer still held\n{trace:#?}"
        );
    }
}

#[test]
fn unsolicited_model_change_followed_by_model_report_holds_prompts_and_preserves_pending_options() {
    // Covers #807 R4-1 under the tightened contract: when the Harness switches to another model
    // by itself, a `ModelOptionsChanged` follows right after `ModelChanged`, even when the
    // options are unchanged. Until that report arrives, prompts wait; the report answers no
    // pending option change; and a subsequent option refusal or carry-out is answered normally.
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

        // Unsolicited model switch to `m1` (same options as `m0`).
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

        // `m1`'s options report (unchanged options) arrives before any option answer.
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

        // Answer to `ClearFast` (carried out or refused).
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
