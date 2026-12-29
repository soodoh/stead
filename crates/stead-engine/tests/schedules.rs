//! Deterministic, fixed-seed generated schedules driving [`Engine`] over [`MemoryHost`] across
//! nested `within` Pools, awaited and unawaited `within`/`step`/`step.try`, retries, `sleep`,
//! `onEnd` direct host calls, workflow `concurrency` caps, pause/resume/cancel, crash/restarts,
//! and workflow upgrades.
//!
//! Every generated schedule is checked against four engine-wide invariants:
//!
//! 1. **Pool and concurrency capacity**: held Pool places and workflow concurrency slots never
//!    exceed their limit at any scheduler boundary, and live `exec()` calls inside active
//!    `within` Pools or concurrency-capped workflows always hold their journaled place/slot
//!    without violating mutual exclusion.
//! 2. **Deadlock freedom**: every finite generated workload settles cleanly without stalling in
//!    an AB-BA or reacquisition deadlock.
//! 3. **Zero slot leaks**: dropped held Pools are released before unrelated waits, and once all
//!    Runs settle, Pool places, concurrency places, and call timers return to zero.
//! 4. **Restart/replay equivalence**: crashing and restarting the Engine at arbitrary journal
//!    prefixes produces the same settled outcomes and canonical journal state as running
//!    uninterrupted.
//!
//! On failure, the suite shrinks the schedule and prints the failing seed, invariant violation,
//! and minimized readable schedule.

mod common;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use serde_json::{Value, json};
use stead_engine::{
    CallKind, CallOutcome, ClockKey, Engine, ExecRequest, HostError, JournalStore, LoadedFolder,
    MemoryHost, MemoryJournalError, MetadataChange, NewRun, RunEnd, RunError, RunId, RunState,
    RunSubject, TimerTarget, VersionHash, VersionSource, WorkflowHost,
};

use common::{load, printed};

// ---------------------------------------------------------------------------
// Deterministic PRNG (SplitMix64)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, end: usize) -> usize {
        assert!(end > 0, "Rng::below requires end > 0");
        usize::try_from(self.next_u64() >> 33).unwrap() % end
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }

    fn derive(&mut self) -> u64 {
        self.next_u64()
    }
}

// ---------------------------------------------------------------------------
// Pool hierarchy & Workflow AST
// ---------------------------------------------------------------------------

/// Named Pools in canonical lock-order hierarchy (`P0 < P1 < P2 < P3`) so random awaited nested
/// compositions are deadlock-free unless the engine introduces a bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum PoolId {
    P0,
    P1,
    P2,
    P3,
}

impl PoolId {
    const ALL: [Self; 4] = [Self::P0, Self::P1, Self::P2, Self::P3];

