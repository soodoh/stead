//! Generated-order state-machine tests for [`ClaudeAdapter`].
//!
//! Feeds enumerated and fixed-seed interleavings of Steady commands, Claude stream-json / control
//! wire frames, and `save_state`/`restore_state` round-trips through [`ClaudeAdapter`]'s public
//! [`Adapter`] seam and checks every step (and the final drained state) against an independent
//! reference model.
//!
//! Covered interactions:
//! - Startup gating (`initialize` and `get_settings` answered in either order) and settings
//!   command serialization (`SetModel`, `SetEffort`, `SetModelOption` for mid-Turn `ultracode`
//!   and Turn-end `fast`, plus `ultracode` clearing across model switches).
//! - Pre-echo `pending_prompts` Turn-end deferral (`SetModel` when fast mode is active/cooldown/
//!   out-of-credits, `SetModelOption("fast", ...)`, `RewindTo`, and skipping second `initialize`
//!   while a Turn is in progress).
//! - Unsolicited Turns during a fast-mode handshake, which hold its `fastMode: true` and
//!   `initialize` requests until they end, or until a Rewind answers it.
//! - `Interrupt` liveness and `Steer` barrier ordering relative to deferred `[SetModel, Prompt]`,
//!   `[SetModel, Compact]`, `[SetModel, FreshSession]`, and `[Prompt, SetModelOption, Interrupt]`.
//! - `TurnPrompts`, `turn_initialized`, `command_lifecycle` (`queued`/`started`/`completed`/
//!   `cancelled`/`discarded`, before/after/without `result`, plus background wake-up runs),
//!   `system/init` (with/without `user_message_uuids` and fast-mode state/reason transitions),
//!   `system/api_retry`, `user` echoes/replays (including late replay after `started -> cancelled`
//!   and joined echoes), `WithdrawSteer`, `FreshSession` resets, and `result` variants.
//!
//! Everything is deterministic and in-memory (SplitMix64 + `BTreeMap`/`BTreeSet`), and every test
//! that runs by default is single-threaded, so this binary stays in `PURE_BINARIES` in
//! `scripts/check-stress.ts`. On failure, a delta minimizer shrinks the step sequence to the
//! shortest failing reproducer and prints a pasteable `play(...)` call.
//!
//! The fixed seeds reach rare defects only when a change reshuffles their histories. To search more,
//! run the ignored sweep with a new seed (`mise run check` and CI skip it):
//!
//! ```sh
//! CLAUDE_ORDERS_SEED=2 mise run test -- -p stead-harness --test claude_orders \
//!     --run-ignored only --success-output immediate sweep_seeded_orders
//! ```
//!
//! `CLAUDE_ORDERS_SEED` defaults to 1 and `CLAUDE_ORDERS_COUNT`, the number of histories, to
//! 60,000. The same seed and count play the same histories. A much larger count can outlast
//! nextest's 120 s limit.

#[path = "common/claude.rs"]
mod common;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind, set_hook, take_hook};

use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, StateBlob};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, Event, EventKind, NativeSessionId, SwitchCause, TurnCause, TurnOutcome,
    WithdrawalOutcome,
};
use stead_harness::model_option::{
    DeclaredModelOptions, ModelOption, ModelOptionValue, ReportedModelOption,
};

// ---------------------------------------------------------------------------
// Deterministic PRNG (SplitMix64)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, len: usize) -> usize {
        assert!(len > 0);
        usize::try_from(self.next_u64() >> 33).unwrap() % len
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

// ---------------------------------------------------------------------------
// Scenario Vocabulary
// ---------------------------------------------------------------------------

const FAST_COOLDOWN_REASON: &str = "Rate limited. Replies run at standard speed until it resets.";
const FAST_OUT_OF_CREDITS_REASON: &str = "Out of usage credits.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ModelKind {
    /// Offers fast mode, ultracode, and effort levels.
    OpusFast,
    /// Offers fast mode and effort levels, but no ultracode (triggers `ClearUltracode`).
    FableFast,
    /// Offers neither fast mode, ultracode, nor effort levels.
    HaikuPlain,
}

impl ModelKind {
    const ALL: [Self; 3] = [Self::OpusFast, Self::FableFast, Self::HaikuPlain];

    fn wire_name(self) -> &'static str {
        match self {
            Self::OpusFast => "claude-opus-5-5",
            Self::FableFast => "fable",
            Self::HaikuPlain => "claude-haiku-5-5",
        }
    }

    fn applied_name(self) -> &'static str {
        match self {
            Self::OpusFast => "claude-opus-5-5",
            Self::FableFast => "claude-fable-5-2",
            Self::HaikuPlain => "claude-haiku-5-5",
        }
    }

    fn from_wire(name: &str) -> Self {
        match name {
            "claude-opus-5-5" => Self::OpusFast,
            "fable" | "claude-fable-5-2" => Self::FableFast,
            "claude-haiku-5-5" => Self::HaikuPlain,
            other => panic!("unexpected model name on wire: {other}"),
        }
    }

    fn supports_fast(self) -> bool {
        matches!(self, Self::OpusFast | Self::FableFast)
    }

    fn supports_ultracode(self) -> bool {
        matches!(self, Self::OpusFast)
    }

    fn supports_effort(self) -> bool {
        matches!(self, Self::OpusFast | Self::FableFast)
    }
}

