//! Pure MCP call-policy rules (ADR 0012).
//!
//! Every tool declares a [`ToolKind`] (`own_records`, `read`, or `write`) and a
//! [`ToolVisibility`] (`all`, `workflow_only`, or `user_only`). Steady enforces these rules
//! itself; the MCP annotations shown to a Harness are only what keeps the Harness from blocking
//! a tool before Steady sees the call.

use serde::{Deserialize, Serialize};
use stead_protocol::thread::{AccessLevel, ThreadParent};

/// Maximum nesting depth of Delegated threads below a non-delegated Thread.
pub const MAX_DELEGATION_DEPTH: u32 = 3;

/// What kind of authority an MCP tool exercises.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Acts only on the calling Thread's own records.
    OwnRecords,
    /// Reads Steady state without mutating it.
    Read,
    /// Mutates or starts work beyond the calling Thread's own records.
    Write,
}

/// Which Threads are listed and permitted to call a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolVisibility {
    /// Every Thread.
    All,
    /// Only Threads started by a Workflow agent step.
    WorkflowOnly,
    /// Only Threads started by the user, including Forks.
    UserOnly,
}

impl ToolVisibility {
    /// Whether a Thread of `origin` is listed and permitted to call a tool with this visibility.
    pub fn allows(self, origin: ThreadOrigin) -> bool {
        match self {
            Self::All => true,
            Self::WorkflowOnly => origin == ThreadOrigin::Workflow,
            Self::UserOnly => origin == ThreadOrigin::User,
        }
    }
}

/// Who started the calling Thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadOrigin {
    /// Started by the user directly, including a Fork.
    User,
    /// Started by a Workflow agent step.
    Workflow,
    /// Started by another Thread via `delegate_task`.
    Delegated,
}

impl ThreadOrigin {
    /// Derives a Thread's origin from its recorded [`ThreadParent`].
    pub fn from_parent(parent: Option<&ThreadParent>) -> Self {
        match parent {
            None | Some(ThreadParent::Fork { .. }) => Self::User,
            Some(ThreadParent::Step { .. }) => Self::Workflow,
            Some(ThreadParent::Delegated { .. }) => Self::Delegated,
        }
    }
}

/// Policy metadata declared for one tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolPolicy {
    /// Unprefixed MCP tool name.
    pub name: &'static str,
    /// Tool authority kind enforced by Steady.
    pub kind: ToolKind,
    /// Which Thread origins may list and call this tool.
    pub visibility: ToolVisibility,
}

/// Policy declarations for every v1 MCP tool (ADR 0012).
pub const V1_TOOL_POLICIES: &[ToolPolicy] = &[
    ToolPolicy {
        name: "submit_output",
        kind: ToolKind::OwnRecords,
        visibility: ToolVisibility::WorkflowOnly,
    },
    ToolPolicy {
        name: "link",
        kind: ToolKind::OwnRecords,
        visibility: ToolVisibility::All,
    },
    ToolPolicy {
        name: "unlink",
        kind: ToolKind::OwnRecords,
        visibility: ToolVisibility::All,
    },
    ToolPolicy {
        name: "send_to_user",
        kind: ToolKind::OwnRecords,
        visibility: ToolVisibility::UserOnly,
    },
    ToolPolicy {
        name: "request_secret",
        kind: ToolKind::OwnRecords,
        visibility: ToolVisibility::All,
    },
    ToolPolicy {
        name: "thread_read",
        kind: ToolKind::Read,
        visibility: ToolVisibility::All,
    },
    ToolPolicy {
        name: "delegate_task",
        kind: ToolKind::Write,
        visibility: ToolVisibility::All,
    },
    ToolPolicy {
        name: "task_status",
        kind: ToolKind::Read,
        visibility: ToolVisibility::All,
    },
    ToolPolicy {
        name: "task_answer",
        kind: ToolKind::OwnRecords,
        visibility: ToolVisibility::All,
    },
    ToolPolicy {
        name: "task_cancel",
        kind: ToolKind::OwnRecords,
        visibility: ToolVisibility::All,
    },
];

/// Looks up the declared policy for a v1 tool by name.
pub fn v1_tool_policy(name: &str) -> Option<ToolPolicy> {
    V1_TOOL_POLICIES
        .iter()
        .copied()
        .find(|policy| policy.name == name)
}

/// Caller-bound attributes observed for the calling Thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerContext {
    /// Who started the calling Thread.
    pub origin: ThreadOrigin,
    /// Whether the calling Thread is archived.
    pub archived: bool,
    /// The calling Thread's current approval level.
    pub access_level: AccessLevel,
    /// Whether the calling Thread is currently in plan mode.
    pub plan_mode: bool,
    /// Number of Delegated thread hops above this Thread (`0` for non-delegated Threads).
    pub delegation_depth: u32,
}

/// Details of a [`ToolKind::Write`] call evaluated by the policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteIntent {
    /// Whether the call launches a new Delegated thread (subject to [`MAX_DELEGATION_DEPTH`]).
    #[serde(default)]
    pub delegates: bool,
    /// Whether the call creates a git Worktree (refused in plan mode).
    #[serde(default)]
    pub creates_worktree: bool,
    /// Whether this write may run in plan mode by capping its target to plan mode (true for
    /// `delegate_task` without a Worktree; false for direct external writes).
    #[serde(default)]
    pub allowed_in_plan_mode: bool,
    /// Optional requested approval level for the write; capped at the caller's level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_access_level: Option<AccessLevel>,
    /// Optional requested plan mode for the target; forced on whenever the caller is in plan mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_plan_mode: Option<bool>,
}