    fn name(self) -> &'static str {
        match self {
            Self::P0 => "p0",
            Self::P1 => "p1",
            Self::P2 => "p2",
            Self::P3 => "p3",
        }
    }

    fn limit(self) -> u32 {
        match self {
            Self::P0 | Self::P1 => 1,
            Self::P2 | Self::P3 => 2,
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "p0" => Some(Self::P0),
            "p1" => Some(Self::P1),
            "p2" => Some(Self::P2),
            "p3" => Some(Self::P3),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    Step,
    StepTry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AwaitMode {
    Awaited,
    Caught,
    /// Stored in `h_<handle>` and awaited later via [`Op::AwaitHandle`], or left detached when
    /// `detached` is true.
    Unawaited {
        detached: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetrySpec {
    times: u32,
    backoff_secs: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopKind {
    Stop,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    Step {
        name: String,
        kind: StepKind,
        retry: Option<RetrySpec>,
        mode: AwaitMode,
        sets_seen: bool,
        store_write: Option<(String, String)>,
        /// Schedules a microtask throw inside the Step when exec returns a `"late"` marker,
        /// exercising `Thrown::late_step` after a Step returns.
        late_throw_on_marker: bool,
    },
    Sleep {
        name: String,
        duration_secs: u32,
        mode: AwaitMode,
    },
    Within {
        pool: PoolId,
        mode: AwaitMode,
        record_clock_title: bool,
        after_clock_title: bool,
        catch_clock_title: bool,
        body: Vec<Op>,
    },
    Parallel {
        branches: Vec<Vec<Op>>,
    },
    /// Direct host call in `onEnd` (optionally preceded by a Store set/get round-trip).
    DirectExec {
        tag: String,
        store_key: Option<String>,
    },
    AwaitHandle {
        handle: String,
        caught: bool,
        sets_seen: bool,
    },
    SetTitle {
        label: String,
        include_clock: bool,
    },
    SetTags(Vec<String>),
    SetSubject(String),
    Throw(String),
    /// Throws `message` only if the previously caught Step/Pool did not set `seen` to `expected`.
    ThrowIfFlagUnset {
        flag_step: String,
        message: String,
    },
    EndBody {
        kind: StopKind,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoleProgram {
    body: Vec<Op>,
    on_end: Option<Vec<Op>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkflowVersion {
    tag: String,
    concurrency: Option<u32>,
    resume_after_secs: Vec<u32>,
    roles: BTreeMap<String, RoleProgram>,
}

impl WorkflowVersion {
    fn has_on_end(&self) -> bool {
        self.roles.values().any(|role| role.on_end.is_some())
    }

    fn emit_ts(&self) -> String {
        let mut out = String::new();
        out.push_str(
            "import { workflow, step, sleep, within, title, tags, subject, exec, stop, skip, store, s } from \"stead\";\n",
        );

        let mut options = Vec::new();
        if let Some(limit) = self.concurrency {
            options.push(format!("concurrency: {limit}"));
        }
        let resumes: Vec<String> = self
            .resume_after_secs
            .iter()
            .map(|secs| format!("\"{secs} seconds\""))
            .collect();
        options.push(format!("resumeAfter: [{}]", resumes.join(", ")));

        if self.has_on_end() {
            let mut on_end_body = String::new();
            on_end_body.push_str("    const role = payload.role;\n");
            on_end_body.push_str("    const runIdx = payload.runIdx;\n");
            let mut first = true;
            for (role, prog) in &self.roles {
                let Some(ops) = &prog.on_end else {
                    continue;
                };
                let kw = if first { "if" } else { "else if" };
                first = false;
                let _ = writeln!(on_end_body, "    {kw} (role === {role:?}) {{");
                emit_role_fn(&mut on_end_body, ops, &self.tag, "onEnd", 6);
                on_end_body.push_str("    }\n");
            }
            options.push(format!(
                "async onEnd(payload: any, _end: any) {{\n{on_end_body}  }}"
            ));
        }

        let _ = writeln!(
            out,
            "export default workflow(\"example\", {{ {} }}, async (payload: any, _run: any) => {{",
            options.join(", ")
        );
        out.push_str("  const role = payload.role;\n");
        out.push_str("  const runIdx = payload.runIdx;\n");
        let mut first = true;
        for (role, prog) in &self.roles {
            let kw = if first { "if" } else { "else if" };
            first = false;
            let _ = writeln!(out, "  {kw} (role === {role:?}) {{");
            emit_role_fn(&mut out, &prog.body, &self.tag, "body", 4);
            out.push_str("  }\n");
        }
        out.push_str("  return \"none\";\n");
        out.push_str("});\n");
        out
    }
}

fn collect_handles_and_pools(
    ops: &[Op],
    handles: &mut BTreeSet<String>,
    pools: &mut BTreeSet<PoolId>,
    flags: &mut BTreeSet<String>,
    has_late_gate: &mut bool,
) {
    for op in ops {
        match op {
            Op::Step {
                name,
                mode: AwaitMode::Unawaited { detached: false },
                late_throw_on_marker,
                ..
            } => {
                handles.insert(name.clone());
                *has_late_gate |= *late_throw_on_marker;
            }
            Op::Step {
                late_throw_on_marker,
                ..
            } => {
                *has_late_gate |= *late_throw_on_marker;
            }
            Op::Sleep {
                name,
                mode: AwaitMode::Unawaited { detached: false },
                ..
            } => {
                handles.insert(name.clone());
            }
            Op::Within {
                pool, mode, body, ..
            } => {
                pools.insert(*pool);
                if matches!(mode, AwaitMode::Unawaited { detached: false }) {
                    handles.insert(pool.name().to_owned());
                }
                collect_handles_and_pools(body, handles, pools, flags, has_late_gate);
            }
            Op::Parallel { branches } => {
                for branch in branches {
                    collect_handles_and_pools(branch, handles, pools, flags, has_late_gate);
                }
            }
            Op::ThrowIfFlagUnset { flag_step, .. } => {
                flags.insert(flag_step.clone());
            }
            _ => {}
        }
    }
}

fn handles_awaited_in(ops: &[Op], out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            Op::AwaitHandle { handle, .. } => {
                out.insert(handle.clone());
            }
            Op::Within { body, .. } => handles_awaited_in(body, out),
            Op::Parallel { branches } => {
                for branch in branches {
                    handles_awaited_in(branch, out);
                }
            }
            _ => {}
        }
    }
}

fn emit_role_fn(out: &mut String, ops: &[Op], version_tag: &str, phase: &str, indent: usize) {
    let pad = " ".repeat(indent);
    let mut handles = BTreeSet::new();
    let mut pools = BTreeSet::new();
    let mut flags = BTreeSet::new();
    let mut has_late_gate = false;
    collect_handles_and_pools(
        ops,
        &mut handles,
        &mut pools,
        &mut flags,
        &mut has_late_gate,
    );

    let _ = writeln!(out, "{pad}let seen = \"\";");
    let _ = writeln!(out, "{pad}const trace: string[] = [];");
    let _ = writeln!(out, "{pad}const okSteps = new Set<string>();");
    for handle in &handles {
        let ident = sanitize_ident(handle);
        let _ = writeln!(out, "{pad}let h_{ident}: Promise<any> | undefined;");
    }
    if has_late_gate {
        let _ = writeln!(out, "{pad}let releaseLate!: () => void;");
        let _ = writeln!(
            out,
            "{pad}const lateGate = new Promise<void>((resolve) => {{ releaseLate = resolve; }});"
        );
    }

    let ctx = EmitCtx {
        version_tag,
        phase,
        awaited_pools: Vec::new(),
        enclosing_awaited_handles: BTreeSet::new(),
    };
    for op in ops {
        emit_op(out, op, &ctx, indent);
    }
    if has_late_gate {
        let _ = writeln!(out, "{pad}releaseLate();");
        let _ = writeln!(out, "{pad}await null;");
    }
    if phase == "body" {
        let _ = writeln!(
            out,
            "{pad}return `${{role}}:${{seen}}:${{trace.join(\",\")}}`;"
        );
    }
}

#[derive(Clone)]
struct EmitCtx<'a> {
    version_tag: &'a str,
    phase: &'a str,
    /// Lexically enclosing `within` Pools that genuinely await the current op (outer -> inner).
    awaited_pools: Vec<PoolId>,
    /// Unawaited handles that are awaited before the immediately enclosing `within` exits.
    enclosing_awaited_handles: BTreeSet<String>,
}

impl EmitCtx<'_> {
    fn awaited_pools_lit(&self) -> String {
        let names: Vec<&str> = self.awaited_pools.iter().map(|p| p.name()).collect();
        format!("{:?}", names.join(","))
    }
}

fn sanitize_ident(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn emit_op(out: &mut String, op: &Op, ctx: &EmitCtx<'_>, indent: usize) {
    let pad = " ".repeat(indent);
    match op {
        Op::Step {
            name,
            kind,
            retry,
            mode,
            sets_seen,
            store_write,
            late_throw_on_marker,
        } => {
            let awaited_by_parent = match mode {
                AwaitMode::Unawaited { detached: false } => {
                    ctx.enclosing_awaited_handles.contains(name)
                }
                AwaitMode::Unawaited { detached: true } => false,
                AwaitMode::Awaited | AwaitMode::Caught => true,
            };
            let step_ctx = if !awaited_by_parent {
                EmitCtx {
                    awaited_pools: Vec::new(),
                    ..ctx.clone()
                }
            } else {
                ctx.clone()
            };
            let fn_name = match kind {
                StepKind::Step => "step",
                StepKind::StepTry => "step.try",
            };
            let retry_opt = match retry {
                Some(RetrySpec {
                    times,
                    backoff_secs,
                }) => format!(", retry: {{ times: {times}, backoff: \"{backoff_secs} seconds\" }}"),
                None => String::new(),
            };
            let awaited_lit = step_ctx.awaited_pools_lit();
            let mut body = String::new();
            if let Some((key, val)) = store_write {
                let _ = write!(
                    body,
                    "await store.entry({key:?}, s.string()).set({val:?}); "
                );
            }
            let _ = write!(
                body,
                "const res = await exec(\"op\", [String(runIdx), {name:?}, {awaited_lit}, \"step\", {:?}, {:?}]); ",
                step_ctx.version_tag, step_ctx.phase
            );
            if *late_throw_on_marker {
                body.push_str(
                    "if (res.stdout.includes(\"late\")) { lateGate.then(() => { throw new Error(\"late boom\"); }); } ",
                );
            }
            body.push_str("return res.stdout;");

            let call_expr = format!(
                "{fn_name}({name:?}, {{ returns: s.string(){retry_opt} }}, async () => {{ {body} }})"
            );
            let wrapped = match (*kind, *sets_seen) {
                (StepKind::Step, true) => format!(
                    "{call_expr}.then((v: string) => {{ okSteps.add({name:?}); seen = v; trace.push(v); return v; }})"
                ),
                (StepKind::Step, false) => format!(
                    "{call_expr}.then((v: string) => {{ okSteps.add({name:?}); trace.push(v); return v; }})"
                ),
                (StepKind::StepTry, true) => format!(
                    "{call_expr}.then((r: any) => {{ if (r.outcome === \"done\") okSteps.add({name:?}); const v = r.outcome === \"done\" ? r.value : `try-err:${{r.reason}}`; seen = v; trace.push(v); return v; }})"
                ),
                (StepKind::StepTry, false) => format!(
                    "{call_expr}.then((r: any) => {{ if (r.outcome === \"done\") okSteps.add({name:?}); const v = r.outcome === \"done\" ? r.value : `try-err:${{r.reason}}`; trace.push(v); return v; }})"
                ),
            };
            match mode {
                AwaitMode::Awaited => {
                    let _ = writeln!(out, "{pad}await {wrapped};");
                }
                AwaitMode::Caught => {
                    let _ = writeln!(out, "{pad}try {{ await {wrapped}; }} catch {{}}");
                }
                AwaitMode::Unawaited { detached: true } => {
                    let _ = writeln!(out, "{pad}void {wrapped};");
                }
                AwaitMode::Unawaited { detached: false } => {
                    let ident = sanitize_ident(name);
                    let _ = writeln!(out, "{pad}h_{ident} = {wrapped};");
                }
            }
        }
        Op::Sleep {
            name,
            duration_secs,
            mode,
        } => {
            let expr = format!("sleep({name:?}, \"{duration_secs} seconds\")");
            match mode {
                AwaitMode::Awaited => {
                    let _ = writeln!(out, "{pad}await {expr};");
                }
                AwaitMode::Caught => {
                    let _ = writeln!(out, "{pad}try {{ await {expr}; }} catch {{}}");
                }
                AwaitMode::Unawaited { detached: true } => {
                    let _ = writeln!(out, "{pad}void {expr};");
                }
                AwaitMode::Unawaited { detached: false } => {
                    let ident = sanitize_ident(name);
                    let _ = writeln!(out, "{pad}h_{ident} = {expr};");
                }
            }
        }
        Op::Within {
            pool,
            mode,
            record_clock_title,
            after_clock_title,
            catch_clock_title,
            body,
        } => {
            let pname = pool.name();
            let limit = pool.limit();
            let awaited_by_parent = match mode {
                AwaitMode::Unawaited { detached: false } => {
                    ctx.enclosing_awaited_handles.contains(pname)
                }
                AwaitMode::Unawaited { detached: true } => false,
                AwaitMode::Awaited | AwaitMode::Caught => true,
            };
            let mut inner_awaited_handles = BTreeSet::new();
            handles_awaited_in(body, &mut inner_awaited_handles);
            let mut inner_ctx = ctx.clone();
            inner_ctx.enclosing_awaited_handles = inner_awaited_handles;
            if !awaited_by_parent {
                inner_ctx.awaited_pools = vec![*pool];
            } else {
                inner_ctx.awaited_pools.push(*pool);
            }

            let mut inner_code = String::new();
            let inner_pad = " ".repeat(indent + 2);
            if *record_clock_title {
                let _ = writeln!(inner_code, "{inner_pad}const t_{pname} = Date.now();");
                let _ = writeln!(
                    inner_code,
                    "{inner_pad}await title(`${{t_{pname}}}:{pname}:${{seen}}`);"
                );
            }
            for child in body {
                emit_op(&mut inner_code, child, &inner_ctx, indent + 2);
            }

            let call = format!(
                "within({pname:?}, {{ limit: {limit} }}, async () => {{\n{inner_code}{pad}}})"
            );
            match mode {
                AwaitMode::Awaited => {
                    let _ = writeln!(out, "{pad}await {call};");
                }
                AwaitMode::Caught => {
                    let _ = writeln!(out, "{pad}try {{");
                    let _ = writeln!(out, "{pad}  await {call};");
                    let _ = writeln!(out, "{pad}}} catch {{");
                    if *catch_clock_title {
                        let _ = writeln!(
                            out,
                            "{pad}  await title(`catch:${{Date.now()}}:{pname}:${{seen}}`);"
                        );
                    }
                    let _ = writeln!(out, "{pad}}}");
                }
                AwaitMode::Unawaited { detached: true } => {
                    let _ = writeln!(out, "{pad}void {call};");
                }
                AwaitMode::Unawaited { detached: false } => {
                    let ident = sanitize_ident(pname);
                    let _ = writeln!(out, "{pad}h_{ident} = {call};");
                }
            }
            if *after_clock_title {
                let _ = writeln!(
                    out,
                    "{pad}await title(`after:${{Date.now()}}:{pname}:${{seen}}`);"
                );
            }
        }
        Op::Parallel { branches } => {
            let _ = writeln!(out, "{pad}await Promise.all([");
            for branch in branches {
                let _ = writeln!(out, "{pad}  (async () => {{");
                for child in branch {
                    emit_op(out, child, ctx, indent + 4);
                }
                let _ = writeln!(out, "{pad}  }})(),");
            }
            let _ = writeln!(out, "{pad}]);");
        }
        Op::DirectExec { tag, store_key } => {
            if let Some(key) = store_key {
                let _ = writeln!(
                    out,
                    "{pad}await store.entry({key:?}, s.string()).set({tag:?});"
                );
                let _ = writeln!(out, "{pad}await store.entry({key:?}, s.string()).get();");
            }
            let awaited_lit = ctx.awaited_pools_lit();
            let _ = writeln!(
                out,
                "{pad}await exec(\"op\", [String(runIdx), {tag:?}, {awaited_lit}, \"direct\", {:?}, {:?}]);",
                ctx.version_tag, ctx.phase
            );
        }
        Op::AwaitHandle {
            handle,
            caught,
            sets_seen,
        } => {
            let ident = sanitize_ident(handle);
            let await_stmt = if *sets_seen {
                format!(
                    "const hv_{ident} = await h_{ident}; if (typeof hv_{ident} === \"string\") seen = hv_{ident};"
                )
            } else {
                format!("await h_{ident};")
            };
            if *caught {
                let _ = writeln!(out, "{pad}try {{ {await_stmt} }} catch {{}}");
            } else {
                let _ = writeln!(out, "{pad}{await_stmt}");
            }
        }
        Op::SetTitle {
            label,
            include_clock,
        } => {
            if *include_clock {
                let _ = writeln!(
                    out,
                    "{pad}await title(`{label}:${{Date.now()}}:${{seen}}`);"
                );
            } else {
                let _ = writeln!(out, "{pad}await title({label:?});");
            }
        }
        Op::SetTags(list) => {
            let _ = writeln!(out, "{pad}await tags({list:?});");
        }
        Op::SetSubject(url) => {
            let _ = writeln!(out, "{pad}await subject({url:?});");
        }
        Op::Throw(msg) => {
            let _ = writeln!(out, "{pad}throw new Error({msg:?});");
        }
        Op::ThrowIfFlagUnset { flag_step, message } => {
            let _ = writeln!(
                out,
                "{pad}if (!okSteps.has({flag_step:?})) throw new Error({message:?});"
            );
        }
        Op::EndBody { kind, reason } => match kind {
            StopKind::Stop => {
                let _ = writeln!(out, "{pad}stop({reason:?});");
            }
            StopKind::Skip => {
                let _ = writeln!(out, "{pad}skip({reason:?});");
            }
        },
    }
}

// ---------------------------------------------------------------------------
// Execution plan, Schedule ops, and Scenario specification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ExecRule {
    /// Fail whenever `resume_epoch[run]` is in this set (for Run-level pause/resume retries).
    fail_epochs: BTreeSet<u32>,
    /// Fail while journaled `call.retrying.failed < fail_step_attempts_below` (Step-level retry).
    fail_step_attempts_below: u32,
    /// Fail whenever the executing workflow version tag is in this set.
    fail_versions: BTreeSet<String>,
    /// If true and `resume_epoch == 0`, return `"late"` in stdout so `late_throw_on_marker` fires.
    emit_late_on_epoch0: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunPlan {
    id: String,
    role: String,
    exec_rules: BTreeMap<String, ExecRule>,
}

/// Known existing engine defects discovered by this generated-schedule suite that have not been
/// fixed yet. When a defect is fixed, [`every_known_defect_reproduces_a_failure`] fails so the
/// carve-out is removed and strict checking covers that interleaving too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum KnownDefect {
    /// `cancel_run` (`crates/stead-engine/src/controls.rs`) immediately releases a cancelled Run's
    /// held Pool places and wakes queued waiters before the cancelled Run's live `Drive` drops its
    /// in-flight `exec()` future and before `stop_agents` runs, allowing a waiter polled first to
    /// execute concurrently inside a `limit: 1` Pool.
    CancelReleasesHeldPoolBeforeStop,
}

impl KnownDefect {
    const ALL: [Self; 1] = [Self::CancelReleasesHeldPoolBeforeStop];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BugClass {
    /// B4 / R2-1a: deadlock promoting an ended `PoolState::Replaying` (detached step in ended Pool).
    B4R21EndedReplayingPool,
    /// B4 / R2-1b: leaked dropped held Pool across crash/restart after `Loaded::begin`.
    B4R21DroppedHeldPoolAfterCrash,
    /// B4 / R2-1c: upgrading an uncapped Pool holder to a concurrency-capped version.
    B4R21UncappedToConcurrencyUpgrade,
    /// R2-3: drive-wide replay order breaking nested / post-higher-order retried Pools.
    R23NestedPostHigherOrderRetriedPool,
    /// R3-1: releasing a legitimately held Pool while a direct `onEnd` host call is in flight.
    R31OnEndDirectHostCallHeldPool,
    /// R4-1: unawaited held inner Pool inside a settled outer Pool on restart.
    R41UnawaitedHeldInnerPoolRestart,
    /// R5-1: retried unawaited within/step/step.try and cancelling queued reacquisition on PoolEnded.
    R51RetriedUnawaitedAndCancelReacquire,
    /// R6-1: skipping enclosing Replaying Pool (AB-BA deadlock & limit:1 mutual exclusion).
    R61ReacquireEnclosingOuterFirst,
    /// R6-2: replay-order divergence in `cancel_reacquiring_pool` / `finish_reacquiring_pool`.
    R62ReacquiringPoolReplayOrder,
}

impl BugClass {
    const ALL: [Self; 9] = [
        Self::B4R21EndedReplayingPool,
        Self::B4R21DroppedHeldPoolAfterCrash,
        Self::B4R21UncappedToConcurrencyUpgrade,
        Self::R23NestedPostHigherOrderRetriedPool,
        Self::R31OnEndDirectHostCallHeldPool,
        Self::R41UnawaitedHeldInnerPoolRestart,
        Self::R51RetriedUnawaitedAndCancelReacquire,
        Self::R61ReacquireEnclosingOuterFirst,
        Self::R62ReacquiringPoolReplayOrder,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScheduleOp {
    DeployVersion {
        version: usize,
    },
    StartRun {
        run: usize,
    },
    PollRun {
        run: usize,
    },
    PollAll {
        reverse: bool,
    },
    GateExec {
        run: usize,
        tag: String,
    },
    ReleaseExec {
        run: usize,
        tag: String,
    },
    Advance {
        secs: u64,
    },
    AdvanceNextTimer,
    Restart {
        reverse_reattach: bool,
    },
    Upgrade {
        run: usize,
    },
    RepinAfterCrash {
        run: usize,
        version: usize,
    },
    Resume {
        run: usize,
    },
    ResumeLatest {
        run: usize,
    },
    Cancel {
        run: usize,
        reason: String,
    },
    /// Mid-run leak assertion: `run` must not currently hold `pool` in `run_pool_places`.
    AssertPoolNotHeld {
        run: usize,
        pool: PoolId,
    },
    /// Mid-run preservation assertion: `run` must currently hold `pool` in `pool_places`.
    AssertPoolHeld {
        run: usize,
        pool: PoolId,
    },
    /// Mid-run check: `run` must NOT have acquired or queued on `pool`.
    AssertPoolAbsentForRun {
        run: usize,
        pool: PoolId,
    },
    /// Records a runtime witness that the current schedule reached `bug_class`.
    Witness(BugClass),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Scenario {
    seed: u64,
    suite: &'static str,
    versions: Vec<WorkflowVersion>,
    runs: Vec<RunPlan>,
    initial_gates: BTreeSet<(usize, String)>,
    ops: Vec<ScheduleOp>,
    /// Whether `RunState::Held` is an accepted settled state at the end of drain.
    allow_held_end: bool,
    /// Whether stripping `ScheduleOp::Restart` from `ops` yields a valid uninterrupted baseline
    /// that must match the restarted run's canonical [`JournalSnapshot`] (Invariant 4).
    compare_without_restarts: bool,
    /// Optional bug-class tags expected to be exercised by this scenario's grammar.
    bug_classes: BTreeSet<BugClass>,
}

impl Scenario {
    fn format_readable(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "seed: {:#018x} (suite: {})", self.seed, self.suite);
        if !self.bug_classes.is_empty() {
            let _ = writeln!(s, "bug_classes: {:?}", self.bug_classes);
        }
        let _ = writeln!(s, "versions ({}):", self.versions.len());
        for (idx, v) in self.versions.iter().enumerate() {
            let _ = writeln!(
                s,
                "  v{idx} [tag={}, concurrency={:?}, resume_after={:?}s, has_on_end={}]",
                v.tag,
                v.concurrency,
                v.resume_after_secs,
                v.has_on_end()
            );
            for (role, prog) in &v.roles {
                let _ = writeln!(s, "    role {role}: body={:?}", prog.body);
                if let Some(on_end) = &prog.on_end {
                    let _ = writeln!(s, "    role {role}: on_end={on_end:?}");
                }
            }
        }
        let _ = writeln!(s, "runs ({}):", self.runs.len());
        for (idx, r) in self.runs.iter().enumerate() {
            let _ = writeln!(
                s,
                "  r{idx} (id={}, role={}, exec_rules={:?})",
                r.id, r.role, r.exec_rules
            );
        }
        if !self.initial_gates.is_empty() {
            let _ = writeln!(s, "initial_gates: {:?}", self.initial_gates);
        }
        let _ = writeln!(s, "ops ({}):", self.ops.len());
        for (idx, op) in self.ops.iter().enumerate() {
            let _ = writeln!(s, "  {idx:02}: {op:?}");
        }
        s
    }

    fn scan_grammar(&self, cov: &mut Coverage) {
        for v in &self.versions {
            for prog in v.roles.values() {
                scan_ops(&prog.body, 0, cov);
                if let Some(on_end) = &prog.on_end {
                    scan_ops(on_end, 0, cov);
                }
            }
        }
        for op in &self.ops {
            match op {
                ScheduleOp::Restart { .. } => cov.restarts += 1,
                ScheduleOp::Upgrade { .. }
                | ScheduleOp::ResumeLatest { .. }
                | ScheduleOp::RepinAfterCrash { .. } => cov.upgrades += 1,
                ScheduleOp::Cancel { .. } => cov.cancellations += 1,
                _ => {}
            }
        }
        for &bc in &self.bug_classes {
            *cov.bug_classes.entry(bc).or_default() += 1;
        }
    }
}

fn scan_ops(ops: &[Op], pool_depth: usize, cov: &mut Coverage) {
    for op in ops {
        match op {
            Op::Step { kind, mode, .. } => match (kind, mode) {
                (StepKind::Step, AwaitMode::Unawaited { .. }) => cov.unawaited_step += 1,
                (StepKind::Step, _) => cov.awaited_step += 1,
                (StepKind::StepTry, AwaitMode::Unawaited { .. }) => {
                    cov.step_try += 1;
                    cov.unawaited_step_try += 1;
                }
                (StepKind::StepTry, _) => cov.step_try += 1,
            },
            Op::Within {
                pool, mode, body, ..
            } => {
                if pool_depth >= 1 {
                    cov.nested_pools += 1;
                }
                if pool.limit() == 1 {
                    cov.pool_limit_1_grammar += 1;
                } else {
                    cov.pool_limit_2_grammar += 1;
                }
                if matches!(mode, AwaitMode::Unawaited { .. }) {
                    cov.unawaited_within += 1;
                } else {
                    cov.awaited_within += 1;
                }
                scan_ops(body, pool_depth + 1, cov);
            }
            Op::Parallel { branches } => {
                for branch in branches {
                    scan_ops(branch, pool_depth, cov);
                }
            }
            Op::DirectExec { .. } => cov.on_end_direct_host_call += 1,
            Op::Sleep { .. } => cov.sleep_grammar += 1,
            Op::EndBody { .. } => cov.stops_or_skips += 1,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Canonical Journal Snapshot (for Invariant 4: Restart/Replay Equivalence)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum OutcomeSnapshot {
    Done(Option<Value>),
    Failed {
        name: Option<String>,
        message: String,
        calls: Vec<String>,
        retry: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct CallSnapshot {
    kind: CallKind,
    on_end: bool,
    entered_order: Option<u64>,
    settled_order: Option<u64>,
    outcome: Option<OutcomeSnapshot>,
    retrying_failed: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MetadataSnapshot {
    sequence: u64,
    on_end: bool,
    step: Option<String>,
    after: Option<String>,
    ordinal: u32,
    change: MetadataChange,
}

#[derive(Debug, Clone, PartialEq)]
struct RunSnapshot {
    state: RunState,
    end: Option<RunEnd>,
    result: Option<Value>,
    error_name: Option<String>,
    error_message: Option<String>,
    title: Option<String>,
    tags: Vec<String>,
    subject: Option<RunSubject>,
    calls: BTreeMap<String, CallSnapshot>,
    metadata_updates: Vec<MetadataSnapshot>,
    clock_reads: BTreeMap<ClockKey, f64>,
}

#[derive(Debug, Clone, PartialEq)]
struct JournalSnapshot {
    runs: BTreeMap<String, RunSnapshot>,
    store: BTreeMap<String, Value>,
}

impl JournalSnapshot {
    async fn capture(host: &MemoryHost, run_ids: &[RunId]) -> Self {
        let ids: Vec<RunId> = run_ids.to_vec();
        host.transact(move |tx| {
            let mut runs = BTreeMap::new();
            for id in &ids {
                let Some(run) = tx.run(id)? else {
                    continue;
                };
                let mut calls = BTreeMap::new();
                for call in tx.calls(id)? {
                    let (settled_order, outcome) = match call.settled {
                        Some(s) => (
                            Some(s.order),
                            Some(match s.outcome {
                                CallOutcome::Done { value } => OutcomeSnapshot::Done(value),
                                CallOutcome::Failed {
                                    error,
                                    calls,
                                    retry,
                                } => OutcomeSnapshot::Failed {
                                    name: error.name,
                                    message: error.message,
                                    calls,
                                    retry,
                                },
                            }),
                        ),
                        None => (None, None),
                    };
                    calls.insert(
                        call.name,
                        CallSnapshot {
                            kind: call.kind,
                            on_end: call.on_end,
                            entered_order: call.entered_order,
                            settled_order,
                            outcome,
                            retrying_failed: call.retrying.map(|r| r.failed),
                        },
                    );
                }
                let metadata_updates = tx
                    .metadata_updates(id)?
                    .into_iter()
                    .map(|m| MetadataSnapshot {
                        sequence: m.sequence,
                        on_end: m.on_end,
                        step: m.step,
                        after: m.after,
                        ordinal: m.ordinal,
                        change: m.change,
                    })
                    .collect();
                let clock_reads = tx
                    .clock_reads(id)?
                    .into_iter()
                    .map(|r| (r.key, r.value))
                    .collect();
                runs.insert(
                    id.as_str().to_owned(),
                    RunSnapshot {
                        state: run.state,
                        end: run.end,
                        result: run.result,
                        error_name: run.error.as_ref().and_then(|e| e.name.clone()),
                        error_message: run.error.as_ref().map(|e| e.message.clone()),
                        title: run.title,
                        tags: run.tags,
                        subject: run.subject,
                        calls,
                        metadata_updates,
                        clock_reads,
                    },
                );
            }
            let store = tx
                .store_entries("")?
                .into_iter()
                .map(|entry| (entry.key, entry.value))
                .collect();
            Ok(Self { runs, store })
        })
        .await
        .unwrap()
    }
}

// ---------------------------------------------------------------------------
// Coverage tracking (runtime-witnessed + structural grammar)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct Coverage {
    scenarios_played: usize,
    scenarios_skipped: usize,
    nested_pools: usize,
    pool_limit_1: usize,
    pool_limit_2: usize,
    pool_limit_1_grammar: usize,
    pool_limit_2_grammar: usize,
    awaited_within: usize,
    unawaited_within: usize,
    awaited_step: usize,
    unawaited_step: usize,
    step_try: usize,
    unawaited_step_try: usize,
    step_retry_backoff: usize,
    run_pause_resume: usize,
    sleep_waits: usize,
    sleep_grammar: usize,
    on_end_direct_host_call: usize,
    concurrency_cap_contention: usize,
    cancellations: usize,
    stops_or_skips: usize,
    restarts: usize,
    upgrades: usize,
    restart_equivalence_cuts: usize,
    uninterrupted_vs_restarted_checks: usize,
    bug_classes: BTreeMap<BugClass, usize>,
}

impl Coverage {
    fn merge(&mut self, other: &Self) {
        self.scenarios_played += other.scenarios_played;
        self.scenarios_skipped += other.scenarios_skipped;
        self.nested_pools += other.nested_pools;
        self.pool_limit_1 += other.pool_limit_1;
        self.pool_limit_2 += other.pool_limit_2;
        self.pool_limit_1_grammar += other.pool_limit_1_grammar;
        self.pool_limit_2_grammar += other.pool_limit_2_grammar;
        self.awaited_within += other.awaited_within;
        self.unawaited_within += other.unawaited_within;
        self.awaited_step += other.awaited_step;
        self.unawaited_step += other.unawaited_step;
        self.step_try += other.step_try;
        self.unawaited_step_try += other.unawaited_step_try;
        self.step_retry_backoff += other.step_retry_backoff;
        self.run_pause_resume += other.run_pause_resume;
        self.sleep_waits += other.sleep_waits;
        self.sleep_grammar += other.sleep_grammar;
        self.on_end_direct_host_call += other.on_end_direct_host_call;
        self.concurrency_cap_contention += other.concurrency_cap_contention;
        self.cancellations += other.cancellations;
        self.stops_or_skips += other.stops_or_skips;
        self.restarts += other.restarts;
        self.upgrades += other.upgrades;
        self.restart_equivalence_cuts += other.restart_equivalence_cuts;
        self.uninterrupted_vs_restarted_checks += other.uninterrupted_vs_restarted_checks;
        for (&bc, &count) in &other.bug_classes {
            *self.bug_classes.entry(bc).or_default() += count;
        }
    }
}

// ---------------------------------------------------------------------------
// Cooperative Single-Threaded Multi-Run Runner & Invariant Checker
// ---------------------------------------------------------------------------

struct WakeFlag(AtomicBool);

impl WakeFlag {
    fn new() -> Arc<Self> {
        Arc::new(Self(AtomicBool::new(false)))
    }

    fn take(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }
}

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

type DriveFuture = Pin<Box<dyn Future<Output = Result<RunState, RunError<MemoryJournalError>>>>>;

struct LiveDrive {
    future: DriveFuture,
    waker_flag: Arc<WakeFlag>,
}

struct PendingExec {
    run_idx: usize,
    tag: String,
    waker: Option<Waker>,
}

struct ExecState {
    next_exec_id: u64,
    rules: Vec<BTreeMap<String, ExecRule>>,
    run_ids: Vec<RunId>,
    version_concurrency: BTreeMap<String, Option<u32>>,
    gated: BTreeSet<(usize, String)>,
    pending: BTreeMap<u64, PendingExec>,
    active_awaited_pool_execs: BTreeMap<PoolId, BTreeMap<u64, usize>>,
    active_concurrency_execs: BTreeMap<u64, (usize, u32)>,
    resume_epoch: Vec<u32>,
    violation: Option<String>,
    saw_on_end_direct_exec: bool,
    saw_step_retry_attempt: bool,
}

struct ActiveExecGuard {
    state: Rc<RefCell<ExecState>>,
    exec_id: u64,
    awaited_pools: Vec<PoolId>,
    has_concurrency: bool,
}

impl Drop for ActiveExecGuard {
    fn drop(&mut self) {
        let mut st = self.state.borrow_mut();
        st.pending.remove(&self.exec_id);
        for pool in &self.awaited_pools {
            if let Some(map) = st.active_awaited_pool_execs.get_mut(pool) {
                map.remove(&self.exec_id);
            }
        }
        if self.has_concurrency {
            st.active_concurrency_execs.remove(&self.exec_id);
        }
    }
}

struct CompiledScenario {
    folders: Vec<LoadedFolder>,
    version_concurrency_by_hash: BTreeMap<VersionHash, Option<u32>>,
}

async fn compile_scenario(
    scenario: &Scenario,
    cache: &mut BTreeMap<String, LoadedFolder>,
) -> CompiledScenario {
    let mut folders = Vec::with_capacity(scenario.versions.len());
    let mut version_concurrency_by_hash = BTreeMap::new();
    for version in &scenario.versions {
        let ts = version.emit_ts();
        let folder = if let Some(cached) = cache.get(&ts) {
            cached.clone()
        } else {
            let loaded = load(&ts).await;
            cache.insert(ts, loaded.clone());
            loaded
        };
        let entry = folder.entry("example.ts").unwrap();
        version_concurrency_by_hash.insert(entry.version.clone(), version.concurrency);
        folders.push(folder);
    }
    CompiledScenario {
        folders,
        version_concurrency_by_hash,
    }
}

#[derive(Debug)]
struct RunOutcomeReport {
    snapshot: JournalSnapshot,
    coverage: Coverage,
    /// Op indices `0..=scenario.ops.len()` at which active drives are genuinely resting with no
    /// pending wakes, due timers, or unapplied `upgrade_to` — valid restart-equivalence cuts.
    equivalence_cuts: Vec<usize>,
}

struct Runner<'a> {
    scenario: &'a Scenario,
    compiled: &'a CompiledScenario,
    host: Rc<MemoryHost>,
    engine: Rc<Engine<MemoryHost>>,
    exec_state: Rc<RefCell<ExecState>>,
    run_ids: Vec<RunId>,
    started: Vec<bool>,
    has_polled: Vec<bool>,
    live_drives: BTreeMap<usize, LiveDrive>,
    drive_order: Vec<usize>,
    coverage: Coverage,
}

impl<'a> Runner<'a> {
    fn new(scenario: &'a Scenario, compiled: &'a CompiledScenario) -> Self {
        let host = Rc::new(MemoryHost::new());
        if let Some(first) = compiled.folders.first() {
            host.set_workflows(first.clone());
        }
        let run_ids: Vec<RunId> = scenario.runs.iter().map(|r| RunId::new(&r.id)).collect();
        let rules: Vec<BTreeMap<String, ExecRule>> =
            scenario.runs.iter().map(|r| r.exec_rules.clone()).collect();
        let version_concurrency = scenario
            .versions
            .iter()
            .map(|v| (v.tag.clone(), v.concurrency))
            .collect();
        let exec_state = Rc::new(RefCell::new(ExecState {
            next_exec_id: 1,
            rules,
            run_ids: run_ids.clone(),
            version_concurrency,
            gated: scenario.initial_gates.clone(),
            pending: BTreeMap::new(),
            active_awaited_pool_execs: BTreeMap::new(),
            active_concurrency_execs: BTreeMap::new(),
            resume_epoch: vec![0; scenario.runs.len()],
            violation: None,
            saw_on_end_direct_exec: false,
            saw_step_retry_attempt: false,
        }));

        install_exec_script(&host, Rc::clone(&exec_state));
        let engine = Rc::new(Engine::new(Rc::clone(&host)));
        let run_count = scenario.runs.len();
        Self {
            scenario,
            compiled,
            host,
            engine,
            exec_state,
            run_ids,
            started: vec![false; run_count],
            has_polled: vec![false; run_count],
            live_drives: BTreeMap::new(),
            drive_order: Vec::new(),
            coverage: Coverage::default(),
        }
    }

    async fn run_all(
        mut self,
        extra_restarts: &[(usize, bool)],
        clock_shift_on_restart_secs: u64,
    ) -> Result<RunOutcomeReport, String> {
        let mut equivalence_cuts = Vec::new();
        for (op_idx, op) in self.scenario.ops.iter().enumerate() {
            for &(cut_at, reverse) in extra_restarts {
                if cut_at == op_idx {
                    if clock_shift_on_restart_secs > 0 {
                        self.host
                            .advance(Duration::from_secs(clock_shift_on_restart_secs));
                    }
                    self.perform_restart(reverse).await?;
                    self.check_step_invariants(&format!("extra_restart@{op_idx}"))
                        .await?;
                }
            }
            self.apply_op(op_idx, op).await?;
            self.check_step_invariants(&format!("op {op_idx}: {op:?}"))
                .await?;
            if self.is_equivalence_cut_point().await {
                equivalence_cuts.push(op_idx + 1);
            }
        }
        for &(cut_at, reverse) in extra_restarts {
            if cut_at == self.scenario.ops.len() {
                if clock_shift_on_restart_secs > 0 {
                    self.host
                        .advance(Duration::from_secs(clock_shift_on_restart_secs));
                }
                self.perform_restart(reverse).await?;
                self.check_step_invariants("extra_restart@end").await?;
            }
        }

        self.drain().await?;
        self.check_post_settle_invariants().await?;

        self.coverage.scenarios_played = 1;
        {
            let st = self.exec_state.borrow();
            if st.saw_on_end_direct_exec {
                self.coverage.on_end_direct_host_call += 1;
            }
            if st.saw_step_retry_attempt {
                self.coverage.step_retry_backoff += 1;
            }
        }
        let snapshot = JournalSnapshot::capture(&self.host, &self.run_ids).await;
        Ok(RunOutcomeReport {
            snapshot,
            coverage: self.coverage,
            equivalence_cuts,
        })
    }

    async fn is_equivalence_cut_point(&self) -> bool {
        if self.live_drives.is_empty() {
            return false;
        }
        // Require every live drive to have been polled at least once and to be genuinely resting
        // (no pending wake flag, no due timer at `now`, no unapplied `upgrade_to`).
        for (&idx, drive) in &self.live_drives {
            if !self.has_polled[idx] || drive.waker_flag.0.load(Ordering::SeqCst) {
                return false;
            }
        }
        let now = self.host.now();
        let ids: Vec<RunId> = self
            .live_drives
            .keys()
            .map(|&i| self.run_ids[i].clone())
            .collect();
        self.host
            .transact(move |tx| {
                if !tx.due_timers(now)?.is_empty() {
                    return Ok(false);
                }
                for id in &ids {
                    if let Some(run) = tx.run(id)?
                        && run.upgrade_to.is_some()
                    {
                        return Ok(false);
                    }
                }
                Ok(true)
            })
            .await
            .unwrap()
    }

    async fn apply_op(&mut self, op_idx: usize, op: &ScheduleOp) -> Result<(), String> {
        match op {
            ScheduleOp::DeployVersion { version } => {
                self.host
                    .set_workflows(self.compiled.folders[*version].clone());
            }
            ScheduleOp::StartRun { run } => {
                if self.started[*run] {
                    return Ok(());
                }
                let plan = &self.scenario.runs[*run];
                let new = NewRun {
                    id: self.run_ids[*run].clone(),
                    workflow: "example".to_owned(),
                    key: Some(plan.id.clone()),
                    payload: json!({ "role": plan.role, "runIdx": *run }),
                };
                self.engine
                    .start(new)
                    .await
                    .map_err(|err| format!("op {op_idx}: start r{run} failed: {err}"))?;
                self.started[*run] = true;
                self.ensure_drive(*run);
            }
            ScheduleOp::PollRun { run } => {
                if self.started[*run] {
                    self.poll_run(*run).await?;
                }
            }
            ScheduleOp::PollAll { reverse } => {
                self.poll_all_active(*reverse).await?;
            }
            ScheduleOp::GateExec { run, tag } => {
                self.exec_state
                    .borrow_mut()
                    .gated
                    .insert((*run, tag.clone()));
            }
            ScheduleOp::ReleaseExec { run, tag } => {
                self.release_exec(*run, tag);
            }
            ScheduleOp::Advance { secs } => {
                self.host.advance(Duration::from_secs(*secs));
                self.activate_due_resumes().await;
            }
            ScheduleOp::AdvanceNextTimer => {
                if let Some(due) = self.earliest_timer().await {
                    let now = self.host.now();
                    if due > now {
                        self.host.advance(Duration::from_millis((due - now) as u64));
                    }
                    self.activate_due_resumes().await;
                }
            }
            ScheduleOp::Restart { reverse_reattach } => {
                self.perform_restart(*reverse_reattach).await?;
            }
            ScheduleOp::Upgrade { run } => {
                if self.started[*run] {
                    let state = self.run_state(*run).await;
                    if matches!(state, Some(RunState::Running | RunState::Waiting)) {
                        self.engine
                            .upgrade(&self.run_ids[*run])
                            .await
                            .map_err(|err| format!("op {op_idx}: upgrade r{run} failed: {err}"))?;
                        self.coverage.upgrades += 1;
                    }
                }
            }
            ScheduleOp::RepinAfterCrash { run, version } => {
                if self.started[*run] {
                    // Crash all live drives so the fresh Engine boots directly on the repinned
                    // version (simulating crash immediately after `Loaded::begin` switched version).
                    self.live_drives.clear();
                    self.drive_order.clear();
                    self.exec_state.borrow_mut().pending.clear();
                    self.engine = Rc::new(Engine::new(Rc::clone(&self.host)));
                    self.coverage.restarts += 1;

                    let entry = self.compiled.folders[*version]
                        .entry("example.ts")
                        .unwrap()
                        .clone();
                    let source = VersionSource {
                        version: entry.version,
                        entry_path: entry.path,
                        sources: entry.sources,
                    };
                    let id = self.run_ids[*run].clone();
                    self.host
                        .transact(move |tx| {
                            tx.put_version(&source)?;
                            if let Some(mut r) = tx.run(&id)?
                                && !r.state.is_finished()
                            {
                                r.version = source.version;
                                r.upgrade_to = None;
                                tx.put_run(&r)?;
                            }
                            Ok(())
                        })
                        .await
                        .unwrap();
                    self.coverage.upgrades += 1;
                }
            }
            ScheduleOp::Resume { run } => {
                if self.started[*run] {
                    let state = self.run_state(*run).await;
                    if matches!(state, Some(RunState::Paused | RunState::Held)) {
                        self.engine
                            .resume(&self.run_ids[*run])
                            .await
                            .map_err(|err| format!("op {op_idx}: resume r{run} failed: {err}"))?;
                        self.exec_state.borrow_mut().resume_epoch[*run] += 1;
                        self.coverage.run_pause_resume += 1;
                        self.ensure_drive(*run);
                    }
                }
            }
            ScheduleOp::ResumeLatest { run } => {
                if self.started[*run] {
                    let state = self.run_state(*run).await;
                    if matches!(state, Some(RunState::Paused | RunState::Held)) {
                        self.engine
                            .resume_latest(&self.run_ids[*run])
                            .await
                            .map_err(|err| {
                                format!("op {op_idx}: resume_latest r{run} failed: {err}")
                            })?;
                        self.exec_state.borrow_mut().resume_epoch[*run] += 1;
                        self.coverage.run_pause_resume += 1;
                        self.coverage.upgrades += 1;
                        self.ensure_drive(*run);
                    }
                }
            }
            ScheduleOp::Cancel { run, reason } => {
                if self.started[*run] {
                    let state = self.run_state(*run).await;
                    if state.is_some_and(|s| !s.is_finished()) {
                        match self
                            .engine
                            .cancel(&self.run_ids[*run], reason.clone())
                            .await
                        {
                            Ok(RunState::Running) => {
                                self.coverage.cancellations += 1;
                                self.ensure_drive(*run);
                            }
                            Ok(_) => {
                                self.coverage.cancellations += 1;
                            }
                            Err(RunError::Ending(_) | RunError::Finished(_)) => {}
                            Err(err) => {
                                return Err(format!("op {op_idx}: cancel r{run} failed: {err}"));
                            }
                        }
                    }
                }
            }
            ScheduleOp::AssertPoolNotHeld { run, pool } => {
                if self.started[*run] {
                    let id = self.run_ids[*run].clone();
                    let places = self
                        .host
                        .transact(move |tx| tx.run_pool_places(&id))
                        .await
                        .unwrap();
                    let still_held = places.iter().any(|p| p.pool == pool.name() && p.held);
                    if still_held {
                        return Err(format!(
                            "LEAK (Invariant 3): r{run} still holds dropped Pool '{}' mid-run: {places:?}",
                            pool.name()
                        ));
                    }
                }
            }
            ScheduleOp::AssertPoolHeld { run, pool } => {
                if self.started[*run] {
                    let pool = *pool;
                    let id = self.run_ids[*run].clone();
                    let places = self
                        .host
                        .transact(move |tx| tx.pool_places(pool.name()))
                        .await
                        .unwrap();
                    let holds = places.iter().any(|p| p.run == id && p.held);
                    if !holds {
                        return Err(format!(
                            "POOL PRESERVATION failed at op {op_idx}: expected r{run} to hold Pool '{}', places={places:?}",
                            pool.name()
                        ));
                    }
                }
            }
            ScheduleOp::AssertPoolAbsentForRun { run, pool } => {
                if self.started[*run] {
                    let pool = *pool;
                    let id = self.run_ids[*run].clone();
                    let places = self
                        .host
                        .transact(move |tx| tx.pool_places(pool.name()))
                        .await
                        .unwrap();
                    let present = places.iter().any(|p| p.run == id);
                    if present {
                        return Err(format!(
                            "POOL ORDERING failed at op {op_idx}: expected r{run} absent from Pool '{}', places={places:?}",
                            pool.name()
                        ));
                    }
                }
            }
            ScheduleOp::Witness(bug_class) => {
                *self.coverage.bug_classes.entry(*bug_class).or_default() += 1;
            }
        }
        Ok(())
    }

    fn ensure_drive(&mut self, run_idx: usize) {
        if self.live_drives.contains_key(&run_idx) {
            return;
        }
        let engine = Rc::clone(&self.engine);
        let id = self.run_ids[run_idx].clone();
        let future = Box::pin(async move { engine.drive(&id).await });
        self.live_drives.insert(
            run_idx,
            LiveDrive {
                future,
                waker_flag: WakeFlag::new(),
            },
        );
        self.has_polled[run_idx] = false;
        if !self.drive_order.contains(&run_idx) {
            self.drive_order.push(run_idx);
        }
    }

    async fn perform_restart(&mut self, reverse_reattach: bool) -> Result<(), String> {
        let mut to_reattach: Vec<usize> = self
            .drive_order
            .iter()
            .copied()
            .filter(|idx| self.live_drives.contains_key(idx))
            .collect();
        self.live_drives.clear();
        self.drive_order.clear();
        self.exec_state.borrow_mut().pending.clear();
        self.engine = Rc::new(Engine::new(Rc::clone(&self.host)));
        self.coverage.restarts += 1;

        if reverse_reattach {
            to_reattach.reverse();
        }
        for run_idx in to_reattach {
            let state = self.run_state(run_idx).await;
            if matches!(state, Some(RunState::Running | RunState::Waiting)) {
                self.ensure_drive(run_idx);
                if self.has_polled[run_idx] {
                    self.poll_run(run_idx).await?;
                }
            }
        }
        self.poll_woken_until_rest().await?;
        Ok(())
    }

    fn release_exec(&mut self, run_idx: usize, tag: &str) {
        let mut st = self.exec_state.borrow_mut();
        st.gated.remove(&(run_idx, tag.to_owned()));
        let wakers: Vec<Waker> = st
            .pending
            .values_mut()
            .filter(|p| p.run_idx == run_idx && p.tag == tag)
            .filter_map(|p| p.waker.take())
            .collect();
        drop(st);
        for waker in wakers {
            waker.wake();
        }
    }

    async fn poll_run(&mut self, run_idx: usize) -> Result<bool, String> {
        if !self.live_drives.contains_key(&run_idx) {
            if matches!(
                self.run_state(run_idx).await,
                Some(RunState::Running | RunState::Waiting)
            ) {
                self.ensure_drive(run_idx);
            } else {
                return Ok(false);
            }
        }
        self.has_polled[run_idx] = true;

        let mut progressed = false;
        for _ in 0..64 {
            let Some(drive) = self.live_drives.get_mut(&run_idx) else {
                break;
            };
            drive.waker_flag.take();
            let waker = Waker::from(Arc::clone(&drive.waker_flag));
            let mut cx = Context::from_waker(&waker);
            match drive.future.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(state)) => {
                    self.live_drives.remove(&run_idx);
                    self.drive_order.retain(|&i| i != run_idx);
                    if matches!(state, RunState::Stopped | RunState::Skipped) {
                        self.coverage.stops_or_skips += 1;
                    }
                    progressed = true;
                    break;
                }
                Poll::Ready(Err(err)) => {
                    self.live_drives.remove(&run_idx);
                    self.drive_order.retain(|&i| i != run_idx);
                    return Err(format!("drive r{run_idx} returned RunError: {err}"));
                }
                Poll::Pending => {
                    if !drive.waker_flag.take() {
                        break;
                    }
                    progressed = true;
                }
            }
        }
        self.drain_host_wakes();
        Ok(progressed)
    }

    fn drain_host_wakes(&mut self) {
        for woken in self.host.take_woken() {
            if let Some(idx) = self.run_ids.iter().position(|id| id == &woken)
                && let Some(drive) = self.live_drives.get(&idx)
            {
                drive.waker_flag.0.store(true, Ordering::SeqCst);
            }
        }
    }

    async fn poll_all_active(&mut self, reverse: bool) -> Result<(), String> {
        let mut order: Vec<usize> = (0..self.scenario.runs.len())
            .filter(|&i| self.started[i])
            .collect();
        if reverse {
            order.reverse();
        }
        for idx in order {
            self.poll_run(idx).await?;
        }
        self.poll_woken_until_rest().await
    }

    async fn poll_woken_until_rest(&mut self) -> Result<(), String> {
        for _ in 0..128 {
            self.drain_host_wakes();
            let ready: Vec<usize> = self
                .live_drives
                .iter()
                .filter(|(i, d)| self.has_polled[**i] && d.waker_flag.0.load(Ordering::SeqCst))
                .map(|(i, _)| *i)
                .collect();
            if ready.is_empty() {
                return Ok(());
            }
            for idx in ready {
                self.poll_run(idx).await?;
            }
        }
        Err("poll_woken_until_rest exceeded 128 iterations (possible livelock)".to_owned())
    }

    async fn activate_due_resumes(&mut self) {
        let now = self.host.now();
        let due = self
            .host
            .transact(move |tx| tx.due_timers(now))
            .await
            .unwrap();
        for timer in due {
            if let TimerTarget::Resume { run } = timer.target
                && let Some(idx) = self.run_ids.iter().position(|id| id == &run)
                && !self.live_drives.contains_key(&idx)
                && self.run_state(idx).await == Some(RunState::Paused)
            {
                self.exec_state.borrow_mut().resume_epoch[idx] += 1;
                self.coverage.run_pause_resume += 1;
                self.ensure_drive(idx);
            }
        }
    }

    async fn earliest_timer(&self) -> Option<i64> {
        let now = self.host.now();
        let ids: Vec<RunId> = (0..self.scenario.runs.len())
            .filter(|&i| self.started[i])
            .map(|i| self.run_ids[i].clone())
            .collect();
        self.host
            .transact(move |tx| {
                let mut earliest = tx.due_timers(i64::MAX)?.into_iter().map(|t| t.due_at).min();
                for id in &ids {
                    if let Some(run) = tx.run(id)?
                        && matches!(run.state, RunState::Running | RunState::Waiting)
                    {
                        for call in tx.calls(id)? {
                            if call.settled.is_none()
                                && let Some(retrying) = call.retrying
                                && retrying.next_at > now
                            {
                                earliest = Some(
                                    earliest
                                        .map_or(retrying.next_at, |cur| cur.min(retrying.next_at)),
                                );
                            }
                        }
                    }
                }
                Ok(earliest)
            })
            .await
            .unwrap()
    }

    async fn run_state(&self, run_idx: usize) -> Option<RunState> {
        let id = self.run_ids[run_idx].clone();
        self.host
            .transact(move |tx| Ok(tx.run(&id)?.map(|r| r.state)))
            .await
            .unwrap()
    }

    /// Deterministically drains all remaining started Runs to settlement after explicit `ops`.
    async fn drain(&mut self) -> Result<(), String> {
        const MAX_DRAIN_STEPS: usize = 400;
        for step in 0..MAX_DRAIN_STEPS {
            let active_indices: Vec<usize> = (0..self.scenario.runs.len())
                .filter(|&i| self.started[i])
                .collect();
            for idx in active_indices {
                let state = self.run_state(idx).await;
                if self.live_drives.contains_key(&idx)
                    || matches!(state, Some(RunState::Running | RunState::Waiting))
                {
                    self.poll_run(idx).await?;
                }
            }
            self.poll_woken_until_rest().await?;
            self.check_step_invariants(&format!("drain#{step}")).await?;

            let mut unresolved = Vec::new();
            let mut paused = Vec::new();
            for idx in 0..self.scenario.runs.len() {
                if !self.started[idx] {
                    continue;
                }
                match self.run_state(idx).await {
                    Some(RunState::Running | RunState::Waiting) => unresolved.push(idx),
                    Some(RunState::Paused) => paused.push(idx),
                    Some(RunState::Held) if !self.scenario.allow_held_end => {
                        unresolved.push(idx);
                    }
                    _ => {}
                }
            }
            if unresolved.is_empty() && paused.is_empty() {
                return Ok(());
            }

            let next_gate = {
                let st = self.exec_state.borrow();
                st.pending
                    .values()
                    .map(|p| (p.run_idx, p.tag.clone()))
                    .min()
                    .or_else(|| st.gated.iter().next().cloned())
            };
            if let Some((run_idx, tag)) = next_gate {
                self.release_exec(run_idx, &tag);
                continue;
            }

            if let Some(due) = self.earliest_timer().await {
                let now = self.host.now();
                if due > now {
                    self.host.advance(Duration::from_millis((due - now) as u64));
                    self.coverage.sleep_waits += 1;
                }
                self.activate_due_resumes().await;
                continue;
            }

            let mut diagnostics = String::new();
            for idx in 0..self.scenario.runs.len() {
                if !self.started[idx] {
                    continue;
                }
                let id = self.run_ids[idx].clone();
                let run = self.host.transact(move |tx| tx.run(&id)).await.unwrap();
                let _ = writeln!(
                    diagnostics,
                    "  r{idx}: {:?}",
                    run.map(|r| (r.state, r.error))
                );
            }
            for pool in PoolId::ALL {
                let places = self
                    .host
                    .transact(move |tx| tx.pool_places(pool.name()))
                    .await
                    .unwrap();
                if !places.is_empty() {
                    let _ = writeln!(diagnostics, "  pool {}: {places:?}", pool.name());
                }
            }
            let cplaces = self
                .host
                .transact(|tx| tx.concurrency_places("example"))
                .await
                .unwrap();
            if !cplaces.is_empty() {
                let _ = writeln!(diagnostics, "  concurrency: {cplaces:?}");
            }
            return Err(format!(
                "DEADLOCK (Invariant 2): unresolved runs {unresolved:?}, paused {paused:?} with no pending execs or timers:\n{diagnostics}"
            ));
        }
        Err("DEADLOCK/LIVELOCK (Invariant 2): drain exceeded MAX_DRAIN_STEPS".to_owned())
    }

    /// Checks Invariant 1 (Pool & concurrency capacity) and engine stuck errors at every step.
    async fn check_step_invariants(&mut self, context: &str) -> Result<(), String> {
        if let Some(err) = self.exec_state.borrow().violation.clone() {
            return Err(format!(
                "CAPACITY/EXCLUSION (Invariant 1) at {context}: {err}"
            ));
        }

        for pool in PoolId::ALL {
            let places = self
                .host
                .transact(move |tx| tx.pool_places(pool.name()))
                .await
                .unwrap();
            let mut seen = BTreeSet::new();
            let mut held = 0usize;
            for place in &places {
                if !seen.insert((place.run.clone(), place.call.clone())) {
                    return Err(format!(
                        "CAPACITY (Invariant 1) at {context}: duplicate PoolPlace in '{}': {places:?}",
                        pool.name()
                    ));
                }
                if place.held {
                    held += 1;
                }
            }
            if held > pool.limit() as usize {
                return Err(format!(
                    "CAPACITY (Invariant 1) at {context}: Pool '{}' has {held} held places > limit {}: {places:?}",
                    pool.name(),
                    pool.limit()
                ));
            }
            if pool.limit() == 1 && places.len() >= 2 {
                self.coverage.pool_limit_1 += 1;
            }
            if pool.limit() == 2 && held >= 2 {
                self.coverage.pool_limit_2 += 1;
            }
        }

        for id in &self.run_ids {
            let id_c = id.clone();
            let held_by_run = self
                .host
                .transact(move |tx| {
                    Ok(tx
                        .run_pool_places(&id_c)?
                        .into_iter()
                        .filter(|p| p.held)
                        .count())
                })
                .await
                .unwrap();
            if held_by_run >= 2 {
                self.coverage.nested_pools += 1;
            }
        }

        let cplaces = self
            .host
            .transact(|tx| tx.concurrency_places("example"))
            .await
            .unwrap();
        let mut seen_c = BTreeSet::new();
        let mut held_caps = Vec::new();
        let mut waiting_c = 0usize;
        for place in &cplaces {
            if !seen_c.insert(place.run.clone()) {
                return Err(format!(
                    "CAPACITY (Invariant 1) at {context}: duplicate ConcurrencyPlace: {cplaces:?}"
                ));
            }
            if place.held {
                let id = place.run.clone();
                let ver = self
                    .host
                    .transact(move |tx| Ok(tx.run(&id)?.map(|r| r.version)))
                    .await
                    .unwrap();
                if let Some(Some(cap)) =
                    ver.and_then(|v| self.compiled.version_concurrency_by_hash.get(&v).copied())
                {
                    held_caps.push(cap);
                }
            } else {
                waiting_c += 1;
            }
        }
        let held_count = cplaces.iter().filter(|p| p.held).count();
        if let Some(&max_cap) = held_caps.iter().max()
            && held_caps.len() == held_count
            && held_count > max_cap as usize
        {
            return Err(format!(
                "CAPACITY (Invariant 1) at {context}: workflow concurrency has {held_count} held > max cap {max_cap}: {cplaces:?}"
            ));
        }
        if waiting_c > 0 && held_count > 0 {
            self.coverage.concurrency_cap_contention += 1;
        }

        let ids = self.run_ids.clone();
        let stuck = self
            .host
            .transact(move |tx| {
                for id in &ids {
                    if let Some(run) = tx.run(id)?
                        && let Some(err) = &run.error
                        && err.message.contains("promise that nothing can settle")
                    {
                        return Ok(Some((id.clone(), err.message.clone())));
                    }
                }
                Ok(None)
            })
            .await
            .unwrap();
        if let Some((id, msg)) = stuck {
            return Err(format!(
                "DEADLOCK (Invariant 2) at {context}: Run '{id}' stalled with engine error: {msg}"
            ));
        }
        Ok(())
    }

    /// Checks Invariant 3 (Zero slot leaks) once all Runs have settled.
    async fn check_post_settle_invariants(&self) -> Result<(), String> {
        for pool in PoolId::ALL {
            let places = self
                .host
                .transact(move |tx| tx.pool_places(pool.name()))
                .await
                .unwrap();
            if !places.is_empty() {
                return Err(format!(
                    "LEAK (Invariant 3): Pool '{}' still has places after all Runs settled: {places:?}",
                    pool.name()
                ));
            }
        }
        for id in &self.run_ids {
            let id_c = id.clone();
            let places = self
                .host
                .transact(move |tx| tx.run_pool_places(&id_c))
                .await
                .unwrap();
            if !places.is_empty() {
                return Err(format!(
                    "LEAK (Invariant 3): Run '{id}' still has run_pool_places after settlement: {places:?}"
                ));
            }
        }
        let cplaces = self
            .host
            .transact(|tx| tx.concurrency_places("example"))
            .await
            .unwrap();
        if !cplaces.is_empty() {
            return Err(format!(
                "LEAK (Invariant 3): workflow concurrency still has places after settlement: {cplaces:?}"
            ));
        }
        let timers = self
            .host
            .transact(|tx| tx.due_timers(i64::MAX))
            .await
            .unwrap();
        for timer in &timers {
            match &timer.target {
                TimerTarget::Call { run, call } => {
                    return Err(format!(
                        "LEAK (Invariant 3): call timer '{call}' for Run '{run}' still armed after settlement: {timers:?}"
                    ));
                }
                TimerTarget::Resume { run } => {
                    let id = run.clone();
                    let state = self
                        .host
                        .transact(move |tx| Ok(tx.run(&id)?.map(|r| r.state)))
                        .await
                        .unwrap();
                    if state.is_some_and(RunState::is_finished) || state == Some(RunState::Held) {
                        return Err(format!(
                            "LEAK (Invariant 3): Resume timer for settled Run '{run}' ({state:?}) still armed"
                        ));
                    }
                }
                TimerTarget::Trigger { .. } => {}
            }
        }
        Ok(())
    }
}

fn parse_pools(csv: &str) -> Vec<PoolId> {
    if csv.is_empty() {
        return Vec::new();
    }
    csv.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| PoolId::from_name(s).unwrap_or_else(|| panic!("unknown pool '{s}'")))
        .collect()
}

fn install_exec_script(host: &Rc<MemoryHost>, state: Rc<RefCell<ExecState>>) {
    let host_ref = Rc::clone(host);
    host.script_exec(move |request: ExecRequest| {
        let host = Rc::clone(&host_ref);
        let state = Rc::clone(&state);
        async move {
            let run_idx: usize = request.args[0].parse().unwrap();
            let call_tag = request.args[1].clone();
            let awaited_pools = parse_pools(&request.args[2]);
            let exec_kind = request.args[3].clone();
            let version_tag = request.args[4].clone();
            let phase = request.args[5].clone();

            let (exec_id, run_id, version_cap) = {
                let mut st = state.borrow_mut();
                let exec_id = st.next_exec_id;
                st.next_exec_id += 1;
                if phase == "onEnd" && exec_kind == "direct" {
                    st.saw_on_end_direct_exec = true;
                }
                let run_id = st.run_ids[run_idx].clone();
                let cap = st.version_concurrency.get(&version_tag).copied().flatten();
                (exec_id, run_id, cap)
            };

            let check_id = run_id.clone();
            let check_awaited = awaited_pools.clone();
            let check_tag = call_tag.clone();
            let check_kind = exec_kind.clone();
            let check_version = version_tag.clone();
            let (retrying_failed, ownership_err) = host
                .transact(move |tx| {
                    let calls = tx.calls(&check_id)?;
                    let retrying_failed = calls
                        .iter()
                        .find(|c| c.name == check_tag)
                        .and_then(|c| c.retrying.as_ref())
                        .map_or(0, |r| r.failed);

                    let must_hold_awaited = if check_kind == "step" {
                        !check_awaited.is_empty()
                    } else if let Some(&innermost) = check_awaited.last() {
                        // Direct `onEnd` exec inside an unsettled or retried `within` MUST hold
                        // all awaited enclosing Pools (catching R6-1 onEnd mutual exclusion), while
                        // a replayed direct `onEnd` exec inside an already-settled `within` does not.
                        calls
                            .iter()
                            .find(|c| c.name == innermost.name())
                            .is_none_or(|c| {
                                c.settled.is_none()
                                    || matches!(
                                        c.settled.as_ref().map(|s| &s.outcome),
                                        Some(CallOutcome::Failed { retry: true, .. })
                                    )
                            })
                    } else {
                        false
                    };

                    if must_hold_awaited {
                        for &pool in &check_awaited {
                            let places = tx.pool_places(pool.name())?;
                            let holds = places.iter().any(|p| p.run == check_id && p.held);
                            if !holds {
                                return Ok((
                                    retrying_failed,
                                    Some(format!(
                                        "Run '{check_id}' executed '{check_tag}' ({check_kind}) inside awaited Pool '{}' without holding it (places={places:?})",
                                        pool.name()
                                    )),
                                ));
                            }
                        }
                    }

                    if let Some(cap) = version_cap {
                        let cplaces = tx.concurrency_places("example")?;
                        let holds = cplaces.iter().any(|p| p.run == check_id && p.held);
                        if !holds {
                            return Ok((
                                retrying_failed,
                                Some(format!(
                                    "Run '{check_id}' executed '{check_tag}' on concurrency:{cap} version '{check_version}' without holding a concurrency slot (places={cplaces:?})"
                                )),
                            ));
                        }
                    }
                    Ok((retrying_failed, None))
                })
                .await
                .unwrap();

            let _guard = ActiveExecGuard {
                state: Rc::clone(&state),
                exec_id,
                awaited_pools: awaited_pools.clone(),
                has_concurrency: version_cap.is_some(),
            };

            {
                let mut st = state.borrow_mut();
                if retrying_failed > 0 {
                    st.saw_step_retry_attempt = true;
                }
                if let Some(err) = ownership_err
                    && st.violation.is_none()
                {
                    st.violation = Some(err);
                }
                for &pool in &awaited_pools {
                    let active = st.active_awaited_pool_execs.entry(pool).or_default();
                    active.insert(exec_id, run_idx);
                    let distinct_runs: BTreeSet<usize> = active.values().copied().collect();
                    if distinct_runs.len() > pool.limit() as usize && st.violation.is_none() {
                        st.violation = Some(format!(
                            "concurrent live execs in awaited Pool '{}' (limit {}) from runs {distinct_runs:?}",
                            pool.name(),
                            pool.limit()
                        ));
                    }
                }
                if let Some(cap) = version_cap {
                    st.active_concurrency_execs.insert(exec_id, (run_idx, cap));
                    let distinct_runs: BTreeSet<usize> = st
                        .active_concurrency_execs
                        .values()
                        .map(|&(r, _)| r)
                        .collect();
                    let max_cap = st
                        .active_concurrency_execs
                        .values()
                        .map(|&(_, c)| c)
                        .max()
                        .unwrap_or(cap);
                    if distinct_runs.len() > max_cap as usize && st.violation.is_none() {
                        st.violation = Some(format!(
                            "concurrent live execs in concurrency-capped workflow (max cap {max_cap}) from runs {distinct_runs:?}"
                        ));
                    }
                }
            }

            let key = (run_idx, call_tag.clone());
            std::future::poll_fn(|cx| {
                let mut st = state.borrow_mut();
                if !st.gated.contains(&key) {
                    st.pending.remove(&exec_id);
                    return Poll::Ready(());
                }
                st.pending.insert(
                    exec_id,
                    PendingExec {
                        run_idx,
                        tag: call_tag.clone(),
                        waker: Some(cx.waker().clone()),
                    },
                );
                Poll::Pending
            })
            .await;

            let (should_fail, emit_late) = {
                let st = state.borrow();
                let epoch = st.resume_epoch[run_idx];
                let rule = st.rules[run_idx].get(&call_tag);
                let fail = rule.is_some_and(|r| {
                    r.fail_epochs.contains(&epoch)
                        || retrying_failed < r.fail_step_attempts_below
                        || r.fail_versions.contains(&version_tag)
                });
                let late = epoch == 0 && rule.is_some_and(|r| r.emit_late_on_epoch0);
                (fail, late)
            };

            if should_fail {
                Err(HostError::new(format!("boom:r{run_idx}:{call_tag}")))
            } else if emit_late {
                Ok(printed(&format!("late:r{run_idx}:{call_tag}")))
            } else {
                Ok(printed(&format!("ok:r{run_idx}:{call_tag}")))
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Scenario execution, Restart Equivalence, and Delta Minimizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum EquivalenceMode {
    /// Check 1–2 representative resting cut points (used on every schedule in broad suites).
    Sampled,
    /// Check every reachable resting prefix cut point (forward + reverse), plus multi-cut and
    /// clock-shifted restarts.
    AllPrefixes,
}

async fn run_and_verify(
    scenario: &Scenario,
    cache: &mut BTreeMap<String, LoadedFolder>,
    eq_mode: EquivalenceMode,
) -> Result<RunOutcomeReport, String> {
    let compiled = compile_scenario(scenario, cache).await;
    let mut baseline = Runner::new(scenario, &compiled).run_all(&[], 0).await?;

    // When `scenario` contains explicit `Restart` ops at resting boundaries (and no crash-specific
    // `RepinAfterCrash` or post-restart `GateExec`), also verify against the true uninterrupted
    // execution (with all `Restart` ops removed) so any replay-order divergence inside `scenario`'s
    // own restarts (e.g., R2-3 or R6-2) is caught directly!
    if scenario.compare_without_restarts
        && scenario
            .ops
            .iter()
            .any(|op| matches!(op, ScheduleOp::Restart { .. }))
    {
        let mut uninterrupted_scenario = scenario.clone();
        uninterrupted_scenario
            .ops
            .retain(|op| !matches!(op, ScheduleOp::Restart { .. }));
        let uninterrupted = Runner::new(&uninterrupted_scenario, &compiled)
            .run_all(&[], 0)
            .await
            .map_err(|err| {
                format!("RESTART EQUIVALENCE (Invariant 4) uninterrupted reference failed: {err}")
            })?;
        if uninterrupted.snapshot != baseline.snapshot {
            return Err(format!(
                "RESTART EQUIVALENCE (Invariant 4) uninterrupted vs restarted snapshot mismatch:\n  uninterrupted: {:?}\n  restarted:     {:?}",
                uninterrupted.snapshot, baseline.snapshot
            ));
        }
        baseline.coverage.uninterrupted_vs_restarted_checks += 1;
        baseline.coverage.restart_equivalence_cuts += 1;
    }

    let cuts_to_check: Vec<(usize, bool)> = match eq_mode {
        EquivalenceMode::Sampled => {
            let mut picks = Vec::new();
            if let Some(&first) = baseline.equivalence_cuts.first() {
                picks.push((first, false));
            }
            if baseline.equivalence_cuts.len() >= 2
                && let Some(&last) = baseline.equivalence_cuts.last()
            {
                picks.push((last, true));
            }
            picks
        }
        EquivalenceMode::AllPrefixes => baseline
            .equivalence_cuts
            .iter()
            .flat_map(|&cut| [(cut, false), (cut, true)])
            .collect(),
    };

    for (cut, reverse) in cuts_to_check {
        let restarted = Runner::new(scenario, &compiled)
            .run_all(&[(cut, reverse)], 0)
            .await
            .map_err(|err| {
                format!(
                    "RESTART EQUIVALENCE (Invariant 4) failed at cut {cut} (reverse={reverse}): {err}"
                )
            })?;
        if restarted.snapshot != baseline.snapshot {
            return Err(format!(
                "RESTART EQUIVALENCE (Invariant 4) snapshot mismatch at cut {cut} (reverse={reverse}):\n  baseline:  {:?}\n  restarted: {:?}",
                baseline.snapshot, restarted.snapshot
            ));
        }
        baseline.coverage.restart_equivalence_cuts += 1;
    }

    if matches!(eq_mode, EquivalenceMode::AllPrefixes) {
        // Multi-crash pass when at least 2 distinct cut points exist.
        if baseline.equivalence_cuts.len() >= 2 {
            let first = baseline.equivalence_cuts[0];
            let last = *baseline.equivalence_cuts.last().unwrap();
            let multi = Runner::new(scenario, &compiled)
                .run_all(&[(first, false), (last, true)], 0)
                .await
                .map_err(|err| {
                    format!(
                        "RESTART EQUIVALENCE (Invariant 4) failed on multi-cut [{first}, {last}]: {err}"
                    )
                })?;
            if multi.snapshot != baseline.snapshot {
                return Err(format!(
                    "RESTART EQUIVALENCE (Invariant 4) multi-cut [{first}, {last}] mismatch:\n  baseline:  {:?}\n  restarted: {:?}",
                    baseline.snapshot, multi.snapshot
                ));
            }
            baseline.coverage.restart_equivalence_cuts += 1;
        }

        // Clock-shifted restart pass (advancing the clock on restart exposes missing ClockKeys).
        if let Some(&cut) = baseline.equivalence_cuts.last() {
            let shifted = Runner::new(scenario, &compiled)
                .run_all(&[(cut, false)], 5)
                .await
                .map_err(|err| {
                    format!(
                        "RESTART EQUIVALENCE (Invariant 4) failed on clock-shifted cut {cut}: {err}"
                    )
                })?;
            for (id, base_run) in &baseline.snapshot.runs {
                let shift_run = &shifted.snapshot.runs[id];
                if base_run.state != shift_run.state
                    || base_run.end != shift_run.end
                    || base_run.result != shift_run.result
                    || base_run.calls != shift_run.calls
                    || base_run.metadata_updates.len() != shift_run.metadata_updates.len()
                {
                    return Err(format!(
                        "RESTART EQUIVALENCE (Invariant 4) clock-shifted divergence on Run '{id}' at cut {cut}:\n  baseline: {base_run:?}\n  shifted:  {shift_run:?}"
                    ));
                }
            }
            baseline.coverage.restart_equivalence_cuts += 1;
        }
    }

    Ok(baseline)
}

fn failure_category(err: &str) -> &str {
    err.split(':').next().unwrap_or(err)
}

async fn minimize_scenario(
    scenario: &Scenario,
    cache: &mut BTreeMap<String, LoadedFolder>,
    eq_mode: EquivalenceMode,
    original_err: &str,
) -> (Scenario, String) {
    let target_cat = failure_category(original_err);
    let mut best = scenario.clone();
    let mut best_err = original_err.to_owned();

    let mut len = best.ops.len();
    while len > 1 {
        let mut candidate = best.clone();
        candidate.ops.truncate(len - 1);
        if let Err(err) = run_and_verify(&candidate, cache, eq_mode).await
            && failure_category(&err) == target_cat
        {
            best = candidate;
            best_err = err;
            len -= 1;
        } else {
            break;
        }
    }

    let mut idx = 0;
    while idx < best.ops.len() {
        let mut candidate = best.clone();
        candidate.ops.remove(idx);
        if let Err(err) = run_and_verify(&candidate, cache, eq_mode).await
            && failure_category(&err) == target_cat
        {
            best = candidate;
            best_err = err;
        } else {
            idx += 1;
        }
    }

    (best, best_err)
}

async fn play_or_panic(
    scenario: &Scenario,
    cache: &mut BTreeMap<String, LoadedFolder>,
    eq_mode: EquivalenceMode,
) -> RunOutcomeReport {
    match run_and_verify(scenario, cache, eq_mode).await {
        Ok(report) => report,
        Err(orig_err) => {
            let (minimized, min_err) = minimize_scenario(scenario, cache, eq_mode, &orig_err).await;
            panic!(
                "generated schedule failed invariant check:\n\noriginal error:\n{orig_err}\n\nminimized error:\n{min_err}\n\nminimized schedule:\n{}",
                minimized.format_readable()
            );
        }
    }
}

fn minimize_vec<T: Clone>(items: &[T], mut fails: impl FnMut(&[T]) -> bool) -> Vec<T> {
    let mut best = items.to_vec();
    if !fails(&best) {
        return best;
    }
    let mut idx = 0;
    while idx < best.len() {
        let mut candidate = best.clone();
        candidate.remove(idx);
        if fails(&candidate) {
            best = candidate;
        } else {
            idx += 1;
        }
    }
    best
}

// ---------------------------------------------------------------------------
// Compositional AST Helpers
// ---------------------------------------------------------------------------

struct NameGen {
    next: usize,
}

impl NameGen {
    fn new() -> Self {
        Self { next: 0 }
    }

    fn next(&mut self, prefix: &str) -> String {
        let id = self.next;
        self.next += 1;
        format!("{prefix}{id}")
    }
}

fn simple_step(name: &str) -> Op {
    Op::Step {
        name: name.to_owned(),
        kind: StepKind::Step,
        retry: None,
        mode: AwaitMode::Awaited,
        sets_seen: false,
        store_write: None,
        late_throw_on_marker: false,
    }
}

fn seen_step(name: &str) -> Op {
    Op::Step {
        name: name.to_owned(),
        kind: StepKind::Step,
        retry: None,
        mode: AwaitMode::Awaited,
        sets_seen: true,
        store_write: None,
        late_throw_on_marker: false,
    }
}

fn pool_holder_role(pool: PoolId, sleep_secs: u32, inner_pool: Option<PoolId>) -> RoleProgram {
    let mut body = vec![Op::Sleep {
        name: "hold".to_owned(),
        duration_secs: sleep_secs,
        mode: AwaitMode::Awaited,
    }];
    if let Some(inner) = inner_pool {
        body.push(Op::Within {
            pool: inner,
            mode: AwaitMode::Awaited,
            record_clock_title: false,
            after_clock_title: false,
            catch_clock_title: false,
            body: vec![simple_step("peer_inner")],
        });
    } else {
        body.push(simple_step("peer_work"));
    }
    RoleProgram {
        body: vec![Op::Within {
            pool,
            mode: AwaitMode::Awaited,
            record_clock_title: false,
            after_clock_title: false,
            catch_clock_title: false,
            body,
        }],
        on_end: None,
    }
}

fn pool_waiter_role(pool: PoolId) -> RoleProgram {
    RoleProgram {
        body: vec![Op::Within {
            pool,
            mode: AwaitMode::Awaited,
            record_clock_title: false,
            after_clock_title: false,
            catch_clock_title: false,
            body: vec![simple_step("waiter_work")],
        }],
        on_end: None,
    }
}

fn fail_epoch0() -> ExecRule {
    let mut r = ExecRule::default();
    r.fail_epochs.insert(0);
    r
}

// ---------------------------------------------------------------------------
// Suite 1: General Nested Pools, Step/StepTry Retries, Sleep, Concurrency,
//          Pause/Resume/Cancel, and Restarts
// ---------------------------------------------------------------------------

struct BlockGen<'a> {
    rng: &'a mut Rng,
    names: NameGen,
    is_on_end: bool,
    role_tag: &'a str,
    exec_rules: BTreeMap<String, ExecRule>,
    gated_tags: Vec<String>,
}

impl BlockGen<'_> {
    fn gen_block(&mut self, available_pools: &[PoolId], depth: usize) -> Vec<Op> {
        let mut ops = Vec::new();
        let mut pool_cursor = 0usize;
        let stmt_count = 1 + self.rng.below(3);

        for _ in 0..stmt_count {
            let can_nest_pool = depth < 2 && pool_cursor < available_pools.len();
            let choice = self.rng.below(10);
            if can_nest_pool && choice < 4 {
                let pool = available_pools[pool_cursor];
                pool_cursor += 1;
                let remaining = &available_pools[pool_cursor..];
                let nested_slice = if !remaining.is_empty() && self.rng.chance(2, 3) {
                    let take = 1.min(remaining.len());
                    pool_cursor += take;
                    &remaining[..take]
                } else {
                    &[]
                };
                let mut body = self.gen_block(nested_slice, depth + 1);
                if body.is_empty() {
                    let sname = self.names.next("s");
                    body.push(seen_step(&sname));
                }
                let mode = if self.rng.chance(1, 5) {
                    AwaitMode::Caught
                } else {
                    AwaitMode::Awaited
                };
                ops.push(Op::Within {
                    pool,
                    mode,
                    record_clock_title: self.rng.chance(2, 3),
                    after_clock_title: self.rng.chance(1, 3),
                    catch_clock_title: matches!(mode, AwaitMode::Caught),
                    body,
                });
            } else if choice < 7 {
                let sname = self.names.next("s");
                let kind = if self.rng.chance(1, 3) {
                    StepKind::StepTry
                } else {
                    StepKind::Step
                };
                let retry = if self.rng.chance(1, 3) {
                    Some(RetrySpec {
                        times: 1 + self.rng.below(2) as u32,
                        backoff_secs: if self.rng.chance(1, 2) { 5 } else { 15 },
                    })
                } else {
                    None
                };
                let mut rule = ExecRule::default();
                if let Some(r) = retry
                    && self.rng.chance(2, 3)
                {
                    rule.fail_step_attempts_below = r.times.min(1);
                } else if (kind == StepKind::StepTry && self.rng.chance(1, 2))
                    || (kind == StepKind::Step && self.rng.chance(1, 4))
                {
                    rule.fail_epochs.insert(0);
                }
                if rule != ExecRule::default() {
                    self.exec_rules.insert(sname.clone(), rule);
                }
                if self.rng.chance(1, 2) {
                    self.gated_tags.push(sname.clone());
                }
                let mode = if kind == StepKind::Step && self.rng.chance(1, 4) {
                    AwaitMode::Caught
                } else {
                    AwaitMode::Awaited
                };
                ops.push(Op::Step {
                    name: sname,
                    kind,
                    retry,
                    mode,
                    sets_seen: self.rng.chance(1, 2),
                    store_write: if self.rng.chance(1, 4) {
                        Some((
                            format!("k/{}/{}", self.role_tag, self.names.next("st")),
                            "v".to_owned(),
                        ))
                    } else {
                        None
                    },
                    late_throw_on_marker: false,
                });
            } else if choice < 9 {
                let slname = self.names.next("sl");
                let duration_secs = self.rng.pick(&[0, 10, 60, 300]);
                ops.push(Op::Sleep {
                    name: slname,
                    duration_secs,
                    mode: AwaitMode::Awaited,
                });
            } else if self.is_on_end {
                let tag = self.names.next("direct_");
                if self.rng.chance(1, 2) {
                    self.gated_tags.push(tag.clone());
                }
                ops.push(Op::DirectExec {
                    tag,
                    store_key: if self.rng.chance(1, 2) {
                        Some(format!("oe/{}/{}", self.role_tag, self.names.next("m")))
                    } else {
                        None
                    },
                });
            } else {
                let left_name = self.names.next("pl");
                let right_name = self.names.next("pr");
                if self.rng.chance(1, 2) {
                    self.gated_tags.push(left_name.clone());
                }
                if self.rng.chance(1, 2) {
                    self.gated_tags.push(right_name.clone());
                }
                let left = vec![Op::Step {
                    name: left_name,
                    kind: if self.rng.chance(1, 3) {
                        StepKind::StepTry
                    } else {
                        StepKind::Step
                    },
                    retry: None,
                    mode: AwaitMode::Awaited,
                    sets_seen: true,
                    store_write: None,
                    late_throw_on_marker: false,
                }];
                let right = if self.rng.chance(1, 2) {
                    vec![Op::Sleep {
                        name: right_name,
                        duration_secs: self.rng.pick(&[0, 30, 120]),
                        mode: AwaitMode::Awaited,
                    }]
                } else {
                    vec![simple_step(&right_name)]
                };
                ops.push(Op::Parallel {
                    branches: vec![left, right],
                });
            }
        }

        if !self.is_on_end && self.rng.chance(1, 3) {
            ops.push(Op::SetTags(vec!["gen".to_owned(), format!("d{depth}")]));
        }
        if !self.is_on_end && depth == 0 && self.rng.chance(1, 5) {
            ops.push(Op::SetSubject("https://example.test/pr/1".to_owned()));
        }
        ops
    }
}

fn gen_nested_pools_and_retries_scenario(seed: u64) -> Scenario {
    let mut rng = Rng(seed);
    let run_count = 3 + rng.below(2); // 3..=4 contending Runs (guarantees limit:2 contention!)
    let concurrency = rng.pick(&[None, None, Some(1), Some(2)]);
    let resume_after_secs = if rng.chance(1, 2) {
        vec![30, 60]
    } else {
        vec![]
    };
    // Vary which Pool tier leads so limit:1 (P0/P1) and limit:2 (P2/P3) both experience contention.
    let focus_limit_2 = rng.chance(1, 2);

    let mut roles = BTreeMap::new();
    let mut runs = Vec::new();
    let mut initial_gates = BTreeSet::new();
    let mut all_gates = Vec::new();

    for r in 0..run_count {
        let role = format!("r{r}");
        let use_on_end = rng.chance(1, 2);
        let (body_pools, on_end_pools): (&[PoolId], &[PoolId]) = match (focus_limit_2, use_on_end) {
            (true, true) => (&[PoolId::P2, PoolId::P3], &[PoolId::P0]),
            (true, false) => (&[PoolId::P2, PoolId::P3], &[]),
            (false, true) => (&[PoolId::P0, PoolId::P1, PoolId::P2], &[PoolId::P3]),
            (false, false) => (&PoolId::ALL, &[]),
        };
        let mut builder = BlockGen {
            rng: &mut rng,
            names: NameGen::new(),
            is_on_end: false,
            role_tag: &role,
            exec_rules: BTreeMap::new(),
            gated_tags: Vec::new(),
        };
        let mut body = builder.gen_block(body_pools, 0);
        if builder.rng.chance(1, 6) {
            body.push(Op::EndBody {
                kind: if builder.rng.chance(1, 2) {
                    StopKind::Stop
                } else {
                    StopKind::Skip
                },
                reason: format!("end-r{r}"),
            });
        }
        let on_end = if use_on_end {
            builder.is_on_end = true;
            Some(builder.gen_block(on_end_pools, 0))
        } else {
            None
        };
        let exec_rules = builder.exec_rules;
        for tag in builder.gated_tags {
            initial_gates.insert((r, tag.clone()));
            all_gates.push((r, tag));
        }
        roles.insert(role.clone(), RoleProgram { body, on_end });
        runs.push(RunPlan {
            id: format!("run-{r}"),
            role,
            exec_rules,
        });
    }

    let v0 = WorkflowVersion {
        tag: "v0".to_owned(),
        concurrency,
        resume_after_secs,
        roles,
    };

    let mut ops = Vec::new();
    for r in 0..run_count {
        ops.push(ScheduleOp::StartRun { run: r });
        if rng.chance(2, 3) {
            ops.push(ScheduleOp::PollRun { run: r });
        }
    }
    ops.push(ScheduleOp::PollAll {
        reverse: rng.chance(1, 2),
    });

    let interleave_steps = 4 + rng.below(5);
    for _ in 0..interleave_steps {
        match rng.below(7) {
            0..=1 if !all_gates.is_empty() => {
                let idx = rng.below(all_gates.len());
                let (run, tag) = all_gates.remove(idx);
                ops.push(ScheduleOp::ReleaseExec { run, tag });
                ops.push(ScheduleOp::PollAll {
                    reverse: rng.chance(1, 2),
                });
            }
            2 => {
                ops.push(ScheduleOp::PollAll { reverse: false });
                ops.push(ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                });
            }
            3 => {
                ops.push(ScheduleOp::AdvanceNextTimer);
                ops.push(ScheduleOp::PollAll {
                    reverse: rng.chance(1, 2),
                });
            }
            4 => {
                let run = rng.below(run_count);
                ops.push(ScheduleOp::Resume { run });
                ops.push(ScheduleOp::PollRun { run });
            }
            5 if rng.chance(1, 3) => {
                let run = rng.below(run_count);
                ops.push(ScheduleOp::Cancel {
                    run,
                    reason: format!("cancel-r{run}"),
                });
                // Drive the cancelled Run once before polling Pool waiters to stay clear of
                // `KnownDefect::CancelReleasesHeldPoolBeforeStop`.
                ops.push(ScheduleOp::PollRun { run });
                ops.push(ScheduleOp::PollAll { reverse: false });
            }
            _ => {
                ops.push(ScheduleOp::PollRun {
                    run: rng.below(run_count),
                });
            }
        }
    }

    for r in 0..run_count {
        ops.push(ScheduleOp::Resume { run: r });
    }

    Scenario {
        seed,
        suite: "nested_pools_and_retries",
        versions: vec![v0],
        runs,
        initial_gates,
        ops,
        allow_held_end: true,
        compare_without_restarts: true,
        bug_classes: BTreeSet::new(),
    }
}

fn suite_nested_pools_and_retries_part(seed: u64, count: usize) -> Vec<Scenario> {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| gen_nested_pools_and_retries_scenario(rng.derive()))
        .collect()
}

// ---------------------------------------------------------------------------
// Suite 2: Unawaited Handles & Reacquisition (B4/R2-1a, R4-1, R5-1, R6-1)
// ---------------------------------------------------------------------------

fn gen_unawaited_and_reacquisition_scenario(seed: u64, variant: usize) -> Scenario {
    let mut rng = Rng(seed);
    match variant % 6 {
        // 0: B4/R2-1a — detached failing step inside already-ended `within`, retried while peer holds Pool.
        0 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1, PoolId::P2]);
            let concurrency = rng.pick(&[None, Some(2)]);
            let mut roles = BTreeMap::new();
            roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![Op::Within {
                        pool,
                        mode: AwaitMode::Awaited,
                        record_clock_title: true,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![Op::Step {
                            name: "detached".to_owned(),
                            kind: StepKind::Step,
                            retry: None,
                            mode: AwaitMode::Unawaited { detached: true },
                            sets_seen: true,
                            store_write: None,
                            late_throw_on_marker: false,
                        }],
                    }],
                    on_end: None,
                },
            );
            roles.insert("r1".to_owned(), pool_holder_role(pool, 300, None));
            let v0 = WorkflowVersion {
                tag: "v0".to_owned(),
                concurrency,
                resume_after_secs: vec![],
                roles,
            };
            let mut r0_rules = BTreeMap::new();
            r0_rules.insert("detached".to_owned(), fail_epoch0());
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // detached fails -> Held; pool settled & released
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 acquires & holds pool behind 300s sleep
                ScheduleOp::AssertPoolHeld { run: 1, pool },
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // r0 retries detached WITHOUT waiting on r1
                ScheduleOp::Witness(BugClass::B4R21EndedReplayingPool),
            ];
            if rng.chance(1, 2) {
                ops.push(ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                });
            }
            Scenario {
                seed,
                suite: "unawaited_and_reacquisition",
                versions: vec![v0],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: r0_rules,
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates: BTreeSet::new(),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::from([BugClass::B4R21EndedReplayingPool]),
            }
        }
        // 1: R4-1 — unawaited held inner Pool inside settled outer Pool on crash/restart
        //           (randomized across body vs onEnd direct exec, and AB-BA peer + FIFO waiter).
        1 => {
            let in_on_end = rng.chance(1, 2);
            let outer = PoolId::P0;
            let inner = PoolId::P1;
            let outer_body = vec![
                Op::Within {
                    pool: inner,
                    mode: AwaitMode::Unawaited { detached: false },
                    record_clock_title: true,
                    after_clock_title: false,
                    catch_clock_title: false,
                    body: vec![seen_step("slow")],
                },
                if in_on_end {
                    Op::DirectExec {
                        tag: "outer_direct".to_owned(),
                        store_key: None,
                    }
                } else {
                    seen_step("a")
                },
            ];
            let r0_ops = vec![
                Op::Within {
                    pool: outer,
                    mode: AwaitMode::Awaited,
                    record_clock_title: false,
                    after_clock_title: false,
                    catch_clock_title: false,
                    body: outer_body,
                },
                Op::AwaitHandle {
                    handle: inner.name().to_owned(),
                    caught: false,
                    sets_seen: true,
                },
            ];
            let r1_ops = vec![Op::Within {
                pool: outer,
                mode: AwaitMode::Awaited,
                record_clock_title: false,
                after_clock_title: false,
                catch_clock_title: false,
                body: vec![Op::Within {
                    pool: inner,
                    mode: AwaitMode::Awaited,
                    record_clock_title: false,
                    after_clock_title: false,
                    catch_clock_title: false,
                    body: vec![simple_step("r1_work")],
                }],
            }];
            let r2_ops = vec![Op::Within {
                pool: inner,
                mode: AwaitMode::Awaited,
                record_clock_title: false,
                after_clock_title: false,
                catch_clock_title: false,
                body: vec![simple_step("r2_work")],
            }];
            let mut roles = BTreeMap::new();
            if in_on_end {
                roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![],
                        on_end: Some(r0_ops),
                    },
                );
                roles.insert(
                    "r1".to_owned(),
                    RoleProgram {
                        body: vec![],
                        on_end: Some(r1_ops),
                    },
                );
                roles.insert(
                    "r2".to_owned(),
                    RoleProgram {
                        body: vec![],
                        on_end: Some(r2_ops),
                    },
                );
            } else {
                roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: r0_ops,
                        on_end: None,
                    },
                );
                roles.insert(
                    "r1".to_owned(),
                    RoleProgram {
                        body: r1_ops,
                        on_end: None,
                    },
                );
                roles.insert(
                    "r2".to_owned(),
                    RoleProgram {
                        body: r2_ops,
                        on_end: None,
                    },
                );
            }
            let v0 = WorkflowVersion {
                tag: "v0".to_owned(),
                concurrency: None,
                resume_after_secs: vec![],
                roles,
            };
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "slow".to_owned()));
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // outer settles, inner stays held behind slow
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 holds outer, queues on inner (AB-BA peer!)
                ScheduleOp::StartRun { run: 2 },
                ScheduleOp::PollRun { run: 2 }, // r2 queues behind r1 on inner
                ScheduleOp::AssertPoolHeld {
                    run: 1,
                    pool: outer,
                },
                ScheduleOp::AssertPoolHeld {
                    run: 0,
                    pool: inner,
                },
            ];
            if in_on_end {
                ops.push(ScheduleOp::GateExec {
                    run: 0,
                    tag: "outer_direct".to_owned(),
                });
            }
            ops.push(ScheduleOp::Restart {
                reverse_reattach: rng.chance(1, 2),
            });
            ops.push(ScheduleOp::Advance { secs: 60 });
            ops.push(ScheduleOp::PollAll { reverse: true });
            // r0 must STILL hold inner and MUST NOT touch outer!
            ops.push(ScheduleOp::AssertPoolHeld {
                run: 0,
                pool: inner,
            });
            ops.push(ScheduleOp::AssertPoolAbsentForRun {
                run: 0,
                pool: outer,
            });
            ops.push(ScheduleOp::Witness(
                BugClass::R41UnawaitedHeldInnerPoolRestart,
            ));
            if in_on_end {
                ops.push(ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "outer_direct".to_owned(),
                });
                ops.push(ScheduleOp::PollAll { reverse: false });
            }
            ops.push(ScheduleOp::ReleaseExec {
                run: 0,
                tag: "slow".to_owned(),
            });
            ops.push(ScheduleOp::PollAll { reverse: false });

            Scenario {
                seed,
                suite: "unawaited_and_reacquisition",
                versions: vec![v0],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                    RunPlan {
                        id: "r2".to_owned(),
                        role: "r2".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: !in_on_end,
                bug_classes: BTreeSet::from([BugClass::R41UnawaitedHeldInnerPoolRestart]),
            }
        }
        // 2: R5-1 (slow-fail, order(outer) < order(unawaited)): retried unawaited `within` / `step` /
        //    `step.try` inside `within(other) -> within(outer)` skips settled `outer` on resume while
        //    AB-BA peer holds `outer` then waits on `other`.
        2 | 3 => {
            let other = PoolId::P0;
            let outer = PoolId::P1;
            let inner = PoolId::P2;
            let mode_pick = if variant % 6 == 2 {
                rng.below(3) // 0=within, 1=step, 2=step.try
            } else {
                2 // ensure unawaited step.try is strongly hit
            };
            let (unawaited_op, handle_name, fail_tag, trailing_throw) = match mode_pick {
                0 => (
                    Op::Within {
                        pool: inner,
                        mode: AwaitMode::Unawaited { detached: false },
                        record_clock_title: true,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![seen_step("slow")],
                    },
                    inner.name().to_owned(),
                    "slow".to_owned(),
                    false,
                ),
                1 => (
                    Op::Step {
                        name: "slow".to_owned(),
                        kind: StepKind::Step,
                        retry: None,
                        mode: AwaitMode::Unawaited { detached: false },
                        sets_seen: true,
                        store_write: None,
                        late_throw_on_marker: false,
                    },
                    "slow".to_owned(),
                    "slow".to_owned(),
                    false,
                ),
                _ => (
                    Op::Step {
                        name: "slow_try".to_owned(),
                        kind: StepKind::StepTry,
                        retry: Some(RetrySpec {
                            times: 1,
                            backoff_secs: 30,
                        }),
                        mode: AwaitMode::Unawaited { detached: false },
                        sets_seen: true,
                        store_write: None,
                        late_throw_on_marker: false,
                    },
                    "slow_try".to_owned(),
                    "slow_try".to_owned(),
                    true,
                ),
            };
            let mut inner_body = vec![Op::Within {
                pool: outer,
                mode: AwaitMode::Awaited,
                record_clock_title: false,
                after_clock_title: false,
                catch_clock_title: false,
                body: vec![unawaited_op, seen_step("a")],
            }];
            if trailing_throw {
                // `slow_try` backs off for 30s after attempt 0 fails, so `after_try` fails and
                // pauses the Run while `slow_try` is still unsettled and `outer` is settled!
                inner_body.push(simple_step("after_try"));
            }
            inner_body.push(Op::AwaitHandle {
                handle: handle_name,
                caught: false,
                sets_seen: true,
            });
            let mut roles = BTreeMap::new();
            roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![Op::Within {
                        pool: other,
                        mode: AwaitMode::Awaited,
                        record_clock_title: false,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: inner_body,
                    }],
                    on_end: None,
                },
            );
            // AB-BA peer holds `outer`, sleeps briefly, then requests `other`!
            roles.insert("r1".to_owned(), pool_holder_role(outer, 120, Some(other)));
            let v0 = WorkflowVersion {
                tag: "v0".to_owned(),
                concurrency: None,
                resume_after_secs: vec![],
                roles,
            };
            let mut r0_rules = BTreeMap::new();
            if trailing_throw {
                r0_rules.insert(
                    fail_tag.clone(),
                    ExecRule {
                        fail_step_attempts_below: 1,
                        ..ExecRule::default()
                    },
                );
                r0_rules.insert("after_try".to_owned(), fail_epoch0());
            } else {
                r0_rules.insert(fail_tag.clone(), fail_epoch0());
            }
            let mut initial_gates = BTreeSet::new();
            if !trailing_throw {
                initial_gates.insert((0, fail_tag.clone()));
            }
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
            ];
            if !trailing_throw {
                ops.push(ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: fail_tag.clone(),
                });
                ops.push(ScheduleOp::PollRun { run: 0 });
            }
            ops.extend([
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 holds outer
                ScheduleOp::GateExec {
                    run: 0,
                    tag: fail_tag.clone(),
                },
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 },
            ]);
            if trailing_throw {
                // Advance past slow_try's 30s backoff (while r1's 120s sleep still holds outer!).
                ops.push(ScheduleOp::Advance { secs: 30 });
                ops.push(ScheduleOp::PollRun { run: 0 }); // r0 skips settled outer, parks in slow_try
                ops.push(ScheduleOp::Advance { secs: 90 });
            } else {
                ops.push(ScheduleOp::Advance { secs: 120 });
            }
            ops.extend([
                ScheduleOp::PollRun { run: 1 }, // r1 wakes & queues on other while holding outer!
                ScheduleOp::AssertPoolHeld {
                    run: 1,
                    pool: outer,
                },
                ScheduleOp::AssertPoolHeld {
                    run: 0,
                    pool: other,
                },
                ScheduleOp::AssertPoolAbsentForRun {
                    run: 0,
                    pool: outer,
                },
                ScheduleOp::Witness(BugClass::R51RetriedUnawaitedAndCancelReacquire),
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: fail_tag,
                },
                ScheduleOp::PollAll { reverse: false },
            ]);
            Scenario {
                seed,
                suite: "unawaited_and_reacquisition",
                versions: vec![v0],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: r0_rules,
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::from([BugClass::R51RetriedUnawaitedAndCancelReacquire]),
            }
        }
        // 4: R5-1 (fast-fail, order(slow) < order(outer)): cancelling queued reacquisition on
        //    `PoolEnded` (both Done and Error in `onEnd`) without AB-BA deadlock.
        4 => {
            let error_in_on_end = rng.chance(1, 2);
            let other = PoolId::P0;
            let outer = PoolId::P1;
            let mut roles = BTreeMap::new();
            let mut r0_rules = BTreeMap::new();
            r0_rules.insert("slow".to_owned(), fail_epoch0());
            if error_in_on_end {
                let mut err_rule = ExecRule::default();
                err_rule.fail_epochs.insert(1);
                r0_rules.insert("after_a".to_owned(), err_rule);
                roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![],
                        on_end: Some(vec![
                            Op::Within {
                                pool: outer,
                                mode: AwaitMode::Awaited,
                                record_clock_title: false,
                                after_clock_title: false,
                                catch_clock_title: false,
                                body: vec![
                                    Op::Step {
                                        name: "slow".to_owned(),
                                        kind: StepKind::Step,
                                        retry: None,
                                        mode: AwaitMode::Unawaited { detached: false },
                                        sets_seen: false,
                                        store_write: None,
                                        late_throw_on_marker: false,
                                    },
                                    seen_step("a"),
                                    Op::DirectExec {
                                        tag: "after_a".to_owned(),
                                        store_key: None,
                                    },
                                ],
                            },
                            Op::AwaitHandle {
                                handle: "slow".to_owned(),
                                caught: false,
                                sets_seen: false,
                            },
                        ]),
                    },
                );
                roles.insert(
                    "r1".to_owned(),
                    RoleProgram {
                        body: vec![],
                        on_end: Some(vec![Op::Within {
                            pool: outer,
                            mode: AwaitMode::Awaited,
                            record_clock_title: false,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![Op::Sleep {
                                name: "hold".to_owned(),
                                duration_secs: 300,
                                mode: AwaitMode::Awaited,
                            }],
                        }]),
                    },
                );
                roles.insert(
                    "r2".to_owned(),
                    RoleProgram {
                        body: vec![],
                        on_end: Some(vec![Op::Within {
                            pool: outer,
                            mode: AwaitMode::Awaited,
                            record_clock_title: false,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![simple_step("r2_work")],
                        }]),
                    },
                );
                let mut initial_gates = BTreeSet::new();
                initial_gates.insert((0, "a".to_owned()));
                let ops = vec![
                    ScheduleOp::StartRun { run: 0 },
                    ScheduleOp::PollRun { run: 0 }, // slow fails while a is gated -> order(slow) < order(outer)
                    ScheduleOp::ReleaseExec {
                        run: 0,
                        tag: "a".to_owned(),
                    },
                    ScheduleOp::PollRun { run: 0 }, // r0 Held
                    ScheduleOp::StartRun { run: 1 },
                    ScheduleOp::PollRun { run: 1 }, // r1 holds outer
                    ScheduleOp::GateExec {
                        run: 0,
                        tag: "after_a".to_owned(),
                    },
                    ScheduleOp::Resume { run: 0 },
                    ScheduleOp::PollRun { run: 0 }, // r0 queued Waiting { reacquiring: true } behind r1
                    ScheduleOp::StartRun { run: 2 },
                    ScheduleOp::PollRun { run: 2 }, // r2 queues behind r0
                    ScheduleOp::ReleaseExec {
                        run: 0,
                        tag: "after_a".to_owned(),
                    },
                    ScheduleOp::PollRun { run: 0 }, // outer throws while Waiting { reacquiring: true } -> Held immediately!
                    ScheduleOp::AssertPoolAbsentForRun {
                        run: 0,
                        pool: outer,
                    },
                    ScheduleOp::Witness(BugClass::R51RetriedUnawaitedAndCancelReacquire),
                ];
                Scenario {
                    seed,
                    suite: "unawaited_and_reacquisition",
                    versions: vec![WorkflowVersion {
                        tag: "v0".to_owned(),
                        concurrency: None,
                        resume_after_secs: vec![],
                        roles,
                    }],
                    runs: vec![
                        RunPlan {
                            id: "r0".to_owned(),
                            role: "r0".to_owned(),
                            exec_rules: r0_rules,
                        },
                        RunPlan {
                            id: "r1".to_owned(),
                            role: "r1".to_owned(),
                            exec_rules: BTreeMap::new(),
                        },
                        RunPlan {
                            id: "r2".to_owned(),
                            role: "r2".to_owned(),
                            exec_rules: BTreeMap::new(),
                        },
                    ],
                    initial_gates,
                    ops,
                    allow_held_end: true,
                    compare_without_restarts: true,
                    bug_classes: BTreeSet::from([BugClass::R51RetriedUnawaitedAndCancelReacquire]),
                }
            } else {
                roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![Op::Within {
                            pool: other,
                            mode: AwaitMode::Awaited,
                            record_clock_title: false,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![
                                Op::Within {
                                    pool: outer,
                                    mode: AwaitMode::Awaited,
                                    record_clock_title: false,
                                    after_clock_title: false,
                                    catch_clock_title: false,
                                    body: vec![
                                        Op::Step {
                                            name: "slow".to_owned(),
                                            kind: StepKind::Step,
                                            retry: None,
                                            mode: AwaitMode::Unawaited { detached: false },
                                            sets_seen: true,
                                            store_write: None,
                                            late_throw_on_marker: false,
                                        },
                                        seen_step("a"),
                                    ],
                                },
                                Op::AwaitHandle {
                                    handle: "slow".to_owned(),
                                    caught: false,
                                    sets_seen: true,
                                },
                            ],
                        }],
                        on_end: None,
                    },
                );
                roles.insert("r1".to_owned(), pool_holder_role(outer, 120, Some(other)));
                let mut initial_gates = BTreeSet::new();
                initial_gates.insert((0, "a".to_owned()));
                let ops = vec![
                    ScheduleOp::StartRun { run: 0 },
                    ScheduleOp::PollRun { run: 0 }, // slow fails while a is gated!
                    ScheduleOp::ReleaseExec {
                        run: 0,
                        tag: "a".to_owned(),
                    },
                    ScheduleOp::PollRun { run: 0 }, // r0 Held with order(slow) < order(a) < order(outer)
                    ScheduleOp::StartRun { run: 1 },
                    ScheduleOp::PollRun { run: 1 }, // r1 holds outer
                    ScheduleOp::GateExec {
                        run: 0,
                        tag: "slow".to_owned(),
                    },
                    ScheduleOp::Resume { run: 0 },
                    ScheduleOp::PollRun { run: 0 }, // r0 cancels queued reacquisition on PoolEnded & runs slow!
                    ScheduleOp::Advance { secs: 120 },
                    ScheduleOp::PollRun { run: 1 }, // r1 wakes & queues on other while holding outer
                    ScheduleOp::AssertPoolAbsentForRun {
                        run: 0,
                        pool: outer,
                    },
                    ScheduleOp::AssertPoolHeld {
                        run: 0,
                        pool: other,
                    },
                    ScheduleOp::Witness(BugClass::R51RetriedUnawaitedAndCancelReacquire),
                    ScheduleOp::ReleaseExec {
                        run: 0,
                        tag: "slow".to_owned(),
                    },
                    ScheduleOp::PollAll { reverse: false },
                ];
                Scenario {
                    seed,
                    suite: "unawaited_and_reacquisition",
                    versions: vec![WorkflowVersion {
                        tag: "v0".to_owned(),
                        concurrency: None,
                        resume_after_secs: vec![],
                        roles,
                    }],
                    runs: vec![
                        RunPlan {
                            id: "r0".to_owned(),
                            role: "r0".to_owned(),
                            exec_rules: r0_rules,
                        },
                        RunPlan {
                            id: "r1".to_owned(),
                            role: "r1".to_owned(),
                            exec_rules: BTreeMap::new(),
                        },
                    ],
                    initial_gates,
                    ops,
                    allow_held_end: false,
                    compare_without_restarts: true,
                    bug_classes: BTreeSet::from([BugClass::R51RetriedUnawaitedAndCancelReacquire]),
                }
            }
        }
        // 5: R6-1 — `resume_latest` awaiting previously unawaited retried inner Pool must reacquire
        //    outer FIRST (tested in both body AB-BA and onEnd direct-exec limit:1 mutual exclusion!).
        _ => {
            let in_on_end = rng.chance(1, 2);
            let outer = PoolId::P0;
            let inner = PoolId::P1;
            let inner_work_op = if in_on_end {
                Op::DirectExec {
                    tag: "inner_exec".to_owned(),
                    store_key: None,
                }
            } else {
                seen_step("inner_exec")
            };
            let v0_r0_ops = vec![
                Op::Within {
                    pool: outer,
                    mode: AwaitMode::Awaited,
                    record_clock_title: false,
                    after_clock_title: false,
                    catch_clock_title: false,
                    body: vec![
                        Op::Within {
                            pool: inner,
                            mode: AwaitMode::Unawaited { detached: false },
                            record_clock_title: false,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![inner_work_op.clone()],
                        },
                        seen_step("a"),
                    ],
                },
                Op::AwaitHandle {
                    handle: inner.name().to_owned(),
                    caught: false,
                    sets_seen: true,
                },
            ];
            let v1_r0_ops = vec![Op::Within {
                pool: outer,
                mode: AwaitMode::Awaited,
                record_clock_title: false,
                after_clock_title: false,
                catch_clock_title: false,
                body: vec![
                    Op::Within {
                        pool: inner,
                        mode: AwaitMode::Unawaited { detached: false },
                        record_clock_title: false,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![inner_work_op],
                    },
                    seen_step("a"),
                    Op::AwaitHandle {
                        handle: inner.name().to_owned(),
                        caught: false,
                        sets_seen: true,
                    },
                ],
            }];
            let r1_ops = vec![Op::Within {
                pool: outer,
                mode: AwaitMode::Awaited,
                record_clock_title: false,
                after_clock_title: false,
                catch_clock_title: false,
                body: vec![
                    Op::Sleep {
                        name: "hold".to_owned(),
                        duration_secs: 300,
                        mode: AwaitMode::Awaited,
                    },
                    if in_on_end {
                        Op::DirectExec {
                            tag: "r1_done".to_owned(),
                            store_key: None,
                        }
                    } else {
                        Op::Within {
                            pool: inner,
                            mode: AwaitMode::Awaited,
                            record_clock_title: false,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![simple_step("r1_inner")],
                        }
                    },
                ],
            }];
            let mk_roles = |r0_ops: Vec<Op>| {
                let mut roles = BTreeMap::new();
                if in_on_end {
                    roles.insert(
                        "r0".to_owned(),
                        RoleProgram {
                            body: vec![],
                            on_end: Some(r0_ops),
                        },
                    );
                    roles.insert(
                        "r1".to_owned(),
                        RoleProgram {
                            body: vec![],
                            on_end: Some(r1_ops.clone()),
                        },
                    );
                } else {
                    roles.insert(
                        "r0".to_owned(),
                        RoleProgram {
                            body: r0_ops,
                            on_end: None,
                        },
                    );
                    roles.insert(
                        "r1".to_owned(),
                        RoleProgram {
                            body: r1_ops.clone(),
                            on_end: None,
                        },
                    );
                }
                roles
            };
            let v0 = WorkflowVersion {
                tag: "v0".to_owned(),
                concurrency: None,
                resume_after_secs: vec![],
                roles: mk_roles(v0_r0_ops),
            };
            let v1 = WorkflowVersion {
                tag: "v1".to_owned(),
                concurrency: None,
                resume_after_secs: vec![],
                roles: mk_roles(v1_r0_ops),
            };
            let mut r0_rules = BTreeMap::new();
            r0_rules.insert("inner_exec".to_owned(), fail_epoch0());
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "inner_exec".to_owned()));
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // outer settles while inner_exec is gated!
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "inner_exec".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 }, // inner fails -> Held (order(outer) < order(inner))
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 holds outer behind 300s sleep
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // r0 MUST queue on outer WITHOUT acquiring inner!
                ScheduleOp::AssertPoolHeld {
                    run: 1,
                    pool: outer,
                },
                ScheduleOp::AssertPoolAbsentForRun {
                    run: 0,
                    pool: inner,
                },
                ScheduleOp::Witness(BugClass::R61ReacquireEnclosingOuterFirst),
                ScheduleOp::Advance { secs: 300 },
                ScheduleOp::PollAll { reverse: false },
            ];
            Scenario {
                seed,
                suite: "unawaited_and_reacquisition",
                versions: vec![v0, v1],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: r0_rules,
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::from([BugClass::R61ReacquireEnclosingOuterFirst]),
            }
        }
    }
}