fn wire_models() -> Value {
    json!([
        {
            "value": "claude-opus-5-5",
            "supportsAdaptiveThinking": true,
            "supportsEffort": true,
            "supportsAutoMode": true,
            "supportsFastMode": true,
        },
        {
            "value": "fable",
            "resolvedModel": "claude-fable-5-2",
            "supportsAdaptiveThinking": true,
            "supportsEffort": true,
            "supportsAutoMode": true,
            "supportsFastMode": true,
        },
        {
            "value": "claude-haiku-5-5",
            "supportsAdaptiveThinking": false,
        },
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effort {
    Low,
    Medium,
    High,
}

impl Effort {
    const ALL: [Self; 3] = [Self::Low, Self::Medium, Self::High];

    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisabledReason {
    Preference,
    NetworkError,
    ModelNotAllowed,
    Pending,
}

impl DisabledReason {
    const ALL: [Self; 4] = [
        Self::Preference,
        Self::NetworkError,
        Self::ModelNotAllowed,
        Self::Pending,
    ];

    fn wire(self) -> &'static str {
        match self {
            Self::Preference => "preference",
            Self::NetworkError => "network_error",
            Self::ModelNotAllowed => "model_not_allowed",
            Self::Pending => "pending",
        }
    }

    fn held_back(self) -> Option<&'static str> {
        match self {
            Self::Preference => Some(
                "Claude reports fast mode as turned off by the organisation; a gateway can cause this too.",
            ),
            Self::NetworkError => Some("Claude couldn't check whether fast mode is available."),
            Self::ModelNotAllowed => Some("Fast mode isn't available for this model."),
            Self::Pending => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastMode {
    Off,
    Cooldown,
    On,
}

impl FastMode {
    fn wire(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Cooldown => "cooldown",
            Self::On => "on",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastSpec {
    Off,
    On,
    Cooldown,
    OffReason(DisabledReason),
}

impl FastSpec {
    fn mode(self) -> FastMode {
        match self {
            Self::Off | Self::OffReason(_) => FastMode::Off,
            Self::Cooldown => FastMode::Cooldown,
            Self::On => FastMode::On,
        }
    }

    fn reason(self) -> Option<DisabledReason> {
        match self {
            Self::OffReason(reason) => Some(reason),
            Self::Off | Self::Cooldown | Self::On => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InitConfig {
    model: ModelKind,
    fast: FastSpec,
    ultracode: bool,
    start_ready: bool,
}

impl InitConfig {
    fn ready(model: ModelKind, fast: FastSpec) -> Self {
        Self {
            model,
            fast,
            ultracode: false,
            start_ready: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsReply {
    Ok,
    Refused,
    /// For `RefreshFastMode` (`initialize`), report this explicit fast-mode state.
    RefreshFast(FastSpec),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelReply {
    Cancelled,
    NotCancelled,
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MsgLifecycle {
    Queued,
    Started,
    Completed,
    Cancelled,
    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeupEvent {
    Started,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitUuids {
    /// Lists the messages currently marked `started` (read) in `user_message_uuids`.
    ReadPrompts,
    /// Explicit empty `"user_message_uuids": []` (e.g. background work or wake-up Turn).
    Empty,
    /// Omits `user_message_uuids` completely (older Claude Code / fake Harness).
    Omitted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitFast {
    Omit,
    Set(FastSpec),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultUuids {
    None,
    Single(u8),
    ReadPrompts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultKind {
    Success {
        uuids: ResultUuids,
        fast: InitFast,
    },
    Interrupted {
        uuids: ResultUuids,
    },
    Error {
        uuids: ResultUuids,
        fast: InitFast,
    },
    UnstartedError {
        uuids: ResultUuids,
        fast: InitFast,
        from_task: bool,
    },
    EmptyTask,
    ClearDone {
        is_error: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    AnswerStartupInit,
    AnswerStartupSettings,
    Prompt(u8),
    Steer(u8),
    Compact(u8),
    FreshSession(u8),
    Interrupt,
    Withdraw(u8),
    SetModel(ModelKind),
    SetEffort(Effort),
    SetFast(bool),
    SetUltracode(bool),
    Rewind,
    AnswerSettings(SettingsReply),
    AnswerCancel(u8, CancelReply),
    AnswerInterrupt,
    Lifecycle(u8, MsgLifecycle),
    Wakeup(u8, WakeupEvent),
    Init {
        uuids: InitUuids,
        fast: InitFast,
        new_session: bool,
    },
    ApiRetry,
    FastOverageNotice,
    ConversationReset(u8),
    UserEcho {
        msg: u8,
        joined: bool,
    },
    Result(ResultKind),
    Restart,
}

// ---------------------------------------------------------------------------
// Coverage Tracker (for Acceptance Criterion Self-Check)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct Coverage {
    pre_echo_deferral: usize,
    api_retry_to_unstarted_error: usize,
    started_to_cancelled_before_result: usize,
    started_to_completed_before_result: usize,
    started_to_cancelled_without_result: usize,
    started_to_completed_without_result: usize,
    wakeup_with_unread_steer: usize,
    prompt_set_model_option_interrupt_queueing: usize,
    steer_blocked_by_deferred_prompt_barrier: usize,
    steer_bypasses_deferred_turn_end_settings: usize,
    withdrawn_too_late_replay_correlation: usize,
    stale_fast_reason_cleared_on_off: usize,
    init_omitting_user_message_uuids: usize,
    startup_gating_deferred_commands: usize,
    rewind_deferred_until_turn_end: usize,
    compact_sent: usize,
    fresh_session_reset: usize,
    save_restore_round_trips: usize,
    fast_overage_notice: usize,
    ultracode_mid_turn: usize,
    withdraw_deferred_barrier: usize,
    fast_step_held: usize,
    held_step_answered_for_rewind: usize,
}

impl Coverage {
    fn merge(&mut self, other: &Self) {
        self.pre_echo_deferral += other.pre_echo_deferral;
        self.api_retry_to_unstarted_error += other.api_retry_to_unstarted_error;
        self.started_to_cancelled_before_result += other.started_to_cancelled_before_result;
        self.started_to_completed_before_result += other.started_to_completed_before_result;
        self.started_to_cancelled_without_result += other.started_to_cancelled_without_result;
        self.started_to_completed_without_result += other.started_to_completed_without_result;
        self.wakeup_with_unread_steer += other.wakeup_with_unread_steer;
        self.prompt_set_model_option_interrupt_queueing +=
            other.prompt_set_model_option_interrupt_queueing;
        self.steer_blocked_by_deferred_prompt_barrier +=
            other.steer_blocked_by_deferred_prompt_barrier;
        self.steer_bypasses_deferred_turn_end_settings +=
            other.steer_bypasses_deferred_turn_end_settings;
        self.withdrawn_too_late_replay_correlation += other.withdrawn_too_late_replay_correlation;
        self.stale_fast_reason_cleared_on_off += other.stale_fast_reason_cleared_on_off;
        self.init_omitting_user_message_uuids += other.init_omitting_user_message_uuids;
        self.startup_gating_deferred_commands += other.startup_gating_deferred_commands;
        self.rewind_deferred_until_turn_end += other.rewind_deferred_until_turn_end;
        self.compact_sent += other.compact_sent;
        self.fresh_session_reset += other.fresh_session_reset;
        self.save_restore_round_trips += other.save_restore_round_trips;
        self.fast_overage_notice += other.fast_overage_notice;
        self.ultracode_mid_turn += other.ultracode_mid_turn;
        self.withdraw_deferred_barrier += other.withdraw_deferred_barrier;
        self.fast_step_held += other.fast_step_held;
        self.held_step_answered_for_rewind += other.held_step_answered_for_rewind;
    }
}

// ---------------------------------------------------------------------------
// Reference Model & Order Driver
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MsgKind {
    Prompt,
    Steer,
    Compact,
    FreshSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MsgPhase {
    Deferred,
    HeldForRewind,
    PendingUnread,
    PendingRead,
    /// `started` -> `cancelled` without `user` echo yet; cleared on next `result`.
    CancelledRead,
    Echoed,
    Settled,
    Withdrawn,
}

#[derive(Debug, Clone)]
struct MsgRecord {
    slot: u8,
    cmd_id: CommandId,
    kind: MsgKind,
    content: Vec<ContentBlock>,
    uuid: Option<String>,
    phase: MsgPhase,
    is_withdrawing: bool,
    was_ever_read: bool,
    /// Set once `SteerWithdrawalFinished` has been observed for this message.
    withdrawal_events: Vec<WithdrawalOutcome>,
}

impl MsgRecord {
    fn is_pending_in_adapter(&self) -> bool {
        matches!(self.phase, MsgPhase::PendingUnread | MsgPhase::PendingRead)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueuedKind {
    Prompt(u8),
    Steer(u8),
    Compact(u8),
    FreshSession(u8),
    Interrupt,
    SetModel(ModelKind),
    SetEffort(Effort),
    SetFast(bool),
    SetUltracode(bool),
}

impl QueuedKind {
    fn is_barrier(self) -> bool {
        matches!(
            self,
            Self::Prompt(_) | Self::Compact(_) | Self::FreshSession(_)
        )
    }

    fn is_steer_barrier(self) -> bool {
        self.is_barrier() || matches!(self, Self::Steer(_))
    }

    fn msg_slot(self) -> Option<u8> {
        match self {
            Self::Prompt(s) | Self::Steer(s) | Self::Compact(s) | Self::FreshSession(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct QueuedCmd {
    cmd_id: CommandId,
    kind: QueuedKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelTurnPrompts {
    Unknown,
    NoMessages,
    Messages(BTreeSet<u8>),
}

impl ModelTurnPrompts {
    fn record_slot(&mut self, slot: u8) {
        match self {
            Self::Messages(slots) => {
                slots.insert(slot);
            }
            Self::Unknown | Self::NoMessages => {
                let mut slots = BTreeSet::new();
                slots.insert(slot);
                *self = Self::Messages(slots);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsReqKind {
    ApplyModel(ModelKind),
    ApplyEffort {
        effort: Effort,
        with_ultracode: bool,
    },
    ApplyUltracode(bool),
    ApplyFast(bool),
    GetSettings,
    ListModels,
    RefreshFastMode,
}

#[derive(Debug, Clone)]
struct PendingSettingsReq {
    request_id: String,
    kind: SettingsReqKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InFlightOp {
    ClearUltracode,
    SetModel { preserve_fast: bool },
    SetEffort,
    SetUltracode,
    SetFast { target: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepExpectation {
    None,
    InterruptWrite,
    CancelWrite(u8),
    WithdrawalEvent(u8, WithdrawalOutcome),
    UserMessage,
    TurnFinished,
    NoUserMessageOrTurn,
}

/// Violation returned instead of panicking immediately, so [`minimize_by`] can shrink failures cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Violation {
    step_index: Option<usize>,
    message: String,
    /// Where the adapter or driver panicked, when [`catch_panic`] made this violation.
    panic_site: Option<String>,
}

impl Violation {
    fn new(step_index: Option<usize>, message: impl Into<String>) -> Self {
        Self {
            step_index,
            message: message.into(),
            panic_site: None,
        }
    }
}

/// Reference model and simulated Claude wire state paired with [`ClaudeAdapter`].
#[derive(Debug, Clone)]
struct OrderDriver {
    adapter: ClaudeAdapter,
    next_cmd_seq: u64,
    session_seq: u32,
    current_session: String,

    // Startup requests
    startup_init_req: Option<String>,
    startup_settings_req: Option<String>,
    startup_init_answered: bool,
    startup_settings_answered: bool,
    startup_done: bool,
    startup_options_emitted: bool,

    // Claude's simulated internal settings
    claude_model: ModelKind,
    claude_effort: Option<Effort>,
    claude_ultracode: bool,
    claude_ultracode_requested: bool,
    claude_fast_mode: FastMode,
    claude_fast_reason: Option<DisabledReason>,

    // Adapter's tracked model / fast-mode view (from wire events)
    adapter_model: ModelKind,
    adapter_ultracode: bool,
    adapter_ultracode_available: bool,
    adapter_fast_mode: FastMode,
    adapter_fast_reason: Option<DisabledReason>,
    adapter_fast_out_of_credits: bool,
    last_reported_options: Option<Vec<ReportedModelOption>>,
    /// The single in-flight non-startup settings control request on the wire, if any.
    pending_settings_req: Option<PendingSettingsReq>,
    in_flight_op: Option<InFlightOp>,
    /// The request the in-flight settings op must write once no Turn is in progress.
    held_request: Option<SettingsReqKind>,
    /// Whether the in-flight settings op still owes `ModelChanged`, `ModelOptionsChanged`, or
    /// `ClearUltracode`'s follow-up `get_settings`.
    awaiting_model_changed: bool,
    awaiting_options_changed: bool,
    awaiting_clear_get_settings: bool,

    // Pending non-settings control requests
    pending_cancel_reqs: BTreeMap<u8, VecDeque<String>>,
    pending_interrupt_reqs: VecDeque<String>,

    // Command queues & Rewind state
    deferred: VecDeque<QueuedCmd>,
    held_for_rewind: Vec<QueuedCmd>,
    staged_rewind: bool,
    rewind_cancelled_for_held: bool,
    exit_requested: bool,
    exit_requests_seen: usize,

    // Messages & Turn state
    msgs: BTreeMap<u8, MsgRecord>,
    uuid_to_slot: BTreeMap<String, u8>,
    turn_active: bool,
    turn_initialized: bool,
    next_turn_is_message: bool,
    saw_api_retry_this_turn: bool,
    saw_wakeup_this_turn: bool,
    wake_ups: BTreeSet<u8>,
    turn_prompts: ModelTurnPrompts,
    clearing_msg: Option<u8>,
    fresh_prompts: BTreeSet<u8>,

    // Coverage signals collected while stepping
    coverage: Coverage,
}

impl OrderDriver {
    fn new(cfg: InitConfig) -> Self {
        let mut adapter = ClaudeAdapter::new(NativeSessionId::new(common::SESSION));
        let [init_req, fixed_req, usage_req, settings_req] = common::startup(&mut adapter);
        let init_id = init_req["request_id"].as_str().unwrap().to_owned();
        let fixed_id = fixed_req["request_id"].as_str().unwrap().to_owned();
        let usage_id = usage_req["request_id"].as_str().unwrap().to_owned();
        let settings_id = settings_req["request_id"].as_str().unwrap().to_owned();

        // Answer fixed settings and get_usage up front (neither gates startup).
        common::feed(
            &mut adapter,
            &[
                control_ok(&fixed_id, json!({})),
                control_ok(&usage_id, json!({"session": {"total_cost_usd": 0.0}})),
            ],
        );
        let aux_outputs = adapter.drain_outputs();
        assert!(
            aux_outputs.is_empty(),
            "unexpected outputs from fixed/usage startup replies: {aux_outputs:?}"
        );

        let initial_ultracode = cfg.ultracode && cfg.model.supports_ultracode();
        let initial_effort = cfg.model.supports_effort().then_some(Effort::High);
        let (initial_fast_mode, initial_fast_reason) = if cfg.model.supports_fast() {
            (cfg.fast.mode(), cfg.fast.reason())
        } else {
            (FastMode::Off, None)
        };

        let mut driver = Self {
            adapter,
            next_cmd_seq: 0,
            session_seq: 0,
            current_session: common::SESSION.to_owned(),
            startup_init_req: Some(init_id),
            startup_settings_req: Some(settings_id),
            startup_init_answered: false,
            startup_settings_answered: false,
            startup_done: false,
            startup_options_emitted: false,
            claude_model: cfg.model,
            claude_effort: initial_effort,
            claude_ultracode: initial_ultracode,
            claude_ultracode_requested: initial_ultracode,
            claude_fast_mode: initial_fast_mode,
            claude_fast_reason: initial_fast_reason,
            adapter_model: cfg.model,
            adapter_ultracode: initial_ultracode,
            adapter_ultracode_available: cfg.model.supports_ultracode(),
            adapter_fast_mode: initial_fast_mode,
            adapter_fast_reason: initial_fast_reason,
            adapter_fast_out_of_credits: false,
            last_reported_options: None,
            pending_settings_req: None,
            in_flight_op: None,
            held_request: None,
            awaiting_model_changed: false,
            awaiting_options_changed: false,
            awaiting_clear_get_settings: false,
            pending_cancel_reqs: BTreeMap::new(),
            pending_interrupt_reqs: VecDeque::new(),
            deferred: VecDeque::new(),
            held_for_rewind: Vec::new(),
            staged_rewind: false,
            rewind_cancelled_for_held: false,
            exit_requested: false,
            exit_requests_seen: 0,
            msgs: BTreeMap::new(),
            uuid_to_slot: BTreeMap::new(),
            turn_active: false,
            turn_initialized: false,
            next_turn_is_message: false,
            saw_api_retry_this_turn: false,
            saw_wakeup_this_turn: false,
            wake_ups: BTreeSet::new(),
            turn_prompts: ModelTurnPrompts::Unknown,
            clearing_msg: None,
            fresh_prompts: BTreeSet::new(),
            coverage: Coverage::default(),
        };

        if cfg.start_ready {
            driver
                .apply_step(Step::AnswerStartupInit, None)
                .expect("start_ready init");
            driver
                .apply_step(Step::AnswerStartupSettings, None)
                .expect("start_ready settings");
        }
        driver
    }

    fn next_cmd_id(&mut self) -> CommandId {
        self.next_cmd_seq += 1;
        CommandId::new(format!("cmd-{}", self.next_cmd_seq))
    }

    fn has_pending_prompts(&self) -> bool {
        self.msgs.values().any(MsgRecord::is_pending_in_adapter)
    }

    fn has_read_pending_prompt(&self) -> bool {
        self.msgs
            .values()
            .any(|msg| msg.phase == MsgPhase::PendingRead)
    }

    fn has_unread_pending_prompt(&self) -> bool {
        self.msgs
            .values()
            .any(|msg| msg.phase == MsgPhase::PendingUnread)
    }

    fn turn_in_progress(&self) -> bool {
        self.turn_active || self.turn_initialized || self.has_pending_prompts()
    }

    fn adapter_should_preserve_fast(&self) -> bool {
        self.adapter_model.supports_fast()
            && (self.adapter_fast_mode != FastMode::Off || self.adapter_fast_out_of_credits)
    }

    fn needs_rewind_restart(&self) -> bool {
        self.staged_rewind || self.rewind_cancelled_for_held || self.exit_requested
    }

    fn declared_option(&self, id: &str) -> ModelOption {
        let DeclaredModelOptions::Known(options) = self.adapter.model_options() else {
            panic!("ClaudeAdapter must declare known model options");
        };
        options
            .into_iter()
            .find(|opt| opt.id == id)
            .unwrap_or_else(|| panic!("ClaudeAdapter missing declared option `{id}`"))
    }

    fn expected_current_options(&self) -> Vec<ReportedModelOption> {
        let mut options = Vec::new();
        if self.adapter_ultracode_available {
            options.push(ReportedModelOption {
                option: self.declared_option("ultracode"),
                value: ModelOptionValue::Switch(self.adapter_ultracode),
                held_back: None,
            });
        }
        if self.adapter_model.supports_fast() {
            let (on, held_back) = match self.adapter_fast_mode {
                FastMode::Cooldown => (false, Some(FAST_COOLDOWN_REASON)),
                _ if self.adapter_fast_out_of_credits => (false, Some(FAST_OUT_OF_CREDITS_REASON)),
                FastMode::On => (true, None),
                FastMode::Off => (
                    false,
                    self.adapter_fast_reason.and_then(DisabledReason::held_back),
                ),
            };
            options.push(ReportedModelOption {
                option: self.declared_option("fast"),
                value: ModelOptionValue::Switch(on),
                held_back: held_back.map(str::to_owned),
            });
        }
        options
    }

    /// Whether `step` is a physically valid Claude wire / Steady command transition from this state.
    fn allows(&self, step: Step) -> bool {
        match step {
            Step::AnswerStartupInit => {
                !self.startup_init_answered && self.startup_init_req.is_some()
            }
            Step::AnswerStartupSettings => {
                !self.startup_settings_answered && self.startup_settings_req.is_some()
            }
            Step::Prompt(slot)
            | Step::Steer(slot)
            | Step::Compact(slot)
            | Step::FreshSession(slot) => !self.msgs.contains_key(&slot),
            Step::Interrupt => true,
            Step::Withdraw(slot) => self.msgs.get(&slot).is_some_and(|m| {
                matches!(m.kind, MsgKind::Prompt | MsgKind::Steer)
                    && !m.is_withdrawing
                    && m.withdrawal_events.is_empty()
            }),
            Step::SetModel(_) | Step::SetEffort(_) | Step::SetFast(_) | Step::SetUltracode(_) => {
                true
            }
            Step::Rewind => !self.exit_requested,
            Step::AnswerSettings(reply) => match (&self.pending_settings_req, reply) {
                (None, _) => false,
                (
                    Some(PendingSettingsReq {
                        kind: SettingsReqKind::RefreshFastMode,
                        ..
                    }),
                    _,
                ) => true,
                (Some(_), SettingsReply::RefreshFast(_)) => false,
                (Some(_), SettingsReply::Ok | SettingsReply::Refused) => true,
            },
            Step::AnswerCancel(slot, _) => self
                .pending_cancel_reqs
                .get(&slot)
                .is_some_and(|reqs| !reqs.is_empty()),
            Step::AnswerInterrupt => !self.pending_interrupt_reqs.is_empty(),
            Step::Lifecycle(slot, lc) => {
                let Some(msg) = self.msgs.get(&slot) else {
                    return false;
                };
                if msg.uuid.is_none() || self.clearing_msg == Some(slot) {
                    return false;
                }
                match lc {
                    MsgLifecycle::Queued => msg.phase == MsgPhase::PendingUnread,
                    MsgLifecycle::Started => {
                        matches!(msg.phase, MsgPhase::PendingUnread | MsgPhase::Echoed)
                    }
                    MsgLifecycle::Completed => {
                        msg.phase == MsgPhase::PendingRead
                            || (msg.phase == MsgPhase::PendingUnread && !self.turn_active)
                            || matches!(msg.phase, MsgPhase::Echoed | MsgPhase::Settled)
                    }
                    MsgLifecycle::Cancelled | MsgLifecycle::Discarded => {
                        msg.is_pending_in_adapter()
                            || matches!(msg.phase, MsgPhase::Echoed | MsgPhase::Settled)
                    }
                }
            }
            Step::Wakeup(slot, ev) => {
                if !self.startup_done {
                    return false;
                }
                match ev {
                    WakeupEvent::Started => {
                        !self.turn_active
                            && !self.turn_initialized
                            && !self.wake_ups.contains(&slot)
                    }
                    WakeupEvent::Completed | WakeupEvent::Cancelled => {
                        self.wake_ups.contains(&slot)
                    }
                }
            }
            Step::Init {
                uuids,
                fast: _,
                new_session,
            } => {
                if !self.startup_done || self.turn_initialized {
                    return false;
                }
                if new_session {
                    return self.clearing_msg.is_some() && matches!(uuids, InitUuids::Empty);
                }
                if self.clearing_msg.is_some() {
                    return false;
                }
                match uuids {
                    InitUuids::ReadPrompts => self.has_read_pending_prompt(),
                    InitUuids::Empty => {
                        // A Turn with empty `user_message_uuids` is valid for a wake-up or
                        // background work when no prompt is currently marked read for it.
                        !self.has_read_pending_prompt()
                    }
                    InitUuids::Omitted => {
                        // Older Claude Code omitting `user_message_uuids` (either for a read
                        // prompt or for a wake-up/background Turn).
                        self.has_read_pending_prompt() || !self.wake_ups.is_empty()
                    }
                }
            }
            Step::ApiRetry => {
                if !self.startup_done || self.clearing_msg.is_some() {
                    return false;
                }
                self.turn_initialized || self.has_read_pending_prompt() || !self.wake_ups.is_empty()
            }
            Step::FastOverageNotice => {
                self.startup_done
                    && self.adapter_model.supports_fast()
                    && (self.turn_active || self.turn_initialized)
                    && !self.adapter_fast_out_of_credits
            }
            Step::ConversationReset(slot) => {
                if !self.startup_done || self.turn_active || self.turn_initialized {
                    return false;
                }
                if self.clearing_msg.is_some() {
                    return false;
                }
                self.fresh_prompts.contains(&slot)
                    && self
                        .msgs
                        .get(&slot)
                        .is_some_and(MsgRecord::is_pending_in_adapter)
            }
            Step::UserEcho { msg, joined } => {
                if !self.startup_done {
                    return false;
                }
                let Some(record) = self.msgs.get(&msg) else {
                    return false;
                };
                if record.uuid.is_none() {
                    return false;
                }
                if self.clearing_msg == Some(msg) {
                    return self.turn_initialized && !joined;
                }
                if self.clearing_msg.is_some() {
                    return false;
                }
                matches!(
                    record.phase,
                    MsgPhase::PendingUnread | MsgPhase::PendingRead | MsgPhase::CancelledRead
                )
            }
            Step::Result(kind) => {
                if !self.startup_done {
                    return false;
                }
                match kind {
                    ResultKind::ClearDone { .. } => {
                        self.clearing_msg.is_some() && self.turn_initialized && !self.turn_active
                    }
                    ResultKind::EmptyTask => {
                        self.clearing_msg.is_none()
                            && self.turn_initialized
                            && !self.turn_active
                            && matches!(self.turn_prompts, ModelTurnPrompts::NoMessages)
                    }
                    ResultKind::Success { uuids, .. }
                    | ResultKind::Interrupted { uuids }
                    | ResultKind::Error { uuids, .. } => {
                        self.clearing_msg.is_none()
                            && (self.turn_active || self.turn_initialized)
                            && self.result_uuids_valid(uuids)
                    }
                    ResultKind::UnstartedError { uuids, .. } => {
                        if self.clearing_msg.is_some() {
                            return false;
                        }
                        let has_turn_context = self.turn_active
                            || self.turn_initialized
                            || self.has_pending_prompts()
                            || !self.wake_ups.is_empty();
                        has_turn_context && self.result_uuids_valid(uuids)
                    }
                }
            }
            Step::Restart => true,
        }
    }

    fn result_uuids_valid(&self, uuids: ResultUuids) -> bool {
        match uuids {
            ResultUuids::None => true,
            ResultUuids::Single(slot) => self.msgs.get(&slot).is_some_and(|m| {
                m.uuid.is_some()
                    && matches!(
                        m.phase,
                        MsgPhase::PendingRead
                            | MsgPhase::Echoed
                            | MsgPhase::CancelledRead
                            | MsgPhase::Settled
                    )
            }),
            ResultUuids::ReadPrompts => self.has_read_pending_prompt(),
        }
    }

    /// Applies one step, asserts all step-level invariants, and returns any violation.
    fn apply_step(
        &mut self,
        step: Step,
        step_index: Option<usize>,
    ) -> Result<Vec<AdapterOutput>, Violation> {
        if !self.allows(step) {
            return Err(Violation::new(
                step_index,
                format!("step {step:?} is not allowed in current state"),
            ));
        }

        let turn_in_progress_before = self.turn_in_progress();
        let list_models_switch = matches!(
            (&step, &self.pending_settings_req),
            (
                Step::AnswerSettings(_),
                Some(PendingSettingsReq {
                    kind: SettingsReqKind::ListModels,
                    ..
                })
            )
        )
        .then_some(self.in_flight_op)
        .flatten();
        let step_expectation = self.pre_step_expectation(step);
        let expected_turn_started = self.expected_turn_started_cause(step);

        // Track unread steers that MUST survive an unrelated `num_turns: 0` error result.
        let unread_before_unstarted_error = self.unrelated_unread_slots_for_step(step);

        // Track coverage milestones.
        self.record_pre_step_coverage(step, turn_in_progress_before);

        // Execute step against ClaudeAdapter and update simulated wire state.
        let outputs = match step {
            Step::AnswerStartupInit => self.do_answer_startup_init(),
            Step::AnswerStartupSettings => self.do_answer_startup_settings(),
            Step::Prompt(slot) => self.do_message_cmd(slot, MsgKind::Prompt),
            Step::Steer(slot) => self.do_message_cmd(slot, MsgKind::Steer),
            Step::Compact(slot) => self.do_message_cmd(slot, MsgKind::Compact),
            Step::FreshSession(slot) => self.do_message_cmd(slot, MsgKind::FreshSession),
            Step::Interrupt => self.do_interrupt_cmd(),
            Step::Withdraw(slot) => self.do_withdraw_cmd(slot),
            Step::SetModel(model) => self.do_settings_cmd(QueuedKind::SetModel(model)),
            Step::SetEffort(effort) => self.do_settings_cmd(QueuedKind::SetEffort(effort)),
            Step::SetFast(on) => self.do_settings_cmd(QueuedKind::SetFast(on)),
            Step::SetUltracode(on) => self.do_settings_cmd(QueuedKind::SetUltracode(on)),
            Step::Rewind => self.do_rewind_cmd(),
            Step::AnswerSettings(reply) => self.do_answer_settings(reply),
            Step::AnswerCancel(slot, reply) => self.do_answer_cancel(slot, reply),
            Step::AnswerInterrupt => self.do_answer_interrupt(),
            Step::Lifecycle(slot, lc) => self.do_msg_lifecycle(slot, lc),
            Step::Wakeup(slot, ev) => self.do_wakeup(slot, ev),
            Step::Init {
                uuids,
                fast,
                new_session,
            } => self.do_init(uuids, fast, new_session),
            Step::ApiRetry => self.do_api_retry(),
            Step::FastOverageNotice => self.do_fast_overage_notice(),
            Step::ConversationReset(slot) => self.do_conversation_reset(slot),
            Step::UserEcho { msg, joined } => self.do_user_echo(msg, joined),
            Step::Result(kind) => self.do_result(kind),
            Step::Restart => {
                self.do_restart(step_index)?;
                Vec::new()
            }
        };

        // Process and verify every AdapterOutput produced by this step.
        self.observe_and_check_outputs(
            step,
            step_index,
            &outputs,
            turn_in_progress_before,
            step_expectation,
            expected_turn_started,
        )?;

        // Bidirectional RefreshFastMode contract after `list_models` during `SetModel`:
        // between Turns, a switch onto (or leaving with fast preserved) a fast-capable model must
        // restore/refresh fast state; mid-Turn it must never emit a second `initialize`.
        if let Some(InFlightOp::SetModel { preserve_fast, .. }) = list_models_switch
            && !self.turn_in_progress()
        {
            let fast_avail = self.adapter_model.supports_fast();
            if preserve_fast && fast_avail {
                if !matches!(
                    self.pending_settings_req,
                    Some(PendingSettingsReq {
                        kind: SettingsReqKind::ApplyFast(true),
                        ..
                    })
                ) {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "SetModel preserving fast onto fast model did not restore fastMode:true: pending={:?}",
                            self.pending_settings_req
                        ),
                    ));
                }
            } else if (fast_avail || preserve_fast)
                && !matches!(
                    self.pending_settings_req,
                    Some(PendingSettingsReq {
                        kind: SettingsReqKind::RefreshFastMode,
                        ..
                    })
                )
            {
                return Err(Violation::new(
                    step_index,
                    format!(
                        "idle SetModel onto/off fast model did not send RefreshFastMode (initialize): pending={:?}",
                        self.pending_settings_req
                    ),
                ));
            }
        }

        // Check structural & behavioral invariants after the step.
        self.check_post_step_invariants(step, step_index, &unread_before_unstarted_error)?;

        Ok(outputs)
    }

    fn record_pre_step_coverage(&mut self, step: Step, turn_in_progress_before: bool) {
        match step {
            Step::SetModel(_)
                if turn_in_progress_before
                    && self.startup_done
                    && self.in_flight_op.is_none()
                    && self.deferred.is_empty()
                    && !self.needs_rewind_restart()
                    && self.adapter_should_preserve_fast()
                    && !self.turn_active
                    && !self.turn_initialized
                    && self.has_pending_prompts() =>
            {
                self.coverage.pre_echo_deferral += 1;
            }
            Step::SetFast(_)
                if turn_in_progress_before
                    && self.startup_done
                    && self.in_flight_op.is_none()
                    && self.deferred.is_empty()
                    && !self.needs_rewind_restart()
                    && !self.turn_active
                    && !self.turn_initialized
                    && self.has_pending_prompts() =>
            {
                self.coverage.pre_echo_deferral += 1;
            }
            Step::SetUltracode(_)
                if turn_in_progress_before
                    && self.startup_done
                    && self.in_flight_op.is_none()
                    && self.deferred.is_empty()
                    && !self.needs_rewind_restart() =>
            {
                self.coverage.ultracode_mid_turn += 1;
            }
            Step::Compact(_) => {
                self.coverage.compact_sent += 1;
            }
            Step::ConversationReset(_) => {
                self.coverage.fresh_session_reset += 1;
            }
            Step::FastOverageNotice => {
                self.coverage.fast_overage_notice += 1;
            }
            Step::Rewind if turn_in_progress_before => {
                self.coverage.rewind_deferred_until_turn_end += 1;
            }
            Step::Restart => {
                self.coverage.save_restore_round_trips += 1;
            }
            Step::Init {
                uuids: InitUuids::Omitted,
                ..
            } => {
                self.coverage.init_omitting_user_message_uuids += 1;
            }
            Step::Steer(_)
                if turn_in_progress_before
                    && self.startup_done
                    && self.in_flight_op.is_none()
                    && !self.needs_rewind_restart() =>
            {
                let has_barrier = self.deferred.iter().any(|c| c.kind.is_steer_barrier());
                if has_barrier {
                    self.coverage.steer_blocked_by_deferred_prompt_barrier += 1;
                } else if !self.deferred.is_empty() {
                    self.coverage.steer_bypasses_deferred_turn_end_settings += 1;
                }
            }
            Step::Interrupt => {
                // Check `[Prompt, SetFast, Interrupt]` queued during startup or settings-in-flight
                // (strict ordering `prompt_pos < fast_pos`, no rewind restart pending, and no
                // later barrier blocking `Interrupt`).
                let prompt_pos = self
                    .deferred
                    .iter()
                    .position(|c| matches!(c.kind, QueuedKind::Prompt(_)));
                let fast_pos = prompt_pos.and_then(|p| {
                    self.deferred
                        .iter()
                        .skip(p + 1)
                        .position(|c| matches!(c.kind, QueuedKind::SetFast(_)))
                        .map(|offset| p + 1 + offset)
                });
                if !turn_in_progress_before
                    && !self.needs_rewind_restart()
                    && let Some(f) = fast_pos
                    && !self
                        .deferred
                        .iter()
                        .skip(f + 1)
                        .any(|c| c.kind.is_barrier())
                {
                    self.coverage.prompt_set_model_option_interrupt_queueing += 1;
                }
            }
            Step::Result(ResultKind::UnstartedError { from_task, .. }) => {
                if self.saw_api_retry_this_turn && !from_task {
                    self.coverage.api_retry_to_unstarted_error += 1;
                }
                if self.saw_wakeup_this_turn
                    && !from_task
                    && matches!(self.turn_prompts, ModelTurnPrompts::NoMessages)
                    && self.has_unread_pending_prompt()
                {
                    self.coverage.wakeup_with_unread_steer += 1;
                }
            }
            Step::Lifecycle(slot, MsgLifecycle::Cancelled | MsgLifecycle::Discarded) => {
                if self
                    .msgs
                    .get(&slot)
                    .is_some_and(|m| m.phase == MsgPhase::PendingRead)
                {
                    if self.turn_active || self.turn_initialized {
                        self.coverage.started_to_cancelled_before_result += 1;
                    } else {
                        self.coverage.started_to_cancelled_without_result += 1;
                    }
                }
            }
            Step::Lifecycle(slot, MsgLifecycle::Completed) => {
                if self
                    .msgs
                    .get(&slot)
                    .is_some_and(|m| m.phase == MsgPhase::PendingRead)
                {
                    if self.turn_active || self.turn_initialized {
                        self.coverage.started_to_completed_before_result += 1;
                    } else {
                        self.coverage.started_to_completed_without_result += 1;
                    }
                }
            }
            Step::UserEcho { msg, .. } => {
                if self.msgs.get(&msg).is_some_and(|m| {
                    m.phase == MsgPhase::CancelledRead
                        || m.withdrawal_events
                            .contains(&WithdrawalOutcome::AlreadyRead)
                }) {
                    self.coverage.withdrawn_too_late_replay_correlation += 1;
                }
            }
            Step::Withdraw(slot) if !self.needs_rewind_restart() => {
                if let Some(pos) = self
                    .deferred
                    .iter()
                    .position(|c| c.kind.msg_slot() == Some(slot))
                {
                    let removed_is_barrier = self.deferred[pos].kind.is_barrier();
                    let has_turn_cmd_behind =
                        self.deferred.iter().skip(pos + 1).any(|c| {
                            matches!(c.kind, QueuedKind::Steer(_) | QueuedKind::Interrupt)
                        });
                    if removed_is_barrier && has_turn_cmd_behind {
                        self.coverage.withdraw_deferred_barrier += 1;
                    }
                }
            }
            _ => {}
        }
    }

    /// Returns the slots of `PendingUnread` messages that MUST survive an unrelated `num_turns: 0`
    /// error `result` executed by `step`.
    fn unrelated_unread_slots_for_step(&self, step: Step) -> Vec<u8> {
        let Step::Result(ResultKind::UnstartedError {
            uuids, from_task, ..
        }) = step
        else {
            return Vec::new();
        };
        let mut effective_prompts = self.turn_prompts.clone();
        for slot in self.resolve_result_slots(uuids) {
            effective_prompts.record_slot(slot);
        }
        let protects_unread = from_task
            || match &effective_prompts {
                ModelTurnPrompts::NoMessages | ModelTurnPrompts::Messages(_) => true,
                ModelTurnPrompts::Unknown => self.has_read_pending_prompt(),
            };
        if !protects_unread {
            return Vec::new();
        }
        let named: BTreeSet<u8> = match effective_prompts {
            ModelTurnPrompts::Messages(slots) => slots,
            _ => BTreeSet::new(),
        };
        self.msgs
            .values()
            .filter(|m| m.phase == MsgPhase::PendingUnread && !named.contains(&m.slot))
            .map(|m| m.slot)
            .collect()
    }

    fn do_answer_startup_init(&mut self) -> Vec<AdapterOutput> {
        let req_id = self.startup_init_req.take().unwrap();
        self.startup_init_answered = true;
        let mut resp = json!({
            "commands": [],
            "models": wire_models(),
            "claude_code_version": "2.1.348",
            "current_permission_mode": "bypassPermissions",
            "fast_mode_state": self.claude_fast_mode.wire(),
        });
        if let Some(reason) = self.claude_fast_reason {
            resp["fast_mode_disabled_reason"] = json!(reason.wire());
        }
        self.adapter_fast_mode = self.claude_fast_mode;
        self.adapter_fast_reason = if self.claude_fast_mode == FastMode::On {
            None
        } else {
            self.claude_fast_reason
        };
        common::feed(&mut self.adapter, &[control_ok(&req_id, resp)]);
        self.adapter.drain_outputs()
    }

    fn do_answer_startup_settings(&mut self) -> Vec<AdapterOutput> {
        let req_id = self.startup_settings_req.take().unwrap();
        self.startup_settings_answered = true;
        self.adapter_model = self.claude_model;
        self.adapter_ultracode = self.claude_ultracode;
        self.adapter_ultracode_available = self.claude_model.supports_ultracode();
        let reply = common::settings_response(&json!(req_id), self.applied_settings_json());
        common::feed(&mut self.adapter, &[reply]);
        self.adapter.drain_outputs()
    }

    fn applied_settings_json(&self) -> Value {
        json!({
            "model": self.claude_model.applied_name(),
            "effort": self.claude_effort.map(Effort::as_str),
            "ultracode": self.claude_ultracode,
            "ultracodeRequested": self.claude_ultracode_requested,
            "ultracodeAvailable": self.claude_model.supports_ultracode(),
        })
    }

    fn do_message_cmd(&mut self, slot: u8, kind: MsgKind) -> Vec<AdapterOutput> {
        let cmd_id = self.next_cmd_id();
        let text = match kind {
            MsgKind::Prompt => format!("prompt-{slot}"),
            MsgKind::Steer => format!("steer-{slot}"),
            MsgKind::Compact => "/compact".to_owned(),
            MsgKind::FreshSession => "/clear".to_owned(),
        };
        let content = vec![ContentBlock::text(text.clone())];
        let body = match kind {
            MsgKind::Prompt => CommandBody::Prompt {
                content: content.clone(),
            },
            MsgKind::Steer => CommandBody::Steer {
                content: content.clone(),
            },
            MsgKind::Compact => CommandBody::Compact { instructions: None },
            MsgKind::FreshSession => CommandBody::FreshSession,
        };
        let queued_kind = match kind {
            MsgKind::Prompt => QueuedKind::Prompt(slot),
            MsgKind::Steer => QueuedKind::Steer(slot),
            MsgKind::Compact => QueuedKind::Compact(slot),
            MsgKind::FreshSession => QueuedKind::FreshSession(slot),
        };
        let initial_phase = if self.needs_rewind_restart() {
            MsgPhase::HeldForRewind
        } else {
            MsgPhase::Deferred
        };
        self.msgs.insert(
            slot,
            MsgRecord {
                slot,
                cmd_id: cmd_id.clone(),
                kind,
                content,
                uuid: None,
                phase: initial_phase,
                is_withdrawing: false,
                was_ever_read: false,
                withdrawal_events: Vec::new(),
            },
        );
        if self.needs_rewind_restart() {
            self.held_for_rewind.push(QueuedCmd {
                cmd_id: cmd_id.clone(),
                kind: queued_kind,
            });
        } else {
            if !self.startup_done {
                self.coverage.startup_gating_deferred_commands += 1;
            }
            self.deferred.push_back(QueuedCmd {
                cmd_id: cmd_id.clone(),
                kind: queued_kind,
            });
        }
        self.adapter.handle_command(Command::new(cmd_id, body));
        self.adapter.drain_outputs()
    }

    fn do_interrupt_cmd(&mut self) -> Vec<AdapterOutput> {
        let cmd_id = self.next_cmd_id();
        let should_defer = !self.turn_in_progress()
            && self
                .deferred
                .iter()
                .any(|c| matches!(c.kind, QueuedKind::Prompt(_) | QueuedKind::Steer(_)));
        if should_defer {
            if !self.startup_done {
                self.coverage.startup_gating_deferred_commands += 1;
            }
            self.deferred.push_back(QueuedCmd {
                cmd_id: cmd_id.clone(),
                kind: QueuedKind::Interrupt,
            });
        }
        self.adapter.handle_command(Command::interrupt(cmd_id));
        self.adapter.drain_outputs()
    }

    fn do_withdraw_cmd(&mut self, slot: u8) -> Vec<AdapterOutput> {
        let target_cmd_id = self.msgs[&slot].cmd_id.clone();
        let withdraw_id = self.next_cmd_id();
        if let Some(pos) = self
            .held_for_rewind
            .iter()
            .position(|c| c.cmd_id == target_cmd_id)
        {
            self.held_for_rewind.remove(pos);
            let msg = self.msgs.get_mut(&slot).unwrap();
            msg.phase = MsgPhase::Withdrawn;
        } else if let Some(pos) = self.deferred.iter().position(|c| c.cmd_id == target_cmd_id) {
            self.deferred.remove(pos);
            let msg = self.msgs.get_mut(&slot).unwrap();
            msg.phase = MsgPhase::Withdrawn;
        } else {
            let msg = self.msgs.get_mut(&slot).unwrap();
            if msg.phase == MsgPhase::PendingUnread {
                msg.is_withdrawing = true;
            }
        }
        self.adapter.handle_command(Command::new(
            withdraw_id,
            CommandBody::WithdrawSteer {
                steer: target_cmd_id,
            },
        ));
        self.adapter.drain_outputs()
    }

    fn do_settings_cmd(&mut self, kind: QueuedKind) -> Vec<AdapterOutput> {
        let cmd_id = self.next_cmd_id();
        let body = match kind {
            QueuedKind::SetModel(model) => CommandBody::SetModel {
                model: model.wire_name().to_owned(),
            },
            QueuedKind::SetEffort(effort) => CommandBody::SetEffort {
                effort: effort.as_str().to_owned(),
            },
            QueuedKind::SetFast(on) => CommandBody::SetModelOption {
                option: "fast".to_owned(),
                value: ModelOptionValue::Switch(on),
            },
            QueuedKind::SetUltracode(on) => CommandBody::SetModelOption {
                option: "ultracode".to_owned(),
                value: ModelOptionValue::Switch(on),
            },
            other => panic!("not a settings command: {other:?}"),
        };
        if self.needs_rewind_restart() {
            self.held_for_rewind.push(QueuedCmd {
                cmd_id: cmd_id.clone(),
                kind,
            });
        } else {
            if !self.startup_done {
                self.coverage.startup_gating_deferred_commands += 1;
            }
            self.deferred.push_back(QueuedCmd {
                cmd_id: cmd_id.clone(),
                kind,
            });
        }
        self.adapter.handle_command(Command::new(cmd_id, body));
        self.adapter.drain_outputs()
    }

    fn do_rewind_cmd(&mut self) -> Vec<AdapterOutput> {
        let cmd_id = self.next_cmd_id();
        self.staged_rewind = true;
        self.rewind_cancelled_for_held = false;
        self.adapter.handle_command(Command::new(
            cmd_id,
            CommandBody::RewindTo {
                anchor: Anchor::claude_uuid("00000000-0000-4000-8000-0000000000aa"),
            },
        ));
        self.adapter.drain_outputs()
    }

    fn do_answer_settings(&mut self, reply: SettingsReply) -> Vec<AdapterOutput> {
        let req = self.pending_settings_req.take().unwrap();
        let next = self.turn_end_request_after(req.kind, reply);
        if self.turn_in_progress() && next.is_some() {
            self.held_request = next;
            self.coverage.fast_step_held += 1;
        }
        let line = match (req.kind, reply) {
            (SettingsReqKind::ApplyModel(target), SettingsReply::Ok) => {
                self.claude_model = target;
                if !target.supports_effort() {
                    self.claude_effort = None;
                } else if self.claude_effort.is_none() {
                    self.claude_effort = Some(Effort::High);
                }
                if !target.supports_ultracode() {
                    self.claude_ultracode = false;
                } else {
                    self.claude_ultracode = self.claude_ultracode_requested;
                }
                if !target.supports_fast() || target == ModelKind::FableFast {
                    // Fable 5.2 drops fast mode to off across a switch until re-enabled.
                    self.claude_fast_mode = FastMode::Off;
                    self.claude_fast_reason = None;
                }
                control_ok(&req.request_id, json!({}))
            }
            (
                SettingsReqKind::ApplyEffort {
                    effort,
                    with_ultracode,
                },
                SettingsReply::Ok,
            ) => {
                if self.claude_model.supports_effort() {
                    self.claude_effort = Some(effort);
                }
                self.claude_ultracode = with_ultracode && self.claude_model.supports_ultracode();
                self.claude_ultracode_requested = with_ultracode;
                control_ok(&req.request_id, json!({}))
            }
            (SettingsReqKind::ApplyUltracode(on), SettingsReply::Ok) => {
                self.claude_ultracode_requested = on;
                self.claude_ultracode = on && self.claude_model.supports_ultracode();
                if self.in_flight_op == Some(InFlightOp::ClearUltracode) {
                    self.awaiting_clear_get_settings = true;
                }
                control_ok(&req.request_id, json!({}))
            }
            (SettingsReqKind::ApplyFast(on), SettingsReply::Ok) => {
                if !on {
                    self.claude_fast_mode = FastMode::Off;
                    self.claude_fast_reason = None;
                } else if self.claude_model.supports_fast() {
                    self.claude_fast_mode = FastMode::On;
                    self.claude_fast_reason = None;
                }
                control_ok(&req.request_id, json!({}))
            }
            (SettingsReqKind::GetSettings, SettingsReply::Ok) => {
                self.adapter_model = self.claude_model;
                self.adapter_ultracode = self.claude_ultracode;
                self.adapter_ultracode_available = self.claude_model.supports_ultracode();
                self.awaiting_clear_get_settings = false;
                common::settings_response(&json!(req.request_id), self.applied_settings_json())
            }
            (SettingsReqKind::ListModels, SettingsReply::Ok) => {
                self.finish_list_models_state();
                control_ok(&req.request_id, json!({"models": wire_models()}))
            }
            (SettingsReqKind::RefreshFastMode, SettingsReply::Ok) => {
                self.adapter_fast_mode = self.claude_fast_mode;
                self.adapter_fast_reason = if self.claude_fast_mode == FastMode::On {
                    None
                } else {
                    self.claude_fast_reason
                };
                refresh_fast_response(
                    &req.request_id,
                    self.claude_fast_mode,
                    self.claude_fast_reason,
                )
            }
            (SettingsReqKind::RefreshFastMode, SettingsReply::RefreshFast(spec)) => {
                self.apply_turn_fast(spec);
                refresh_fast_response(&req.request_id, spec.mode(), spec.reason())
            }
            (SettingsReqKind::ListModels, SettingsReply::Refused) => {
                self.finish_list_models_state();
                control_err(&req.request_id, "refused")
            }
            (SettingsReqKind::GetSettings, SettingsReply::Refused) => {
                self.awaiting_clear_get_settings = false;
                control_err(&req.request_id, "refused")
            }
            (_, SettingsReply::Refused) => control_err(&req.request_id, "refused"),
            (_, SettingsReply::RefreshFast(_)) => unreachable!(),
        };
        common::feed(&mut self.adapter, &[line]);
        self.adapter.drain_outputs()
    }

    /// The `fastMode: true` or `initialize` request that the answer to `answered` leads to, which
    /// Claude takes only between Turns. A model switch between Turns is checked after its
    /// `list_models` answer instead.
    fn turn_end_request_after(
        &self,
        answered: SettingsReqKind,
        reply: SettingsReply,
    ) -> Option<SettingsReqKind> {
        match (answered, self.in_flight_op?) {
            (SettingsReqKind::ApplyFast(false), InFlightOp::SetFast { target: true })
                if reply == SettingsReply::Ok =>
            {
                Some(SettingsReqKind::ApplyFast(true))
            }
            (SettingsReqKind::ApplyFast(_), InFlightOp::SetFast { .. })
            | (SettingsReqKind::ApplyFast(true), InFlightOp::SetModel { .. }) => {
                Some(SettingsReqKind::RefreshFastMode)
            }
            (
                SettingsReqKind::ListModels,
                InFlightOp::SetModel {
                    preserve_fast: true,
                },
            ) if self.adapter_model.supports_fast() => Some(SettingsReqKind::ApplyFast(true)),
            _ => None,
        }
    }

    fn finish_list_models_state(&mut self) {
        if !self.adapter_model.supports_fast() {
            self.adapter_fast_out_of_credits = false;
        } else if self.adapter_fast_reason == Some(DisabledReason::ModelNotAllowed) {
            self.adapter_fast_reason = None;
        }
        if let Some(InFlightOp::SetModel {
            preserve_fast: true,
        }) = self.in_flight_op
            && !self.adapter_model.supports_fast()
        {
            self.adapter_fast_mode = FastMode::Off;
            self.adapter_fast_reason = None;
        }
    }

    fn do_answer_cancel(&mut self, slot: u8, reply: CancelReply) -> Vec<AdapterOutput> {
        let req_id = self
            .pending_cancel_reqs
            .get_mut(&slot)
            .unwrap()
            .pop_front()
            .unwrap();
        let uuid = self.msgs[&slot].uuid.clone().unwrap();
        let line = match reply {
            CancelReply::Cancelled => {
                self.model_drop_message(slot);
                control_ok(&req_id, json!({"cancelled": true, "message_uuid": uuid}))
            }
            CancelReply::NotCancelled => control_ok(&req_id, json!({"cancelled": false})),
            CancelReply::Refused => control_err(&req_id, "cannot cancel"),
        };
        common::feed(&mut self.adapter, &[line]);
        self.adapter.drain_outputs()
    }

    fn do_answer_interrupt(&mut self) -> Vec<AdapterOutput> {
        let req_id = self.pending_interrupt_reqs.pop_front().unwrap();
        common::feed(&mut self.adapter, &[control_ok(&req_id, json!({}))]);
        self.adapter.drain_outputs()
    }

    fn do_msg_lifecycle(&mut self, slot: u8, lc: MsgLifecycle) -> Vec<AdapterOutput> {
        let uuid = self.msgs[&slot].uuid.clone().unwrap();
        let state = match lc {
            MsgLifecycle::Queued => "queued",
            MsgLifecycle::Started => {
                let msg = self.msgs.get_mut(&slot).unwrap();
                if msg.phase == MsgPhase::PendingUnread {
                    msg.phase = MsgPhase::PendingRead;
                }
                msg.was_ever_read = true;
                msg.is_withdrawing = false;
                "started"
            }
            MsgLifecycle::Completed => {
                if self.msgs[&slot].is_pending_in_adapter() {
                    let msg = self.msgs.get_mut(&slot).unwrap();
                    msg.phase = MsgPhase::Settled;
                    msg.was_ever_read = true;
                    msg.is_withdrawing = false;
                    self.fresh_prompts.remove(&slot);
                    if self.turn_active || self.turn_initialized {
                        self.turn_prompts.record_slot(slot);
                    }
                }
                "completed"
            }
            MsgLifecycle::Cancelled => {
                self.model_drop_message(slot);
                "cancelled"
            }
            MsgLifecycle::Discarded => {
                self.model_drop_message(slot);
                "discarded"
            }
        };
        common::feed(
            &mut self.adapter,
            &[json!({
                "type": "command_lifecycle",
                "command_uuid": uuid,
                "state": state,
            })],
        );
        self.adapter.drain_outputs()
    }

    fn model_drop_message(&mut self, slot: u8) {
        let Some(msg) = self.msgs.get_mut(&slot) else {
            return;
        };
        match msg.phase {
            MsgPhase::PendingUnread => {
                msg.phase = MsgPhase::Withdrawn;
                msg.is_withdrawing = false;
                self.fresh_prompts.remove(&slot);
            }
            MsgPhase::PendingRead => {
                msg.phase = MsgPhase::CancelledRead;
                msg.is_withdrawing = false;
                self.fresh_prompts.remove(&slot);
                if self.turn_active || self.turn_initialized {
                    self.turn_prompts.record_slot(slot);
                }
            }
            _ => {}
        }
    }

    fn do_wakeup(&mut self, slot: u8, ev: WakeupEvent) -> Vec<AdapterOutput> {
        let uuid = format!("wake-{slot}");
        let line = match ev {
            WakeupEvent::Started => {
                if !self.turn_active {
                    self.wake_ups.insert(slot);
                    self.saw_wakeup_this_turn = true;
                    if !self.turn_initialized
                        && matches!(self.turn_prompts, ModelTurnPrompts::Unknown)
                    {
                        self.turn_prompts = ModelTurnPrompts::NoMessages;
                    }
                }
                json!({
                    "type": "command_lifecycle",
                    "command_uuid": uuid,
                    "state": "started",
                    "wakeup_source": "loop_wakeup",
                })
            }
            WakeupEvent::Completed => {
                self.model_end_wake_up(slot);
                json!({
                    "type": "command_lifecycle",
                    "command_uuid": uuid,
                    "state": "completed",
                })
            }
            WakeupEvent::Cancelled => {
                self.model_end_wake_up(slot);
                json!({
                    "type": "command_lifecycle",
                    "command_uuid": uuid,
                    "state": "cancelled",
                })
            }
        };
        common::feed(&mut self.adapter, &[line]);
        self.adapter.drain_outputs()
    }

    fn model_end_wake_up(&mut self, slot: u8) {
        if self.wake_ups.remove(&slot)
            && !self.turn_active
            && !self.turn_initialized
            && self.wake_ups.is_empty()
        {
            self.saw_wakeup_this_turn = false;
            if matches!(self.turn_prompts, ModelTurnPrompts::NoMessages) {
                self.turn_prompts = ModelTurnPrompts::Unknown;
            }
        }
    }

    fn do_init(
        &mut self,
        uuids: InitUuids,
        fast: InitFast,
        new_session: bool,
    ) -> Vec<AdapterOutput> {
        let mut init = common::init();
        init["session_id"] = json!(self.current_session);
        let read_slots: Vec<u8> = self
            .msgs
            .values()
            .filter(|m| m.phase == MsgPhase::PendingRead)
            .map(|m| m.slot)
            .collect();
        let takes_messages = match uuids {
            InitUuids::ReadPrompts => {
                let wire_uuids: Vec<String> = read_slots
                    .iter()
                    .map(|s| self.msgs[s].uuid.clone().unwrap())
                    .collect();
                init["user_message_uuids"] = json!(wire_uuids);
                !read_slots.is_empty()
            }
            InitUuids::Empty => {
                init["user_message_uuids"] = json!([]);
                false
            }
            InitUuids::Omitted => {
                // Deliberately omit `user_message_uuids`.
                false
            }
        };
        if let InitFast::Set(spec) = fast {
            if spec == FastSpec::Off
                && self.adapter_model.supports_fast()
                && self.adapter_fast_reason.is_some()
            {
                self.coverage.stale_fast_reason_cleared_on_off += 1;
            }
            init["fast_mode_state"] = json!(spec.mode().wire());
            if let Some(reason) = spec.reason() {
                init["fast_mode_disabled_reason"] = json!(reason.wire());
            }
            self.apply_turn_fast(spec);
        }

        self.turn_initialized = true;
        if new_session && self.staged_rewind {
            self.staged_rewind = false;
            if !self.held_for_rewind.is_empty() {
                self.rewind_cancelled_for_held = true;
            }
        }

        if !self.turn_active {
            self.next_turn_is_message = takes_messages;
            self.turn_prompts = if takes_messages {
                ModelTurnPrompts::Messages(read_slots.into_iter().collect())
            } else if !self.wake_ups.is_empty() || !self.has_read_pending_prompt() {
                ModelTurnPrompts::NoMessages
            } else {
                ModelTurnPrompts::Unknown
            };
        } else if takes_messages {
            for s in read_slots {
                self.turn_prompts.record_slot(s);
            }
        } else if matches!(self.turn_prompts, ModelTurnPrompts::Unknown)
            && (!self.wake_ups.is_empty() || !self.has_read_pending_prompt())
        {
            self.turn_prompts = ModelTurnPrompts::NoMessages;
        }

        common::feed(&mut self.adapter, &[init]);
        self.adapter.drain_outputs()
    }

    fn apply_turn_fast(&mut self, spec: FastSpec) {
        self.claude_fast_mode = spec.mode();
        self.claude_fast_reason = spec.reason();
        self.adapter_fast_mode = spec.mode();
        self.adapter_fast_reason = if spec.mode() == FastMode::On {
            None
        } else {
            spec.reason()
        };
    }

    fn do_api_retry(&mut self) -> Vec<AdapterOutput> {
        if !self.turn_active {
            self.turn_active = true;
            let is_message = std::mem::take(&mut self.next_turn_is_message);
            if !is_message {
                self.wake_ups.clear();
            }
        }
        self.saw_api_retry_this_turn = true;
        common::feed(
            &mut self.adapter,
            &[json!({
                "type": "system",
                "subtype": "api_retry",
                "attempt": 1,
                "max_retries": 3,
                "retry_delay_ms": 500,
                "error_status": 529,
                "error": "overloaded",
            })],
        );
        self.adapter.drain_outputs()
    }

    fn do_fast_overage_notice(&mut self) -> Vec<AdapterOutput> {
        if self.adapter_model.supports_fast() {
            self.adapter_fast_out_of_credits = true;
        }
        common::feed(
            &mut self.adapter,
            &[json!({
                "type": "system",
                "subtype": "notification",
                "key": "fast-mode-overage-rejected",
            })],
        );
        self.adapter.drain_outputs()
    }

    fn do_conversation_reset(&mut self, slot: u8) -> Vec<AdapterOutput> {
        let uuid = self.msgs[&slot].uuid.clone().unwrap();
        let old_session = self.current_session.clone();
        self.session_seq += 1;
        self.current_session = format!("011e12ed-6901-4937-a931-{:012}", self.session_seq);
        if self.fresh_prompts.remove(&slot) {
            self.clearing_msg = Some(slot);
        }
        common::feed(
            &mut self.adapter,
            &[json!({
                "type": "conversation_reset",
                "new_conversation_id": "42cfc7b9-other",
                "trigger": "clear",
                "user_message_uuid": uuid,
                "session_id": old_session,
            })],
        );
        self.adapter.drain_outputs()
    }

    fn do_user_echo(&mut self, slot: u8, joined: bool) -> Vec<AdapterOutput> {
        let uuid = self.msgs[&slot].uuid.clone().unwrap();
        let is_clearing = self.clearing_msg == Some(slot);
        let wire_content = if is_clearing {
            json!("<command-name>/clear</command-name>")
        } else if joined {
            json!([
                {"type": "text", "text": "joined-prefix\n"},
                {"type": "text", "text": format!("echo-{slot}")},
            ])
        } else {
            json!(format!("echo-{slot}"))
        };
        if is_clearing {
            let msg = self.msgs.get_mut(&slot).unwrap();
            msg.phase = MsgPhase::Settled;
            msg.was_ever_read = true;
            msg.is_withdrawing = false;
        } else {
            self.clearing_msg = None;
            if !self.turn_active {
                self.turn_active = true;
                self.next_turn_is_message = false;
            }
            self.turn_prompts.record_slot(slot);
            let msg = self.msgs.get_mut(&slot).unwrap();
            msg.phase = MsgPhase::Echoed;
            msg.was_ever_read = true;
            msg.is_withdrawing = false;
        }
        let mut echo = common::replay(&uuid, wire_content);
        echo["session_id"] = json!(self.current_session);
        common::feed(&mut self.adapter, &[echo]);
        self.adapter.drain_outputs()
    }

    fn resolve_result_slots(&self, uuids: ResultUuids) -> Vec<u8> {
        match uuids {
            ResultUuids::None => Vec::new(),
            ResultUuids::Single(slot) => vec![slot],
            ResultUuids::ReadPrompts => self
                .msgs
                .values()
                .filter(|m| m.phase == MsgPhase::PendingRead)
                .map(|m| m.slot)
                .collect(),
        }
    }

    fn do_result(&mut self, kind: ResultKind) -> Vec<AdapterOutput> {
        let line = match kind {
            ResultKind::ClearDone { is_error } => {
                if let Some(slot) = self.clearing_msg.take()
                    && let Some(msg) = self.msgs.get_mut(&slot)
                    && msg.is_pending_in_adapter()
                {
                    msg.phase = MsgPhase::Settled;
                    msg.was_ever_read = true;
                    msg.is_withdrawing = false;
                }
                self.turn_initialized = false;
                self.next_turn_is_message = false;
                self.turn_prompts = ModelTurnPrompts::Unknown;
                self.saw_api_retry_this_turn = false;
                self.saw_wakeup_this_turn = !self.wake_ups.is_empty();
                self.clear_cancelled_read_messages();
                json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": is_error,
                    "num_turns": 0,
                    "session_id": self.current_session,
                    "result": if is_error { "clear hook failed" } else { "" },
                })
            }
            ResultKind::EmptyTask => {
                self.turn_initialized = false;
                self.next_turn_is_message = false;
                self.turn_prompts = ModelTurnPrompts::Unknown;
                self.saw_api_retry_this_turn = false;
                self.saw_wakeup_this_turn = !self.wake_ups.is_empty();
                json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": false,
                    "num_turns": 0,
                    "session_id": self.current_session,
                    "origin": {"kind": "task-notification", "runId": "run-1"},
                })
            }
            ResultKind::Success { uuids, fast }
            | ResultKind::Error { uuids, fast }
            | ResultKind::UnstartedError { uuids, fast, .. } => {
                let is_error = !matches!(kind, ResultKind::Success { .. });
                let is_unstarted = matches!(kind, ResultKind::UnstartedError { .. });
                let from_task = matches!(
                    kind,
                    ResultKind::UnstartedError {
                        from_task: true,
                        ..
                    }
                );
                let num_turns = if is_unstarted { 0 } else { 1 };
                let result_slots = self.resolve_result_slots(uuids);
                if let InitFast::Set(spec) = fast {
                    if spec == FastSpec::Off
                        && self.adapter_model.supports_fast()
                        && self.adapter_fast_reason.is_some()
                    {
                        self.coverage.stale_fast_reason_cleared_on_off += 1;
                    }
                    self.apply_turn_fast(spec);
                }
                let mut res = json!({
                    "type": "result",
                    "subtype": if is_error { "error_during_execution" } else { "success" },
                    "is_error": is_error,
                    "num_turns": num_turns,
                    "session_id": self.current_session,
                });
                if is_error {
                    res["errors"] = json!(["turn failed"]);
                } else {
                    res["result"] = json!("done");
                    res["terminal_reason"] = json!("completed");
                }
                if from_task {
                    res["origin"] = json!({"kind": "task-notification", "runId": "run-1"});
                }
                self.attach_result_uuids(&mut res, uuids, &result_slots);
                if let InitFast::Set(spec) = fast {
                    res["fast_mode_state"] = json!(spec.mode().wire());
                    if let Some(reason) = spec.reason() {
                        res["fast_mode_disabled_reason"] = json!(reason.wire());
                    }
                }
                self.finish_model_turn(is_unstarted, from_task, &result_slots);
                res
            }
            ResultKind::Interrupted { uuids } => {
                let result_slots = self.resolve_result_slots(uuids);
                let mut res = json!({
                    "type": "result",
                    "subtype": "success",
                    "is_error": false,
                    "num_turns": 1,
                    "terminal_reason": "aborted_tools",
                    "session_id": self.current_session,
                });
                self.attach_result_uuids(&mut res, uuids, &result_slots);
                self.finish_model_turn(false, false, &result_slots);
                res
            }
        };
        common::feed(&mut self.adapter, &[line]);
        self.adapter.drain_outputs()
    }

    fn attach_result_uuids(&self, res: &mut Value, uuids: ResultUuids, slots: &[u8]) {
        match uuids {
            ResultUuids::None => {}
            ResultUuids::Single(slot) => {
                res["user_message_uuid"] = json!(self.msgs[&slot].uuid.clone().unwrap());
            }
            ResultUuids::ReadPrompts => {
                let list: Vec<String> = slots
                    .iter()
                    .map(|s| self.msgs[s].uuid.clone().unwrap())
                    .collect();
                res["user_message_uuids"] = json!(list);
            }
        }
    }

    fn finish_model_turn(
        &mut self,
        is_unstarted_error: bool,
        from_task: bool,
        result_slots: &[u8],
    ) {
        let is_message = std::mem::take(&mut self.next_turn_is_message);
        if !self.turn_active && !from_task && !is_message {
            // `finish_turn` calls `refine_from_result` then `ensure_turn(None)`, which consumes
            // `TurnCause::Harness` wake_ups only when the Turn is neither a Message nor BackgroundWork Turn.
            self.wake_ups.clear();
        }
        let mut prompts = std::mem::replace(&mut self.turn_prompts, ModelTurnPrompts::Unknown);
        for &slot in result_slots {
            prompts.record_slot(slot);
        }
        self.turn_active = false;
        self.turn_initialized = false;
        self.saw_api_retry_this_turn = false;
        self.saw_wakeup_this_turn = !self.wake_ups.is_empty();

        match prompts {
            ModelTurnPrompts::Messages(slots) => {
                for slot in slots {
                    self.settle_model_msg(slot);
                }
                if is_unstarted_error && !from_task {
                    self.settle_read_model_msgs();
                }
            }
            ModelTurnPrompts::NoMessages => {}
            ModelTurnPrompts::Unknown => {
                if is_unstarted_error && !from_task && !self.settle_read_model_msgs() {
                    let all_pending: Vec<u8> = self
                        .msgs
                        .values()
                        .filter(|m| m.is_pending_in_adapter())
                        .map(|m| m.slot)
                        .collect();
                    for slot in all_pending {
                        let msg = self.msgs.get_mut(&slot).unwrap();
                        msg.phase = MsgPhase::Settled;
                        msg.is_withdrawing = false;
                        self.fresh_prompts.remove(&slot);
                    }
                }
            }
        }
        self.clear_cancelled_read_messages();
    }

    fn settle_model_msg(&mut self, slot: u8) {
        if let Some(msg) = self.msgs.get_mut(&slot)
            && msg.is_pending_in_adapter()
        {
            msg.phase = MsgPhase::Settled;
            msg.was_ever_read = true;
            msg.is_withdrawing = false;
            self.fresh_prompts.remove(&slot);
        }
    }

    fn settle_read_model_msgs(&mut self) -> bool {
        let read: Vec<u8> = self
            .msgs
            .values()
            .filter(|m| m.phase == MsgPhase::PendingRead)
            .map(|m| m.slot)
            .collect();
        if read.is_empty() {
            return false;
        }
        for slot in read {
            self.settle_model_msg(slot);
        }
        true
    }

    fn clear_cancelled_read_messages(&mut self) {
        for msg in self.msgs.values_mut() {
            if msg.phase == MsgPhase::CancelledRead {
                msg.phase = MsgPhase::Settled;
            }
        }
    }

    fn do_restart(&mut self, step_index: Option<usize>) -> Result<(), Violation> {
        let held_before = self.adapter.held_commands();
        let exit_before = self.adapter.exit_requested();
        let rewind_before = self.adapter.pending_rewind().cloned();
        let saved_before = self.adapter.has_saved_session();

        let bytes = self
            .adapter
            .save_state()
            .map_err(|e| Violation::new(step_index, format!("save_state failed: {e}")))?
            .to_bytes()
            .map_err(|e| Violation::new(step_index, format!("to_bytes failed: {e}")))?;
        let blob = StateBlob::from_bytes(&bytes)
            .map_err(|e| Violation::new(step_index, format!("from_bytes failed: {e}")))?;
        self.adapter = ClaudeAdapter::restore_state(&blob)
            .map_err(|e| Violation::new(step_index, format!("restore_state failed: {e}")))?;

        if self.adapter.held_commands() != held_before {
            return Err(Violation::new(
                step_index,
                format!(
                    "save/restore changed held_commands: before={held_before:?} after={:?}",
                    self.adapter.held_commands()
                ),
            ));
        }
        if self.adapter.exit_requested() != exit_before {
            return Err(Violation::new(
                step_index,
                format!(
                    "save/restore changed exit_requested: before={exit_before} after={}",
                    self.adapter.exit_requested()
                ),
            ));
        }
        if self.adapter.pending_rewind().cloned() != rewind_before {
            return Err(Violation::new(
                step_index,
                format!(
                    "save/restore changed pending_rewind: before={rewind_before:?} after={:?}",
                    self.adapter.pending_rewind()
                ),
            ));
        }
        if self.adapter.has_saved_session() != saved_before {
            return Err(Violation::new(
                step_index,
                format!(
                    "save/restore changed has_saved_session: before={saved_before} after={}",
                    self.adapter.has_saved_session()
                ),
            ));
        }
        Ok(())
    }

    fn pre_step_expectation(&self, step: Step) -> StepExpectation {
        match step {
            Step::Interrupt => {
                let deferred = !self.turn_in_progress()
                    && self
                        .deferred
                        .iter()
                        .any(|c| matches!(c.kind, QueuedKind::Prompt(_) | QueuedKind::Steer(_)));
                if deferred {
                    StepExpectation::None
                } else {
                    StepExpectation::InterruptWrite
                }
            }
            Step::Withdraw(slot) => {
                let msg = &self.msgs[&slot];
                match msg.phase {
                    MsgPhase::Deferred | MsgPhase::HeldForRewind => {
                        StepExpectation::WithdrawalEvent(slot, WithdrawalOutcome::Withdrawn)
                    }
                    MsgPhase::PendingUnread => StepExpectation::CancelWrite(slot),
                    _ => StepExpectation::WithdrawalEvent(slot, WithdrawalOutcome::AlreadyRead),
                }
            }
            Step::UserEcho { msg, .. } => {
                if self.clearing_msg == Some(msg) {
                    StepExpectation::NoUserMessageOrTurn
                } else {
                    StepExpectation::UserMessage
                }
            }
            Step::Result(ResultKind::EmptyTask | ResultKind::ClearDone { .. }) => {
                StepExpectation::NoUserMessageOrTurn
            }
            Step::Result(_) => StepExpectation::TurnFinished,
            _ => StepExpectation::None,
        }
    }

    fn expected_turn_started_cause(&self, step: Step) -> Option<TurnCause> {
        if self.turn_active {
            return None;
        }
        match step {
            Step::ApiRetry => Some(if self.next_turn_is_message {
                TurnCause::Message
            } else {
                TurnCause::Harness
            }),
            Step::UserEcho { msg, .. } if self.clearing_msg != Some(msg) => {
                Some(TurnCause::Message)
            }
            Step::Result(ResultKind::UnstartedError {
                from_task: true, ..
            }) => Some(TurnCause::BackgroundWork {
                finished: Vec::new(),
            }),
            Step::Result(
                ResultKind::Success { .. }
                | ResultKind::Interrupted { .. }
                | ResultKind::Error { .. }
                | ResultKind::UnstartedError {
                    from_task: false, ..
                },
            ) => Some(if self.next_turn_is_message {
                TurnCause::Message
            } else {
                TurnCause::Harness
            }),
            _ => None,
        }
    }

    /// Inspects every [`AdapterOutput`] emitted by a step, updates wire-tracking state, and
    /// checks Turn-end safety, replay correlation, withdrawal outcomes, and option-report rules.
    fn observe_and_check_outputs(
        &mut self,
        step: Step,
        step_index: Option<usize>,
        outputs: &[AdapterOutput],
        turn_in_progress_before: bool,
        expectation: StepExpectation,
        expected_turn_started: Option<TurnCause>,
    ) -> Result<(), Violation> {
        let step_started_turn = matches!(step, Step::Init { .. } | Step::ApiRetry)
            || (matches!(step, Step::UserEcho { .. })
                && !matches!(expectation, StepExpectation::NoUserMessageOrTurn));
        let mut turn_now = turn_in_progress_before || step_started_turn;
        // If this step itself ended a Turn / settled a prompt, track when the Turn finishes
        // inside the output stream (before `TurnFinished` -> still in Turn; after `TurnFinished`
        // or if the step cleared the last pending prompt -> `self.turn_in_progress()`).
        let step_ended_turn = matches!(
            step,
            Step::Result(_)
                | Step::Lifecycle(
                    _,
                    MsgLifecycle::Completed | MsgLifecycle::Cancelled | MsgLifecycle::Discarded
                )
                | Step::AnswerCancel(_, CancelReply::Cancelled)
        );
        if step_ended_turn
            && !matches!(
                step,
                Step::Result(
                    ResultKind::Success { .. }
                        | ResultKind::Error { .. }
                        | ResultKind::UnstartedError { .. }
                        | ResultKind::Interrupted { .. }
                )
            )
        {
            turn_now = self.turn_in_progress();
        }

        let mut startup_just_finished = false;
        if !self.startup_done && self.startup_init_answered && self.startup_settings_answered {
            self.startup_done = true;
            startup_just_finished = true;
        }

        let mut saw_interrupt_write = false;
        let mut saw_cancel_write_for: Option<u8> = None;
        let mut saw_user_message = false;
        let mut saw_turn_started = false;
        let mut saw_turn_started_cause: Option<TurnCause> = None;
        let mut saw_turn_finished = false;
        let mut saw_withdrawal: Option<(CommandId, WithdrawalOutcome)> = None;

        self.maybe_clear_finished_settings_op();
        if self.needs_rewind_restart() && !self.turn_in_progress() && self.held_request.is_some() {
            // The process is about to end, so the op is answered without its held request.
            self.held_request = None;
            self.coverage.held_step_answered_for_rewind += 1;
        }

        for output in outputs {
            match output {
                AdapterOutput::WriteBytes(write) => {
                    let line = write.bytes.strip_suffix(b"\n").ok_or_else(|| {
                        Violation::new(step_index, "write missing trailing newline")
                    })?;
                    let json: Value = serde_json::from_slice(line).map_err(|e| {
                        Violation::new(step_index, format!("invalid JSON write: {e}"))
                    })?;
                    if json["type"] == "control_request" {
                        match json["request"]["subtype"].as_str() {
                            Some("interrupt") => saw_interrupt_write = true,
                            Some("cancel_async_message") => {
                                if let Some(uuid) = json["request"]["message_uuid"].as_str()
                                    && let Some(&slot) = self.uuid_to_slot.get(uuid)
                                {
                                    saw_cancel_write_for = Some(slot);
                                }
                            }
                            _ => {}
                        }
                    }
                    self.handle_observed_write(
                        step,
                        step_index,
                        write.command_id.as_ref(),
                        &json,
                        &mut turn_now,
                    )?;
                }
                AdapterOutput::RequestExit(exit) => {
                    if exit.force {
                        return Err(Violation::new(
                            step_index,
                            "RewindTo must request graceful exit (force: false)",
                        ));
                    }
                    if turn_now {
                        return Err(Violation::new(
                            step_index,
                            format!(
                                "RequestExit emitted while Turn is in progress (step={step:?})"
                            ),
                        ));
                    }
                    if !self.needs_rewind_restart() {
                        return Err(Violation::new(
                            step_index,
                            format!("unexpected RequestExit without staged Rewind (step={step:?})"),
                        ));
                    }
                    self.exit_requested = true;
                    self.exit_requests_seen += 1;
                    if self.exit_requests_seen > 1 {
                        return Err(Violation::new(
                            step_index,
                            "RequestExit emitted more than once",
                        ));
                    }
                }
                AdapterOutput::Event { event } => {
                    match &event.kind {
                        EventKind::UserMessage { .. } => saw_user_message = true,
                        EventKind::TurnStarted { cause } => {
                            if saw_turn_started {
                                return Err(Violation::new(
                                    step_index,
                                    format!(
                                        "duplicate TurnStarted emitted in {step:?}: {outputs:?}"
                                    ),
                                ));
                            }
                            saw_turn_started = true;
                            saw_turn_started_cause = Some(cause.clone());
                        }
                        EventKind::TurnFinished { .. } => saw_turn_finished = true,
                        EventKind::SteerWithdrawalFinished { steer, outcome } => {
                            saw_withdrawal = Some((steer.clone(), *outcome));
                        }
                        _ => {}
                    }
                    self.handle_observed_event(
                        step,
                        step_index,
                        event,
                        &mut turn_now,
                        startup_just_finished,
                    )?;
                    self.maybe_clear_finished_settings_op();
                }
                other => {
                    return Err(Violation::new(
                        step_index,
                        format!("unexpected AdapterOutput variant: {other:?}"),
                    ));
                }
            }
        }

        if saw_turn_started_cause != expected_turn_started {
            return Err(Violation::new(
                step_index,
                format!(
                    "TurnStarted cause mismatch on {step:?}: expected {expected_turn_started:?}, got {saw_turn_started_cause:?}"
                ),
            ));
        }

        match expectation {
            StepExpectation::None => {}
            StepExpectation::InterruptWrite => {
                if !saw_interrupt_write {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "immediate Interrupt did not write control_request(interrupt): outputs={outputs:?}"
                        ),
                    ));
                }
            }
            StepExpectation::CancelWrite(slot) => {
                if saw_cancel_write_for != Some(slot) {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "Withdraw({slot}) of unread pending message did not write cancel_async_message: outputs={outputs:?}"
                        ),
                    ));
                }
            }
            StepExpectation::WithdrawalEvent(slot, expected_outcome) => {
                let expected_id = &self.msgs[&slot].cmd_id;
                if saw_withdrawal.as_ref() != Some(&(expected_id.clone(), expected_outcome)) {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "Withdraw({slot}) expected SteerWithdrawalFinished({expected_id:?}, {expected_outcome:?}), got {saw_withdrawal:?}"
                        ),
                    ));
                }
            }
            StepExpectation::UserMessage => {
                if !saw_user_message {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "UserEcho did not emit EventKind::UserMessage: outputs={outputs:?}"
                        ),
                    ));
                }
            }
            StepExpectation::TurnFinished => {
                if !saw_turn_finished {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "Result({step:?}) did not emit EventKind::TurnFinished: outputs={outputs:?}"
                        ),
                    ));
                }
            }
            StepExpectation::NoUserMessageOrTurn => {
                if saw_user_message || saw_turn_started || saw_turn_finished {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "{step:?} must not emit UserMessage/TurnStarted/TurnFinished: outputs={outputs:?}"
                        ),
                    ));
                }
            }
        }

        // If a settings command completed without spawning a follow-up request, verify all
        // promised events were emitted.
        if self.pending_settings_req.is_none()
            && self.held_request.is_none()
            && self.in_flight_op.is_some()
        {
            if self.awaiting_model_changed
                || self.awaiting_options_changed
                || self.awaiting_clear_get_settings
            {
                return Err(Violation::new(
                    step_index,
                    format!(
                        "settings op {:?} finished without emitting expected events (awaiting_model={}, awaiting_options={}, awaiting_clear_get_settings={})",
                        self.in_flight_op,
                        self.awaiting_model_changed,
                        self.awaiting_options_changed,
                        self.awaiting_clear_get_settings
                    ),
                ));
            }
            self.in_flight_op = None;
        }

        Ok(())
    }

    /// Checks a request that continues the in-flight op against the one it held, if it did.
    fn take_held_request(
        &mut self,
        written: SettingsReqKind,
        step_index: Option<usize>,
    ) -> Result<(), Violation> {
        match self.held_request.take() {
            Some(held) if held != written => Err(Violation::new(
                step_index,
                format!("held {held:?} but wrote {written:?}"),
            )),
            _ => Ok(()),
        }
    }

    fn maybe_clear_finished_settings_op(&mut self) {
        if self.pending_settings_req.is_none()
            && self.in_flight_op.is_some()
            && !self.awaiting_model_changed
            && !self.awaiting_options_changed
            && !self.awaiting_clear_get_settings
        {
            self.in_flight_op = None;
        }
    }

    fn handle_observed_write(
        &mut self,
        step: Step,
        step_index: Option<usize>,
        cmd_id: Option<&CommandId>,
        json: &Value,
        turn_now: &mut bool,
    ) -> Result<(), Violation> {
        let msg_type = json["type"].as_str().unwrap_or("");
        match msg_type {
            "user" => {
                if !self.startup_done {
                    return Err(Violation::new(
                        step_index,
                        format!("user message written during startup gating: {json}"),
                    ));
                }
                // A held op has no request out, so a `Steer` can still reach the Turn.
                let steers_held_op = self.held_request.is_some()
                    && self.deferred.iter().any(|c| {
                        Some(&c.cmd_id) == cmd_id && matches!(c.kind, QueuedKind::Steer(_))
                    });
                if self.in_flight_op.is_some() && !steers_held_op {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "user message written while settings op {:?} is in flight: {json}",
                            self.in_flight_op
                        ),
                    ));
                }
                if self.needs_rewind_restart() {
                    return Err(Violation::new(
                        step_index,
                        format!("user message written while Rewind restart is pending: {json}"),
                    ));
                }
                let cmd_id = cmd_id.ok_or_else(|| {
                    Violation::new(step_index, "user message write missing command_id")
                })?;
                let uuid = json["uuid"]
                    .as_str()
                    .ok_or_else(|| Violation::new(step_index, "user message missing uuid"))?
                    .to_owned();

                // Verify barrier contract when popping from `self.deferred`.
                let pos = self
                    .deferred
                    .iter()
                    .position(|c| &c.cmd_id == cmd_id)
                    .ok_or_else(|| {
                        Violation::new(
                            step_index,
                            format!("wrote unexpected user command {cmd_id:?} not in deferred"),
                        )
                    })?;
                let popped = self.deferred.remove(pos).unwrap();
                match popped.kind {
                    QueuedKind::Steer(_) => {
                        // A Steer may NEVER jump over a deferred Prompt/Compact/FreshSession/Steer!
                        if self
                            .deferred
                            .iter()
                            .take(pos)
                            .any(|c| c.kind.is_steer_barrier())
                        {
                            return Err(Violation::new(
                                step_index,
                                format!(
                                    "Steer {cmd_id:?} bypassed deferred barrier: remaining prefix={:?}",
                                    self.deferred.iter().take(pos).collect::<Vec<_>>()
                                ),
                            ));
                        }
                    }
                    QueuedKind::Prompt(_)
                    | QueuedKind::Compact(_)
                    | QueuedKind::FreshSession(_) => {
                        if pos != 0 {
                            return Err(Violation::new(
                                step_index,
                                format!(
                                    "{:?} bypassed earlier deferred commands at index {pos}: {:?}",
                                    popped.kind, self.deferred
                                ),
                            ));
                        }
                    }
                    other => {
                        return Err(Violation::new(
                            step_index,
                            format!("user write matched non-message command {other:?}"),
                        ));
                    }
                }
                let slot = popped.kind.msg_slot().unwrap();
                let record = self.msgs.get_mut(&slot).unwrap();
                record.uuid = Some(uuid.clone());
                record.phase = MsgPhase::PendingUnread;
                if record.kind == MsgKind::FreshSession {
                    self.fresh_prompts.insert(slot);
                }
                self.uuid_to_slot.insert(uuid, slot);
                // Writing a message puts it into `pending_prompts`, so a Turn is now in progress!
                *turn_now = true;
                Ok(())
            }
            "control_request" => {
                let req_id = json["request_id"]
                    .as_str()
                    .ok_or_else(|| {
                        Violation::new(step_index, "control_request missing request_id")
                    })?
                    .to_owned();
                let subtype = json["request"]["subtype"]
                    .as_str()
                    .ok_or_else(|| Violation::new(step_index, "control_request missing subtype"))?;
                match subtype {
                    "interrupt" => {
                        if let Some(cid) = cmd_id
                            && let Some(pos) = self.deferred.iter().position(|c| &c.cmd_id == cid)
                        {
                            // Interrupt must not bypass an earlier deferred Prompt/Compact/FreshSession.
                            if self.deferred.iter().take(pos).any(|c| c.kind.is_barrier()) {
                                return Err(Violation::new(
                                    step_index,
                                    format!(
                                        "deferred Interrupt {cid:?} bypassed barrier: {:?}",
                                        self.deferred
                                    ),
                                ));
                            }
                            self.deferred.remove(pos);
                        }
                        self.pending_interrupt_reqs.push_back(req_id);
                        Ok(())
                    }
                    "cancel_async_message" => {
                        let uuid = json["request"]["message_uuid"].as_str().ok_or_else(|| {
                            Violation::new(step_index, "cancel_async_message missing message_uuid")
                        })?;
                        let slot = *self.uuid_to_slot.get(uuid).ok_or_else(|| {
                            Violation::new(
                                step_index,
                                format!("cancel_async_message for unknown uuid {uuid}"),
                            )
                        })?;
                        self.pending_cancel_reqs
                            .entry(slot)
                            .or_default()
                            .push_back(req_id);
                        Ok(())
                    }
                    "apply_flag_settings" => {
                        if self.pending_settings_req.is_some() {
                            return Err(Violation::new(
                                step_index,
                                format!(
                                    "overlapping settings control request {json} while {:?} is pending",
                                    self.pending_settings_req
                                ),
                            ));
                        }
                        let settings = &json["request"]["settings"];
                        self.handle_settings_write(
                            step, step_index, cmd_id, req_id, settings, *turn_now,
                        )
                    }
                    "get_settings" => {
                        if self.pending_settings_req.is_some() {
                            return Err(Violation::new(
                                step_index,
                                format!(
                                    "overlapping get_settings while {:?} is pending",
                                    self.pending_settings_req
                                ),
                            ));
                        }
                        self.pending_settings_req = Some(PendingSettingsReq {
                            request_id: req_id,
                            kind: SettingsReqKind::GetSettings,
                        });
                        Ok(())
                    }
                    "list_models" => {
                        if self.pending_settings_req.is_some() {
                            return Err(Violation::new(
                                step_index,
                                format!(
                                    "overlapping list_models while {:?} is pending",
                                    self.pending_settings_req
                                ),
                            ));
                        }
                        self.pending_settings_req = Some(PendingSettingsReq {
                            request_id: req_id,
                            kind: SettingsReqKind::ListModels,
                        });
                        Ok(())
                    }
                    "initialize" => {
                        // A second `initialize` (`RefreshFastMode`) MUST NEVER be written while a
                        // Turn is initialized, active, or has an in-flight prompt!
                        if *turn_now {
                            return Err(Violation::new(
                                step_index,
                                format!(
                                    "second `initialize` (RefreshFastMode) written while Turn is in progress (step={step:?}, in_flight={:?})",
                                    self.in_flight_op
                                ),
                            ));
                        }
                        if self.pending_settings_req.is_some() {
                            return Err(Violation::new(
                                step_index,
                                format!(
                                    "overlapping initialize while {:?} is pending",
                                    self.pending_settings_req
                                ),
                            ));
                        }
                        self.take_held_request(SettingsReqKind::RefreshFastMode, step_index)?;
                        self.pending_settings_req = Some(PendingSettingsReq {
                            request_id: req_id,
                            kind: SettingsReqKind::RefreshFastMode,
                        });
                        Ok(())
                    }
                    other => Err(Violation::new(
                        step_index,
                        format!("unexpected control_request subtype {other:?}: {json}"),
                    )),
                }
            }
            other => Err(Violation::new(
                step_index,
                format!("unexpected write type {other:?}: {json}"),
            )),
        }
    }

    fn handle_settings_write(
        &mut self,
        step: Step,
        step_index: Option<usize>,
        cmd_id: Option<&CommandId>,
        req_id: String,
        settings: &Value,
        turn_now: bool,
    ) -> Result<(), Violation> {
        // Continuation of an already in-flight settings operation (protocol-internal write).
        if cmd_id.is_none() {
            if let Some(model) = settings["model"].as_str() {
                if !matches!(
                    self.in_flight_op,
                    Some(InFlightOp::SetModel {
                        preserve_fast: true,
                    })
                ) {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "unexpected protocol model write {settings} during {:?}",
                            self.in_flight_op
                        ),
                    ));
                }
                self.pending_settings_req = Some(PendingSettingsReq {
                    request_id: req_id,
                    kind: SettingsReqKind::ApplyModel(ModelKind::from_wire(model)),
                });
                return Ok(());
            }
            if let Some(on) = settings["fastMode"].as_bool() {
                if turn_now {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "protocol fastMode:{on} written while Turn is in progress (step={step:?}, in_flight={:?})",
                            self.in_flight_op
                        ),
                    ));
                }
                if !on
                    || !matches!(
                        self.in_flight_op,
                        Some(
                            InFlightOp::SetFast { target: true }
                                | InFlightOp::SetModel {
                                    preserve_fast: true,
                                }
                        )
                    )
                {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "unexpected protocol fastMode write {settings} during {:?}",
                            self.in_flight_op
                        ),
                    ));
                }
                self.take_held_request(SettingsReqKind::ApplyFast(on), step_index)?;
                self.pending_settings_req = Some(PendingSettingsReq {
                    request_id: req_id,
                    kind: SettingsReqKind::ApplyFast(on),
                });
                return Ok(());
            }
            if settings["ultracode"] == json!(false) {
                if self.in_flight_op.is_some() {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "unexpected ClearUltracode while {:?} still owes events",
                            self.in_flight_op
                        ),
                    ));
                }
                // `ClearUltracode` after startup, model switch, effort, or option.
                self.in_flight_op = Some(InFlightOp::ClearUltracode);
                self.pending_settings_req = Some(PendingSettingsReq {
                    request_id: req_id,
                    kind: SettingsReqKind::ApplyUltracode(false),
                });
                return Ok(());
            }
            return Err(Violation::new(
                step_index,
                format!("unexpected protocol apply_flag_settings: {settings}"),
            ));
        }

        // Starting a new Steady settings command!
        if !self.startup_done {
            return Err(Violation::new(
                step_index,
                format!("settings command started during startup gating: {settings}"),
            ));
        }
        if self.in_flight_op.is_some() {
            return Err(Violation::new(
                step_index,
                format!(
                    "settings command started while {:?} still in flight: {settings}",
                    self.in_flight_op
                ),
            ));
        }
        if self.needs_rewind_restart() {
            return Err(Violation::new(
                step_index,
                format!("settings command started while Rewind restart pending: {settings}"),
            ));
        }

        let cid = cmd_id.unwrap();
        let front = self.deferred.pop_front().ok_or_else(|| {
            Violation::new(
                step_index,
                format!("settings command {cid:?} started when deferred queue was empty"),
            )
        })?;
        if front.cmd_id != *cid {
            return Err(Violation::new(
                step_index,
                format!(
                    "settings command {cid:?} bypassed front of deferred queue {:?}",
                    front
                ),
            ));
        }

        match front.kind {
            QueuedKind::SetModel(target) => {
                let preserve_fast = self.adapter_should_preserve_fast();
                if turn_now && preserve_fast {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "Turn-end SetModel({target:?}) started while Turn is in progress (step={step:?})"
                        ),
                    ));
                }
                self.in_flight_op = Some(InFlightOp::SetModel { preserve_fast });
                self.awaiting_model_changed = true;
                self.awaiting_options_changed = true;
                if preserve_fast {
                    if settings["fastMode"] != json!(false) {
                        return Err(Violation::new(
                            step_index,
                            format!(
                                "fast-preserving SetModel must clear fastMode first, got {settings}"
                            ),
                        ));
                    }
                    self.pending_settings_req = Some(PendingSettingsReq {
                        request_id: req_id,
                        kind: SettingsReqKind::ApplyFast(false),
                    });
                } else {
                    let wire_m = settings["model"].as_str().unwrap_or("");
                    if wire_m != target.wire_name() {
                        return Err(Violation::new(
                            step_index,
                            format!("SetModel expected {}, got {settings}", target.wire_name()),
                        ));
                    }
                    self.pending_settings_req = Some(PendingSettingsReq {
                        request_id: req_id,
                        kind: SettingsReqKind::ApplyModel(target),
                    });
                }
                Ok(())
            }
            QueuedKind::SetEffort(effort) => {
                if settings["effortLevel"] != json!(effort.as_str()) {
                    return Err(Violation::new(
                        step_index,
                        format!("SetEffort expected {}, got {settings}", effort.as_str()),
                    ));
                }
                let with_ultracode = settings["ultracode"].as_bool().unwrap_or(false);
                if self.adapter_ultracode && !with_ultracode {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "SetEffort must carry ultracode:true when ultracode is on: {settings}"
                        ),
                    ));
                }
                self.in_flight_op = Some(InFlightOp::SetEffort);
                self.awaiting_model_changed = true;
                self.awaiting_options_changed = false;
                self.pending_settings_req = Some(PendingSettingsReq {
                    request_id: req_id,
                    kind: SettingsReqKind::ApplyEffort {
                        effort,
                        with_ultracode,
                    },
                });
                Ok(())
            }
            QueuedKind::SetFast(on) => {
                if turn_now {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "Turn-end SetModelOption(fast, {on}) started while Turn is in progress (step={step:?})"
                        ),
                    ));
                }
                if settings["fastMode"] != json!(false) {
                    return Err(Violation::new(
                        step_index,
                        format!("SetFast({on}) must send fastMode:false first, got {settings}"),
                    ));
                }
                if !on {
                    self.adapter_fast_out_of_credits = false;
                }
                self.in_flight_op = Some(InFlightOp::SetFast { target: on });
                self.awaiting_model_changed = false;
                self.awaiting_options_changed = true;
                self.pending_settings_req = Some(PendingSettingsReq {
                    request_id: req_id,
                    kind: SettingsReqKind::ApplyFast(false),
                });
                Ok(())
            }
            QueuedKind::SetUltracode(on) => {
                self.in_flight_op = Some(InFlightOp::SetUltracode);
                self.awaiting_model_changed = false;
                self.awaiting_options_changed = true;
                self.pending_settings_req = Some(PendingSettingsReq {
                    request_id: req_id,
                    kind: SettingsReqKind::ApplyUltracode(on),
                });
                Ok(())
            }
            other => Err(Violation::new(
                step_index,
                format!("apply_flag_settings matched non-settings command {other:?}"),
            )),
        }
    }

    fn handle_observed_event(
        &mut self,
        step: Step,
        step_index: Option<usize>,
        event: &Event,
        turn_now: &mut bool,
        startup_just_finished: bool,
    ) -> Result<(), Violation> {
        match &event.kind {
            EventKind::TurnFinished { outcome } => {
                // Verify expected outcome kind for Result steps.
                if let Step::Result(kind) = step {
                    let ok = matches!(
                        (kind, outcome),
                        (ResultKind::Success { .. }, TurnOutcome::Completed)
                            | (ResultKind::Interrupted { .. }, TurnOutcome::Interrupted)
                            | (
                                ResultKind::Error { .. } | ResultKind::UnstartedError { .. },
                                TurnOutcome::Failed { .. },
                            )
                    );
                    if !ok {
                        return Err(Violation::new(
                            step_index,
                            format!("TurnFinished outcome {outcome:?} mismatch for {kind:?}"),
                        ));
                    }
                }
                *turn_now = self.turn_in_progress();
            }
            EventKind::UserMessage {
                command_id,
                content,
            } => {
                let Step::UserEcho { msg: slot, .. } = step else {
                    return Err(Violation::new(
                        step_index,
                        format!("unexpected UserMessage outside UserEcho: {event:?}"),
                    ));
                };
                let expected = &self.msgs[&slot];
                if command_id.as_ref() != Some(&expected.cmd_id) {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "UserMessage command_id mismatch for msg {slot}: expected {:?}, got {command_id:?}",
                            Some(&expected.cmd_id)
                        ),
                    ));
                }
                if content != &expected.content {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "UserMessage content mismatch for msg {slot}: expected {:?}, got {content:?}",
                            expected.content
                        ),
                    ));
                }
            }
            EventKind::SteerWithdrawalFinished { steer, outcome } => {
                let Some(record) = self.msgs.values_mut().find(|m| m.cmd_id == *steer) else {
                    return Err(Violation::new(
                        step_index,
                        format!("SteerWithdrawalFinished for unknown command {steer:?}"),
                    ));
                };
                if *outcome == WithdrawalOutcome::Withdrawn && record.was_ever_read {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "message {} ({steer:?}) was already read, but reported Withdrawn!",
                            record.slot
                        ),
                    ));
                }
                record.withdrawal_events.push(*outcome);
                if record.withdrawal_events.len() > 1 {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "duplicate SteerWithdrawalFinished for {} ({steer:?}): {:?}",
                            record.slot, record.withdrawal_events
                        ),
                    ));
                }
            }
            EventKind::ModelChanged { .. } => {
                if !self.awaiting_model_changed {
                    return Err(Violation::new(
                        step_index,
                        format!("unexpected ModelChanged event: {event:?}"),
                    ));
                }
                self.awaiting_model_changed = false;
            }
            EventKind::ModelOptionsChanged { options } => {
                if !self.startup_done {
                    return Err(Violation::new(
                        step_index,
                        format!("ModelOptionsChanged emitted before startup finished: {options:?}"),
                    ));
                }
                let is_noop_fast_true = !self.awaiting_options_changed
                    && self
                        .deferred
                        .front()
                        .is_some_and(|c| c.kind == QueuedKind::SetFast(true))
                    && !self.adapter_model.supports_fast()
                    && !*turn_now
                    && self.in_flight_op.is_none();

                if startup_just_finished && !self.startup_options_emitted {
                    self.startup_options_emitted = true;
                } else if self.awaiting_options_changed {
                    if self.awaiting_model_changed {
                        return Err(Violation::new(
                            step_index,
                            format!(
                                "SetModel emitted ModelOptionsChanged before ModelChanged: {options:?}"
                            ),
                        ));
                    }
                    self.awaiting_options_changed = false;
                } else if is_noop_fast_true {
                    // `SetFast(true)` on a non-fast model answers immediately without writing.
                    self.deferred.pop_front();
                } else {
                    // Unsolicited update: must NOT fire while settings are in flight, must not
                    // repeat an unchanged report, and must not bypass a deferred SetModel or
                    // SetModelOption for a changed option!
                    if self.in_flight_op.is_some() {
                        return Err(Violation::new(
                            step_index,
                            format!(
                                "unsolicited ModelOptionsChanged emitted while {:?} is in flight: {options:?}",
                                self.in_flight_op
                            ),
                        ));
                    }
                    if self.last_reported_options.as_deref() == Some(options.as_slice()) {
                        return Err(Violation::new(
                            step_index,
                            format!(
                                "redundant unchanged unsolicited ModelOptionsChanged emitted: {options:?}"
                            ),
                        ));
                    }
                    let prev = self.last_reported_options.as_deref().unwrap_or_default();
                    let blocked = self.deferred.iter().any(|c| match c.kind {
                        QueuedKind::SetModel(_) => true,
                        QueuedKind::SetFast(_) => {
                            let before = prev.iter().find(|o| o.option.id == "fast");
                            let after = options.iter().find(|o| o.option.id == "fast");
                            before != after
                        }
                        QueuedKind::SetUltracode(_) => {
                            let before = prev.iter().find(|o| o.option.id == "ultracode");
                            let after = options.iter().find(|o| o.option.id == "ultracode");
                            before != after
                        }
                        _ => false,
                    });
                    if blocked {
                        return Err(Violation::new(
                            step_index,
                            format!(
                                "unsolicited ModelOptionsChanged bypassed deferred settings command: deferred={:?}, options={options:?}",
                                self.deferred
                            ),
                        ));
                    }
                }
                self.last_reported_options = Some(options.clone());
            }
            EventKind::SessionSwitched { cause, .. }
                if !matches!(cause, SwitchCause::FreshSession) =>
            {
                return Err(Violation::new(
                    step_index,
                    format!("unexpected SessionSwitched cause: {cause:?}"),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn check_post_step_invariants(
        &mut self,
        step: Step,
        step_index: Option<usize>,
        unread_before_unstarted_error: &[u8],
    ) -> Result<(), Violation> {
        // 1. `adapter.held_commands()` must match our expected deferred + held commands in exact
        //    chronological order.
        let expected_held: Vec<CommandId> = self
            .deferred
            .iter()
            .chain(self.held_for_rewind.iter())
            .map(|c| c.cmd_id.clone())
            .collect();
        let actual_held = self.adapter.held_commands();
        if actual_held != expected_held {
            return Err(Violation::new(
                step_index,
                format!(
                    "held_commands mismatch after {step:?}:\n  expected: {expected_held:?}\n  actual:   {actual_held:?}"
                ),
            ));
        }

        // 2. Interrupt liveness and Steer barrier invariant:
        //    Whenever a Turn is in progress, startup is done, no settings op is in flight, and
        //    no rewind exit is requested, NO `Interrupt` or `Steer` may sit ahead of the first
        //    `Prompt | Compact | FreshSession` barrier in `deferred_commands`!
        if self.turn_in_progress()
            && self.startup_done
            && (self.in_flight_op.is_none() || self.held_request.is_some())
            && !self.exit_requested
            && !self.needs_rewind_restart()
        {
            for cmd in &self.deferred {
                if cmd.kind.is_barrier() {
                    break;
                }
                if matches!(cmd.kind, QueuedKind::Interrupt | QueuedKind::Steer(_)) {
                    return Err(Violation::new(
                        step_index,
                        format!(
                            "{:?} ({:?}) is trapped behind deferred Turn-end settings while Turn is in progress (step={step:?}, deferred={:?})",
                            cmd.kind, cmd.cmd_id, self.deferred
                        ),
                    ));
                }
            }
        }

        if !self.turn_in_progress() && self.held_request.is_some() {
            return Err(Violation::new(
                step_index,
                format!(
                    "held {:?} was not written once idle after {step:?}",
                    self.held_request
                ),
            ));
        }

        // 3. When idle with startup done, no settings in flight, and no exit requested, deferred
        //    commands must have drained completely!
        if !self.turn_in_progress()
            && self.startup_done
            && self.in_flight_op.is_none()
            && !self.exit_requested
            && !self.needs_rewind_restart()
            && !self.deferred.is_empty()
        {
            return Err(Violation::new(
                step_index,
                format!(
                    "deferred_commands failed to drain while idle after {step:?}: {:?}",
                    self.deferred
                ),
            ));
        }

        // 4. Unread queued steers must NEVER be wiped by an unrelated `num_turns: 0` error or
        //    wake-up failure! Verify directly through the public `WithdrawSteer` seam on a clone.
        for &slot in unread_before_unstarted_error {
            let record = &self.msgs[&slot];
            if record.phase != MsgPhase::PendingUnread {
                continue;
            }
            let expected_uuid = record.uuid.as_ref().unwrap();
            let mut probe = self.adapter.clone();
            probe.handle_command(Command::new(
                CommandId::new("probe-unread-alive"),
                CommandBody::WithdrawSteer {
                    steer: record.cmd_id.clone(),
                },
            ));
            let probe_outputs = probe.drain_outputs();
            let wrote_cancel = probe_outputs.iter().any(|out| {
                let AdapterOutput::WriteBytes(write) = out else {
                    return false;
                };
                serde_json::from_slice::<Value>(&write.bytes).is_ok_and(|v| {
                    v["request"]["subtype"] == "cancel_async_message"
                        && v["request"]["message_uuid"] == json!(expected_uuid)
                })
            });
            if !wrote_cancel {
                return Err(Violation::new(
                    step_index,
                    format!(
                        "unread steer slot {slot} ({:?}) was wiped by {step:?}! WithdrawSteer probe outputs: {probe_outputs:?}",
                        record.cmd_id
                    ),
                ));
            }
        }

        // 5. Stale `fast_disabled_reason` check: whenever idle, startup done, no settings in
        //    flight, and no deferred SetModel/SetFast, the last reported `ModelOptionsChanged`
        //    must match expected current options (including `held_back: None` after `off` with no
        //    reason!).
        let options_should_be_synced = self.startup_done
            && self.in_flight_op.is_none()
            && !self.deferred.iter().any(|c| {
                matches!(
                    c.kind,
                    QueuedKind::SetModel(_) | QueuedKind::SetFast(_) | QueuedKind::SetUltracode(_)
                )
            });
        if options_should_be_synced {
            let expected = self.expected_current_options();
            if self.last_reported_options.as_ref() != Some(&expected) {
                return Err(Violation::new(
                    step_index,
                    format!(
                        "reported ModelOptionsChanged out of sync after {step:?}:\n  expected: {expected:?}\n  actual:   {:?}",
                        self.last_reported_options
                    ),
                ));
            }
        }

        Ok(())
    }

    /// Deterministically drains all remaining startup requests, active Turns, wake-ups, pending
    /// prompts, and in-flight settings requests, then runs public-seam idle probes.
    fn drain_and_verify(&mut self) -> Result<(), Violation> {
        let mut guard = 0usize;
        while guard < 128 {
            guard += 1;
            if !self.startup_init_answered {
                self.apply_step(Step::AnswerStartupInit, None)?;
                continue;
            }
            if !self.startup_settings_answered {
                self.apply_step(Step::AnswerStartupSettings, None)?;
                continue;
            }
            if self.pending_settings_req.is_some() {
                self.apply_step(Step::AnswerSettings(SettingsReply::Ok), None)?;
                continue;
            }
            if !self.pending_interrupt_reqs.is_empty() {
                self.apply_step(Step::AnswerInterrupt, None)?;
                continue;
            }
            if let Some(&slot) = self
                .pending_cancel_reqs
                .iter()
                .find(|(_, reqs)| !reqs.is_empty())
                .map(|(slot, _)| slot)
            {
                self.apply_step(Step::AnswerCancel(slot, CancelReply::NotCancelled), None)?;
                continue;
            }
            if let Some(clear_slot) = self.clearing_msg {
                if !self.turn_initialized {
                    self.apply_step(
                        Step::Init {
                            uuids: InitUuids::Empty,
                            fast: InitFast::Omit,
                            new_session: true,
                        },
                        None,
                    )?;
                } else if self.msgs[&clear_slot].is_pending_in_adapter() {
                    self.apply_step(
                        Step::UserEcho {
                            msg: clear_slot,
                            joined: false,
                        },
                        None,
                    )?;
                } else {
                    self.apply_step(
                        Step::Result(ResultKind::ClearDone { is_error: false }),
                        None,
                    )?;
                }
                continue;
            }
            if self.turn_active || self.turn_initialized {
                // Finish any echoed/read Turn cleanly.
                let next_read = self
                    .msgs
                    .values()
                    .find(|m| m.phase == MsgPhase::PendingRead)
                    .map(|m| m.slot);
                if let Some(slot) = next_read {
                    self.apply_step(
                        Step::UserEcho {
                            msg: slot,
                            joined: false,
                        },
                        None,
                    )?;
                    continue;
                }
                self.apply_step(
                    Step::Result(ResultKind::Success {
                        uuids: ResultUuids::None,
                        fast: InitFast::Omit,
                    }),
                    None,
                )?;
                continue;
            }
            if let Some(&wake) = self.wake_ups.first() {
                self.apply_step(Step::Wakeup(wake, WakeupEvent::Cancelled), None)?;
                continue;
            }
            if let Some(slot) = self
                .msgs
                .values()
                .find(|m| m.is_pending_in_adapter())
                .map(|m| m.slot)
            {
                if self.fresh_prompts.contains(&slot) {
                    self.apply_step(Step::ConversationReset(slot), None)?;
                } else {
                    self.apply_step(
                        Step::UserEcho {
                            msg: slot,
                            joined: false,
                        },
                        None,
                    )?;
                }
                continue;
            }
            break;
        }
        if guard >= 128 {
            return Err(Violation::new(None, "drain loop did not terminate"));
        }

        // Verify post-drain state.
        if self.needs_rewind_restart() {
            if !self.adapter.exit_requested() {
                return Err(Violation::new(
                    None,
                    "staged Rewind did not request exit once drained",
                ));
            }
            return Ok(());
        }

        if self.adapter.exit_requested() {
            return Err(Violation::new(
                None,
                "unexpected exit_requested after drain without Rewind",
            ));
        }
        if !self.adapter.held_commands().is_empty() {
            return Err(Violation::new(
                None,
                format!(
                    "deferred_commands did not drain completely: {:?}",
                    self.adapter.held_commands()
                ),
            ));
        }

        // Public-seam idle probes (confirming `turn_in_progress() == false` and ZERO settled
        // prompts wedged in `pending_prompts`!).
        // Probe A: `SetModelOption("fast", false)` must write immediately, never defer.
        let mut fast_probe = self.adapter.clone();
        fast_probe.handle_command(Command::new(
            CommandId::new("probe-idle-fast"),
            CommandBody::SetModelOption {
                option: "fast".to_owned(),
                value: ModelOptionValue::Switch(false),
            },
        ));
        let fast_probe_out = fast_probe.drain_outputs();
        let wrote_fast_off = fast_probe_out.iter().any(|out| {
            let AdapterOutput::WriteBytes(write) = out else {
                return false;
            };
            serde_json::from_slice::<Value>(&write.bytes).is_ok_and(|v| {
                v["request"]["subtype"] == "apply_flag_settings"
                    && v["request"]["settings"]["fastMode"] == json!(false)
            })
        });
        if !wrote_fast_off || !fast_probe.held_commands().is_empty() {
            return Err(Violation::new(
                None,
                format!(
                    "adapter stayed wedged after drain: SetFast(false) probe did not flush immediately (outputs={fast_probe_out:?}, held={:?})",
                    fast_probe.held_commands()
                ),
            ));
        }

        // Probe B: `RewindTo` must emit `RequestExit` immediately.
        let mut rewind_probe = self.adapter.clone();
        rewind_probe.handle_command(Command::new(
            CommandId::new("probe-idle-rewind"),
            CommandBody::RewindTo {
                anchor: Anchor::claude_uuid("00000000-0000-4000-8000-0000000000bb"),
            },
        ));
        let rewind_probe_out = rewind_probe.drain_outputs();
        if !rewind_probe.exit_requested()
            || !rewind_probe_out
                .iter()
                .any(|o| matches!(o, AdapterOutput::RequestExit(e) if !e.force))
        {
            return Err(Violation::new(
                None,
                format!(
                    "adapter stayed wedged after drain: RewindTo probe did not emit RequestExit (outputs={rewind_probe_out:?})"
                ),
            ));
        }

        // Probe C: `WithdrawSteer` for every message sent in the history must immediately report
        // `AlreadyRead` with zero stdin writes (no settled prompt stuck unread in `pending_prompts`).
        for msg in self.msgs.values() {
            let mut withdraw_probe = self.adapter.clone();
            withdraw_probe.handle_command(Command::new(
                CommandId::new("probe-settled-withdraw"),
                CommandBody::WithdrawSteer {
                    steer: msg.cmd_id.clone(),
                },
            ));
            let out = withdraw_probe.drain_outputs();
            let expected = vec![AdapterOutput::event(Event::new(
                EventKind::SteerWithdrawalFinished {
                    steer: msg.cmd_id.clone(),
                    outcome: WithdrawalOutcome::AlreadyRead,
                },
            ))];
            if out != expected {
                return Err(Violation::new(
                    None,
                    format!(
                        "settled message slot {} ({:?}) remained wedged in pending_prompts: WithdrawSteer probe produced {out:?}",
                        msg.slot, msg.cmd_id
                    ),
                ));
            }
        }

        // Final ModelOptionsChanged matches expected state.
        let expected_opts = self.expected_current_options();
        if self.last_reported_options.as_ref() != Some(&expected_opts) {
            return Err(Violation::new(
                None,
                format!(
                    "final reported options mismatch:\n  expected: {expected_opts:?}\n  actual:   {:?}",
                    self.last_reported_options
                ),
            ));
        }

        Ok(())
    }
}

fn control_ok(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response,
        }
    })
}