/// Input to [`evaluate`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRequest {
    /// Unprefixed MCP tool name.
    pub tool_name: String,
    /// Declared kind of the tool.
    pub kind: ToolKind,
    /// Declared visibility of the tool.
    pub visibility: ToolVisibility,
    /// Attributes of the calling Thread.
    pub caller: CallerContext,
    /// Write-specific intent when `kind` is [`ToolKind::Write`].
    #[serde(default)]
    pub write: WriteIntent,
}

/// Maximum approval level and plan mode a permitted [`ToolKind::Write`] call may exercise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteCap {
    /// Effective approval level, never broader than the caller's.
    pub access_level: AccessLevel,
    /// Effective plan mode, always `true` when the caller is in plan mode.
    pub plan_mode: bool,
}

/// Machine-readable category for a policy refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    /// The calling Thread is archived.
    ArchivedCaller,
    /// The tool is not available to Threads with the caller's origin.
    ToolNotAvailableForThread,
    /// Launching another Delegated thread would exceed [`MAX_DELEGATION_DEPTH`].
    DelegationDepthExceeded,
    /// `isolation: "worktree"` is refused while the caller is in plan mode.
    WorktreeDisallowedInPlanMode,
    /// Direct write tools are refused while the caller is in plan mode.
    WriteDisallowedInPlanMode,
}

/// Outcome of [`evaluate`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    /// The tool call is allowed to run.
    Allow {
        /// Effective approval cap for [`ToolKind::Write`] tools; `None` for `own_records`/`read`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cap: Option<WriteCap>,
    },
    /// The tool call is refused with a reason returned to the model as a tool error.
    Refuse {
        /// Why the call was refused.
        code: RefusalCode,
        /// Human- and agent-readable explanation returned in the MCP tool error.
        reason: String,
    },
}

/// Evaluates Steady's call policy for one tool invocation.
pub fn evaluate(request: &PolicyRequest) -> PolicyDecision {
    if request.caller.archived {
        return PolicyDecision::Refuse {
            code: RefusalCode::ArchivedCaller,
            reason: "archived Threads cannot call MCP tools".to_owned(),
        };
    }

    if !request.visibility.allows(request.caller.origin) {
        let reason = match request.visibility {
            ToolVisibility::All => unreachable!("ToolVisibility::All allows every ThreadOrigin"),
            ToolVisibility::WorkflowOnly => format!(
                "`{}` is only available to Threads started by a workflow",
                request.tool_name
            ),
            ToolVisibility::UserOnly => format!(
                "`{}` is only available to Threads started by the user; Delegated threads \
                 and workflow steps return their final reply or submitted output to their \
                 parent",
                request.tool_name
            ),
        };
        return PolicyDecision::Refuse {
            code: RefusalCode::ToolNotAvailableForThread,
            reason,
        };
    }

    match request.kind {
        ToolKind::OwnRecords | ToolKind::Read => PolicyDecision::Allow { cap: None },
        ToolKind::Write => evaluate_write(request),
    }
}

fn evaluate_write(request: &PolicyRequest) -> PolicyDecision {
    let caller = request.caller;
    let write = request.write;

    if write.delegates && caller.delegation_depth >= MAX_DELEGATION_DEPTH {
        return PolicyDecision::Refuse {
            code: RefusalCode::DelegationDepthExceeded,
            reason: format!(
                "delegation depth limit of {MAX_DELEGATION_DEPTH} reached; cannot start another \
                 Delegated thread"
            ),
        };
    }

    if caller.plan_mode {
        if write.creates_worktree {
            return PolicyDecision::Refuse {
                code: RefusalCode::WorktreeDisallowedInPlanMode,
                reason: "cannot use isolation \"worktree\" in plan mode; delegate without \
                         isolation \"worktree\" instead"
                    .to_owned(),
            };
        }
        if !write.allowed_in_plan_mode {
            return PolicyDecision::Refuse {
                code: RefusalCode::WriteDisallowedInPlanMode,
                reason: format!("write tool `{}` cannot run in plan mode", request.tool_name),
            };
        }
    }

    PolicyDecision::Allow {
        cap: Some(WriteCap {
            access_level: cap_access_level(write.requested_access_level, caller.access_level),
            plan_mode: cap_plan_mode(write.requested_plan_mode, caller.plan_mode),
        }),
    }
}

/// Caps `requested` at `caller`'s approval level, defaulting to `caller` when `requested` is
/// `None`.
pub fn cap_access_level(requested: Option<AccessLevel>, caller: AccessLevel) -> AccessLevel {
    match requested {
        Some(requested) if access_rank(requested) < access_rank(caller) => requested,
        _ => caller,
    }
}

/// Caps plan mode so a caller in plan mode can never start or lower a target out of plan mode.
pub fn cap_plan_mode(requested: Option<bool>, caller_plan_mode: bool) -> bool {
    caller_plan_mode || requested.unwrap_or(false)
}

/// How permissive an access level is, from most restricted (`0`) to unrestricted (`3`).
pub fn access_rank(level: AccessLevel) -> u8 {
    match level {
        AccessLevel::Supervised => 0,
        AccessLevel::AutoAcceptEdits => 1,
        AccessLevel::Auto => 2,
        AccessLevel::FullAccess => 3,
    }
}