fn suite_unawaited_and_reacquisition() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0002);
    (0..24)
        .map(|i| gen_unawaited_and_reacquisition_scenario(rng.derive(), i))
        .collect()
}

// ---------------------------------------------------------------------------
// Suite 3: Workflow Upgrades & Concurrency Transitions
//          (B4/R2-1b, B4/R2-1c, R6-2 held/waiting reacquire & 3-version upgrades)
// ---------------------------------------------------------------------------

fn gen_upgrade_and_concurrency_scenario(seed: u64, variant: usize) -> Scenario {
    let mut rng = Rng(seed);
    match variant % 4 {
        // 0: B4/R2-1b — dropped held Pool released via `upgrade` or `RepinAfterCrash`
        //    (simulating crash right after `Loaded::begin` switched version), unblocking peer
        //    while upgraded Run sleeps!
        0 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let use_repin_after_crash = rng.chance(2, 3);
            let mut v0_roles = BTreeMap::new();
            v0_roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![Op::Within {
                        pool,
                        mode: AwaitMode::Awaited,
                        record_clock_title: true,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![seen_step("a"), seen_step("b")],
                    }],
                    on_end: None,
                },
            );
            v0_roles.insert("r1".to_owned(), pool_waiter_role(pool));

            let mut v1_roles = BTreeMap::new();
            v1_roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![
                        seen_step("a"),
                        Op::Sleep {
                            name: "v1_nap".to_owned(),
                            duration_secs: 3600,
                            mode: AwaitMode::Awaited,
                        },
                    ],
                    on_end: None,
                },
            );
            v1_roles.insert("r1".to_owned(), pool_waiter_role(pool));

            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "b".to_owned()));
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // r0 holds pool & parks in step b
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 queues behind r0 on pool
                ScheduleOp::AssertPoolHeld { run: 0, pool },
                ScheduleOp::DeployVersion { version: 1 },
            ];
            if use_repin_after_crash {
                ops.push(ScheduleOp::RepinAfterCrash { run: 0, version: 1 });
            } else {
                ops.push(ScheduleOp::Upgrade { run: 0 });
                ops.push(ScheduleOp::Restart {
                    reverse_reattach: false,
                });
            }
            ops.push(ScheduleOp::PollRun { run: 0 }); // r0 replays a, drops pool, enters 1h sleep
            ops.push(ScheduleOp::AssertPoolNotHeld { run: 0, pool });
            ops.push(ScheduleOp::PollRun { run: 1 }); // r1 acquires pool & completes immediately!
            ops.push(ScheduleOp::Witness(
                BugClass::B4R21DroppedHeldPoolAfterCrash,
            ));

            Scenario {
                seed,
                suite: "upgrade_and_concurrency",
                versions: vec![
                    WorkflowVersion {
                        tag: "v0".to_owned(),
                        concurrency: None,
                        resume_after_secs: vec![],
                        roles: v0_roles,
                    },
                    WorkflowVersion {
                        tag: "v1".to_owned(),
                        concurrency: None,
                        resume_after_secs: vec![],
                        roles: v1_roles,
                    },
                ],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
                bug_classes: BTreeSet::from([BugClass::B4R21DroppedHeldPoolAfterCrash]),
            }
        }
        // 1: B4/R2-1c — uncapped Pool holder upgraded to concurrency-capped version while a peer
        //    holds the concurrency cap and queues on the same Pool (AB-BA avoidance!).
        1 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let cap = rng.pick(&[1, 1, 2]);
            let body_ops = vec![Op::Within {
                pool,
                mode: AwaitMode::Awaited,
                record_clock_title: true,
                after_clock_title: false,
                catch_clock_title: false,
                body: vec![seen_step("a"), seen_step("b")],
            }];
            let mk_roles = |count: usize| {
                let mut roles = BTreeMap::new();
                for i in 0..count {
                    roles.insert(
                        format!("r{i}"),
                        RoleProgram {
                            body: body_ops.clone(),
                            on_end: None,
                        },
                    );
                }
                roles
            };
            let run_count = (cap as usize) + 1;
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "a".to_owned()));
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 }, // uncapped v0
                ScheduleOp::PollRun { run: 0 },  // holds pool, parked in step a
                ScheduleOp::AssertPoolHeld { run: 0, pool },
                ScheduleOp::DeployVersion { version: 1 }, // concurrency: cap
            ];
            for r in 1..run_count {
                ops.push(ScheduleOp::StartRun { run: r }); // acquires concurrency slots, queues on pool
                ops.push(ScheduleOp::PollRun { run: r });
            }
            ops.push(ScheduleOp::Upgrade { run: 0 });
            ops.push(ScheduleOp::ReleaseExec {
                run: 0,
                tag: "a".to_owned(),
            });
            ops.push(ScheduleOp::PollRun { run: 0 }); // reloads onto v1, queues for concurrency, releases pool!
            ops.push(ScheduleOp::AssertPoolNotHeld { run: 0, pool });
            ops.push(ScheduleOp::Witness(
                BugClass::B4R21UncappedToConcurrencyUpgrade,
            ));
            ops.push(ScheduleOp::PollAll {
                reverse: rng.chance(1, 2),
            });
            Scenario {
                seed,
                suite: "upgrade_and_concurrency",
                versions: vec![
                    WorkflowVersion {
                        tag: "v0".to_owned(),
                        concurrency: None,
                        resume_after_secs: vec![],
                        roles: mk_roles(run_count),
                    },
                    WorkflowVersion {
                        tag: "v1".to_owned(),
                        concurrency: Some(cap),
                        resume_after_secs: vec![],
                        roles: mk_roles(run_count),
                    },
                ],
                runs: (0..run_count)
                    .map(|i| RunPlan {
                        id: format!("r{i}"),
                        role: format!("r{i}"),
                        exec_rules: BTreeMap::new(),
                    })
                    .collect(),
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
                bug_classes: BTreeSet::from([BugClass::B4R21UncappedToConcurrencyUpgrade]),
            }
        }
        // 2: Concurrency-waiting Run upgraded to uncapped or higher-cap version (waking queued peers).
        2 => {
            let raise_to_uncapped = rng.chance(1, 2);
            let pool = PoolId::P0;
            let mk_roles = || {
                let mut roles = BTreeMap::new();
                for i in 0..3 {
                    roles.insert(
                        format!("r{i}"),
                        RoleProgram {
                            body: vec![Op::Within {
                                pool,
                                mode: AwaitMode::Awaited,
                                record_clock_title: false,
                                after_clock_title: false,
                                catch_clock_title: false,
                                body: vec![seen_step("work")],
                            }],
                            on_end: None,
                        },
                    );
                }
                roles
            };
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "work".to_owned()));
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // holds concurrency:1 & pool
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // waiting on concurrency:1
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::StartRun { run: 2 }, // starts on v1 (higher cap / uncapped)
                ScheduleOp::Upgrade { run: 1 },
                ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "work".to_owned(),
                },
                ScheduleOp::PollAll { reverse: false },
            ];
            Scenario {
                seed,
                suite: "upgrade_and_concurrency",
                versions: vec![
                    WorkflowVersion {
                        tag: "v0".to_owned(),
                        concurrency: Some(1),
                        resume_after_secs: vec![],
                        roles: mk_roles(),
                    },
                    WorkflowVersion {
                        tag: "v1".to_owned(),
                        concurrency: if raise_to_uncapped { None } else { Some(2) },
                        resume_after_secs: vec![],
                        roles: mk_roles(),
                    },
                ],
                runs: (0..3)
                    .map(|i| RunPlan {
                        id: format!("r{i}"),
                        role: format!("r{i}"),
                        exec_rules: BTreeMap::new(),
                    })
                    .collect(),
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
                bug_classes: BTreeSet::new(),
            }
        }
        // 3: R6-2 — 3-version upgrade (`v0 -> v1 -> v2`): crash while holding a reacquired settled
        //    Pool (`Held { reacquiring: true }`) beside a higher-order settled sibling, then
        //    upgrade to `v2` that either removes the added step (restoring original settled.order!)
        //    or drops the Pool completely!
        _ => {
            let pool = PoolId::P0;
            let drop_in_v2 = rng.chance(1, 2);
            let mk_v = |tag: &str, within_body: Option<Vec<Op>>, tail_throw: bool| {
                let mut roles = BTreeMap::new();
                let left = match within_body {
                    Some(inner) => vec![Op::Within {
                        pool,
                        mode: AwaitMode::Awaited,
                        record_clock_title: false,
                        after_clock_title: true,
                        catch_clock_title: false,
                        body: inner,
                    }],
                    None => vec![seen_step("a")],
                };
                let mut r0_body = vec![Op::Parallel {
                    branches: vec![left, vec![seen_step("late_sib")]],
                }];
                if tail_throw {
                    r0_body.push(Op::Throw("boom after".to_owned()));
                }
                roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: r0_body,
                        on_end: None,
                    },
                );
                roles.insert("r1".to_owned(), pool_waiter_role(pool));
                WorkflowVersion {
                    tag: tag.to_owned(),
                    concurrency: None,
                    resume_after_secs: vec![],
                    roles,
                }
            };
            let v0 = mk_v("v0", Some(vec![seen_step("a")]), true);
            let v1 = mk_v("v1", Some(vec![seen_step("a"), seen_step("b")]), false);
            let v2 = if drop_in_v2 {
                mk_v("v2", None, false)
            } else {
                mk_v("v2", Some(vec![seen_step("a")]), false)
            };
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "late_sib".to_owned()));
            initial_gates.insert((0, "b".to_owned()));
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // outer settles before late_sib!
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "late_sib".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 }, // r0 Held with outer.order < late_sib.order
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // r0 reacquires & holds pool while parked in b
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 queues behind r0 on pool
                ScheduleOp::AssertPoolHeld { run: 0, pool },
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::Advance { secs: 300 },
                ScheduleOp::DeployVersion { version: 2 },
                ScheduleOp::Upgrade { run: 0 },
                ScheduleOp::PollAll { reverse: true },
                ScheduleOp::Witness(BugClass::R62ReacquiringPoolReplayOrder),
            ];
            Scenario {
                seed,
                suite: "upgrade_and_concurrency",
                versions: vec![v0, v1, v2],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
                bug_classes: BTreeSet::from([BugClass::R62ReacquiringPoolReplayOrder]),
            }
        }
    }
}