fn control_err(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id,
            "error": error,
        }
    })
}

fn refresh_fast_response(
    request_id: &str,
    mode: FastMode,
    reason: Option<DisabledReason>,
) -> Value {
    let mut resp = json!({
        "models": wire_models(),
        "fast_mode_state": mode.wire(),
    });
    if let Some(reason) = reason {
        resp["fast_mode_disabled_reason"] = json!(reason.wire());
    }
    control_ok(request_id, resp)
}

// ---------------------------------------------------------------------------
// Runner, Restart Equivalence, and Delta Minimizer
// ---------------------------------------------------------------------------

type StepTrace = Vec<(Vec<AdapterOutput>, Vec<CommandId>)>;

fn run_history(
    cfg: InitConfig,
    steps: &[Step],
    restart_every_step: bool,
) -> Result<(Coverage, StepTrace), Violation> {
    let mut driver = OrderDriver::new(cfg);
    let mut trace = Vec::with_capacity(steps.len());
    for (idx, &step) in steps.iter().enumerate() {
        let outputs = driver.apply_step(step, Some(idx))?;
        if restart_every_step && step != Step::Restart {
            driver.do_restart(Some(idx))?;
        }
        trace.push((outputs, driver.adapter.held_commands()));
    }
    driver.drain_and_verify()?;
    Ok((driver.coverage, trace))
}