fn suite_upgrade_and_concurrency() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0003);
    (0..24)
        .map(|i| gen_upgrade_and_concurrency_scenario(rng.derive(), i))
        .collect()
}

// ---------------------------------------------------------------------------
// Suite 4: `onEnd` Direct Host Calls, Pools, Concurrency, and Cancellations (R3-1)
// ---------------------------------------------------------------------------

fn gen_on_end_direct_host_call_scenario(seed: u64, variant: usize) -> Scenario {
    let mut rng = Rng(seed);
    match variant % 3 {
        // 0: R3-1 — restart while direct `onEnd` host call (Store + exec) stays in flight ahead
        //    of a held `within` Pool (with a queued peer): Pool must NOT be released early!
        0 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let drop_on_v1 = rng.chance(1, 2);
            let mut v0_roles = BTreeMap::new();
            v0_roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![],
                    on_end: Some(vec![
                        Op::DirectExec {
                            tag: "prep".to_owned(),
                            store_key: Some("r31/r0/marker".to_owned()),
                        },
                        Op::Parallel {
                            branches: vec![
                                vec![Op::Within {
                                    pool,
                                    mode: AwaitMode::Awaited,
                                    record_clock_title: true,
                                    after_clock_title: false,
                                    catch_clock_title: false,
                                    body: vec![seen_step("s")],
                                }],
                                vec![seen_step("fast")],
                            ],
                        },
                    ]),
                },
            );
            v0_roles.insert(
                "r1".to_owned(),
                RoleProgram {
                    body: vec![],
                    on_end: Some(vec![Op::Within {
                        pool,
                        mode: AwaitMode::Awaited,
                        record_clock_title: false,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![simple_step("r1_s")],
                    }]),
                },
            );

            let mut versions = vec![WorkflowVersion {
                tag: "v0".to_owned(),
                concurrency: rng.pick(&[None, Some(2)]),
                resume_after_secs: vec![],
                roles: v0_roles,
            }];

            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "s".to_owned()));
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // prep runs, fast settles, pool held, s parked
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 queues behind r0 on pool
                ScheduleOp::AssertPoolHeld { run: 0, pool },
            ];

            if drop_on_v1 {
                let mut v1_roles = BTreeMap::new();
                v1_roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![],
                        on_end: Some(vec![
                            Op::DirectExec {
                                tag: "prep".to_owned(),
                                store_key: None,
                            },
                            Op::Sleep {
                                name: "v1_wait".to_owned(),
                                duration_secs: 3600,
                                mode: AwaitMode::Awaited,
                            },
                        ]),
                    },
                );
                v1_roles.insert(
                    "r1".to_owned(),
                    RoleProgram {
                        body: vec![],
                        on_end: Some(vec![Op::Within {
                            pool,
                            mode: AwaitMode::Awaited,
                            record_clock_title: false,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![simple_step("r1_s")],
                        }]),
                    },
                );
                versions.push(WorkflowVersion {
                    tag: "v1".to_owned(),
                    concurrency: versions[0].concurrency,
                    resume_after_secs: vec![],
                    roles: v1_roles,
                });
                ops.push(ScheduleOp::GateExec {
                    run: 0,
                    tag: "prep".to_owned(),
                });
                ops.push(ScheduleOp::DeployVersion { version: 1 });
                ops.push(ScheduleOp::RepinAfterCrash { run: 0, version: 1 });
                ops.push(ScheduleOp::PollAll { reverse: true });
                // While direct `prep` is in flight, pool is still held; once `prep` completes,
                // dropped pool is released and r1 completes before r0's 1h sleep!
                ops.push(ScheduleOp::AssertPoolHeld { run: 0, pool });
                ops.push(ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "prep".to_owned(),
                });
                ops.push(ScheduleOp::PollRun { run: 0 });
                ops.push(ScheduleOp::AssertPoolNotHeld { run: 0, pool });
                ops.push(ScheduleOp::PollRun { run: 1 });
                ops.push(ScheduleOp::Witness(
                    BugClass::R31OnEndDirectHostCallHeldPool,
                ));
            } else {
                ops.push(ScheduleOp::GateExec {
                    run: 0,
                    tag: "prep".to_owned(),
                });
                ops.push(ScheduleOp::Advance { secs: 120 });
                ops.push(ScheduleOp::Restart {
                    reverse_reattach: true,
                });
                // Polling r1 while r0's direct `prep` is in flight MUST NOT drop r0's held Pool!
                ops.push(ScheduleOp::PollRun { run: 1 });
                ops.push(ScheduleOp::AssertPoolHeld { run: 0, pool });
                ops.push(ScheduleOp::Witness(
                    BugClass::R31OnEndDirectHostCallHeldPool,
                ));
                ops.push(ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "prep".to_owned(),
                });
                ops.push(ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "s".to_owned(),
                });
                ops.push(ScheduleOp::PollAll { reverse: false });
            }

            Scenario {
                seed,
                suite: "on_end_direct_host_calls",
                versions,
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
                bug_classes: BTreeSet::from([BugClass::R31OnEndDirectHostCallHeldPool]),
            }
        }
        // 1: Cancel during body holding a Pool -> triggers `onEnd` with direct host call + Pool
        //    under Workflow `concurrency` cap!
        1 => {
            let cap = rng.pick(&[Some(1), Some(2)]);
            let mut roles = BTreeMap::new();
            for i in 0..3 {
                roles.insert(
                    format!("r{i}"),
                    RoleProgram {
                        body: vec![Op::Within {
                            pool: PoolId::P0,
                            mode: AwaitMode::Awaited,
                            record_clock_title: true,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![seen_step("body_work")],
                        }],
                        on_end: Some(vec![
                            Op::DirectExec {
                                tag: "cleanup_direct".to_owned(),
                                store_key: Some(format!("cancel/r{i}")),
                            },
                            Op::Within {
                                pool: PoolId::P2,
                                mode: AwaitMode::Awaited,
                                record_clock_title: false,
                                after_clock_title: false,
                                catch_clock_title: false,
                                body: vec![simple_step("cleanup_step")],
                            },
                        ]),
                    },
                );
            }
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "body_work".to_owned()));
            initial_gates.insert((0, "cleanup_direct".to_owned()));
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::StartRun { run: 2 },
                ScheduleOp::PollRun { run: 2 },
                ScheduleOp::Cancel {
                    run: 0,
                    reason: "user cancel".to_owned(),
                },
                // Drive the cancelled Run once before polling Pool waiters to stay clear of
                // `KnownDefect::CancelReleasesHeldPoolBeforeStop`.
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::PollAll {
                    reverse: rng.chance(1, 2),
                },
                ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "cleanup_direct".to_owned(),
                },
                ScheduleOp::PollAll { reverse: false },
            ];
            Scenario {
                seed,
                suite: "on_end_direct_host_calls",
                versions: vec![WorkflowVersion {
                    tag: "v0".to_owned(),
                    concurrency: cap,
                    resume_after_secs: vec![],
                    roles,
                }],
                runs: (0..3)
                    .map(|i| RunPlan {
                        id: format!("r{i}"),
                        role: format!("r{i}"),
                        exec_rules: BTreeMap::new(),
                    })
                    .collect(),
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::new(),
            }
        }
        // 2: Resumed `onEnd` respecting Workflow `concurrency: 1` and upgrading Waiting `onEnd` to
        //    a direct host call.
        _ => {
            let mut v0_roles = BTreeMap::new();
            v0_roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![Op::Within {
                        pool: PoolId::P0,
                        mode: AwaitMode::Awaited,
                        record_clock_title: false,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![Op::Sleep {
                            name: "hold".to_owned(),
                            duration_secs: 180,
                            mode: AwaitMode::Awaited,
                        }],
                    }],
                    on_end: Some(vec![]),
                },
            );
            v0_roles.insert(
                "r1".to_owned(),
                RoleProgram {
                    body: vec![],
                    on_end: Some(vec![Op::Within {
                        pool: PoolId::P0,
                        mode: AwaitMode::Awaited,
                        record_clock_title: false,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![Op::DirectExec {
                            tag: "v0_clean".to_owned(),
                            store_key: None,
                        }],
                    }]),
                },
            );
            let mut v1_roles = BTreeMap::new();
            v1_roles.insert("r0".to_owned(), v0_roles["r0"].clone());
            v1_roles.insert(
                "r1".to_owned(),
                RoleProgram {
                    body: vec![],
                    on_end: Some(vec![Op::DirectExec {
                        tag: "direct_clean".to_owned(),
                        store_key: Some("oe/r1/direct".to_owned()),
                    }]),
                },
            );
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((1, "direct_clean".to_owned()));
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 waiting on P0 inside onEnd
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::Upgrade { run: 1 },
                ScheduleOp::Advance { secs: 180 },
                ScheduleOp::PollRun { run: 0 }, // r0 releases P0
                ScheduleOp::PollRun { run: 1 }, // r1 upgrades to v1 & runs direct_clean
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::ReleaseExec {
                    run: 1,
                    tag: "direct_clean".to_owned(),
                },
                ScheduleOp::PollAll { reverse: false },
            ];
            Scenario {
                seed,
                suite: "on_end_direct_host_calls",
                versions: vec![
                    WorkflowVersion {
                        tag: "v0".to_owned(),
                        concurrency: Some(2),
                        resume_after_secs: vec![],
                        roles: v0_roles,
                    },
                    WorkflowVersion {
                        tag: "v1".to_owned(),
                        concurrency: Some(2),
                        resume_after_secs: vec![],
                        roles: v1_roles,
                    },
                ],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::new(),
            }
        }
    }
}

fn suite_on_end_direct_host_calls() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0004);
    (0..18)
        .map(|i| gen_on_end_direct_host_call_scenario(rng.derive(), i))
        .collect()
}

// ---------------------------------------------------------------------------
// Suite 5: Nested / Post-Higher-Order Retried Pools & Reacquiring Pool Replay
//          Order (R2-3, R6-2)
// ---------------------------------------------------------------------------

fn gen_retried_pool_order_scenario(seed: u64, variant: usize) -> Scenario {
    let mut rng = Rng(seed);
    match variant % 5 {
        // 0: R2-3a — nested retried `within(inner)` beside settled sibling inside `within(outer)`
        //    that waited behind a holder on resume, then crashed & restarted.
        0 => {
            let outer = PoolId::P0;
            let inner = PoolId::P1;
            let mut roles = BTreeMap::new();
            roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![Op::Within {
                        pool: outer,
                        mode: AwaitMode::Awaited,
                        record_clock_title: false,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![Op::Parallel {
                            branches: vec![
                                vec![Op::Within {
                                    pool: inner,
                                    mode: AwaitMode::Awaited,
                                    record_clock_title: true,
                                    after_clock_title: false,
                                    catch_clock_title: false,
                                    body: vec![seen_step("slow")],
                                }],
                                vec![seen_step("fast")],
                            ],
                        }],
                    }],
                    on_end: None,
                },
            );
            roles.insert("r1".to_owned(), pool_holder_role(outer, 180, None));
            let mut r0_rules = BTreeMap::new();
            r0_rules.insert("slow".to_owned(), fail_epoch0());
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // outer=0, inner=1, fast=2, slow fails -> Held
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 holds outer
                ScheduleOp::GateExec {
                    run: 0,
                    tag: "slow".to_owned(),
                },
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // r0 waits on outer
                ScheduleOp::Advance { secs: 180 },
                ScheduleOp::PollAll { reverse: false }, // outer gets higher entered_order, inner preserves 1!
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::Advance { secs: 60 },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "slow".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::Witness(BugClass::R23NestedPostHigherOrderRetriedPool),
            ];
            Scenario {
                seed,
                suite: "nested_retried_pool_order",
                versions: vec![WorkflowVersion {
                    tag: "v0".to_owned(),
                    concurrency: None,
                    resume_after_secs: vec![],
                    roles,
                }],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: r0_rules,
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates: BTreeSet::new(),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::from([BugClass::R23NestedPostHigherOrderRetriedPool]),
            }
        }
        // 1: R2-3b — sequential higher-order `prep` step added via `resume_latest` before
        //    `Promise.all([within(p), step(fast)])`, followed by multiple crash/restarts.
        1 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P2]);
            let par = Op::Parallel {
                branches: vec![
                    vec![Op::Within {
                        pool,
                        mode: AwaitMode::Awaited,
                        record_clock_title: true,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![seen_step("slow")],
                    }],
                    vec![seen_step("fast")],
                ],
            };
            let v0 = WorkflowVersion {
                tag: "v0".to_owned(),
                concurrency: None,
                resume_after_secs: vec![],
                roles: BTreeMap::from([(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![par.clone()],
                        on_end: None,
                    },
                )]),
            };
            let v1 = WorkflowVersion {
                tag: "v1".to_owned(),
                concurrency: None,
                resume_after_secs: vec![],
                roles: BTreeMap::from([(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![seen_step("prep"), par],
                        on_end: None,
                    },
                )]),
            };
            let mut r0_rules = BTreeMap::new();
            r0_rules.insert("slow".to_owned(), fail_epoch0());
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // Held
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::Advance { secs: 60 },
                ScheduleOp::GateExec {
                    run: 0,
                    tag: "slow".to_owned(),
                },
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // prep settles at high order, pool keeps entered_order 0
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::Advance { secs: 60 },
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "slow".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::Witness(BugClass::R23NestedPostHigherOrderRetriedPool),
            ];
            Scenario {
                seed,
                suite: "nested_retried_pool_order",
                versions: vec![v0, v1],
                runs: vec![RunPlan {
                    id: "r0".to_owned(),
                    role: "r0".to_owned(),
                    exec_rules: r0_rules,
                }],
                initial_gates: BTreeSet::new(),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::from([BugClass::R23NestedPostHigherOrderRetriedPool]),
            }
        }
        // 2: R2-3c — live settlement of sibling `live` while retried `within(inner)` is blocked
        //    waiting for `outer` to reacquire (per-call `seen_order`).
        2 => {
            let outer = PoolId::P0;
            let inner = PoolId::P1;
            let mut roles = BTreeMap::new();
            roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![
                        Op::Parallel {
                            branches: vec![
                                vec![Op::Within {
                                    pool: outer,
                                    mode: AwaitMode::Awaited,
                                    record_clock_title: false,
                                    after_clock_title: false,
                                    catch_clock_title: false,
                                    body: vec![Op::Within {
                                        pool: inner,
                                        mode: AwaitMode::Caught,
                                        record_clock_title: true,
                                        after_clock_title: false,
                                        catch_clock_title: false,
                                        body: vec![seen_step("slow")],
                                    }],
                                }],
                                vec![Op::Step {
                                    name: "live".to_owned(),
                                    kind: StepKind::Step,
                                    retry: None,
                                    mode: AwaitMode::Caught,
                                    sets_seen: true,
                                    store_write: None,
                                    late_throw_on_marker: false,
                                }],
                            ],
                        },
                        Op::ThrowIfFlagUnset {
                            flag_step: "slow".to_owned(),
                            message: "unclear retry".to_owned(),
                        },
                    ],
                    on_end: None,
                },
            );
            roles.insert("r1".to_owned(), pool_holder_role(outer, 120, None));
            let mut r0_rules = BTreeMap::new();
            r0_rules.insert("slow".to_owned(), fail_epoch0());
            r0_rules.insert("live".to_owned(), fail_epoch0());
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // both slow & live fail -> Held (unclear retry)
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 holds outer
                ScheduleOp::GateExec {
                    run: 0,
                    tag: "slow".to_owned(),
                },
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // live succeeds while inner waits behind outer!
                ScheduleOp::Advance { secs: 120 },
                ScheduleOp::PollAll { reverse: false }, // inner stamps fresh entered_order > live.order!
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::Advance { secs: 60 },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "slow".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::Witness(BugClass::R23NestedPostHigherOrderRetriedPool),
            ];
            Scenario {
                seed,
                suite: "nested_retried_pool_order",
                versions: vec![WorkflowVersion {
                    tag: "v0".to_owned(),
                    concurrency: None,
                    resume_after_secs: vec![],
                    roles,
                }],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: r0_rules,
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates: BTreeSet::new(),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::from([BugClass::R23NestedPostHigherOrderRetriedPool]),
            }
        }
        // 3: R6-2a — cancelling queued reacquiring Pool with changed outcome replays earlier
        //    settled sibling before re-settling outer!
        3 => {
            let outer = PoolId::P0;
            let mk_v = |tag: &str, v1_throw: bool| {
                let mut within_body = vec![
                    Op::Step {
                        name: "slow".to_owned(),
                        kind: StepKind::Step,
                        retry: None,
                        mode: AwaitMode::Unawaited { detached: false },
                        sets_seen: true,
                        store_write: None,
                        late_throw_on_marker: false,
                    },
                    seen_step("a"),
                ];
                if v1_throw {
                    within_body.push(Op::Throw("v1 boom after a".to_owned()));
                } else {
                    within_body.push(seen_step("a2"));
                }
                let mut roles = BTreeMap::new();
                roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![
                            Op::Parallel {
                                branches: vec![
                                    vec![Op::Within {
                                        pool: outer,
                                        mode: AwaitMode::Caught,
                                        record_clock_title: false,
                                        after_clock_title: false,
                                        catch_clock_title: true,
                                        body: within_body,
                                    }],
                                    vec![seen_step("sibling")],
                                ],
                            },
                            Op::AwaitHandle {
                                handle: "slow".to_owned(),
                                caught: false,
                                sets_seen: true,
                            },
                        ],
                        on_end: None,
                    },
                );
                roles.insert("r1".to_owned(), pool_holder_role(outer, 300, None));
                roles.insert("r2".to_owned(), pool_waiter_role(outer));
                WorkflowVersion {
                    tag: tag.to_owned(),
                    concurrency: None,
                    resume_after_secs: vec![],
                    roles,
                }
            };
            let v0 = mk_v("v0", false);
            let v1 = mk_v("v1", true);
            let mut r0_rules = BTreeMap::new();
            r0_rules.insert("slow".to_owned(), fail_epoch0());
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "a".to_owned()));
            initial_gates.insert((0, "sibling".to_owned()));
            initial_gates.insert((0, "a2".to_owned()));
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // slow fails first
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "a".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 }, // a settles
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "sibling".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 }, // sibling settles BEFORE a2 & outer!
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "a2".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 }, // outer settles, r0 Held
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 }, // r1 holds outer
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::GateExec {
                    run: 0,
                    tag: "slow".to_owned(),
                },
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // r0 cancels reacquire on changed throw, replays sibling first!
                ScheduleOp::StartRun { run: 2 },
                ScheduleOp::PollRun { run: 2 }, // r2 queues behind r1 cleanly
                ScheduleOp::AssertPoolAbsentForRun {
                    run: 0,
                    pool: outer,
                },
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "slow".to_owned(),
                },
                ScheduleOp::PollAll { reverse: false },
                ScheduleOp::Witness(BugClass::R62ReacquiringPoolReplayOrder),
            ];
            Scenario {
                seed,
                suite: "nested_retried_pool_order",
                versions: vec![v0, v1],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: r0_rules,
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                    RunPlan {
                        id: "r2".to_owned(),
                        role: "r2".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::from([BugClass::R62ReacquiringPoolReplayOrder]),
            }
        }
        // 4: R6-2b — higher-order inner settlement inside reacquiring Pool followed by lower-order
        //    settled step replay, OR changed error attribution with `late_throw_on_marker`!
        _ => {
            let test_late_error_attr = rng.chance(1, 2);
            let outer = PoolId::P0;
            if test_late_error_attr {
                let mut v0_roles = BTreeMap::new();
                v0_roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![
                            Op::Step {
                                name: "caught".to_owned(),
                                kind: StepKind::Step,
                                retry: None,
                                mode: AwaitMode::Caught,
                                sets_seen: false,
                                store_write: None,
                                late_throw_on_marker: false,
                            },
                            Op::Within {
                                pool: outer,
                                mode: AwaitMode::Caught,
                                record_clock_title: false,
                                after_clock_title: false,
                                catch_clock_title: false,
                                body: vec![
                                    Op::Step {
                                        name: "slow".to_owned(),
                                        kind: StepKind::Step,
                                        retry: None,
                                        mode: AwaitMode::Unawaited { detached: true },
                                        sets_seen: false,
                                        store_write: None,
                                        late_throw_on_marker: true,
                                    },
                                    simple_step("x"),
                                ],
                            },
                        ],
                        on_end: None,
                    },
                );
                v0_roles.insert("r1".to_owned(), pool_holder_role(outer, 180, None));
                let mut v1_roles = BTreeMap::new();
                v1_roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![
                            Op::Step {
                                name: "caught".to_owned(),
                                kind: StepKind::Step,
                                retry: None,
                                mode: AwaitMode::Caught,
                                sets_seen: false,
                                store_write: None,
                                late_throw_on_marker: false,
                            },
                            Op::Within {
                                pool: outer,
                                mode: AwaitMode::Awaited,
                                record_clock_title: false,
                                after_clock_title: false,
                                catch_clock_title: false,
                                body: vec![
                                    Op::Step {
                                        name: "slow".to_owned(),
                                        kind: StepKind::Step,
                                        retry: None,
                                        mode: AwaitMode::Unawaited { detached: true },
                                        sets_seen: false,
                                        store_write: None,
                                        late_throw_on_marker: false,
                                    },
                                    Op::Step {
                                        name: "x".to_owned(),
                                        kind: StepKind::Step,
                                        retry: None,
                                        mode: AwaitMode::Caught,
                                        sets_seen: false,
                                        store_write: None,
                                        late_throw_on_marker: false,
                                    },
                                    Op::Throw("e2".to_owned()),
                                ],
                            },
                        ],
                        on_end: None,
                    },
                );
                v1_roles.insert("r1".to_owned(), pool_holder_role(outer, 180, None));
                let mut v2_roles = BTreeMap::new();
                v2_roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![seen_step("caught")],
                        on_end: None,
                    },
                );
                v2_roles.insert("r1".to_owned(), pool_holder_role(outer, 180, None));
                let mut r0_rules = BTreeMap::new();
                r0_rules.insert("caught".to_owned(), fail_epoch0());
                r0_rules.insert("x".to_owned(), fail_epoch0());
                r0_rules.insert(
                    "slow".to_owned(),
                    ExecRule {
                        emit_late_on_epoch0: true,
                        ..ExecRule::default()
                    },
                );
                let mut initial_gates = BTreeSet::new();
                initial_gates.insert((0, "x".to_owned()));
                let ops = vec![
                    ScheduleOp::StartRun { run: 0 },
                    ScheduleOp::PollRun { run: 0 }, // caught fails, slow settles with late marker, x gated
                    ScheduleOp::ReleaseExec {
                        run: 0,
                        tag: "x".to_owned(),
                    },
                    ScheduleOp::PollRun { run: 0 }, // x fails, late boom -> Held
                    ScheduleOp::StartRun { run: 1 },
                    ScheduleOp::PollRun { run: 1 }, // r1 holds outer
                    ScheduleOp::DeployVersion { version: 1 },
                    ScheduleOp::ResumeLatest { run: 0 },
                    ScheduleOp::PollRun { run: 0 }, // outer throws e2 while reacquiring -> Held, marks caught retry:true
                    ScheduleOp::DeployVersion { version: 2 },
                    ScheduleOp::ResumeLatest { run: 0 },
                    ScheduleOp::PollAll { reverse: false },
                    ScheduleOp::Witness(BugClass::R62ReacquiringPoolReplayOrder),
                ];
                Scenario {
                    seed,
                    suite: "nested_retried_pool_order",
                    versions: vec![
                        WorkflowVersion {
                            tag: "v0".to_owned(),
                            concurrency: None,
                            resume_after_secs: vec![],
                            roles: v0_roles,
                        },
                        WorkflowVersion {
                            tag: "v1".to_owned(),
                            concurrency: None,
                            resume_after_secs: vec![],
                            roles: v1_roles,
                        },
                        WorkflowVersion {
                            tag: "v2".to_owned(),
                            concurrency: None,
                            resume_after_secs: vec![],
                            roles: v2_roles,
                        },
                    ],
                    runs: vec![
                        RunPlan {
                            id: "r0".to_owned(),
                            role: "r0".to_owned(),
                            exec_rules: r0_rules,
                        },
                        RunPlan {
                            id: "r1".to_owned(),
                            role: "r1".to_owned(),
                            exec_rules: BTreeMap::new(),
                        },
                    ],
                    initial_gates,
                    ops,
                    allow_held_end: false,
                    compare_without_restarts: true,
                    bug_classes: BTreeSet::from([BugClass::R62ReacquiringPoolReplayOrder]),
                }
            } else {
                let mut roles = BTreeMap::new();
                roles.insert(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![
                            Op::Parallel {
                                branches: vec![
                                    vec![
                                        Op::Within {
                                            pool: outer,
                                            mode: AwaitMode::Awaited,
                                            record_clock_title: false,
                                            after_clock_title: true,
                                            catch_clock_title: false,
                                            body: vec![
                                                Op::Step {
                                                    name: "slow".to_owned(),
                                                    kind: StepKind::Step,
                                                    retry: None,
                                                    mode: AwaitMode::Caught,
                                                    sets_seen: false,
                                                    store_write: None,
                                                    late_throw_on_marker: false,
                                                },
                                                seen_step("a"),
                                            ],
                                        },
                                        seen_step("after"),
                                    ],
                                    vec![seen_step("late_sib")],
                                ],
                            },
                            Op::ThrowIfFlagUnset {
                                flag_step: "slow".to_owned(),
                                message: "slow did not succeed".to_owned(),
                            },
                        ],
                        on_end: None,
                    },
                );
                let mut r0_rules = BTreeMap::new();
                r0_rules.insert("slow".to_owned(), fail_epoch0());
                let mut initial_gates = BTreeSet::new();
                initial_gates.insert((0, "late_sib".to_owned()));
                let ops = vec![
                    ScheduleOp::StartRun { run: 0 },
                    ScheduleOp::PollRun { run: 0 }, // slow fails, a settles, outer settles, late_sib gated
                    ScheduleOp::ReleaseExec {
                        run: 0,
                        tag: "late_sib".to_owned(),
                    },
                    ScheduleOp::PollRun { run: 0 }, // r0 Held with a < outer < late_sib
                    ScheduleOp::Advance { secs: 60 },
                    ScheduleOp::GateExec {
                        run: 0,
                        tag: "after".to_owned(),
                    },
                    ScheduleOp::Resume { run: 0 },
                    ScheduleOp::PollRun { run: 0 }, // slow succeeds at high order, a replays, outer re-settles > slow!
                    ScheduleOp::Restart {
                        reverse_reattach: false,
                    },
                    ScheduleOp::Advance { secs: 60 },
                    ScheduleOp::ReleaseExec {
                        run: 0,
                        tag: "after".to_owned(),
                    },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::Witness(BugClass::R62ReacquiringPoolReplayOrder),
                ];
                Scenario {
                    seed,
                    suite: "nested_retried_pool_order",
                    versions: vec![WorkflowVersion {
                        tag: "v0".to_owned(),
                        concurrency: None,
                        resume_after_secs: vec![],
                        roles,
                    }],
                    runs: vec![RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: r0_rules,
                    }],
                    initial_gates,
                    ops,
                    allow_held_end: false,
                    compare_without_restarts: true,
                    bug_classes: BTreeSet::from([BugClass::R62ReacquiringPoolReplayOrder]),
                }
            }
        }
    }
}