/// Runs `steps` only if every step is valid (`allows`), returning `None` for invalid shrink
/// candidates and `Some(Result<StepTrace, Violation>)` for valid ones.
fn try_run_valid_history(
    cfg: InitConfig,
    steps: &[Step],
    restart_every_step: bool,
) -> Option<Result<StepTrace, Violation>> {
    let mut driver = OrderDriver::new(cfg);
    let mut trace = Vec::with_capacity(steps.len());
    for (idx, &step) in steps.iter().enumerate() {
        if !driver.allows(step) {
            return None;
        }
        let outputs = match driver.apply_step(step, Some(idx)) {
            Ok(outputs) => outputs,
            Err(v) => return Some(Err(v)),
        };
        if restart_every_step
            && step != Step::Restart
            && let Err(v) = driver.do_restart(Some(idx))
        {
            return Some(Err(v));
        }
        trace.push((outputs, driver.adapter.held_commands()));
    }
    match driver.drain_and_verify() {
        Ok(()) => Some(Ok(trace)),
        Err(v) => Some(Err(v)),
    }
}

/// Checks whether a candidate shortened step sequence is valid (`allows` every step) and still
/// reproduces a violation (distinct from an invalid-step error).
fn reproduces_failure(
    cfg: InitConfig,
    steps: &[Step],
    restart_every_step: bool,
) -> Option<Violation> {
    try_run_valid_history(cfg, steps, restart_every_step).and_then(Result::err)
}

/// Checks whether a candidate shortened step sequence is valid and produces different outputs
/// between uninterrupted and restart-every-step execution (or fails on restart-every-step).
fn reproduces_restart_divergence(cfg: InitConfig, steps: &[Step]) -> Option<Violation> {
    let uninterrupted = try_run_valid_history(cfg, steps, false)?.ok()?;
    match run_history(cfg, steps, true) {
        Err(v) => Some(v),
        Ok((_, restarted)) if restarted != uninterrupted => Some(Violation::new(
            None,
            "uninterrupted vs restart-every-step outputs diverged",
        )),
        Ok(_) => None,
    }
}

/// Delta-shrinks `steps` to a minimal failing step sequence satisfying `check`.
fn minimize_by(
    steps: &[Step],
    check: impl Fn(&[Step]) -> Option<Violation>,
) -> (Vec<Step>, Violation) {
    let mut current = steps.to_vec();
    let mut last_violation = check(&current).expect("input must fail");

    // 1. Try shorter prefixes first.
    for len in 1..current.len() {
        if let Some(v) = check(&current[..len]) {
            current.truncate(len);
            last_violation = v;
            break;
        }
    }

    // 2. Iteratively delete chunks, single steps, and correlated message slots.
    let mut changed = true;
    while changed {
        changed = false;
        let mut chunk = current.len() / 2;
        while chunk >= 1 {
            let mut i = 0;
            while i + chunk <= current.len() {
                let mut candidate = Vec::with_capacity(current.len() - chunk);
                candidate.extend_from_slice(&current[..i]);
                candidate.extend_from_slice(&current[i + chunk..]);
                if let Some(v) = check(&candidate) {
                    current = candidate;
                    last_violation = v;
                    changed = true;
                } else {
                    i += 1;
                }
            }
            chunk /= 2;
        }
        let mut slots = BTreeSet::new();
        for &step in &current {
            if let Some(s) = step_msg_slot(step) {
                slots.insert(s);
            }
        }
        for slot in slots {
            let candidate: Vec<Step> = current
                .iter()
                .copied()
                .filter(|&s| step_msg_slot(s) != Some(slot))
                .collect();
            if candidate.len() < current.len()
                && let Some(v) = check(&candidate)
            {
                current = candidate;
                last_violation = v;
                changed = true;
                break;
            }
        }
    }

    (current, last_violation)
}