fn suite_nested_retried_pool_order() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0005);
    (0..20)
        .map(|i| gen_retried_pool_order_scenario(rng.derive(), i))
        .collect()
}

// ---------------------------------------------------------------------------
// Suite 6: Exhaustive All-Prefix Restart/Replay Equivalence (Invariant 4)
// ---------------------------------------------------------------------------

fn gen_all_prefix_equivalence_scenario(seed: u64, variant: usize) -> Scenario {
    let mut rng = Rng(seed);
    match variant % 4 {
        // 0: Multi-Run nested Pools (`P0 -> P1` and `P2`), Step retry + backoff, sleep, metadata,
        //    and Store writes — zero built-in restarts so AllPrefixes sweeps every single cut point!
        0 => {
            let concurrency = rng.pick(&[None, Some(1), Some(2)]);
            let mut roles = BTreeMap::new();
            let mut runs = Vec::new();
            let mut initial_gates = BTreeSet::new();
            let mut gate_list = Vec::new();
            for r in 0..2 {
                let mut names = NameGen::new();
                let mut exec_rules = BTreeMap::new();
                let mut gated_tags = Vec::new();
                let role = format!("r{r}");
                let body = vec![
                    Op::Within {
                        pool: PoolId::P0,
                        mode: AwaitMode::Awaited,
                        record_clock_title: true,
                        after_clock_title: true,
                        catch_clock_title: false,
                        body: vec![
                            Op::Within {
                                pool: PoolId::P1,
                                mode: AwaitMode::Awaited,
                                record_clock_title: true,
                                after_clock_title: false,
                                catch_clock_title: false,
                                body: vec![Op::Step {
                                    name: names.next("s"),
                                    kind: if r == 0 {
                                        StepKind::Step
                                    } else {
                                        StepKind::StepTry
                                    },
                                    retry: Some(RetrySpec {
                                        times: 1,
                                        backoff_secs: 10,
                                    }),
                                    mode: AwaitMode::Awaited,
                                    sets_seen: true,
                                    store_write: Some((format!("eq/{role}/k"), format!("v{r}"))),
                                    late_throw_on_marker: false,
                                }],
                            },
                            Op::Sleep {
                                name: names.next("sl"),
                                duration_secs: 20,
                                mode: AwaitMode::Awaited,
                            },
                        ],
                    },
                    Op::Parallel {
                        branches: vec![
                            vec![Op::Within {
                                pool: PoolId::P2,
                                mode: AwaitMode::Awaited,
                                record_clock_title: true,
                                after_clock_title: false,
                                catch_clock_title: false,
                                body: vec![seen_step(&names.next("s"))],
                            }],
                            vec![seen_step(&names.next("sib"))],
                        ],
                    },
                    Op::SetTitle {
                        label: format!("done-{role}"),
                        include_clock: true,
                    },
                ];
                exec_rules.insert(
                    "s0".to_owned(),
                    ExecRule {
                        fail_step_attempts_below: 1,
                        ..ExecRule::default()
                    },
                );
                gated_tags.push("s0".to_owned());
                gated_tags.push("s2".to_owned());
                for tag in gated_tags {
                    initial_gates.insert((r, tag.clone()));
                    gate_list.push((r, tag));
                }
                roles.insert(
                    role.clone(),
                    RoleProgram {
                        body,
                        on_end: if rng.chance(1, 2) {
                            Some(vec![Op::DirectExec {
                                tag: "oe_done".to_owned(),
                                store_key: Some(format!("eq/{role}/oe")),
                            }])
                        } else {
                            None
                        },
                    },
                );
                runs.push(RunPlan {
                    id: format!("eq-{r}"),
                    role,
                    exec_rules,
                });
            }
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
            ];
            for (run, tag) in gate_list {
                ops.push(ScheduleOp::ReleaseExec { run, tag });
                ops.push(ScheduleOp::PollAll { reverse: false });
                ops.push(ScheduleOp::AdvanceNextTimer);
                ops.push(ScheduleOp::PollAll { reverse: false });
            }
            Scenario {
                seed,
                suite: "restart_replay_equivalence",
                versions: vec![WorkflowVersion {
                    tag: "v0".to_owned(),
                    concurrency,
                    resume_after_secs: vec![],
                    roles,
                }],
                runs,
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::new(),
            }
        }
        // 1: Pause/resume + `resume_latest` adding a Step inside a settled Pool beside a sibling.
        1 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P2]);
            let mk_v = |tag: &str, extra: bool| WorkflowVersion {
                tag: tag.to_owned(),
                concurrency: None,
                resume_after_secs: vec![],
                roles: BTreeMap::from([(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![
                            Op::Parallel {
                                branches: vec![
                                    vec![Op::Within {
                                        pool,
                                        mode: AwaitMode::Awaited,
                                        record_clock_title: true,
                                        after_clock_title: true,
                                        catch_clock_title: false,
                                        body: if extra {
                                            vec![seen_step("a"), seen_step("b")]
                                        } else {
                                            vec![seen_step("a")]
                                        },
                                    }],
                                    vec![seen_step("sib")],
                                ],
                            },
                            if extra {
                                seen_step("finish")
                            } else {
                                Op::Throw("pause v0".to_owned())
                            },
                        ],
                        on_end: None,
                    },
                )]),
            };
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "a".to_owned()));
            initial_gates.insert((0, "b".to_owned()));
            initial_gates.insert((0, "sib".to_owned()));
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "a".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "sib".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 }, // Held
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 }, // parked in b holding reacquired pool
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "b".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 },
            ];
            Scenario {
                seed,
                suite: "restart_replay_equivalence",
                versions: vec![mk_v("v0", false), mk_v("v1", true)],
                runs: vec![RunPlan {
                    id: "r0".to_owned(),
                    role: "r0".to_owned(),
                    exec_rules: BTreeMap::new(),
                }],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::new(),
            }
        }
        // 2: Unawaited inner Pool + unawaited step.try + `onEnd` direct host call + Pool.
        2 => {
            let mut roles = BTreeMap::new();
            roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![
                        Op::Within {
                            pool: PoolId::P0,
                            mode: AwaitMode::Awaited,
                            record_clock_title: true,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![
                                Op::Within {
                                    pool: PoolId::P1,
                                    mode: AwaitMode::Unawaited { detached: false },
                                    record_clock_title: true,
                                    after_clock_title: false,
                                    catch_clock_title: false,
                                    body: vec![seen_step("inner_s")],
                                },
                                Op::Step {
                                    name: "try_s".to_owned(),
                                    kind: StepKind::StepTry,
                                    retry: None,
                                    mode: AwaitMode::Unawaited { detached: false },
                                    sets_seen: true,
                                    store_write: None,
                                    late_throw_on_marker: false,
                                },
                                seen_step("outer_s"),
                            ],
                        },
                        Op::AwaitHandle {
                            handle: PoolId::P1.name().to_owned(),
                            caught: false,
                            sets_seen: true,
                        },
                        Op::AwaitHandle {
                            handle: "try_s".to_owned(),
                            caught: false,
                            sets_seen: true,
                        },
                    ],
                    on_end: Some(vec![
                        Op::DirectExec {
                            tag: "oe_prep".to_owned(),
                            store_key: Some("eq/unawaited/oe".to_owned()),
                        },
                        Op::Within {
                            pool: PoolId::P2,
                            mode: AwaitMode::Awaited,
                            record_clock_title: true,
                            after_clock_title: false,
                            catch_clock_title: false,
                            body: vec![seen_step("oe_step")],
                        },
                    ]),
                },
            );
            let mut r0_rules = BTreeMap::new();
            r0_rules.insert("try_s".to_owned(), fail_epoch0());
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "inner_s".to_owned()));
            initial_gates.insert((0, "outer_s".to_owned()));
            initial_gates.insert((0, "oe_step".to_owned()));
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "outer_s".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 }, // outer settled, inner still held behind inner_s!
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "inner_s".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 }, // enters onEnd, parked in oe_step holding P2
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "oe_step".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 },
            ];
            Scenario {
                seed,
                suite: "restart_replay_equivalence",
                versions: vec![WorkflowVersion {
                    tag: "v0".to_owned(),
                    concurrency: Some(1),
                    resume_after_secs: vec![],
                    roles,
                }],
                runs: vec![RunPlan {
                    id: "r0".to_owned(),
                    role: "r0".to_owned(),
                    exec_rules: r0_rules,
                }],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::new(),
            }
        }
        // 3: Cancel + stop/skip + sleep + Pool contention across 2 Runs.
        _ => {
            let use_cancel = rng.chance(1, 2);
            let mut roles = BTreeMap::new();
            roles.insert(
                "r0".to_owned(),
                RoleProgram {
                    body: vec![Op::Within {
                        pool: PoolId::P0,
                        mode: AwaitMode::Awaited,
                        record_clock_title: true,
                        after_clock_title: false,
                        catch_clock_title: false,
                        body: vec![
                            seen_step("s0"),
                            if use_cancel {
                                Op::Sleep {
                                    name: "nap".to_owned(),
                                    duration_secs: 60,
                                    mode: AwaitMode::Awaited,
                                }
                            } else {
                                Op::EndBody {
                                    kind: StopKind::Stop,
                                    reason: "early stop".to_owned(),
                                }
                            },
                        ],
                    }],
                    on_end: Some(vec![
                        Op::DirectExec {
                            tag: "oe_after".to_owned(),
                            store_key: Some("eq/cancel/oe".to_owned()),
                        },
                        seen_step("oe_s"),
                    ]),
                },
            );
            roles.insert("r1".to_owned(), pool_waiter_role(PoolId::P0));
            let mut initial_gates = BTreeSet::new();
            initial_gates.insert((0, "s0".to_owned()));
            initial_gates.insert((0, "oe_s".to_owned()));
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::ReleaseExec {
                    run: 0,
                    tag: "s0".to_owned(),
                },
                ScheduleOp::PollRun { run: 0 },
            ];
            if use_cancel {
                ops.push(ScheduleOp::Cancel {
                    run: 0,
                    reason: "cancel during sleep".to_owned(),
                });
                ops.push(ScheduleOp::PollAll { reverse: false });
            }
            ops.push(ScheduleOp::ReleaseExec {
                run: 0,
                tag: "oe_s".to_owned(),
            });
            ops.push(ScheduleOp::PollAll { reverse: false });
            Scenario {
                seed,
                suite: "restart_replay_equivalence",
                versions: vec![WorkflowVersion {
                    tag: "v0".to_owned(),
                    concurrency: Some(2),
                    resume_after_secs: vec![],
                    roles,
                }],
                runs: vec![
                    RunPlan {
                        id: "r0".to_owned(),
                        role: "r0".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                    RunPlan {
                        id: "r1".to_owned(),
                        role: "r1".to_owned(),
                        exec_rules: BTreeMap::new(),
                    },
                ],
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
                bug_classes: BTreeSet::new(),
            }
        }
    }
}