fn step_msg_slot(step: Step) -> Option<u8> {
    match step {
        Step::Prompt(s)
        | Step::Steer(s)
        | Step::Compact(s)
        | Step::FreshSession(s)
        | Step::Withdraw(s)
        | Step::AnswerCancel(s, _)
        | Step::Lifecycle(s, _)
        | Step::ConversationReset(s)
        | Step::UserEcho { msg: s, .. }
        | Step::Result(
            ResultKind::Success {
                uuids: ResultUuids::Single(s),
                ..
            }
            | ResultKind::Interrupted {
                uuids: ResultUuids::Single(s),
            }
            | ResultKind::Error {
                uuids: ResultUuids::Single(s),
                ..
            }
            | ResultKind::UnstartedError {
                uuids: ResultUuids::Single(s),
                ..
            },
        ) => Some(s),
        _ => None,
    }
}

fn fmt_fast_spec(spec: FastSpec) -> String {
    match spec {
        FastSpec::Off => "FastSpec::Off".to_owned(),
        FastSpec::On => "FastSpec::On".to_owned(),
        FastSpec::Cooldown => "FastSpec::Cooldown".to_owned(),
        FastSpec::OffReason(r) => format!("FastSpec::OffReason(DisabledReason::{r:?})"),
    }
}

fn fmt_init_fast(fast: InitFast) -> String {
    match fast {
        InitFast::Omit => "InitFast::Omit".to_owned(),
        InitFast::Set(spec) => format!("InitFast::Set({})", fmt_fast_spec(spec)),
    }
}

fn fmt_result_uuids(uuids: ResultUuids) -> String {
    match uuids {
        ResultUuids::None => "ResultUuids::None".to_owned(),
        ResultUuids::Single(s) => format!("ResultUuids::Single({s})"),
        ResultUuids::ReadPrompts => "ResultUuids::ReadPrompts".to_owned(),
    }
}

fn fmt_init_config(cfg: InitConfig) -> String {
    format!(
        "InitConfig {{ model: ModelKind::{:?}, fast: {}, ultracode: {}, start_ready: {} }}",
        cfg.model,
        fmt_fast_spec(cfg.fast),
        cfg.ultracode,
        cfg.start_ready,
    )
}

fn fmt_step(step: Step) -> String {
    match step {
        Step::AnswerStartupInit => "Step::AnswerStartupInit".to_owned(),
        Step::AnswerStartupSettings => "Step::AnswerStartupSettings".to_owned(),
        Step::Prompt(s) => format!("Step::Prompt({s})"),
        Step::Steer(s) => format!("Step::Steer({s})"),
        Step::Compact(s) => format!("Step::Compact({s})"),
        Step::FreshSession(s) => format!("Step::FreshSession({s})"),
        Step::Interrupt => "Step::Interrupt".to_owned(),
        Step::Withdraw(s) => format!("Step::Withdraw({s})"),
        Step::SetModel(m) => format!("Step::SetModel(ModelKind::{m:?})"),
        Step::SetEffort(e) => format!("Step::SetEffort(Effort::{e:?})"),
        Step::SetFast(on) => format!("Step::SetFast({on})"),
        Step::SetUltracode(on) => format!("Step::SetUltracode({on})"),
        Step::Rewind => "Step::Rewind".to_owned(),
        Step::AnswerSettings(SettingsReply::Ok) => {
            "Step::AnswerSettings(SettingsReply::Ok)".to_owned()
        }
        Step::AnswerSettings(SettingsReply::Refused) => {
            "Step::AnswerSettings(SettingsReply::Refused)".to_owned()
        }
        Step::AnswerSettings(SettingsReply::RefreshFast(spec)) => {
            format!(
                "Step::AnswerSettings(SettingsReply::RefreshFast({}))",
                fmt_fast_spec(spec)
            )
        }
        Step::AnswerCancel(s, reply) => {
            format!("Step::AnswerCancel({s}, CancelReply::{reply:?})")
        }
        Step::AnswerInterrupt => "Step::AnswerInterrupt".to_owned(),
        Step::Lifecycle(s, lc) => format!("Step::Lifecycle({s}, MsgLifecycle::{lc:?})"),
        Step::Wakeup(s, ev) => format!("Step::Wakeup({s}, WakeupEvent::{ev:?})"),
        Step::Init {
            uuids,
            fast,
            new_session,
        } => format!(
            "Step::Init {{ uuids: InitUuids::{uuids:?}, fast: {}, new_session: {new_session} }}",
            fmt_init_fast(fast)
        ),
        Step::ApiRetry => "Step::ApiRetry".to_owned(),
        Step::FastOverageNotice => "Step::FastOverageNotice".to_owned(),
        Step::ConversationReset(s) => format!("Step::ConversationReset({s})"),
        Step::UserEcho { msg, joined } => {
            format!("Step::UserEcho {{ msg: {msg}, joined: {joined} }}")
        }
        Step::Result(ResultKind::Success { uuids, fast }) => format!(
            "Step::Result(ResultKind::Success {{ uuids: {}, fast: {} }})",
            fmt_result_uuids(uuids),
            fmt_init_fast(fast)
        ),
        Step::Result(ResultKind::Interrupted { uuids }) => format!(
            "Step::Result(ResultKind::Interrupted {{ uuids: {} }})",
            fmt_result_uuids(uuids)
        ),
        Step::Result(ResultKind::Error { uuids, fast }) => format!(
            "Step::Result(ResultKind::Error {{ uuids: {}, fast: {} }})",
            fmt_result_uuids(uuids),
            fmt_init_fast(fast)
        ),
        Step::Result(ResultKind::UnstartedError {
            uuids,
            fast,
            from_task,
        }) => format!(
            "Step::Result(ResultKind::UnstartedError {{ uuids: {}, fast: {}, from_task: {from_task} }})",
            fmt_result_uuids(uuids),
            fmt_init_fast(fast)
        ),
        Step::Result(ResultKind::EmptyTask) => "Step::Result(ResultKind::EmptyTask)".to_owned(),
        Step::Result(ResultKind::ClearDone { is_error }) => {
            format!("Step::Result(ResultKind::ClearDone {{ is_error: {is_error} }})")
        }
        Step::Restart => "Step::Restart".to_owned(),
    }
}

fn format_repro(cfg: InitConfig, steps: &[Step], violation: &Violation, fn_name: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "ClaudeAdapter invariant violation: {}",
        violation.message
    );
    if let Some(idx) = violation.step_index {
        let _ = writeln!(
            out,
            "Failed at step #{idx}: {}",
            steps.get(idx).map_or_else(String::new, |&s| fmt_step(s))
        );
    } else if let Some(site) = &violation.panic_site {
        let _ = writeln!(out, "Panicked at {site}");
    } else {
        let _ = writeln!(out, "Failed during drain / idle verification");
    }
    let _ = writeln!(out, "\nPasteable regression test:");
    let _ = writeln!(out, "{fn_name}(");
    let _ = writeln!(out, "    {},", fmt_init_config(cfg));
    let _ = writeln!(out, "    &[");
    for &step in steps {
        let _ = writeln!(out, "        {},", fmt_step(step));
    }
    let _ = writeln!(out, "    ],");
    let _ = writeln!(out, ");");
    out
}

fn run_or_minimize_panic(
    cfg: InitConfig,
    steps: &[Step],
    restart_every_step: bool,
    fn_name: &str,
) -> (Coverage, StepTrace) {
    match run_history(cfg, steps, restart_every_step) {
        Ok(res) => res,
        Err(orig) => {
            if reproduces_failure(cfg, steps, restart_every_step).is_some() {
                let (min_steps, min_violation) = minimize_by(steps, |cand| {
                    reproduces_failure(cfg, cand, restart_every_step)
                });
                panic!("{}", format_repro(cfg, &min_steps, &min_violation, fn_name));
            }
            panic!("{}", format_repro(cfg, steps, &orig, fn_name));
        }
    }
}

/// Runs a single history, shrinking and printing a pasteable `play(...)` call on failure.
fn play(cfg: InitConfig, steps: &[Step]) -> Coverage {
    run_or_minimize_panic(cfg, steps, false, "play").0
}