fn suite_all_prefix_equivalence() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0006);
    (0..16)
        .map(|i| gen_all_prefix_equivalence_scenario(rng.derive(), i))
        .collect()
}

// ---------------------------------------------------------------------------
// Integration Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn nested_pools_and_retries_schedules() {
    let mut cache = BTreeMap::new();
    let mut total = Coverage::default();
    let scenarios = suite_nested_pools_and_retries_part(0x8750_0001, 16);
    for scenario in &scenarios {
        let report = play_or_panic(scenario, &mut cache, EquivalenceMode::Sampled).await;
        total.merge(&report.coverage);
    }

    assert_eq!(total.scenarios_played, scenarios.len());
    assert!(
        total.scenarios_played > total.scenarios_skipped,
        "played must exceed skipped"
    );
    assert!(total.nested_pools > 0, "expected nested Pool holding");
    assert!(total.pool_limit_1 > 0, "expected limit:1 Pool contention");
    assert!(total.pool_limit_2 > 0, "expected limit:2 Pool contention");
    assert!(
        total.concurrency_cap_contention > 0,
        "expected concurrency cap contention"
    );
    assert!(
        total.step_retry_backoff > 0,
        "expected Step-level retry/backoff execution"
    );
    assert!(
        total.run_pause_resume > 0,
        "expected Run-level pause/resume execution"
    );
    assert!(total.sleep_waits > 0, "expected durable sleep waits");
    assert!(
        total.on_end_direct_host_call > 0,
        "expected onEnd direct host calls"
    );
    assert!(total.restarts > 0, "expected crash/restarts");
    assert!(
        total.restart_equivalence_cuts > 0,
        "expected restart/replay equivalence cuts"
    );
    assert!(
        total.uninterrupted_vs_restarted_checks > 0,
        "expected uninterrupted vs restarted snapshot checks"
    );
}