/// Runs a single history both uninterrupted and with `save_state`/`restore_state` after every
/// step, asserting bit-for-bit identical outputs and `held_commands`.
fn play_with_restart_equivalence(cfg: InitConfig, steps: &[Step]) -> Coverage {
    let (cov, uninterrupted) = run_or_minimize_panic(cfg, steps, false, "play");
    match run_history(cfg, steps, true) {
        Ok((_, restarted)) if restarted == uninterrupted => cov,
        Err(_) | Ok(_) => {
            let (min_steps, min_violation) =
                minimize_by(steps, |cand| reproduces_restart_divergence(cfg, cand));
            panic!(
                "{}",
                format_repro(
                    cfg,
                    &min_steps,
                    &min_violation,
                    "play_with_restart_equivalence"
                )
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Enumerated & Seeded Generators
// ---------------------------------------------------------------------------

fn enumerated_deferral_cases() -> Vec<(InitConfig, Vec<Step>)> {
    use Step::*;
    let mut cases = Vec::new();

    // 1. Startup gating: both `initialize -> get_settings` and `get_settings -> initialize`
    //    orders with queued command sequences including `[Prompt, SetFast, Interrupt]`,
    //    `[SetModel, Prompt, Steer]`, `[SetFast, SetUltracode, Steer]`, `[Compact, SetFast]`,
    //    and `[FreshSession, SetModel]`.
    let startup_orders = [
        [AnswerStartupInit, AnswerStartupSettings],
        [AnswerStartupSettings, AnswerStartupInit],
    ];
    let startup_queues: &[&[Step]] = &[
        &[Prompt(0), SetFast(false), Interrupt],
        &[SetFast(false), Prompt(0), Interrupt],
        &[Prompt(0), SetModel(ModelKind::FableFast), Interrupt],
        &[SetModel(ModelKind::FableFast), Prompt(0), Steer(1)],
        &[Prompt(0), SetModel(ModelKind::FableFast), Steer(1)],
        &[
            Prompt(0),
            SetModel(ModelKind::FableFast),
            Compact(1),
            Steer(2),
        ],
        &[
            Prompt(0),
            SetModel(ModelKind::FableFast),
            FreshSession(1),
            Steer(2),
        ],
        &[SetUltracode(true), Prompt(0), SetFast(false)],
        &[Prompt(0), Withdraw(0), SetFast(false)],
        &[Prompt(0), Rewind, Steer(1)],
    ];
    for model in [ModelKind::OpusFast, ModelKind::HaikuPlain] {
        for fast in [FastSpec::On, FastSpec::Off] {
            for order in startup_orders {
                for queue in startup_queues {
                    let mut steps = Vec::new();
                    steps.extend_from_slice(queue);
                    steps.push(Restart);
                    steps.push(order[0]);
                    steps.push(Restart);
                    steps.push(order[1]);
                    cases.push((
                        InitConfig {
                            model,
                            fast,
                            ultracode: false,
                            start_ready: false,
                        },
                        steps,
                    ));
                }
            }
        }
    }

    // 2. Queued behind an idle in-flight `SetEffort`, plus withdrawing a deferred `Prompt`
    //    barrier AFTER `SetEffort` flushes `Prompt(0)` so a trailing `Interrupt` or `Steer`
    //    behind a Turn-end settings command unblocks immediately.
    let behind_effort_idle: &[&[Step]] = &[
        &[Prompt(0), SetFast(false), Interrupt],
        &[
            Prompt(0),
            SetFast(false),
            SetEffort(Effort::Medium),
            Interrupt,
        ],
        &[Prompt(0), SetModel(ModelKind::FableFast), Steer(1)],
        &[
            Prompt(0),
            SetModel(ModelKind::FableFast),
            Prompt(1),
            Steer(2),
        ],
        &[Prompt(0), SetFast(false), Prompt(1), Interrupt, Withdraw(1)],
        &[
            Prompt(0),
            SetModel(ModelKind::FableFast),
            Prompt(1),
            Steer(2),
            Withdraw(1),
        ],
    ];
    for queue in behind_effort_idle {
        let mut steps = vec![SetEffort(Effort::Low)];
        steps.extend_from_slice(queue);
        steps.push(Restart);
        steps.push(AnswerSettings(SettingsReply::Ok));
        steps.push(AnswerSettings(SettingsReply::Ok));
        cases.push((InitConfig::ready(ModelKind::OpusFast, FastSpec::On), steps));
    }

    // Withdrawing deferred barrier `Prompt(1)` AFTER `SetEffort` has flushed `Prompt(0)` must
    // immediately flush trailing `Interrupt` / `Steer` behind deferred Turn-end settings.
    cases.push((
        InitConfig::ready(ModelKind::OpusFast, FastSpec::On),
        vec![
            SetEffort(Effort::Low),
            Prompt(0),
            SetFast(false),
            Prompt(1),
            Interrupt,
            AnswerSettings(SettingsReply::Ok),
            AnswerSettings(SettingsReply::Ok),
            Restart,
            Withdraw(1),
        ],
    ));
    for fast in [FastSpec::On, FastSpec::Cooldown] {
        cases.push((
            InitConfig::ready(ModelKind::FableFast, fast),
            vec![
                Prompt(0),
                SetModel(ModelKind::HaikuPlain),
                Prompt(1),
                Steer(2),
                Restart,
                Withdraw(1),
            ],
        ));
    }

    // Staged Rewind during startup or while settings are in flight must not flush deferred
    // `Interrupt` or reorder `held_commands` when settings finish.
    cases.push((
        InitConfig {
            model: ModelKind::HaikuPlain,
            fast: FastSpec::Off,
            ultracode: false,
            start_ready: false,
        },
        vec![Prompt(0), Interrupt, Rewind, Restart],
    ));
    cases.push((
        InitConfig {
            model: ModelKind::FableFast,
            fast: FastSpec::On,
            ultracode: false,
            start_ready: false,
        },
        vec![
            SetModel(ModelKind::OpusFast),
            Rewind,
            AnswerStartupInit,
            AnswerStartupSettings,
            Restart,
            Init {
                uuids: InitUuids::Empty,
                fast: InitFast::Set(FastSpec::OffReason(DisabledReason::Preference)),
                new_session: false,
            },
        ],
    ));
    cases.push((
        InitConfig {
            model: ModelKind::FableFast,
            fast: FastSpec::Off,
            ultracode: false,
            start_ready: false,
        },
        vec![
            AnswerStartupSettings,
            SetUltracode(true),
            AnswerStartupInit,
            SetFast(true),
            Steer(0),
            Rewind,
            SetEffort(Effort::Medium),
            Wakeup(0, WakeupEvent::Started),
            ApiRetry,
        ],
    ));

    // 3. Mid-Turn barrier matrix across fast states (On, Cooldown, OffReason, Off) and barriers
    //    (none, Prompt, Compact, FreshSession), both arriving directly (pre-echo and post-echo)
    //    and queued behind an in-flight mid-Turn `SetEffort` or `SetUltracode`.
    for fast in [
        FastSpec::On,
        FastSpec::Cooldown,
        FastSpec::OffReason(DisabledReason::Preference),
        FastSpec::Off,
    ] {
        for barrier in [
            None,
            Some(Prompt(1)),
            Some(Compact(1)),
            Some(FreshSession(1)),
        ] {
            // Direct mid-Turn (after echo) and pre-echo (before echo).
            for pre_echo in [false, true] {
                let mut steps = vec![Prompt(0)];
                if !pre_echo {
                    steps.push(UserEcho {
                        msg: 0,
                        joined: false,
                    });
                }
                steps.push(SetModel(ModelKind::FableFast));
                if let Some(b) = barrier {
                    steps.push(b);
                }
                steps.push(Steer(2));
                steps.push(Interrupt);
                steps.push(Restart);
                cases.push((InitConfig::ready(ModelKind::OpusFast, fast), steps));
            }
            // Mid-Turn queued behind an in-flight `SetEffort` or `SetUltracode`.
            for in_flight in [SetEffort(Effort::Low), SetUltracode(true)] {
                let mut steps = vec![
                    Prompt(0),
                    UserEcho {
                        msg: 0,
                        joined: false,
                    },
                    in_flight,
                    SetModel(ModelKind::FableFast),
                ];
                if let Some(b) = barrier {
                    steps.push(b);
                }
                steps.push(Steer(2));
                steps.push(Interrupt);
                steps.push(Restart);
                steps.push(AnswerSettings(SettingsReply::Ok));
                steps.push(AnswerSettings(SettingsReply::Ok));
                cases.push((InitConfig::ready(ModelKind::OpusFast, fast), steps));
            }
        }
    }

    // 4. Pre-echo fast-off SetModel switching to a fast-capable model skips RefreshFastMode.
    for pre_echo_phase in [0u8, 1, 2] {
        let mut steps = vec![Prompt(0)];
        if pre_echo_phase == 1 {
            steps.push(Lifecycle(0, MsgLifecycle::Started));
        } else if pre_echo_phase == 2 {
            steps.push(Lifecycle(0, MsgLifecycle::Started));
            steps.push(Init {
                uuids: InitUuids::ReadPrompts,
                fast: InitFast::Omit,
                new_session: false,
            });
        }
        steps.extend_from_slice(&[
            SetModel(ModelKind::OpusFast),
            AnswerSettings(SettingsReply::Ok), // apply_flag_settings
            AnswerSettings(SettingsReply::Ok), // get_settings
            Restart,
            AnswerSettings(SettingsReply::Ok), // list_models (must NOT emit initialize!)
        ]);
        cases.push((
            InitConfig::ready(ModelKind::HaikuPlain, FastSpec::Off),
            steps,
        ));
    }

    // 5. Out-of-credits notification (`fast-mode-overage-rejected`) makes SetModel wait for
    //    Turn end even if `fast_mode_state` is `off`, and `SetFast(false)` clears it.
    cases.push((
        InitConfig::ready(ModelKind::OpusFast, FastSpec::On),
        vec![
            Prompt(0),
            UserEcho {
                msg: 0,
                joined: false,
            },
            FastOverageNotice,
            SetModel(ModelKind::FableFast),
            SetFast(false),
            Restart,
            Result(ResultKind::Success {
                uuids: ResultUuids::None,
                fast: InitFast::Set(FastSpec::Off),
            }),
        ],
    ));

    // 6. Ultracode clearing across OpusFast -> FableFast switch mid-Turn and between Turns.
    for mid_turn in [false, true] {
        let mut steps = Vec::new();
        if mid_turn {
            steps.push(Prompt(0));
            steps.push(UserEcho {
                msg: 0,
                joined: false,
            });
        }
        steps.extend_from_slice(&[
            SetModel(ModelKind::FableFast),
            Steer(1),
            SetEffort(Effort::Low),
            Restart,
        ]);
        cases.push((
            InitConfig {
                model: ModelKind::OpusFast,
                fast: FastSpec::Off,
                ultracode: true,
                start_ready: true,
            },
            steps,
        ));
    }

    cases
}

fn enumerated_lifecycle_and_turn_prompts_cases() -> Vec<(InitConfig, Vec<Step>)> {
    use Step::*;
    let mut cases = Vec::new();
    let cfg = InitConfig::ready(ModelKind::OpusFast, FastSpec::On);

    // 1. Prompt(0) un-echoed terminal paths + unread Steer(1) + deferred SetModel/SetFast/Rewind.
    for deferred_cmd in [SetModel(ModelKind::FableFast), SetFast(false), Rewind] {
        // 1a. `started` -> `init(ReadPrompts | Omitted)` -> `api_retry` -> `UnstartedError` / `Error`
        for init_uuids in [InitUuids::ReadPrompts, InitUuids::Omitted] {
            for with_api_retry in [false, true] {
                for terminal_order in [0u8, 1, 2] {
                    // 0 = no lifecycle before result; 1 = cancelled before result; 2 = completed before result
                    let mut steps = vec![
                        Prompt(0),
                        Lifecycle(0, MsgLifecycle::Started),
                        Init {
                            uuids: init_uuids,
                            fast: InitFast::Omit,
                            new_session: false,
                        },
                    ];
                    if with_api_retry {
                        steps.push(ApiRetry);
                    }
                    steps.push(Steer(1));
                    steps.push(deferred_cmd);
                    steps.push(Restart);
                    if terminal_order == 1 {
                        steps.push(Lifecycle(0, MsgLifecycle::Cancelled));
                        steps.push(Restart);
                    } else if terminal_order == 2 {
                        steps.push(Lifecycle(0, MsgLifecycle::Completed));
                        steps.push(Restart);
                    }
                    steps.push(Result(ResultKind::UnstartedError {
                        uuids: ResultUuids::None,
                        fast: InitFast::Omit,
                        from_task: false,
                    }));
                    cases.push((cfg, steps));
                }
            }
        }

        // 1b. `started` -> `api_retry` (NO `init`!) -> `cancelled`/`completed` before & after `UnstartedError`
        for lc in [MsgLifecycle::Cancelled, MsgLifecycle::Completed] {
            for before_result in [true, false] {
                let mut steps = vec![
                    Prompt(0),
                    Lifecycle(0, MsgLifecycle::Started),
                    ApiRetry,
                    Steer(1),
                    deferred_cmd,
                    Restart,
                ];
                if before_result {
                    steps.push(Lifecycle(0, lc));
                    steps.push(Result(ResultKind::UnstartedError {
                        uuids: ResultUuids::None,
                        fast: InitFast::Omit,
                        from_task: false,
                    }));
                } else {
                    steps.push(Result(ResultKind::UnstartedError {
                        uuids: ResultUuids::None,
                        fast: InitFast::Omit,
                        from_task: false,
                    }));
                    steps.push(Lifecycle(0, lc));
                }
                cases.push((cfg, steps));
            }
        }

        // 1c. `started` -> `cancelled`/`completed` WITHOUT `init` or `result`, both sole prompt and
        //     with unread `Steer(1)` followed by `Steer(1)`'s own `UnstartedError`!
        for lc in [MsgLifecycle::Cancelled, MsgLifecycle::Completed] {
            // Sole prompt
            cases.push((
                cfg,
                vec![
                    Prompt(0),
                    Lifecycle(0, MsgLifecycle::Started),
                    deferred_cmd,
                    Restart,
                    Lifecycle(0, lc),
                ],
            ));
            // With unread Steer(1) -> then UnstartedError for Steer(1)
            cases.push((
                cfg,
                vec![
                    Prompt(0),
                    Lifecycle(0, MsgLifecycle::Started),
                    Steer(1),
                    deferred_cmd,
                    Restart,
                    Lifecycle(0, lc),
                    Restart,
                    Result(ResultKind::UnstartedError {
                        uuids: ResultUuids::None,
                        fast: InitFast::Omit,
                        from_task: false,
                    }),
                ],
            ));
        }

        // 1d. `started` -> `init(ReadPrompts)` -> `api_retry` -> `Error(num_turns: 1)` with and
        //     without `user_message_uuid` + `cancelled` after result.
        for res_uuids in [
            ResultUuids::None,
            ResultUuids::Single(0),
            ResultUuids::ReadPrompts,
        ] {
            cases.push((
                cfg,
                vec![
                    Prompt(0),
                    Lifecycle(0, MsgLifecycle::Started),
                    Init {
                        uuids: InitUuids::ReadPrompts,
                        fast: InitFast::Omit,
                        new_session: false,
                    },
                    ApiRetry,
                    Steer(1),
                    deferred_cmd,
                    Result(ResultKind::Error {
                        uuids: res_uuids,
                        fast: InitFast::Omit,
                    }),
                    Lifecycle(0, MsgLifecycle::Cancelled),
                ],
            ));
        }
        // 1e. `Prompt(1)` entering `pending_prompts` after `init([0])` + `0` `cancelled`/`completed`
        //     and before `0`'s `num_turns: 0` error `result` must survive intact.
        for lc in [MsgLifecycle::Cancelled, MsgLifecycle::Completed] {
            cases.push((
                cfg,
                vec![
                    Prompt(0),
                    Lifecycle(0, MsgLifecycle::Started),
                    Init {
                        uuids: InitUuids::ReadPrompts,
                        fast: InitFast::Omit,
                        new_session: false,
                    },
                    Lifecycle(0, lc),
                    Restart,
                    Prompt(1),
                    deferred_cmd,
                    Result(ResultKind::UnstartedError {
                        uuids: ResultUuids::None,
                        fast: InitFast::Omit,
                        from_task: false,
                    }),
                ],
            ));
        }
    }

    // 2. Background wake-up runs + unread steer survival (all R3-1 transitions!).
    // 2a. Wake-up -> init([]) -> api_retry -> UnstartedError (with unread steer)
    cases.push((
        cfg,
        vec![
            Wakeup(0, WakeupEvent::Started),
            Init {
                uuids: InitUuids::Empty,
                fast: InitFast::Omit,
                new_session: false,
            },
            ApiRetry,
            Restart,
            Steer(0),
            SetModel(ModelKind::FableFast),
            Result(ResultKind::UnstartedError {
                uuids: ResultUuids::None,
                fast: InitFast::Omit,
                from_task: false,
            }),
        ],
    ));
    // 2b. Wake-up -> init([]) -> wake-up completed/cancelled before UnstartedError (with unread steer)
    for ev in [WakeupEvent::Completed, WakeupEvent::Cancelled] {
        cases.push((
            cfg,
            vec![
                Wakeup(0, WakeupEvent::Started),
                Init {
                    uuids: InitUuids::Empty,
                    fast: InitFast::Omit,
                    new_session: false,
                },
                Steer(0),
                SetModel(ModelKind::FableFast),
                Restart,
                Wakeup(0, ev),
                Result(ResultKind::UnstartedError {
                    uuids: ResultUuids::None,
                    fast: InitFast::Omit,
                    from_task: false,
                }),
            ],
        ));
    }
    // 2c. Two overlapping wake-ups: wake-0 ends while wake-1 remains pending -> UnstartedError keeps unread steer!
    for ev in [WakeupEvent::Completed, WakeupEvent::Cancelled] {
        cases.push((
            cfg,
            vec![
                Wakeup(0, WakeupEvent::Started),
                Wakeup(1, WakeupEvent::Started),
                Wakeup(0, ev),
                Steer(0),
                SetModel(ModelKind::FableFast),
                Restart,
                ApiRetry,
                Result(ResultKind::UnstartedError {
                    uuids: ResultUuids::None,
                    fast: InitFast::Omit,
                    from_task: false,
                }),
            ],
        ));
    }
    // 2d. Sole wake-up cancelled BEFORE init resets NoMessages -> Unknown so later prompt clears on UnstartedError!
    cases.push((
        cfg,
        vec![
            Wakeup(0, WakeupEvent::Started),
            Wakeup(0, WakeupEvent::Cancelled),
            Restart,
            Prompt(0),
            SetModel(ModelKind::FableFast),
            Result(ResultKind::UnstartedError {
                uuids: ResultUuids::None,
                fast: InitFast::Omit,
                from_task: false,
            }),
        ],
    ));
    // 2e. Withdrawing an unrelated unread prompt while `!turn_active` after wake-up or bg `init([])`
    //     must keep `NoMessages` so a second unread prompt survives `api_retry -> UnstartedError`!
    for start_with_init in [false, true] {
        let mut steps = vec![Prompt(0)];
        if start_with_init {
            steps.push(Init {
                uuids: InitUuids::Empty,
                fast: InitFast::Omit,
                new_session: false,
            });
        } else {
            steps.push(Wakeup(0, WakeupEvent::Started));
        }
        steps.extend_from_slice(&[
            Withdraw(0),
            AnswerCancel(0, CancelReply::Cancelled),
            Prompt(1),
            SetModel(ModelKind::FableFast),
            Restart,
            ApiRetry,
            Result(ResultKind::UnstartedError {
                uuids: ResultUuids::None,
                fast: InitFast::Omit,
                from_task: false,
            }),
        ]);
        cases.push((cfg, steps));
    }
    // 2f. Empty task result (`num_turns: 0`, `origin: task-notification`) clears `turn_initialized`
    //     and flushes deferred Turn-end fast change.
    cases.push((
        cfg,
        vec![
            Init {
                uuids: InitUuids::Empty,
                fast: InitFast::Omit,
                new_session: false,
            },
            SetFast(false),
            Restart,
            Result(ResultKind::EmptyTask),
        ],
    ));
    // 2g. Message Turn (`Init(ReadPrompts)`) with a pending wake-up must NOT clear `wake_ups`
    //     (both directly on `Result(Error)` and via `Cancelled -> ApiRetry -> Result(Error)`),
    //     so a subsequent `Init(Omitted) -> UnstartedError` still treats the wake-up as pending.
    for via_api_retry in [false, true] {
        let mut steps = vec![
            Wakeup(0, WakeupEvent::Started),
            Prompt(0),
            Lifecycle(0, MsgLifecycle::Started),
            Init {
                uuids: InitUuids::ReadPrompts,
                fast: InitFast::Omit,
                new_session: false,
            },
        ];
        if via_api_retry {
            steps.push(Lifecycle(0, MsgLifecycle::Cancelled));
            steps.push(ApiRetry);
        }
        steps.extend_from_slice(&[
            Restart,
            Result(ResultKind::Error {
                uuids: ResultUuids::None,
                fast: InitFast::Omit,
            }),
            Prompt(1),
            Lifecycle(1, MsgLifecycle::Started),
            Init {
                uuids: InitUuids::Omitted,
                fast: InitFast::Omit,
                new_session: false,
            },
            Restart,
            Result(ResultKind::UnstartedError {
                uuids: ResultUuids::None,
                fast: InitFast::Omit,
                from_task: false,
            }),
        ]);
        cases.push((cfg, steps));
    }
    // 2h. Background task `num_turns: 0` error (`origin: task-notification`) with `TurnPrompts::Unknown`
    //     must preserve unread prompts and pending wake-ups (`!from_task` + `refine_from_result`).
    cases.push((
        cfg,
        vec![
            Prompt(0),
            SetFast(false),
            Restart,
            Result(ResultKind::UnstartedError {
                uuids: ResultUuids::None,
                fast: InitFast::Omit,
                from_task: true,
            }),
        ],
    ));
    cases.push((
        cfg,
        vec![
            Wakeup(0, WakeupEvent::Started),
            Prompt(0),
            Restart,
            Result(ResultKind::UnstartedError {
                uuids: ResultUuids::None,
                fast: InitFast::Omit,
                from_task: true,
            }),
        ],
    ));

    // 3. Withdrawn-too-late and `started -> cancelled` late replay correlation (including joined
    //    content and `Restart` in between).
    for joined in [false, true] {
        // 3a. `started` -> `Withdraw` (`AlreadyRead`) -> `cancelled` -> `Restart` -> late `UserEcho`
        cases.push((
            cfg,
            vec![
                Prompt(0),
                Lifecycle(0, MsgLifecycle::Started),
                Withdraw(0),
                Lifecycle(0, MsgLifecycle::Cancelled),
                Restart,
                UserEcho { msg: 0, joined },
            ],
        ));
        // 3b. `Withdraw` while unread -> `AnswerCancel(NotCancelled)` -> `started` (`AlreadyRead`)
        //     -> `cancelled` -> `Restart` -> late `UserEcho`
        cases.push((
            cfg,
            vec![
                Prompt(0),
                Withdraw(0),
                AnswerCancel(0, CancelReply::NotCancelled),
                Restart,
                Lifecycle(0, MsgLifecycle::Started),
                Lifecycle(0, MsgLifecycle::Cancelled),
                Restart,
                UserEcho { msg: 0, joined },
            ],
        ));
        // 3c. `Withdraw` while unread -> `AnswerCancel(Refused)` -> `UserEcho` (mid-Turn echo before started)
        cases.push((
            cfg,
            vec![
                Prompt(0),
                Withdraw(0),
                AnswerCancel(0, CancelReply::Refused),
                Restart,
                UserEcho { msg: 0, joined },
                Lifecycle(0, MsgLifecycle::Started),
            ],
        ));
        // 3d. `Withdraw` while unread -> `MsgLifecycle(Discarded)` -> `AnswerCancel(Cancelled)` (single Withdrawn!)
        cases.push((
            cfg,
            vec![
                Prompt(0),
                SetFast(false),
                Withdraw(0),
                Lifecycle(0, MsgLifecycle::Discarded),
                Restart,
                AnswerCancel(0, CancelReply::Cancelled),
            ],
        ));
    }

    // 4. `FreshSession` reset + `SetFast` / `Steer` / `Rewind` interleavings.
    cases.push((
        cfg,
        vec![
            FreshSession(0),
            SetFast(false),
            ConversationReset(0),
            Restart,
            Init {
                uuids: InitUuids::Empty,
                fast: InitFast::Omit,
                new_session: true,
            },
            UserEcho {
                msg: 0,
                joined: false,
            },
            Restart,
            Result(ResultKind::ClearDone { is_error: false }),
        ],
    ));
    // `FreshSession` cancelling a staged `Rewind` (with and without held commands after Rewind).
    for hold_after_rewind in [false, true] {
        let mut steps = vec![FreshSession(0), Rewind];
        if hold_after_rewind {
            steps.push(Prompt(1));
        }
        steps.extend_from_slice(&[
            ConversationReset(0),
            Restart,
            Init {
                uuids: InitUuids::Empty,
                fast: InitFast::Omit,
                new_session: true,
            },
            Result(ResultKind::ClearDone { is_error: false }),
        ]);
        cases.push((cfg, steps));
    }

    cases
}

fn enumerated_fast_mode_transition_cases() -> Vec<(InitConfig, Vec<Step>)> {
    use Step::*;
    let mut cases = Vec::new();

    // 1. Stale `fast_disabled_reason` cleared by `init` or `result` with `fast_mode_state: "off"`
    //    and no reason, and preserved when both fields are omitted.
    for reason in DisabledReason::ALL {
        let cfg = InitConfig::ready(ModelKind::OpusFast, FastSpec::OffReason(reason));
        // Cleared on `init`
        cases.push((
            cfg,
            vec![
                Prompt(0),
                Lifecycle(0, MsgLifecycle::Started),
                Init {
                    uuids: InitUuids::ReadPrompts,
                    fast: InitFast::Set(FastSpec::Off),
                    new_session: false,
                },
                Restart,
                UserEcho {
                    msg: 0,
                    joined: false,
                },
                Result(ResultKind::Success {
                    uuids: ResultUuids::None,
                    fast: InitFast::Omit,
                }),
            ],
        ));
        // Preserved on omitted `init`, cleared on `result`
        cases.push((
            cfg,
            vec![
                Prompt(0),
                Lifecycle(0, MsgLifecycle::Started),
                Init {
                    uuids: InitUuids::ReadPrompts,
                    fast: InitFast::Omit,
                    new_session: false,
                },
                UserEcho {
                    msg: 0,
                    joined: false,
                },
                Restart,
                Result(ResultKind::Success {
                    uuids: ResultUuids::None,
                    fast: InitFast::Set(FastSpec::Off),
                }),
            ],
        ));
    }

    // 2. Fast toggles (`true`/`false`), refusals, cooldown, and model switches (including
    //    RefreshFastMode returning an error when leaving a fast model).
    for from in ModelKind::ALL {
        for to in ModelKind::ALL {
            if from == to {
                continue;
            }
            for init_fast in [
                FastSpec::Off,
                FastSpec::On,
                FastSpec::Cooldown,
                FastSpec::OffReason(DisabledReason::Preference),
            ] {
                let cfg = InitConfig::ready(from, init_fast);
                cases.push((
                    cfg,
                    vec![
                        SetModel(to),
                        Restart,
                        SetFast(true),
                        SetFast(false),
                        Prompt(0),
                    ],
                ));
            }
        }
    }

    // 3. RefreshFastMode refused (error) when leaving fast model -> must clear `fast_state`
    //    so a subsequent `SetModel` mid-Turn does not think fast is still active!
    cases.push((
        InitConfig::ready(ModelKind::OpusFast, FastSpec::On),
        vec![
            SetModel(ModelKind::HaikuPlain),
            AnswerSettings(SettingsReply::Ok), // fastMode: false
            AnswerSettings(SettingsReply::Ok), // model: haiku
            AnswerSettings(SettingsReply::Ok), // get_settings
            AnswerSettings(SettingsReply::Ok), // list_models
            Restart,
            AnswerSettings(SettingsReply::Refused), // RefreshFastMode error!
            Prompt(0),
            UserEcho {
                msg: 0,
                joined: false,
            },
            SetModel(ModelKind::OpusFast),
        ],
    ));

    // 4. `SetFast(true)` refused by Claude (`RefreshFast(OffReason(Preference))`), then retried.
    cases.push((
        InitConfig::ready(ModelKind::OpusFast, FastSpec::Off),
        vec![
            SetFast(true),
            AnswerSettings(SettingsReply::Ok), // fastMode: false
            AnswerSettings(SettingsReply::Ok), // fastMode: true
            AnswerSettings(SettingsReply::RefreshFast(FastSpec::OffReason(
                DisabledReason::Preference,
            ))),
            Restart,
            Prompt(0),
            Lifecycle(0, MsgLifecycle::Started),
            Init {
                uuids: InitUuids::ReadPrompts,
                fast: InitFast::Set(FastSpec::On),
                new_session: false,
            },
            UserEcho {
                msg: 0,
                joined: false,
            },
            Result(ResultKind::Success {
                uuids: ResultUuids::None,
                fast: InitFast::Set(FastSpec::Cooldown),
            }),
        ],
    ));

    // 5. Mid-Turn `SetUltracode` while `SetFast` is deferred (must stay deferred behind `SetFast`
    //    to preserve option-answer ordering) and unsolicited `init` fast update while `SetFast`
    //    is deferred (must be held back until `SetFast` answers!).
    cases.push((
        InitConfig::ready(ModelKind::OpusFast, FastSpec::On),
        vec![
            Prompt(0),
            Lifecycle(0, MsgLifecycle::Started),
            SetFast(false),
            SetUltracode(true),
            Restart,
            Init {
                uuids: InitUuids::ReadPrompts,
                fast: InitFast::Set(FastSpec::Cooldown),
                new_session: false,
            },
            UserEcho {
                msg: 0,
                joined: false,
            },
            Result(ResultKind::Success {
                uuids: ResultUuids::None,
                fast: InitFast::Set(FastSpec::OffReason(DisabledReason::NetworkError)),
            }),
        ],
    ));

    // 6. Cooldown -> Off transition clears held-back cooldown without a stale reason.
    cases.push((
        InitConfig::ready(ModelKind::OpusFast, FastSpec::Cooldown),
        vec![
            Prompt(0),
            Lifecycle(0, MsgLifecycle::Started),
            Init {
                uuids: InitUuids::ReadPrompts,
                fast: InitFast::Set(FastSpec::Cooldown),
                new_session: false,
            },
            UserEcho {
                msg: 0,
                joined: false,
            },
            Restart,
            Result(ResultKind::Success {
                uuids: ResultUuids::None,
                fast: InitFast::Set(FastSpec::Off),
            }),
        ],
    ));

    cases
}

/// Generates one valid random history from a deterministic PRNG.
fn generate_seeded_case(rng: &mut Rng, max_steps: usize) -> (InitConfig, Vec<Step>) {
    let model = rng.pick(&ModelKind::ALL);
    let fast = if model.supports_fast() {
        match rng.below(5) {
            0 => FastSpec::Off,
            1 | 2 => FastSpec::On,
            3 => FastSpec::Cooldown,
            _ => FastSpec::OffReason(rng.pick(&DisabledReason::ALL)),
        }
    } else {
        FastSpec::Off
    };
    let ultracode = model.supports_ultracode() && rng.chance(1, 3);
    let start_ready = rng.chance(3, 4);
    let cfg = InitConfig {
        model,
        fast,
        ultracode,
        start_ready,
    };

    let Ok(mut sim) = catch_panic(|| OrderDriver::new(cfg)) else {
        // The caller's replay panics at startup again.
        return (cfg, Vec::new());
    };
    let mut steps = Vec::with_capacity(max_steps);
    let mut next_msg_slot: u8 = 0;

    for _ in 0..max_steps {
        let mut candidates: Vec<Step> = Vec::new();

        // Startup answers
        if sim.allows(Step::AnswerStartupInit) {
            candidates.push(Step::AnswerStartupInit);
            candidates.push(Step::AnswerStartupInit);
        }
        if sim.allows(Step::AnswerStartupSettings) {
            candidates.push(Step::AnswerStartupSettings);
            candidates.push(Step::AnswerStartupSettings);
        }

        // Commands (keep message slot count bounded so histories focus on dense interleavings)
        if next_msg_slot < 5 {
            candidates.push(Step::Prompt(next_msg_slot));
            candidates.push(Step::Steer(next_msg_slot));
            if rng.chance(1, 3) {
                candidates.push(Step::Compact(next_msg_slot));
            }
            if rng.chance(1, 4) {
                candidates.push(Step::FreshSession(next_msg_slot));
            }
        }
        candidates.push(Step::Interrupt);
        candidates.push(Step::SetModel(rng.pick(&ModelKind::ALL)));
        candidates.push(Step::SetEffort(rng.pick(&Effort::ALL)));
        candidates.push(Step::SetFast(rng.chance(1, 2)));
        candidates.push(Step::SetUltracode(rng.chance(1, 2)));
        if rng.chance(1, 5) && sim.allows(Step::Rewind) {
            candidates.push(Step::Rewind);
        }

        // Withdrawals of existing messages
        for &slot in sim.msgs.keys() {
            if sim.allows(Step::Withdraw(slot)) {
                candidates.push(Step::Withdraw(slot));
            }
        }

        // Control responses
        if sim.allows(Step::AnswerSettings(SettingsReply::Ok)) {
            candidates.push(Step::AnswerSettings(SettingsReply::Ok));
            candidates.push(Step::AnswerSettings(SettingsReply::Ok));
            if rng.chance(1, 5) && sim.allows(Step::AnswerSettings(SettingsReply::Refused)) {
                candidates.push(Step::AnswerSettings(SettingsReply::Refused));
            }
            let spec = match rng.below(4) {
                0 => FastSpec::On,
                1 => FastSpec::Off,
                2 => FastSpec::Cooldown,
                _ => FastSpec::OffReason(rng.pick(&DisabledReason::ALL)),
            };
            if sim.allows(Step::AnswerSettings(SettingsReply::RefreshFast(spec))) {
                candidates.push(Step::AnswerSettings(SettingsReply::RefreshFast(spec)));
            }
        }
        for (&slot, reqs) in &sim.pending_cancel_reqs {
            if !reqs.is_empty() {
                let reply = rng.pick(&[
                    CancelReply::Cancelled,
                    CancelReply::NotCancelled,
                    CancelReply::Refused,
                ]);
                candidates.push(Step::AnswerCancel(slot, reply));
            }
        }
        if sim.allows(Step::AnswerInterrupt) {
            candidates.push(Step::AnswerInterrupt);
        }

        // Message lifecycles, echoes, and conversation resets
        for &slot in sim.msgs.keys() {
            for lc in [
                MsgLifecycle::Queued,
                MsgLifecycle::Started,
                MsgLifecycle::Completed,
                MsgLifecycle::Cancelled,
                MsgLifecycle::Discarded,
            ] {
                if sim.allows(Step::Lifecycle(slot, lc)) {
                    candidates.push(Step::Lifecycle(slot, lc));
                }
            }
            let joined = rng.chance(1, 3);
            if sim.allows(Step::UserEcho { msg: slot, joined }) {
                candidates.push(Step::UserEcho { msg: slot, joined });
            }
            if sim.allows(Step::ConversationReset(slot)) {
                candidates.push(Step::ConversationReset(slot));
            }
        }

        // Background wake-ups
        for wake in 0u8..2 {
            for ev in [
                WakeupEvent::Started,
                WakeupEvent::Completed,
                WakeupEvent::Cancelled,
            ] {
                if sim.allows(Step::Wakeup(wake, ev)) {
                    candidates.push(Step::Wakeup(wake, ev));
                }
            }
        }

        // Turn init / retry / notification / results
        let init_fast = if rng.chance(1, 2) {
            InitFast::Omit
        } else {
            InitFast::Set(match rng.below(4) {
                0 => FastSpec::On,
                1 => FastSpec::Off,
                2 => FastSpec::Cooldown,
                _ => FastSpec::OffReason(rng.pick(&DisabledReason::ALL)),
            })
        };
        for new_session in [false, true] {
            for uuids in [InitUuids::ReadPrompts, InitUuids::Empty, InitUuids::Omitted] {
                let s = Step::Init {
                    uuids,
                    fast: init_fast,
                    new_session,
                };
                if sim.allows(s) {
                    candidates.push(s);
                }
            }
        }
        if sim.allows(Step::ApiRetry) {
            candidates.push(Step::ApiRetry);
            candidates.push(Step::ApiRetry);
        }
        if sim.allows(Step::FastOverageNotice) {
            candidates.push(Step::FastOverageNotice);
        }

        let res_uuids = match rng.below(3) {
            0 => ResultUuids::None,
            1 => ResultUuids::ReadPrompts,
            _ => sim
                .msgs
                .values()
                .find(|m| m.uuid.is_some())
                .map_or(ResultUuids::None, |m| ResultUuids::Single(m.slot)),
        };
        for rk in [
            ResultKind::Success {
                uuids: res_uuids,
                fast: init_fast,
            },
            ResultKind::Interrupted { uuids: res_uuids },
            ResultKind::Error {
                uuids: res_uuids,
                fast: init_fast,
            },
            ResultKind::UnstartedError {
                uuids: res_uuids,
                fast: init_fast,
                from_task: false,
            },
            ResultKind::UnstartedError {
                uuids: ResultUuids::None,
                fast: init_fast,
                from_task: true,
            },
            ResultKind::EmptyTask,
            ResultKind::ClearDone { is_error: false },
            ResultKind::ClearDone { is_error: true },
        ] {
            if sim.allows(Step::Result(rk)) {
                candidates.push(Step::Result(rk));
            }
        }

        // Periodic persistence round-trip
        if rng.chance(1, 5) {
            candidates.push(Step::Restart);
        }

        if candidates.is_empty() {
            break;
        }

        let chosen = rng.pick(&candidates);
        if matches!(
            chosen,
            Step::Prompt(_) | Step::Steer(_) | Step::Compact(_) | Step::FreshSession(_)
        ) {
            next_msg_slot += 1;
        }
        steps.push(chosen);
        // Advance `sim` to keep generator choices aligned with the evolving wire state; if an
        // invariant fails or the adapter panics here, stop extending and let the caller's replay
        // of `steps` report it.
        let applied = catch_panic(|| sim.apply_step(chosen, Some(steps.len() - 1)));
        if !matches!(applied, Ok(Ok(_))) {
            break;
        }
    }

    (cfg, steps)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn enumerated_pre_echo_and_turn_end_deferral_orders() {
    for (cfg, steps) in enumerated_deferral_cases() {
        play_with_restart_equivalence(cfg, &steps);
    }
}

#[test]
fn enumerated_un_echoed_turn_end_and_lifecycle_orders() {
    for (cfg, steps) in enumerated_lifecycle_and_turn_prompts_cases() {
        play_with_restart_equivalence(cfg, &steps);
    }
}

#[test]
fn enumerated_fast_mode_state_and_reason_transitions() {
    for (cfg, steps) in enumerated_fast_mode_transition_cases() {
        play_with_restart_equivalence(cfg, &steps);
    }
}

const SEEDED_CASE_COUNT: usize = 1_200;
const SEEDED_MASTER_SEED: u64 = 0x51ea_d110_1c1a_0de5;

#[test]
fn seeded_generated_orders_preserve_all_invariants() {
    let mut rng = Rng(SEEDED_MASTER_SEED);
    for _ in 0..SEEDED_CASE_COUNT {
        let len = 10 + rng.below(18);
        let (cfg, steps) = generate_seeded_case(&mut rng, len);
        play(cfg, &steps);
    }
}

#[test]
fn seeded_restart_equivalence_matches_uninterrupted() {
    let mut rng = Rng(0x7e57_a127_1101_0001);
    for _ in 0..250 {
        let len = 8 + rng.below(14);
        let (cfg, steps) = generate_seeded_case(&mut rng, len);
        play_with_restart_equivalence(cfg, &steps);
    }
}

// ---------------------------------------------------------------------------
// Opt-in Multi-Seed Sweep
// ---------------------------------------------------------------------------

const SWEEP_DEFAULT_SEED: u64 = 1;
const SWEEP_DEFAULT_COUNT: usize = 60_000;
/// One thread each. Fixed rather than taken from the machine, so that a seed and count play the
/// same histories everywhere.
const SWEEP_SHARDS: usize = 4;
/// Failing histories minimized per violation group, shortest first. Minimizing every failure of a
/// common defect would outlast nextest's limit.
const SWEEP_MINIMIZED_PER_GROUP: usize = 5;

/// Failing histories whose violations read the same apart from their values.
#[derive(Default)]
struct FailureGroup {
    count: usize,
    /// The shortest of them, at most [`SWEEP_MINIMIZED_PER_GROUP`].
    shortest: Vec<(InitConfig, Vec<Step>)>,
}

impl FailureGroup {
    fn add(&mut self, other: Self) {
        self.count += other.count;
        self.shortest.extend(other.shortest);
        // Stable, so ties stay in play order and the report stays deterministic.
        self.shortest.sort_by_key(|(_, steps)| steps.len());
        self.shortest.truncate(SWEEP_MINIMIZED_PER_GROUP);
    }
}

thread_local! {
    /// Set while [`catch_panic`] runs, for the sweep's panic hook.
    static CATCHING: Cell<bool> = const { Cell::new(false) };
    /// Where the hook saw the panic that [`catch_panic`] is catching.
    static PANIC_SITE: Cell<Option<String>> = const { Cell::new(None) };
}

/// Returns a panic as a violation, so that a sweep keeps going and can minimize it.
fn catch_panic<T>(run: impl FnOnce() -> T) -> Result<T, Violation> {
    let was_catching = CATCHING.replace(true);
    let result = catch_unwind(AssertUnwindSafe(run));
    CATCHING.set(was_catching);
    result.map_err(|payload| {
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("unknown payload");
        Violation {
            panic_site: PANIC_SITE.take(),
            ..Violation::new(None, format!("panic: {message}"))
        }
    })
}

/// The violation that `run` returns or panics with.
fn catch_violation(run: impl FnOnce() -> Option<Violation>) -> Option<Violation> {
    catch_panic(run).unwrap_or_else(Some)
}

/// The first line of a violation's message, without bracketed values and with words holding digits
/// masked, then where it panicked.
fn violation_group(violation: &Violation) -> String {
    let mut depth = 0_usize;
    let mut kept = String::new();
    for c in violation.message.lines().next().unwrap_or_default().chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => kept.push(c),
            _ => {}
        }
    }
    let mut words: Vec<&str> = kept
        .split_whitespace()
        .map(|word| {
            if word.contains(|c: char| c.is_ascii_digit()) {
                "_"
            } else {
                word
            }
        })
        .collect();
    if let Some(site) = &violation.panic_site {
        words.extend(["at", site.as_str()]);
    }
    words.join(" ")
}

fn sweep_shard(seed: u64, count: usize) -> BTreeMap<String, FailureGroup> {
    let mut rng = Rng(seed);
    let mut groups = BTreeMap::<String, FailureGroup>::new();
    for _ in 0..count {
        let len = 10 + rng.below(18);
        let (cfg, steps) = generate_seeded_case(&mut rng, len);
        if let Some(violation) = catch_violation(|| run_history(cfg, &steps, false).err()) {
            groups
                .entry(violation_group(&violation))
                .or_default()
                .add(FailureGroup {
                    count: 1,
                    shortest: vec![(cfg, steps)],
                });
        }
    }
    groups
}

/// The shortest `play(...)` call that minimizing the group's histories finds.
fn shortest_repro(name: &str, group: &FailureGroup) -> String {
    group
        .shortest
        .iter()
        .map(|(cfg, steps)| {
            let cfg = *cfg;
            let same_group = |candidate: &[Step]| {
                catch_violation(|| reproduces_failure(cfg, candidate, false))
                    .filter(|violation| violation_group(violation) == name)
            };
            let (steps, violation) = if same_group(steps).is_some() {
                minimize_by(steps, same_group)
            } else {
                let violation = catch_violation(|| run_history(cfg, steps, false).err())
                    .expect("a failing history fails again");
                (steps.clone(), violation)
            };
            (steps.len(), format_repro(cfg, &steps, &violation, "play"))
        })
        .min_by_key(|(len, _)| *len)
        .map(|(_, repro)| repro)
        .expect("a group has a history")
}

fn env_number<T: std::str::FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value:?} is not a whole number")),
        Err(std::env::VarError::NotPresent) => default,
        Err(e) => panic!("{name}: {e}"),
    }
}

#[test]
#[ignore = "opt-in search over more seeds; see the module docs"]
fn sweep_seeded_orders() {
    let seed = env_number("CLAUDE_ORDERS_SEED", SWEEP_DEFAULT_SEED);
    let count = env_number("CLAUDE_ORDERS_COUNT", SWEEP_DEFAULT_COUNT);
    let run = format!("CLAUDE_ORDERS_SEED={seed} CLAUDE_ORDERS_COUNT={count}");
    // Up front as well as at the end, so that a run nextest ends for time still names them.
    eprintln!("sweeping {run}");
    // A panic in `ClaudeAdapter` can hit thousands of histories. The report names it once.
    let print_panic = take_hook();
    set_hook(Box::new(move |info| {
        if CATCHING.get() {
            PANIC_SITE.set(info.location().map(ToString::to_string));
        } else {
            print_panic(info);
        }
    }));

    let mut seeds = Rng(seed);
    let mut groups = BTreeMap::<String, FailureGroup>::new();
    std::thread::scope(|scope| {
        let shards: Vec<_> = (0..SWEEP_SHARDS)
            .map(|shard| {
                let shard_seed = seeds.next_u64();
                let shard_count = count / SWEEP_SHARDS + usize::from(shard < count % SWEEP_SHARDS);
                scope.spawn(move || sweep_shard(shard_seed, shard_count))
            })
            .collect();
        for shard in shards {
            for (name, group) in shard.join().expect("sweep thread") {
                groups.entry(name).or_default().add(group);
            }
        }
    });

    let failed: usize = groups.values().map(|group| group.count).sum();
    let summary = format!(
        "swept {run}: {failed} failing histories in {} groups",
        groups.len()
    );
    eprintln!("{summary}");
    if groups.is_empty() {
        return;
    }
    for (name, group) in &groups {
        eprintln!(
            "\n== {} histories: {name}\n{}",
            group.count,
            shortest_repro(name, group)
        );
    }
    panic!("{summary}");
}

#[test]
fn session_switch_that_cancels_a_rewind_sends_the_deferred_steer() {
    use Step::*;
    play_with_restart_equivalence(
        InitConfig {
            model: ModelKind::OpusFast,
            fast: FastSpec::On,
            ultracode: false,
            start_ready: false,
        },
        &[
            FreshSession(0),
            SetUltracode(true),
            Steer(3),
            AnswerStartupSettings,
            AnswerStartupInit,
            Rewind,
        ],
    );
}

#[test]
fn model_change_deferred_by_a_cancelled_rewind_keeps_the_new_sessions_fast_mode() {
    use Step::*;
    play_with_restart_equivalence(
        InitConfig::ready(ModelKind::OpusFast, FastSpec::Off),
        &[
            FreshSession(0),
            SetUltracode(true),
            SetModel(ModelKind::FableFast),
            Rewind,
            AnswerSettings(SettingsReply::Ok),
            AnswerSettings(SettingsReply::Ok),
            ConversationReset(0),
            Init {
                uuids: InitUuids::Empty,
                fast: InitFast::Set(FastSpec::On),
                new_session: true,
            },
        ],
    );
}

#[test]
fn refused_effort_settings_read_reports_the_options_change_held_behind_it() {
    use Step::*;
    play_with_restart_equivalence(
        InitConfig::ready(ModelKind::OpusFast, FastSpec::Off),
        &[
            Init {
                uuids: InitUuids::Empty,
                fast: InitFast::Set(FastSpec::OffReason(DisabledReason::ModelNotAllowed)),
                new_session: false,
            },
            SetEffort(Effort::Medium),
            AnswerSettings(SettingsReply::Ok),
            FastOverageNotice,
            AnswerSettings(SettingsReply::Refused),
        ],
    );
}

/// Switches a running Turn from an ultracode model to one without it, so that `ClearUltracode`
/// is left in flight, then runs `then`.
fn play_clearing_ultracode_mid_turn(then: &[Step]) {
    use Step::*;
    let mut steps = vec![
        Prompt(0),
        Lifecycle(0, MsgLifecycle::Started),
        Init {
            uuids: InitUuids::ReadPrompts,
            fast: InitFast::Set(FastSpec::Off),
            new_session: false,
        },
        SetModel(ModelKind::FableFast),
        AnswerSettings(SettingsReply::Ok),
        AnswerSettings(SettingsReply::Ok),
        AnswerSettings(SettingsReply::Ok),
    ];
    steps.extend_from_slice(then);
    let cfg = InitConfig {
        model: ModelKind::OpusFast,
        fast: FastSpec::Off,
        ultracode: true,
        start_ready: true,
    };
    play_with_restart_equivalence(cfg, &steps);
}

#[test]
fn refused_clear_ultracode_reports_the_options_change_held_behind_it() {
    use Step::*;
    play_clearing_ultracode_mid_turn(&[FastOverageNotice, AnswerSettings(SettingsReply::Refused)]);
}

#[test]
fn refused_settings_read_after_clear_ultracode_reports_the_options_change_held_behind_it() {
    use Step::*;
    play_clearing_ultracode_mid_turn(&[
        AnswerSettings(SettingsReply::Ok),
        FastOverageNotice,
        AnswerSettings(SettingsReply::Refused),
    ]);
}

#[test]
fn withdraw_steer_ignores_deferred_non_message_commands() {
    let mut adapter = common::ready();
    adapter.handle_command(Command::new(
        CommandId::new("cmd-effort"),
        CommandBody::SetEffort {
            effort: "low".to_owned(),
        },
    ));
    let _ = common::written(&mut adapter);

    // Queue non-message deferred commands behind in-flight SetEffort.
    adapter.handle_command(Command::new(
        CommandId::new("cmd-model"),
        CommandBody::SetModel {
            model: "fable".to_owned(),
        },
    ));
    adapter.handle_command(Command::new(
        CommandId::new("cmd-compact"),
        CommandBody::Compact { instructions: None },
    ));
    assert_eq!(adapter.drain_outputs(), []);

    for target in ["cmd-model", "cmd-compact"] {
        adapter.handle_command(Command::new(
            CommandId::new(format!("withdraw-{target}")),
            CommandBody::WithdrawSteer {
                steer: CommandId::new(target),
            },
        ));
        assert_eq!(
            common::events(&mut adapter),
            [Event::new(EventKind::SteerWithdrawalFinished {
                steer: CommandId::new(target),
                outcome: WithdrawalOutcome::AlreadyRead,
            })]
        );
    }
    assert_eq!(
        adapter.held_commands(),
        [CommandId::new("cmd-model"), CommandId::new("cmd-compact")]
    );
}

#[test]
fn protocol_fast_mode_write_mid_turn_is_rejected_by_model() {
    for in_flight in [
        InFlightOp::SetFast { target: true },
        InFlightOp::SetModel {
            preserve_fast: true,
        },
    ] {
        let mut driver = OrderDriver::new(InitConfig::ready(ModelKind::OpusFast, FastSpec::Off));
        driver.in_flight_op = Some(in_flight);
        let err = driver
            .handle_settings_write(
                Step::AnswerSettings(SettingsReply::Ok),
                Some(0),
                None,
                "req-mid-turn-fast".to_owned(),
                &json!({"fastMode": true}),
                true,
            )
            .expect_err("protocol fastMode:true mid-Turn must fail model invariant");
        assert!(
            err.message.contains("fastMode:true") && err.message.contains("Turn is in progress"),
            "unexpected violation message for {in_flight:?}: {}",
            err.message
        );
    }
}

#[test]
fn self_check_generated_histories_cover_all_key_interleavings() {
    let mut total = Coverage::default();

    for (cfg, steps) in enumerated_deferral_cases() {
        total.merge(&play(cfg, &steps));
    }
    for (cfg, steps) in enumerated_lifecycle_and_turn_prompts_cases() {
        total.merge(&play(cfg, &steps));
    }
    for (cfg, steps) in enumerated_fast_mode_transition_cases() {
        total.merge(&play(cfg, &steps));
    }

    let mut seeded = Coverage::default();
    let mut rng = Rng(SEEDED_MASTER_SEED);
    for _ in 0..SEEDED_CASE_COUNT {
        let len = 10 + rng.below(18);
        let (cfg, steps) = generate_seeded_case(&mut rng, len);
        seeded.merge(&play(cfg, &steps));
    }
    total.merge(&seeded);

    // Every required interleaving must be hit by the generated histories.
    assert!(total.pre_echo_deferral > 0, "missed pre_echo_deferral");
    assert!(
        total.api_retry_to_unstarted_error > 0,
        "missed api_retry_to_unstarted_error"
    );
    assert!(
        total.started_to_cancelled_before_result > 0,
        "missed started_to_cancelled_before_result"
    );
    assert!(
        total.started_to_completed_before_result > 0,
        "missed started_to_completed_before_result"
    );
    assert!(
        total.started_to_cancelled_without_result > 0,
        "missed started_to_cancelled_without_result"
    );
    assert!(
        total.started_to_completed_without_result > 0,
        "missed started_to_completed_without_result"
    );
    assert!(
        total.wakeup_with_unread_steer > 0,
        "missed wakeup_with_unread_steer"
    );
    assert!(
        total.prompt_set_model_option_interrupt_queueing > 0,
        "missed prompt_set_model_option_interrupt_queueing"
    );

    // Also verify the seeded generator itself exercises core interleavings (not only hardcoded
    // enumerated slices).
    assert!(
        seeded.pre_echo_deferral > 0,
        "seeded generator missed pre_echo_deferral: {seeded:?}"
    );
    assert!(
        seeded.api_retry_to_unstarted_error > 0,
        "seeded generator missed api_retry_to_unstarted_error: {seeded:?}"
    );
    assert!(
        seeded.started_to_cancelled_before_result > 0
            && seeded.started_to_completed_before_result > 0
            && seeded.started_to_cancelled_without_result > 0
            && seeded.started_to_completed_without_result > 0,
        "seeded generator missed lifecycle interleavings: {seeded:?}"
    );
    assert!(
        seeded.wakeup_with_unread_steer > 0,
        "seeded generator missed wakeup_with_unread_steer: {seeded:?}"
    );
    assert!(
        seeded.prompt_set_model_option_interrupt_queueing > 0,
        "seeded generator missed prompt_set_model_option_interrupt_queueing: {seeded:?}"
    );
    assert!(
        seeded.steer_blocked_by_deferred_prompt_barrier > 0
            && seeded.steer_bypasses_deferred_turn_end_settings > 0,
        "seeded generator missed steer barrier interleavings: {seeded:?}"
    );
    assert!(
        seeded.withdrawn_too_late_replay_correlation > 0,
        "seeded generator missed withdrawn_too_late_replay_correlation: {seeded:?}"
    );
    assert!(
        seeded.stale_fast_reason_cleared_on_off > 0,
        "seeded generator missed stale_fast_reason_cleared_on_off: {seeded:?}"
    );
    assert!(
        seeded.init_omitting_user_message_uuids > 0,
        "seeded generator missed init_omitting_user_message_uuids: {seeded:?}"
    );
    assert!(
        seeded.startup_gating_deferred_commands > 0
            && seeded.rewind_deferred_until_turn_end > 0
            && seeded.compact_sent > 0
            && seeded.fresh_session_reset > 0
            && seeded.save_restore_round_trips > 0
            && seeded.fast_overage_notice > 0
            && seeded.ultracode_mid_turn > 0
            && seeded.fast_step_held > 0
            && total.held_step_answered_for_rewind > 0
            && total.withdraw_deferred_barrier > 0,
        "seeded generator missed secondary coverage targets: seeded={seeded:?}, total={total:?}"
    );
}