#[tokio::test]
async fn nested_pools_high_contention_schedules() {
    let mut cache = BTreeMap::new();
    let mut total = Coverage::default();
    let scenarios = suite_nested_pools_and_retries_part(0x8750_0011, 16);
    for scenario in &scenarios {
        let report = play_or_panic(scenario, &mut cache, EquivalenceMode::Sampled).await;
        total.merge(&report.coverage);
    }

    assert_eq!(total.scenarios_played, scenarios.len());
    assert!(total.nested_pools > 0, "expected nested Pool holding");
    assert!(total.pool_limit_1 > 0, "expected limit:1 Pool contention");
    assert!(total.pool_limit_2 > 0, "expected limit:2 Pool contention");
    assert!(total.cancellations > 0, "expected cancellations");
    assert!(
        total.uninterrupted_vs_restarted_checks > 0,
        "expected uninterrupted vs restarted snapshot checks"
    );
}

#[tokio::test]
async fn unawaited_handles_and_reacquisition_schedules() {
    let mut cache = BTreeMap::new();
    let mut total = Coverage::default();
    let scenarios = suite_unawaited_and_reacquisition();
    for scenario in &scenarios {
        let report = play_or_panic(scenario, &mut cache, EquivalenceMode::Sampled).await;
        total.merge(&report.coverage);
    }

    assert_eq!(total.scenarios_played, scenarios.len());
    for bc in [
        BugClass::B4R21EndedReplayingPool,
        BugClass::R41UnawaitedHeldInnerPoolRestart,
        BugClass::R51RetriedUnawaitedAndCancelReacquire,
        BugClass::R61ReacquireEnclosingOuterFirst,
    ] {
        assert!(
            total.bug_classes.get(&bc).copied().unwrap_or(0) > 0,
            "bug class {bc:?} was not witnessed at runtime"
        );
    }
    assert!(
        total.restart_equivalence_cuts > 0,
        "expected restart/replay equivalence cuts"
    );
}

#[tokio::test]
async fn upgrade_and_concurrency_transition_schedules() {
    let mut cache = BTreeMap::new();
    let mut total = Coverage::default();
    let scenarios = suite_upgrade_and_concurrency();
    for scenario in &scenarios {
        let report = play_or_panic(scenario, &mut cache, EquivalenceMode::Sampled).await;
        total.merge(&report.coverage);
    }

    assert_eq!(total.scenarios_played, scenarios.len());
    for bc in [
        BugClass::B4R21DroppedHeldPoolAfterCrash,
        BugClass::B4R21UncappedToConcurrencyUpgrade,
        BugClass::R62ReacquiringPoolReplayOrder,
    ] {
        assert!(
            total.bug_classes.get(&bc).copied().unwrap_or(0) > 0,
            "bug class {bc:?} was not witnessed at runtime"
        );
    }
    assert!(total.upgrades > 0, "expected workflow upgrades");
    assert!(
        total.restart_equivalence_cuts > 0,
        "expected restart/replay equivalence cuts"
    );
}

#[tokio::test]
async fn on_end_direct_host_call_schedules() {
    let mut cache = BTreeMap::new();
    let mut total = Coverage::default();
    let scenarios = suite_on_end_direct_host_calls();
    for scenario in &scenarios {
        let report = play_or_panic(scenario, &mut cache, EquivalenceMode::Sampled).await;
        total.merge(&report.coverage);
    }

    assert_eq!(total.scenarios_played, scenarios.len());
    assert!(
        total
            .bug_classes
            .get(&BugClass::R31OnEndDirectHostCallHeldPool)
            .copied()
            .unwrap_or(0)
            > 0,
        "R3-1 was not witnessed at runtime"
    );
    assert!(
        total.on_end_direct_host_call > 0,
        "expected onEnd direct host calls"
    );
    assert!(
        total.restart_equivalence_cuts > 0,
        "expected restart/replay equivalence cuts"
    );
}

#[tokio::test]
async fn nested_retried_pool_order_schedules() {
    let mut cache = BTreeMap::new();
    let mut total = Coverage::default();
    let scenarios = suite_nested_retried_pool_order();
    for scenario in &scenarios {
        let report = play_or_panic(scenario, &mut cache, EquivalenceMode::Sampled).await;
        total.merge(&report.coverage);
    }

    assert_eq!(total.scenarios_played, scenarios.len());
    for bc in [
        BugClass::R23NestedPostHigherOrderRetriedPool,
        BugClass::R62ReacquiringPoolReplayOrder,
    ] {
        assert!(
            total.bug_classes.get(&bc).copied().unwrap_or(0) > 0,
            "bug class {bc:?} was not witnessed at runtime"
        );
    }
    assert!(
        total.restart_equivalence_cuts > 0,
        "expected restart/replay equivalence cuts"
    );
    assert!(
        total.uninterrupted_vs_restarted_checks >= 16,
        "expected uninterrupted vs restarted verification on R2-3/R6-2 schedules, got {}",
        total.uninterrupted_vs_restarted_checks
    );
}

#[tokio::test]
async fn restart_replay_equivalence_all_prefixes() {
    let mut cache = BTreeMap::new();
    let mut total = Coverage::default();
    let scenarios = suite_all_prefix_equivalence();
    for scenario in &scenarios {
        let report = play_or_panic(scenario, &mut cache, EquivalenceMode::AllPrefixes).await;
        total.merge(&report.coverage);
    }

    assert_eq!(total.scenarios_played, scenarios.len());
    assert!(
        total.restart_equivalence_cuts >= 60,
        "expected thorough all-prefix restart equivalence coverage, got {}",
        total.restart_equivalence_cuts
    );
}

/// Verifies that the generated schedule suites collectively cover every PR #857 bug class and
/// every required workflow/schedule primitive, mirroring `agy_orders.rs`'s coverage checks.
#[test]
fn suites_cover_all_pr857_bug_classes_and_primitives() {
    let mut cov = Coverage::default();
    let suites: [Vec<Scenario>; 7] = [
        suite_nested_pools_and_retries_part(0x8750_0001, 16),
        suite_nested_pools_and_retries_part(0x8750_0011, 16),
        suite_unawaited_and_reacquisition(),
        suite_upgrade_and_concurrency(),
        suite_on_end_direct_host_calls(),
        suite_nested_retried_pool_order(),
        suite_all_prefix_equivalence(),
    ];
    for suite in &suites {
        cov.scenarios_played += suite.len();
        for scenario in suite {
            scenario.scan_grammar(&mut cov);
        }
    }

    assert!(
        cov.scenarios_played > cov.scenarios_skipped,
        "generated suites must play more scenarios than skipped"
    );
    for bc in BugClass::ALL {
        assert!(
            cov.bug_classes.get(&bc).copied().unwrap_or(0) > 0,
            "PR #857 bug class {bc:?} is missing from the generated grammar"
        );
    }
    assert!(cov.nested_pools > 0, "missing nested within Pools");
    assert!(cov.pool_limit_1_grammar > 0, "missing limit:1 Pools");
    assert!(cov.pool_limit_2_grammar > 0, "missing limit:2 Pools");
    assert!(cov.awaited_within > 0, "missing awaited within");
    assert!(cov.unawaited_within > 0, "missing unawaited within");
    assert!(cov.awaited_step > 0, "missing awaited step");
    assert!(cov.unawaited_step > 0, "missing unawaited step");
    assert!(cov.step_try > 0, "missing step.try");
    assert!(cov.unawaited_step_try > 0, "missing unawaited step.try");
    assert!(cov.sleep_grammar > 0, "missing sleep");
    assert!(cov.on_end_direct_host_call > 0, "missing onEnd direct exec");
    assert!(cov.restarts > 0, "missing restarts");
    assert!(cov.upgrades > 0, "missing upgrades");
    assert!(cov.cancellations > 0, "missing cancellations");
    assert!(cov.stops_or_skips > 0, "missing stop/skip");
}

#[tokio::test]
async fn every_known_defect_reproduces_a_failure() {
    let mut cache = BTreeMap::new();
    for defect in KnownDefect::ALL {
        match defect {
            KnownDefect::CancelReleasesHeldPoolBeforeStop => {
                // r0 holds P0 (limit: 1) with an in-flight exec; r1 queues on P0; r0 is cancelled,
                // and r1 is polled BEFORE r0's live Drive observes the interrupt and drops its exec.
                let mut roles = BTreeMap::new();
                for role in ["r0", "r1"] {
                    roles.insert(
                        role.to_owned(),
                        RoleProgram {
                            body: vec![Op::Within {
                                pool: PoolId::P0,
                                mode: AwaitMode::Awaited,
                                record_clock_title: false,
                                after_clock_title: false,
                                catch_clock_title: false,
                                body: vec![seen_step("work")],
                            }],
                            on_end: None,
                        },
                    );
                }
                let scenario = Scenario {
                    seed: 0x8750_dead,
                    suite: "known_defect_repro",
                    versions: vec![WorkflowVersion {
                        tag: "v0".to_owned(),
                        concurrency: None,
                        resume_after_secs: vec![],
                        roles,
                    }],
                    runs: vec![
                        RunPlan {
                            id: "r0".to_owned(),
                            role: "r0".to_owned(),
                            exec_rules: BTreeMap::new(),
                        },
                        RunPlan {
                            id: "r1".to_owned(),
                            role: "r1".to_owned(),
                            exec_rules: BTreeMap::new(),
                        },
                    ],
                    initial_gates: BTreeSet::from([(0, "work".to_owned())]),
                    ops: vec![
                        ScheduleOp::StartRun { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::StartRun { run: 1 },
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::Cancel {
                            run: 0,
                            reason: "cancel holder".to_owned(),
                        },
                        // Poll waiter r1 before cancelled holder r0 drops its in-flight exec!
                        ScheduleOp::PollRun { run: 1 },
                    ],
                    allow_held_end: false,
                    compare_without_restarts: false,
                    bug_classes: BTreeSet::new(),
                };
                let err = run_and_verify(&scenario, &mut cache, EquivalenceMode::Sampled)
                    .await
                    .expect_err(
                        "KnownDefect::CancelReleasesHeldPoolBeforeStop no longer reproduces; remove the carve-out",
                    );
                assert!(
                    err.contains("concurrent live execs in awaited Pool 'p0'"),
                    "unexpected failure for {defect:?}: {err}"
                );
            }
        }
    }
}

#[test]
fn minimizer_shrinks_failing_schedule_and_formats_seed() {
    let items: Vec<usize> = (0..12).collect();
    let minimized = minimize_vec(&items, |slice| slice.contains(&3) && slice.contains(&9));
    assert_eq!(minimized, vec![3, 9]);

    let scenario = gen_nested_pools_and_retries_scenario(0xdead_beef);
    let text = scenario.format_readable();
    assert!(text.contains("0x00000000deadbeef"), "{text}");
    assert!(text.contains("ops ("), "{text}");
}
