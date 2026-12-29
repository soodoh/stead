//! Deterministic, fixed-seed generated schedules driving [`Engine`] over [`MemoryHost`] across
//! nested `within` Pools, awaited and unawaited `within`/`step`/`step.try`, retries, `sleep`,
//! `onEnd` direct host calls, workflow `concurrency` caps, pause/resume/cancel, crash/restarts,
//! and workflow upgrades.
//!
//! Every generated schedule is checked against four engine-wide invariants:
//!
//! 1. **Pool and concurrency capacity**: held Pool places and workflow concurrency slots never
//!    exceed their limit at any poll boundary, and live `exec()` calls inside active awaited
//!    `within` Pools or concurrency-capped workflows always hold their journaled place/slot
//!    without violating mutual exclusion.
//! 2. **Deadlock freedom**: every finite generated workload settles cleanly without stalling in
//!    an AB-BA or reacquisition deadlock.
//! 3. **Zero slot leaks**: dropped held Pools are released before unrelated waits, and once all
//!    Runs settle, Pool places, concurrency places, and call timers return to zero.
//! 4. **Restart/replay equivalence**: crashing and restarting the Engine at arbitrary journal
//!    prefixes (both explicit schedule boundaries and drain steps) produces the same settled
//!    outcomes and canonical journal state as running uninterrupted.
//!
//! On failure, [`minimize_scenario`] delta-shrinks the schedule while preserving the
//! [`ViolationKind`] and prints the failing seed, violation, and minimized readable schedule.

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

use serde::{Deserialize, Serialize};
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
// Pool Hierarchy, Workflow AST, and Compact Builders
// ---------------------------------------------------------------------------

/// Named Pools in canonical lock-order hierarchy (`P0 < P1 < P2 < P3`) so random awaited nested
/// compositions are deadlock-free unless the engine introduces a bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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
    /// Stored in `h_<handle>` and awaited later via [`Op::AwaitHandle`], or detached (`void`).
    Unawaited {
        detached: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetrySpec {
    times: u32,
    backoff_secs: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ClockHooks {
    on_enter: bool,
    on_exit: bool,
    on_catch: bool,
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
    },
    Within {
        pool: PoolId,
        mode: AwaitMode,
        clock: ClockHooks,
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
    SetTitle(String),
    SetTags(Vec<String>),
    SetSubject(String),
    Throw(String),
    ThrowIfFlagUnset {
        flag_step: String,
        message: String,
    },
    EndBody {
        kind: StopKind,
        reason: String,
    },
}

// Compact AST builders to keep generators readable and free of repetitive struct literals.

fn step_op(name: impl Into<String>) -> Op {
    Op::Step {
        name: name.into(),
        kind: StepKind::Step,
        retry: None,
        mode: AwaitMode::Awaited,
        sets_seen: false,
        store_write: None,
        late_throw_on_marker: false,
    }
}

fn seen_step(name: impl Into<String>) -> Op {
    Op::Step {
        name: name.into(),
        kind: StepKind::Step,
        retry: None,
        mode: AwaitMode::Awaited,
        sets_seen: true,
        store_write: None,
        late_throw_on_marker: false,
    }
}

fn caught_step(name: impl Into<String>, sets_seen: bool) -> Op {
    Op::Step {
        name: name.into(),
        kind: StepKind::Step,
        retry: None,
        mode: AwaitMode::Caught,
        sets_seen,
        store_write: None,
        late_throw_on_marker: false,
    }
}

fn unawaited_step(name: impl Into<String>, kind: StepKind, detached: bool) -> Op {
    Op::Step {
        name: name.into(),
        kind,
        retry: None,
        mode: AwaitMode::Unawaited { detached },
        sets_seen: !detached,
        store_write: None,
        late_throw_on_marker: false,
    }
}

fn sleep_op(name: impl Into<String>, duration_secs: u32) -> Op {
    Op::Sleep {
        name: name.into(),
        duration_secs,
    }
}

fn within_op(pool: PoolId, body: Vec<Op>) -> Op {
    Op::Within {
        pool,
        mode: AwaitMode::Awaited,
        clock: ClockHooks::default(),
        body,
    }
}

fn within_clock(pool: PoolId, clock: ClockHooks, body: Vec<Op>) -> Op {
    Op::Within {
        pool,
        mode: AwaitMode::Awaited,
        clock,
        body,
    }
}

fn within_unawaited(pool: PoolId, on_enter_clock: bool, body: Vec<Op>) -> Op {
    Op::Within {
        pool,
        mode: AwaitMode::Unawaited { detached: false },
        clock: ClockHooks {
            on_enter: on_enter_clock,
            ..ClockHooks::default()
        },
        body,
    }
}

fn within_caught(pool: PoolId, clock: ClockHooks, body: Vec<Op>) -> Op {
    Op::Within {
        pool,
        mode: AwaitMode::Caught,
        clock,
        body,
    }
}

fn await_h(handle: impl Into<String>) -> Op {
    Op::AwaitHandle {
        handle: handle.into(),
        caught: false,
        sets_seen: true,
    }
}

fn direct_exec(tag: impl Into<String>, store_key: Option<String>) -> Op {
    Op::DirectExec {
        tag: tag.into(),
        store_key,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoleProgram {
    body: Vec<Op>,
    on_end: Option<Vec<Op>>,
}

impl RoleProgram {
    fn body_only(body: Vec<Op>) -> Self {
        Self { body, on_end: None }
    }

    fn on_end_only(on_end: Vec<Op>) -> Self {
        Self {
            body: Vec::new(),
            on_end: Some(on_end),
        }
    }

    fn placed(in_on_end: bool, ops: Vec<Op>) -> Self {
        if in_on_end {
            Self::on_end_only(ops)
        } else {
            Self::body_only(ops)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkflowVersion {
    tag: String,
    concurrency: Option<u32>,
    resume_after_secs: Vec<u32>,
    roles: BTreeMap<String, RoleProgram>,
}

impl WorkflowVersion {
    fn new(
        tag: impl Into<String>,
        concurrency: Option<u32>,
        resume_after_secs: Vec<u32>,
        roles: impl IntoIterator<Item = (String, RoleProgram)>,
    ) -> Self {
        Self {
            tag: tag.into(),
            concurrency,
            resume_after_secs,
            roles: roles.into_iter().collect(),
        }
    }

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
                emit_role_fn(&mut on_end_body, ops, &self.tag, ExecPhase::OnEnd, 6);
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
            emit_role_fn(&mut out, &prog.body, &self.tag, ExecPhase::Body, 4);
            out.push_str("  }\n");
        }
        out.push_str("  return \"none\";\n");
        out.push_str("});\n");
        out
    }
}

// Structured metadata passed from generated TypeScript into `script_exec` via JSON,
// avoiding positional string marshalling.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ExecKind {
    Step,
    Direct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ExecPhase {
    Body,
    OnEnd,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExecMeta {
    tag: String,
    awaited_pools: Vec<PoolId>,
    kind: ExecKind,
    version_tag: String,
    phase: ExecPhase,
}

fn collect_handles_and_late(ops: &[Op], handles: &mut BTreeSet<String>, has_late_gate: &mut bool) {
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
            Op::Within {
                pool, mode, body, ..
            } => {
                if matches!(mode, AwaitMode::Unawaited { detached: false }) {
                    handles.insert(pool.name().to_owned());
                }
                collect_handles_and_late(body, handles, has_late_gate);
            }
            Op::Parallel { branches } => {
                for branch in branches {
                    collect_handles_and_late(branch, handles, has_late_gate);
                }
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

fn emit_role_fn(out: &mut String, ops: &[Op], version_tag: &str, phase: ExecPhase, indent: usize) {
    let pad = " ".repeat(indent);
    let mut handles = BTreeSet::new();
    let mut has_late_gate = false;
    collect_handles_and_late(ops, &mut handles, &mut has_late_gate);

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
        within_frames: Vec::new(),
    };
    for op in ops {
        emit_op(out, op, &ctx, indent);
    }
    if has_late_gate {
        let _ = writeln!(out, "{pad}releaseLate();");
        let _ = writeln!(out, "{pad}await null;");
    }
    if phase == ExecPhase::Body {
        let _ = writeln!(
            out,
            "{pad}return `${{role}}:${{seen}}:${{trace.join(\",\")}}`;"
        );
    }
}

#[derive(Clone)]
struct WithinFrame {
    pool: PoolId,
    /// Unawaited handle names awaited anywhere inside this `within` block's body.
    awaited_handles: BTreeSet<String>,
}

#[derive(Clone)]
struct EmitCtx<'a> {
    version_tag: &'a str,
    phase: ExecPhase,
    /// Lexically enclosing `within` frames (outer -> inner) that genuinely await the current op.
    within_frames: Vec<WithinFrame>,
}

impl EmitCtx<'_> {
    fn retained_frames_for(&self, mode: AwaitMode, handle: &str) -> Vec<WithinFrame> {
        match mode {
            AwaitMode::Awaited | AwaitMode::Caught => self.within_frames.clone(),
            AwaitMode::Unawaited { detached: true } => Vec::new(),
            AwaitMode::Unawaited { detached: false } => self
                .within_frames
                .iter()
                .rposition(|f| f.awaited_handles.contains(handle))
                .map_or_else(Vec::new, |idx| self.within_frames[..=idx].to_vec()),
        }
    }

    fn awaited_pools_for(&self, mode: AwaitMode, handle: &str) -> Vec<PoolId> {
        self.retained_frames_for(mode, handle)
            .into_iter()
            .map(|f| f.pool)
            .collect()
    }

    fn all_awaited_pools(&self) -> Vec<PoolId> {
        self.within_frames.iter().map(|f| f.pool).collect()
    }

    fn exec_meta_json(&self, tag: &str, kind: ExecKind, awaited_pools: Vec<PoolId>) -> String {
        let meta = ExecMeta {
            tag: tag.to_owned(),
            awaited_pools,
            kind,
            version_tag: self.version_tag.to_owned(),
            phase: self.phase,
        };
        serde_json::to_string(&meta).unwrap()
    }
}

fn sanitize_ident(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn emit_await_mode(out: &mut String, pad: &str, mode: AwaitMode, handle: &str, expr: &str) {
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
            let ident = sanitize_ident(handle);
            let _ = writeln!(out, "{pad}h_{ident} = {expr};");
        }
    }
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
            let awaited_pools = ctx.awaited_pools_for(*mode, name);
            let meta_json = ctx.exec_meta_json(name, ExecKind::Step, awaited_pools);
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
            let mut body = String::new();
            if let Some((key, val)) = store_write {
                let _ = write!(
                    body,
                    "await store.entry({key:?}, s.string()).set({val:?}); "
                );
            }
            let _ = write!(
                body,
                "const res = await exec(\"op\", [String(runIdx), {meta_json:?}]); "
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
            let set_seen = if *sets_seen { "seen = v; " } else { "" };
            let wrapped = match kind {
                StepKind::Step => format!(
                    "{call_expr}.then((v: string) => {{ okSteps.add({name:?}); {set_seen}trace.push(v); return v; }})"
                ),
                StepKind::StepTry => format!(
                    "{call_expr}.then((r: any) => {{ if (r.outcome === \"done\") okSteps.add({name:?}); const v = r.outcome === \"done\" ? r.value : `try-err:${{r.reason}}`; {set_seen}trace.push(v); return v; }})"
                ),
            };
            emit_await_mode(out, &pad, *mode, name, &wrapped);
        }
        Op::Sleep {
            name,
            duration_secs,
        } => {
            let expr = format!("sleep({name:?}, \"{duration_secs} seconds\")");
            emit_await_mode(out, &pad, AwaitMode::Awaited, name, &expr);
        }
        Op::Within {
            pool,
            mode,
            clock,
            body,
        } => {
            let pname = pool.name();
            let limit = pool.limit();
            let mut inner_awaited_handles = BTreeSet::new();
            handles_awaited_in(body, &mut inner_awaited_handles);
            let mut inner_frames = ctx.retained_frames_for(*mode, pname);
            inner_frames.push(WithinFrame {
                pool: *pool,
                awaited_handles: inner_awaited_handles,
            });
            let inner_ctx = EmitCtx {
                version_tag: ctx.version_tag,
                phase: ctx.phase,
                within_frames: inner_frames,
            };

            let mut inner_code = String::new();
            let inner_pad = " ".repeat(indent + 2);
            if clock.on_enter {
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
            if matches!(mode, AwaitMode::Caught) && clock.on_catch {
                let _ = writeln!(out, "{pad}try {{");
                let _ = writeln!(out, "{pad}  await {call};");
                let _ = writeln!(out, "{pad}}} catch {{");
                let _ = writeln!(
                    out,
                    "{pad}  await title(`catch:${{Date.now()}}:{pname}:${{seen}}`);"
                );
                let _ = writeln!(out, "{pad}}}");
            } else {
                emit_await_mode(out, &pad, *mode, pname, &call);
            }
            if clock.on_exit {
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
            let meta_json = ctx.exec_meta_json(tag, ExecKind::Direct, ctx.all_awaited_pools());
            let _ = writeln!(
                out,
                "{pad}await exec(\"op\", [String(runIdx), {meta_json:?}]);"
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
        Op::SetTitle(label) => {
            let _ = writeln!(
                out,
                "{pad}await title(`{label}:${{Date.now()}}:${{seen}}`);"
            );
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
// Schedule Model, Known Defects, Domain Features, and Typed Violations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GateKey {
    run: usize,
    tag: String,
}

impl GateKey {
    fn new(run: usize, tag: impl Into<String>) -> Self {
        Self {
            run,
            tag: tag.into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ExecRule {
    /// Fail whenever `resume_epoch[run]` is in this set (for Run-level pause/resume retries).
    fail_epochs: BTreeSet<u32>,
    /// Fail while journaled `call.retrying.failed < fail_step_attempts_below` (Step-level retry).
    fail_step_attempts_below: u32,
    /// If true and `resume_epoch == 0`, return `"late"` in stdout so `late_throw_on_marker` fires.
    emit_late_on_epoch0: bool,
}

fn fail_epoch(epoch: u32) -> ExecRule {
    let mut r = ExecRule::default();
    r.fail_epochs.insert(epoch);
    r
}

fn fail_step_attempts(below: u32) -> ExecRule {
    ExecRule {
        fail_step_attempts_below: below,
        ..ExecRule::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunPlan {
    id: String,
    role: String,
    exec_rules: BTreeMap<String, ExecRule>,
}

fn run_plans(
    count: usize,
    rules_by_run: impl IntoIterator<Item = (usize, BTreeMap<String, ExecRule>)>,
) -> Vec<RunPlan> {
    let mut rules: BTreeMap<usize, BTreeMap<String, ExecRule>> = rules_by_run.into_iter().collect();
    (0..count)
        .map(|i| RunPlan {
            id: format!("r{i}"),
            role: format!("r{i}"),
            exec_rules: rules.remove(&i).unwrap_or_default(),
        })
        .collect()
}

/// Engine state-machine features observed directly from journal and execution state (zero
/// self-declared scenario tags). Together these cover every bug class encountered during PR #857:
/// `B4`/`R2-1`, `R2-3`, `R3-1`, `R4-1`, `R5-1`, `R6-1`, and `R6-2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ObservedFeature {
    /// PR #857 B4/R2-1a: retrying a failed Step inside an already-settled `within` while a peer holds that Pool.
    EndedReplayingPoolRetry,
    /// PR #857 B4/R2-1b: releasing a dropped held Pool after crash/repin/upgrade while a peer waits and the Run stays `Waiting`.
    DroppedHeldPoolAfterCrash,
    /// PR #857 B4/R2-1c: upgrading an uncapped Pool holder to a `concurrency`-capped version with a contending peer.
    UncappedToConcurrencyUpgrade,
    /// PR #857 R2-3: nested or post-higher-order retried Pool preserving replay order across restart.
    NestedPostHigherOrderRetriedPool,
    /// PR #857 R3-1: restarted `onEnd` with an in-flight direct host call preserving a held Pool ahead of a waiter.
    OnEndDirectHostCallHeldPool,
    /// PR #888 R1: unchanged `Resume` replays an already-settled `onEnd` `within` Pool with an
    /// in-flight direct host call concurrently with higher-order recorded `Step`/`within` calls
    /// while preserving raw pre-`Resume` `settled_order`.
    OnEndSettledPoolDirectHostCallReplay,
    /// PR #888 R2-1: unchanged `Resume` replays an already-settled `onEnd` `within` Pool with an
    /// in-flight direct host call while deferring an enclosed retry (inside a second ended
    /// settled `onEnd` Pool), an unsettled `Pool` (`entered_order: None`), an elapsed `Sleep`, or
    /// a retried `Step`.
    OnEndSettledPoolDefersLiveAndRetriedCalls,
    /// PR #857 R4-1: restarting with an unawaited held inner Pool inside an already-settled outer Pool held by a peer.
    UnawaitedHeldInnerPoolRestart,
    /// PR #857 R5-1a: resuming an unawaited retried/unsettled `within`/`step`/`step.try` inside an
    /// enclosing Pool while skipping an already-settled `outer` Pool held by a peer.
    RetriedUnawaitedHandle,
    /// PR #857 R5-1b: queued reacquisition (`!held`) on a `Done` Pool cancelled on `PoolEnded`
    /// while a peer still holds that Pool.
    CancelledQueuedReacquire,
    /// PR #857 R6-1: `resume_latest` awaiting a previously unawaited retried inner Pool reacquires `outer` before `inner`.
    ReacquireEnclosingOuterFirst,
    /// PR #857 R6-2: reacquiring Pool surviving crash while held or re-settling at updated order/outcome beside settled siblings.
    ReacquiringPoolReplayOrder,
}

impl ObservedFeature {
    const ALL: [Self; 12] = [
        Self::EndedReplayingPoolRetry,
        Self::DroppedHeldPoolAfterCrash,
        Self::UncappedToConcurrencyUpgrade,
        Self::NestedPostHigherOrderRetriedPool,
        Self::OnEndDirectHostCallHeldPool,
        Self::OnEndSettledPoolDirectHostCallReplay,
        Self::OnEndSettledPoolDefersLiveAndRetriedCalls,
        Self::UnawaitedHeldInnerPoolRestart,
        Self::RetriedUnawaitedHandle,
        Self::CancelledQueuedReacquire,
        Self::ReacquireEnclosingOuterFirst,
        Self::ReacquiringPoolReplayOrder,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViolationKind {
    Capacity,
    Deadlock,
    Leak,
    RestartEquivalence,
    EngineError,
}

#[derive(Debug, Clone)]
struct Violation {
    kind: ViolationKind,
    message: String,
}

impl Violation {
    fn new(kind: ViolationKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScheduleOp {
    DeployVersion { version: usize },
    StartRun { run: usize },
    PollRun { run: usize },
    PollAll { reverse: bool },
    GateExec(GateKey),
    ReleaseExec(GateKey),
    Advance { secs: u64 },
    AdvanceNextTimer,
    Restart { reverse_reattach: bool },
    Upgrade { run: usize },
    RepinAfterCrash { run: usize, version: usize },
    Resume { run: usize },
    ResumeLatest { run: usize },
    Cancel { run: usize, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Scenario {
    seed: u64,
    suite: &'static str,
    versions: Vec<WorkflowVersion>,
    runs: Vec<RunPlan>,
    initial_gates: BTreeSet<GateKey>,
    ops: Vec<ScheduleOp>,
    allow_held_end: bool,
    /// Whether stripping explicit `ScheduleOp::Restart` ops produces a valid uninterrupted baseline
    /// that must match the restarted run's canonical [`JournalSnapshot`].
    compare_without_restarts: bool,
}

impl Scenario {
    fn format_readable(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "seed: {:#018x} (suite: {})", self.seed, self.suite);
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

    fn scan_grammar(&self, cov: &mut GrammarCoverage) {
        cov.scenarios += 1;
        for v in &self.versions {
            if v.concurrency.is_some() {
                cov.concurrency_versions += 1;
            }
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
    }
}

#[derive(Debug, Default)]
struct GrammarCoverage {
    scenarios: usize,
    nested_pools: usize,
    pool_limit_1: usize,
    pool_limit_2: usize,
    awaited_within: usize,
    unawaited_within: usize,
    awaited_step: usize,
    unawaited_step: usize,
    step_try: usize,
    unawaited_step_try: usize,
    sleep: usize,
    on_end_direct_exec: usize,
    concurrency_versions: usize,
    restarts: usize,
    upgrades: usize,
    cancellations: usize,
    stops_or_skips: usize,
}

fn scan_ops(ops: &[Op], pool_depth: usize, cov: &mut GrammarCoverage) {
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
                    cov.pool_limit_1 += 1;
                } else {
                    cov.pool_limit_2 += 1;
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
            Op::DirectExec { .. } => cov.on_end_direct_exec += 1,
            Op::Sleep { .. } => cov.sleep += 1,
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
                // Dense-rank compress `entered_order` and `settled_order` within each Run:
                // `Loaded::begin` recomputes `next_order = max_order(calls) + 1`, so crashing while
                // a highest-order `Failed { retry: true }` call is in flight (`settled: None`)
                // compresses unused numeric gaps (e.g. `0, 1, 3` -> `0, 1, 2`) without changing any
                // relative causal order. Rank compression catches every relative-order divergence
                // (R2-3, R6-2) while ignoring harmless dead-gap compression.
                let mut distinct_orders = BTreeSet::new();
                for call in calls.values() {
                    if let Some(o) = call.entered_order {
                        distinct_orders.insert(o);
                    }
                    if let Some(o) = call.settled_order {
                        distinct_orders.insert(o);
                    }
                }
                let rank_map: BTreeMap<u64, u64> = distinct_orders
                    .into_iter()
                    .enumerate()
                    .map(|(rank, raw)| (raw, rank as u64))
                    .collect();
                for call in calls.values_mut() {
                    call.entered_order = call.entered_order.map(|o| rank_map[&o]);
                    call.settled_order = call.settled_order.map(|o| rank_map[&o]);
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
// Runtime-Witnessed Coverage (Observed Directly from Journal & Exec State)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct RuntimeCoverage {
    played: usize,
    nested_pools_held: usize,
    pool_limit_1_contended: usize,
    pool_limit_2_parallel_holders: usize,
    concurrency_contended: usize,
    step_retry_backoff: usize,
    run_pause_resume: usize,
    sleep_waits: usize,
    on_end_direct_exec: usize,
    cancellations: usize,
    stops_or_skips: usize,
    restarts: usize,
    upgrades: usize,
    restart_equivalence_cuts: usize,
    uninterrupted_vs_restarted: usize,
    features: BTreeMap<ObservedFeature, usize>,
}

impl RuntimeCoverage {
    fn record_feature(&mut self, feature: ObservedFeature) {
        *self.features.entry(feature).or_default() += 1;
    }

    fn merge(&mut self, other: &Self) {
        self.played += other.played;
        self.nested_pools_held += other.nested_pools_held;
        self.pool_limit_1_contended += other.pool_limit_1_contended;
        self.pool_limit_2_parallel_holders += other.pool_limit_2_parallel_holders;
        self.concurrency_contended += other.concurrency_contended;
        self.step_retry_backoff += other.step_retry_backoff;
        self.run_pause_resume += other.run_pause_resume;
        self.sleep_waits += other.sleep_waits;
        self.on_end_direct_exec += other.on_end_direct_exec;
        self.cancellations += other.cancellations;
        self.stops_or_skips += other.stops_or_skips;
        self.restarts += other.restarts;
        self.upgrades += other.upgrades;
        self.restart_equivalence_cuts += other.restart_equivalence_cuts;
        self.uninterrupted_vs_restarted += other.uninterrupted_vs_restarted;
        for (&f, &n) in &other.features {
            *self.features.entry(f).or_default() += n;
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
    gate: GateKey,
    waker: Option<Waker>,
}

struct ExecState {
    next_exec_id: u64,
    rules: Vec<BTreeMap<String, ExecRule>>,
    run_ids: Vec<RunId>,
    version_concurrency: BTreeMap<String, Option<u32>>,
    gated: BTreeSet<GateKey>,
    pending: BTreeMap<u64, PendingExec>,
    /// All active live execs: `exec_id -> (run_idx, call_tag)`.
    active_exec_runs: BTreeMap<u64, (usize, String)>,
    /// Active `onEnd` direct host calls (`step: None` / `open_top_level_host_calls` in
    /// `engine.rs:2228-2233`): `exec_id -> (run_idx, raw_enclosing_awaited_pools)`.
    active_on_end_direct_execs: BTreeMap<u64, (usize, Vec<PoolId>)>,
    /// `onEnd` non-direct `exec()` calls that launched while another `onEnd` direct host call
    /// inside an enclosing `within` Pool was already in flight for the same Run:
    /// `(run_idx, call_tag, enclosing_pools_of_active_direct_exec)`.
    execs_launched_during_on_end_direct: Vec<(usize, String, Vec<PoolId>)>,
    /// Active live execs per awaited Pool: `pool -> (exec_id -> run_idx)`.
    active_awaited_pool_execs: BTreeMap<PoolId, BTreeMap<u64, usize>>,
    /// Active live execs per concurrency-capped workflow: `exec_id -> (run_idx, cap)`.
    active_concurrency_execs: BTreeMap<u64, (usize, u32)>,
    resume_epoch: Vec<u32>,
    violation: Option<Violation>,
    saw_on_end_direct_exec: bool,
    saw_step_retry_attempt: bool,
    /// True after a `Restart` has occurred, so we can directly observe a post-restart in-flight
    /// `onEnd` direct host call holding a Pool ahead of a peer (R3-1).
    restarted_once: bool,
    observed_features: BTreeSet<ObservedFeature>,
}

struct LiveExecInfo<'a> {
    exec_id: u64,
    run_idx: usize,
    call_tag: String,
    is_top_level_on_end_direct: bool,
    enclosing_awaited_pools: &'a [PoolId],
    tracked_awaited_pools: &'a [PoolId],
    version_cap: Option<u32>,
    retrying_failed: u32,
    witness_r31: bool,
    ownership_err: Option<String>,
}

impl ExecState {
    fn begin_exec(
        &mut self,
        run_idx: usize,
        phase: ExecPhase,
        kind: ExecKind,
        version_tag: &str,
    ) -> (u64, RunId, Option<u32>, bool) {
        let exec_id = self.next_exec_id;
        self.next_exec_id += 1;
        if phase == ExecPhase::OnEnd && kind == ExecKind::Direct {
            self.saw_on_end_direct_exec = true;
        }
        let run_id = self.run_ids[run_idx].clone();
        let cap = self.version_concurrency.get(version_tag).copied().flatten();
        (exec_id, run_id, cap, self.restarted_once)
    }

    fn register_live_exec(&mut self, info: LiveExecInfo<'_>) {
        let LiveExecInfo {
            exec_id,
            run_idx,
            call_tag,
            is_top_level_on_end_direct,
            enclosing_awaited_pools,
            tracked_awaited_pools,
            version_cap,
            retrying_failed,
            witness_r31,
            ownership_err,
        } = info;
        if retrying_failed > 0 {
            self.saw_step_retry_attempt = true;
        }
        if witness_r31 {
            self.observed_features
                .insert(ObservedFeature::OnEndDirectHostCallHeldPool);
        }
        if let Some(err) = ownership_err
            && self.violation.is_none()
        {
            self.violation = Some(Violation::new(ViolationKind::Capacity, err));
        }
        self.active_exec_runs.insert(exec_id, (run_idx, call_tag));
        if is_top_level_on_end_direct {
            self.active_on_end_direct_execs
                .insert(exec_id, (run_idx, enclosing_awaited_pools.to_vec()));
        } else {
            let active_direct_pools: Vec<PoolId> = self
                .active_on_end_direct_execs
                .values()
                .filter(|(r, _)| *r == run_idx)
                .flat_map(|(_, pools)| pools.iter().copied())
                .collect();
            if !active_direct_pools.is_empty() {
                let tag = self.active_exec_runs[&exec_id].1.clone();
                self.execs_launched_during_on_end_direct
                    .push((run_idx, tag, active_direct_pools));
            }
        }
        for &pool in tracked_awaited_pools {
            let active = self.active_awaited_pool_execs.entry(pool).or_default();
            active.insert(exec_id, run_idx);
            let distinct_runs: BTreeSet<usize> = active.values().copied().collect();
            if distinct_runs.len() > pool.limit() as usize && self.violation.is_none() {
                self.violation = Some(Violation::new(
                    ViolationKind::Capacity,
                    format!(
                        "concurrent live execs in awaited Pool '{}' (limit {}) from runs {distinct_runs:?}",
                        pool.name(),
                        pool.limit()
                    ),
                ));
            }
        }
        if let Some(cap) = version_cap {
            self.active_concurrency_execs
                .insert(exec_id, (run_idx, cap));
            let distinct_runs: BTreeSet<usize> = self
                .active_concurrency_execs
                .values()
                .map(|&(r, _)| r)
                .collect();
            let max_cap = self
                .active_concurrency_execs
                .values()
                .map(|&(_, c)| c)
                .max()
                .unwrap_or(cap);
            if distinct_runs.len() > max_cap as usize && self.violation.is_none() {
                self.violation = Some(Violation::new(
                    ViolationKind::Capacity,
                    format!(
                        "concurrent live execs in concurrency-capped workflow (max cap {max_cap}) from runs {distinct_runs:?}"
                    ),
                ));
            }
        }
    }

    fn clear_live_on_restart(&mut self) {
        self.pending.clear();
        self.active_exec_runs.clear();
        self.active_on_end_direct_execs.clear();
        self.execs_launched_during_on_end_direct.clear();
        self.active_awaited_pool_execs.clear();
        self.active_concurrency_execs.clear();
        self.restarted_once = true;
    }
}

struct ActiveExecGuard {
    state: Rc<RefCell<ExecState>>,
    exec_id: u64,
    awaited_pools: Vec<PoolId>,
    has_concurrency: bool,
    is_top_level_on_end_direct: bool,
}

impl Drop for ActiveExecGuard {
    fn drop(&mut self) {
        let mut st = self.state.borrow_mut();
        st.pending.remove(&self.exec_id);
        st.active_exec_runs.remove(&self.exec_id);
        if self.is_top_level_on_end_direct {
            st.active_on_end_direct_execs.remove(&self.exec_id);
        }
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

/// Awaited control-flow prerequisites that must have completed before a given uncaught close
/// trigger is reached in a Role's sequential/nested AST.
#[derive(Debug, Default, Clone)]
struct ClosePrereqs {
    /// Lexically enclosing awaited `within` Pools that must already have been entered (and not
    /// currently waiting `!held` in `run_pool_places`).
    enclosing_pools: BTreeSet<String>,
    /// Lexically preceding awaited durable calls (`Step`, `StepTry`, `Sleep`, `Within`, or prior
    /// `AwaitHandle`) that must have settled (`Done` or `Failed { retry: false }`) and not still
    /// occupy a `PoolPlace`.
    calls: BTreeSet<String>,
    /// Lexically preceding `DirectExec` tags (including inside preceding awaited/caught `within`
    /// blocks) that must not currently be in flight.
    direct_execs: BTreeSet<String>,
}

/// Trigger condition for a call or statement that immediately closes a Role's body/onEnd
/// (`closed = true` in `engine.rs:966`), used to detect `closed = true && open_host_calls > 0`.
#[derive(Debug, Clone)]
enum UncaughtCloseTrigger {
    /// An uncaught `Op::Step` (`StepKind::Step`, `AwaitMode::Awaited`), `Op::Within`
    /// (`AwaitMode::Awaited`), or `Op::AwaitHandle` (`caught: false`, non-`StepTry`) outside
    /// `Caught`/`Unawaited` scopes.
    Call { name: String, prereqs: ClosePrereqs },
    /// An uncaught `Op::Throw` (outside `Caught`/`Unawaited`) or `Op::EndBody` (outside
    /// `Unawaited`), closing the body once all lexically preceding awaited ops have completed.
    Always { prereqs: ClosePrereqs },
    /// `Op::ThrowIfFlagUnset` outside `Caught`/`Unawaited`, closing the body once its preceding
    /// awaited ops have completed and `flag_step` did not settle `Done`.
    ThrowIfFlagUnset {
        flag_step: String,
        prereqs: ClosePrereqs,
    },
}

/// Precomputed AST metadata for one `(VersionHash, role, on_end)` program.
#[derive(Debug, Default)]
struct RoleAstInfo {
    /// Pools declared in this AST, used to detect leaked dropped Pools.
    pools: BTreeSet<PoolId>,
    /// Call names lexically inside each `within(pool)` body.
    pool_inner_calls: BTreeMap<PoolId, BTreeSet<String>>,
    /// Call names spawned with `AwaitMode::Unawaited` (or inside an unawaited `within`).
    unawaited_calls: BTreeSet<String>,
    /// Uncaught failure / early-end triggers that set `closed = true` while another host call may
    /// still be open.
    uncaught_closes: Vec<UncaughtCloseTrigger>,
    /// Steps with `late_throw_on_marker: true` that arm a non-durable in-memory JS microtask
    /// (`lateGate.then(() => throw)`) once settled with a `"late"` marker.
    late_throw_steps: BTreeSet<String>,
}

struct CompiledScenario {
    folders: Vec<LoadedFolder>,
    version_concurrency_by_hash: BTreeMap<VersionHash, Option<u32>>,
    /// Per-`(version, role, on_end)` precomputed AST metadata.
    role_ast: BTreeMap<(VersionHash, String, bool), RoleAstInfo>,
}

fn collect_call_names(ops: &[Op], out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            Op::Step { name, .. } | Op::Sleep { name, .. } => {
                out.insert(name.clone());
            }
            Op::Within { pool, body, .. } => {
                out.insert(pool.name().to_owned());
                collect_call_names(body, out);
            }
            Op::Parallel { branches } => {
                for branch in branches {
                    collect_call_names(branch, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_step_try_names(ops: &[Op], out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            Op::Step {
                name,
                kind: StepKind::StepTry,
                ..
            } => {
                out.insert(name.clone());
            }
            Op::Within { body, .. } => collect_step_try_names(body, out),
            Op::Parallel { branches } => {
                for branch in branches {
                    collect_step_try_names(branch, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_awaited_direct_exec_tags(ops: &[Op], out: &mut BTreeSet<String>) {
    for op in ops {
        match op {
            Op::DirectExec { tag, .. } => {
                out.insert(tag.clone());
            }
            Op::Within { mode, body, .. } => {
                if !matches!(mode, AwaitMode::Unawaited { .. }) {
                    collect_awaited_direct_exec_tags(body, out);
                }
            }
            Op::Parallel { branches } => {
                for branch in branches {
                    collect_awaited_direct_exec_tags(branch, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_role_ast_info(
    ops: &[Op],
    inside_unawaited_within: bool,
    inside_caught: bool,
    step_try_names: &BTreeSet<String>,
    prereqs: &mut ClosePrereqs,
    info: &mut RoleAstInfo,
) {
    for op in ops {
        match op {
            Op::Step {
                name,
                kind,
                mode,
                late_throw_on_marker,
                ..
            } => {
                if *late_throw_on_marker {
                    info.late_throw_steps.insert(name.clone());
                }
                if inside_unawaited_within || matches!(mode, AwaitMode::Unawaited { .. }) {
                    info.unawaited_calls.insert(name.clone());
                }
                // Only awaited `step` calls outside `Caught`/`Unawaited` scopes immediately close
                // the body on failure (`step.try` never throws, and detached/unawaited rejections
                // are only harvested once `at_rest` in `engine.rs:1061-1067`).
                if !inside_caught
                    && !inside_unawaited_within
                    && *kind == StepKind::Step
                    && matches!(mode, AwaitMode::Awaited)
                {
                    info.uncaught_closes.push(UncaughtCloseTrigger::Call {
                        name: name.clone(),
                        prereqs: prereqs.clone(),
                    });
                }
                if matches!(mode, AwaitMode::Awaited | AwaitMode::Caught) {
                    prereqs.calls.insert(name.clone());
                }
            }
            Op::Sleep { name, .. } => {
                prereqs.calls.insert(name.clone());
            }
            Op::DirectExec { tag, .. } => {
                prereqs.direct_execs.insert(tag.clone());
            }
            Op::AwaitHandle { handle, caught, .. } => {
                if !inside_caught
                    && !inside_unawaited_within
                    && !*caught
                    && !step_try_names.contains(handle)
                {
                    info.uncaught_closes.push(UncaughtCloseTrigger::Call {
                        name: handle.clone(),
                        prereqs: prereqs.clone(),
                    });
                }
                prereqs.calls.insert(handle.clone());
            }
            Op::Within {
                pool, mode, body, ..
            } => {
                info.pools.insert(*pool);
                let inner_names = info.pool_inner_calls.entry(*pool).or_default();
                collect_call_names(body, inner_names);
                let child_unawaited =
                    inside_unawaited_within || matches!(mode, AwaitMode::Unawaited { .. });
                if child_unawaited {
                    info.unawaited_calls.insert(pool.name().to_owned());
                }
                let child_caught = inside_caught || matches!(mode, AwaitMode::Caught);
                if !child_caught && !child_unawaited && matches!(mode, AwaitMode::Awaited) {
                    info.uncaught_closes.push(UncaughtCloseTrigger::Call {
                        name: pool.name().to_owned(),
                        prereqs: prereqs.clone(),
                    });
                }
                let mut child_prereqs = prereqs.clone();
                if matches!(mode, AwaitMode::Awaited | AwaitMode::Caught) {
                    child_prereqs.enclosing_pools.insert(pool.name().to_owned());
                }
                collect_role_ast_info(
                    body,
                    child_unawaited,
                    child_caught,
                    step_try_names,
                    &mut child_prereqs,
                    info,
                );
                if matches!(mode, AwaitMode::Awaited | AwaitMode::Caught) {
                    prereqs.calls.insert(pool.name().to_owned());
                    collect_awaited_direct_exec_tags(body, &mut prereqs.direct_execs);
                }
            }
            Op::Parallel { branches } => {
                let base_prereqs = prereqs.clone();
                for branch in branches {
                    let mut branch_prereqs = base_prereqs.clone();
                    collect_role_ast_info(
                        branch,
                        inside_unawaited_within,
                        inside_caught,
                        step_try_names,
                        &mut branch_prereqs,
                        info,
                    );
                    prereqs.calls.extend(branch_prereqs.calls);
                    prereqs.direct_execs.extend(branch_prereqs.direct_execs);
                }
            }
            Op::Throw(_) => {
                if !inside_caught && !inside_unawaited_within {
                    info.uncaught_closes.push(UncaughtCloseTrigger::Always {
                        prereqs: prereqs.clone(),
                    });
                }
            }
            Op::ThrowIfFlagUnset { flag_step, .. } => {
                if !inside_caught && !inside_unawaited_within {
                    info.uncaught_closes
                        .push(UncaughtCloseTrigger::ThrowIfFlagUnset {
                            flag_step: flag_step.clone(),
                            prereqs: prereqs.clone(),
                        });
                }
            }
            Op::EndBody { .. } => {
                if !inside_unawaited_within {
                    info.uncaught_closes.push(UncaughtCloseTrigger::Always {
                        prereqs: prereqs.clone(),
                    });
                }
            }
            Op::SetTitle(_) | Op::SetTags(_) | Op::SetSubject(_) => {}
        }
    }
}

async fn compile_scenario(
    scenario: &Scenario,
    cache: &mut BTreeMap<String, LoadedFolder>,
) -> CompiledScenario {
    let mut folders = Vec::with_capacity(scenario.versions.len());
    let mut version_concurrency_by_hash = BTreeMap::new();
    let mut role_ast = BTreeMap::new();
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
        let ver_hash = entry.version.clone();
        version_concurrency_by_hash.insert(ver_hash.clone(), version.concurrency);
        for (role, prog) in &version.roles {
            for (on_end, ops) in [(false, Some(&prog.body)), (true, prog.on_end.as_ref())] {
                let mut info = RoleAstInfo::default();
                if let Some(ops) = ops {
                    let mut step_try_names = BTreeSet::new();
                    collect_step_try_names(ops, &mut step_try_names);
                    let mut prereqs = ClosePrereqs::default();
                    collect_role_ast_info(
                        ops,
                        false,
                        false,
                        &step_try_names,
                        &mut prereqs,
                        &mut info,
                    );
                }
                role_ast.insert((ver_hash.clone(), role.clone(), on_end), info);
            }
        }
        folders.push(folder);
    }
    CompiledScenario {
        folders,
        version_concurrency_by_hash,
        role_ast,
    }
}

#[derive(Debug)]
struct RunOutcomeReport {
    snapshot: JournalSnapshot,
    coverage: RuntimeCoverage,
    /// Monotonic step coordinates (`0..`) across explicit `ops` AND `drain` rounds where all active
    /// drives are resting with no pending wakes, due timers, or unapplied `upgrade_to`.
    equivalence_cuts: Vec<usize>,
    /// Run indices where an explicit `ScheduleOp::Restart` happened while that Run had already
    /// closed its body (`closed = true`) and was only draining an in-flight unawaited host call
    /// (`engine.rs:1045`). Crashing there kills the in-flight unawaited host call before commit
    /// whereas uninterrupted execution lets it commit before pausing, so strict order/trace
    /// equality does not apply to those affected Runs (unaffected peer Runs still require full
    /// causal `RunSnapshot` equality up to shared-clock `Date.now()` timestamps).
    restarted_during_unawaited_shutdown: BTreeSet<usize>,
}

/// Per-Run journal history tracked by [`Runner`] to witness state-machine transitions directly
/// from persisted journal state without relying on scenario-declared tags.
#[derive(Default)]
struct WitnessTracker {
    /// Pools held by a Run immediately prior to a version switch / crash-repin, together with
    /// the old version hash and the peer Run indices that were queued behind it.
    dropped_pool_candidates: BTreeMap<(usize, PoolId), (VersionHash, Vec<usize>)>,
    /// Runs that held a Pool while on an uncapped version (`concurrency: None`).
    uncapped_pool_holders: BTreeSet<(usize, PoolId)>,
    /// Runs that held an unsettled inner Pool inside a settled outer Pool at a `Restart`.
    unawaited_inner_on_restart: BTreeMap<usize, (PoolId, PoolId)>,
    /// Runs that queued on `outer` while absent from `inner` after `resume_latest`.
    outer_before_inner_reacquire: BTreeSet<usize>,
    /// Runs that held a reacquiring permanently settled Pool at a `Restart`.
    held_reacquire_on_restart: BTreeSet<usize>,
    /// Initial `(settled.order, is_failed)` of permanently settled (`Done` or
    /// `Failed { retry: false }`) Pools before resume/upgrade, to detect R6-2 re-settlement.
    prior_pool_settled: BTreeMap<(usize, String), (u64, bool)>,
    /// Pools that genuinely failed with `Failed { retry: true }` before resume, recording their
    /// pre-resume `entered_order` to witness R2-3.
    retried_pools: BTreeMap<(usize, String), Option<u64>>,
    /// Any Step/Pool call that had `Failed { retry: true }` before resume, recording its
    /// pre-resume `settled.order` (for B4/R2-1a and R5-1a witnesses).
    retried_call_orders: BTreeMap<(usize, String), u64>,
    /// Calls that were still unsettled (`settled: None`, e.g., backing-off `step.try`) before
    /// resume (for R5-1a witnesses).
    unsettled_on_resume: BTreeSet<(usize, String)>,
    /// Runs observed queued (`!held`) to reacquire a `Done` Pool behind a peer, to witness
    /// R5-1b cancellation on `PoolEnded`.
    queued_done_pool_reacquire: BTreeSet<(usize, PoolId)>,
    /// Raw `(version_hash, settled.order, is_failed)` of permanently settled (`Done` or
    /// `Failed { retry: false }`) `onEnd` `within` Pools immediately prior to an unchanged
    /// `Resume`, so spurious re-settlement commits are caught without dense-rank compression.
    unchanged_on_end_settled_pools: BTreeMap<(usize, String), (VersionHash, u64, bool)>,
    /// `onEnd` `within` Pools that were unsettled with `entered_order: None` prior to an
    /// unchanged `Resume`.
    pre_resume_unentered_pools: BTreeSet<(usize, String)>,
    /// `onEnd` `Sleep` calls that were unsettled (`settled: None`) prior to an unchanged `Resume`.
    pre_resume_unsettled_sleeps: BTreeSet<(usize, String)>,
    /// Non-Pool `onEnd` calls that were `Failed { retry: true }` prior to an unchanged `Resume`,
    /// recording their raw pre-`Resume` `settled.order`.
    pre_resume_retried_steps: BTreeMap<(usize, String), u64>,
}

impl WitnessTracker {
    fn clear_unchanged_on_end_resume(&mut self, run_idx: usize) {
        self.unchanged_on_end_settled_pools
            .retain(|&(r, _), _| r != run_idx);
        self.pre_resume_unentered_pools
            .retain(|&(r, _)| r != run_idx);
        self.pre_resume_unsettled_sleeps
            .retain(|&(r, _)| r != run_idx);
        self.pre_resume_retried_steps
            .retain(|&(r, _), _| r != run_idx);
    }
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
    coverage: RuntimeCoverage,
    witness: WitnessTracker,
    /// Global step counter incremented after each explicit op and each drain iteration, so restart
    /// cut points work uniformly across both phases.
    step_seq: usize,
    equivalence_cuts: Vec<usize>,
    restarted_during_unawaited_shutdown: BTreeSet<usize>,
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
            active_exec_runs: BTreeMap::new(),
            active_on_end_direct_execs: BTreeMap::new(),
            execs_launched_during_on_end_direct: Vec::new(),
            active_awaited_pool_execs: BTreeMap::new(),
            active_concurrency_execs: BTreeMap::new(),
            resume_epoch: vec![0; scenario.runs.len()],
            violation: None,
            saw_on_end_direct_exec: false,
            saw_step_retry_attempt: false,
            restarted_once: false,
            observed_features: BTreeSet::new(),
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
            coverage: RuntimeCoverage::default(),
            witness: WitnessTracker::default(),
            step_seq: 0,
            equivalence_cuts: Vec::new(),
            restarted_during_unawaited_shutdown: BTreeSet::new(),
        }
    }

    async fn run_all(
        mut self,
        extra_restarts: &[(usize, bool)],
        clock_shift_on_restart_secs: u64,
    ) -> Result<RunOutcomeReport, Violation> {
        for (op_idx, op) in self.scenario.ops.iter().enumerate() {
            self.maybe_inject_restarts(extra_restarts, clock_shift_on_restart_secs)
                .await?;
            self.apply_op(op_idx, op).await?;
            self.check_step_invariants(&format!("op {op_idx}: {op:?}"))
                .await?;
            self.observe_runtime_features().await;
            self.step_seq += 1;
            if self.is_equivalence_cut_point().await {
                self.equivalence_cuts.push(self.step_seq);
            }
        }

        self.drain(extra_restarts, clock_shift_on_restart_secs)
            .await?;
        self.check_post_settle_invariants().await?;
        self.observe_post_settle_features().await;

        self.coverage.played = 1;
        {
            let st = self.exec_state.borrow();
            if st.saw_on_end_direct_exec {
                self.coverage.on_end_direct_exec += 1;
            }
            if st.saw_step_retry_attempt {
                self.coverage.step_retry_backoff += 1;
            }
            for &feat in &st.observed_features {
                self.coverage.record_feature(feat);
            }
        }
        let snapshot = JournalSnapshot::capture(&self.host, &self.run_ids).await;
        Ok(RunOutcomeReport {
            snapshot,
            coverage: self.coverage,
            equivalence_cuts: self.equivalence_cuts,
            restarted_during_unawaited_shutdown: self.restarted_during_unawaited_shutdown,
        })
    }

    async fn runs_in_uncaught_failure_shutdown(&self) -> BTreeSet<usize> {
        let (pending_runs, active_exec_tags_by_run): (
            BTreeSet<usize>,
            BTreeMap<usize, BTreeSet<String>>,
        ) = {
            let st = self.exec_state.borrow();
            let pending_runs = st.pending.values().map(|p| p.gate.run).collect();
            let mut active = BTreeMap::<usize, BTreeSet<String>>::new();
            for &(r, ref tag) in st.active_exec_runs.values() {
                active.entry(r).or_default().insert(tag.clone());
            }
            (pending_runs, active)
        };
        let mut shutdown_runs = BTreeSet::new();
        for idx in pending_runs {
            if !self.live_drives.contains_key(&idx) {
                continue;
            }
            let id = self.run_ids[idx].clone();
            let (run_opt, calls, places) = self
                .host
                .transact(move |tx| Ok((tx.run(&id)?, tx.calls(&id)?, tx.run_pool_places(&id)?)))
                .await
                .unwrap();
            let Some(run) = run_opt else {
                continue;
            };
            if run.state != RunState::Running {
                continue;
            }
            let on_end = run.end.is_some();
            let role = &self.scenario.runs[idx].role;
            let Some(ast) =
                self.compiled
                    .role_ast
                    .get(&(run.version.clone(), role.clone(), on_end))
            else {
                continue;
            };
            let active_tags = active_exec_tags_by_run.get(&idx);
            let prereqs_met = |prereqs: &ClosePrereqs| -> bool {
                prereqs.enclosing_pools.iter().all(|pool| {
                    calls
                        .iter()
                        .any(|c| c.on_end == on_end && c.name == *pool && c.entered_order.is_some())
                        && !places.iter().any(|p| p.pool == *pool && !p.held)
                }) && prereqs.calls.iter().all(|name| {
                    calls.iter().any(|c| {
                        c.on_end == on_end
                            && c.name == *name
                            && matches!(
                                c.settled.as_ref().map(|s| &s.outcome),
                                Some(
                                    CallOutcome::Done { .. }
                                        | CallOutcome::Failed { retry: false, .. }
                                )
                            )
                    }) && !places.iter().any(|p| p.pool == *name)
                }) && prereqs
                    .direct_execs
                    .iter()
                    .all(|tag| !active_tags.is_some_and(|tags| tags.contains(tag)))
            };
            let is_closed = ast.uncaught_closes.iter().any(|trigger| match trigger {
                UncaughtCloseTrigger::Call { name, prereqs } => {
                    calls.iter().any(|c| {
                        c.on_end == on_end
                            && c.name == *name
                            && c.kind != CallKind::StepTry
                            && matches!(
                                c.settled.as_ref().map(|s| &s.outcome),
                                Some(CallOutcome::Failed { retry: false, .. })
                            )
                    }) && prereqs_met(prereqs)
                }
                UncaughtCloseTrigger::Always { prereqs } => prereqs_met(prereqs),
                UncaughtCloseTrigger::ThrowIfFlagUnset { flag_step, prereqs } => {
                    !calls.iter().any(|c| {
                        c.on_end == on_end
                            && c.name == *flag_step
                            && matches!(
                                c.settled.as_ref().map(|s| &s.outcome),
                                Some(CallOutcome::Done { .. })
                            )
                    }) && prereqs_met(prereqs)
                }
            });
            if is_closed {
                shutdown_runs.insert(idx);
            }
        }
        shutdown_runs
    }

    async fn maybe_inject_restarts(
        &mut self,
        extra_restarts: &[(usize, bool)],
        clock_shift_secs: u64,
    ) -> Result<(), Violation> {
        for &(cut_at, reverse) in extra_restarts {
            if cut_at == self.step_seq {
                if clock_shift_secs > 0 {
                    self.host.advance(Duration::from_secs(clock_shift_secs));
                }
                self.perform_restart(reverse).await?;
                self.check_step_invariants(&format!("extra_restart@{}", self.step_seq))
                    .await?;
            }
        }
        Ok(())
    }

    /// True while any active `Running` drive has an already-settled `late_throw_on_marker` Step
    /// whose `"late"` marker armed a non-durable in-memory `lateGate.then(() => throw)` closure
    /// that has not yet been released by `releaseLate()`. Crashing during that window discards the
    /// leaked microtask because replay skips already-settled `Done` Step bodies.
    async fn has_armed_in_memory_late_throw(&self) -> bool {
        for &idx in self.live_drives.keys() {
            let id = self.run_ids[idx].clone();
            let (run_opt, calls) = self
                .host
                .transact(move |tx| Ok((tx.run(&id)?, tx.calls(&id)?)))
                .await
                .unwrap();
            let Some(run) = run_opt else {
                continue;
            };
            if run.state != RunState::Running {
                continue;
            }
            let on_end = run.end.is_some();
            let role = &self.scenario.runs[idx].role;
            let Some(ast) =
                self.compiled
                    .role_ast
                    .get(&(run.version.clone(), role.clone(), on_end))
            else {
                continue;
            };
            if ast.late_throw_steps.is_empty() {
                continue;
            }
            let armed = calls.iter().any(|c| {
                c.on_end == on_end
                    && ast.late_throw_steps.contains(&c.name)
                    && matches!(
                        c.settled.as_ref().map(|s| &s.outcome),
                        Some(CallOutcome::Done {
                            value: Some(Value::String(s))
                        }) if s.contains("late")
                    )
            });
            if armed {
                return true;
            }
        }
        false
    }

    async fn is_equivalence_cut_point(&self) -> bool {
        if self.live_drives.is_empty() {
            return false;
        }
        for (&idx, drive) in &self.live_drives {
            if !self.has_polled[idx] || drive.waker_flag.0.load(Ordering::SeqCst) {
                return false;
            }
        }
        if !self.runs_in_uncaught_failure_shutdown().await.is_empty()
            || self.has_armed_in_memory_late_throw().await
        {
            return false;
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

    async fn apply_op(&mut self, op_idx: usize, op: &ScheduleOp) -> Result<(), Violation> {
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
                self.engine.start(new).await.map_err(|err| {
                    Violation::new(
                        ViolationKind::EngineError,
                        format!("op {op_idx}: start r{run} failed: {err}"),
                    )
                })?;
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
            ScheduleOp::GateExec(gate) => {
                self.exec_state.borrow_mut().gated.insert(gate.clone());
            }
            ScheduleOp::ReleaseExec(gate) => {
                self.release_exec(gate);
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
                        self.snapshot_pre_upgrade_held_pools(*run).await;
                        self.witness.clear_unchanged_on_end_resume(*run);
                        self.engine
                            .upgrade(&self.run_ids[*run])
                            .await
                            .map_err(|err| {
                                Violation::new(
                                    ViolationKind::EngineError,
                                    format!("op {op_idx}: upgrade r{run} failed: {err}"),
                                )
                            })?;
                        self.coverage.upgrades += 1;
                    }
                }
            }
            ScheduleOp::RepinAfterCrash { run, version } => {
                if self.started[*run] {
                    self.snapshot_pre_upgrade_held_pools(*run).await;
                    self.witness.clear_unchanged_on_end_resume(*run);
                    self.drop_live_engine();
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
                        self.snapshot_pre_resume_calls(*run, true).await;
                        self.engine
                            .resume(&self.run_ids[*run])
                            .await
                            .map_err(|err| {
                                Violation::new(
                                    ViolationKind::EngineError,
                                    format!("op {op_idx}: resume r{run} failed: {err}"),
                                )
                            })?;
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
                        self.witness.clear_unchanged_on_end_resume(*run);
                        self.snapshot_pre_resume_calls(*run, false).await;
                        self.engine
                            .resume_latest(&self.run_ids[*run])
                            .await
                            .map_err(|err| {
                                Violation::new(
                                    ViolationKind::EngineError,
                                    format!("op {op_idx}: resume_latest r{run} failed: {err}"),
                                )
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
                                return Err(Violation::new(
                                    ViolationKind::EngineError,
                                    format!("op {op_idx}: cancel r{run} failed: {err}"),
                                ));
                            }
                        }
                    }
                }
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

    /// Drops all live drive contexts and recreates a fresh [`Engine`] against the same host.
    fn drop_live_engine(&mut self) {
        self.live_drives.clear();
        self.drive_order.clear();
        self.has_polled.fill(false);
        self.exec_state.borrow_mut().clear_live_on_restart();
        self.engine = Rc::new(Engine::new(Rc::clone(&self.host)));
        self.coverage.restarts += 1;
    }

    async fn perform_restart(&mut self, reverse_reattach: bool) -> Result<(), Violation> {
        self.restarted_during_unawaited_shutdown
            .extend(self.runs_in_uncaught_failure_shutdown().await);
        self.snapshot_pre_restart_witnesses().await;
        // Capture `(run_idx, was_polled)` BEFORE `drop_live_engine` / `ensure_drive` resets
        // `has_polled`, so every previously driven Run genuinely replays back to rest!
        let mut to_reattach: Vec<(usize, bool)> = self
            .drive_order
            .iter()
            .copied()
            .filter(|idx| self.live_drives.contains_key(idx))
            .map(|idx| (idx, self.has_polled[idx]))
            .collect();
        self.drop_live_engine();

        if reverse_reattach {
            to_reattach.reverse();
        }
        for (run_idx, was_polled) in to_reattach {
            let state = self.run_state(run_idx).await;
            if matches!(state, Some(RunState::Running | RunState::Waiting)) {
                self.ensure_drive(run_idx);
                if was_polled {
                    self.poll_run(run_idx).await?;
                    self.check_step_invariants(&format!("restart_reattach(r{run_idx})"))
                        .await?;
                }
            }
        }
        self.poll_woken_until_rest().await?;
        Ok(())
    }

    fn release_exec(&mut self, gate: &GateKey) {
        let mut st = self.exec_state.borrow_mut();
        st.gated.remove(gate);
        let wakers: Vec<Waker> = st
            .pending
            .values_mut()
            .filter(|p| &p.gate == gate)
            .filter_map(|p| p.waker.take())
            .collect();
        drop(st);
        for waker in wakers {
            waker.wake();
        }
    }

    /// Runs a single Run's live `Drive` until it parks or finishes.
    async fn poll_run(&mut self, run_idx: usize) -> Result<bool, Violation> {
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
        // Drain any host wakes queued prior to polling (such as the wake emitted by
        // `Engine::start`/`resume`/`resume_latest`/`upgrade`/`cancel`) into `waker_flag` BEFORE
        // polling `run_idx`, so the wake meant to schedule THIS poll is consumed by
        // `waker_flag.take()` instead of remaining stale after `run_idx` parks at rest.
        self.drain_host_wakes();
        // When `activate_due_resumes` attached a drive for a due `TimerTarget::Resume`, the
        // journaled Run stays `Paused` until `Loaded::begin` transitions it on this first poll.
        // Advance `resume_epoch` here (never before polling) so a `Restart` or explicit `Resume`
        // before polling cannot double-increment `resume_epoch`.
        if matches!(
            self.run_state(run_idx).await,
            Some(RunState::Paused | RunState::Held)
        ) {
            self.snapshot_pre_resume_calls(run_idx, true).await;
            self.exec_state.borrow_mut().resume_epoch[run_idx] += 1;
            self.coverage.run_pause_resume += 1;
        }
        self.has_polled[run_idx] = true;

        let mut progressed = false;
        for iter in 0..64 {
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
                    return Err(Violation::new(
                        ViolationKind::EngineError,
                        format!("drive r{run_idx} returned RunError: {err}"),
                    ));
                }
                Poll::Pending => {
                    if !drive.waker_flag.take() {
                        break;
                    }
                    if iter == 63 {
                        drive.waker_flag.0.store(true, Ordering::SeqCst);
                        return Err(Violation::new(
                            ViolationKind::Deadlock,
                            format!(
                                "poll_run(r{run_idx}) exceeded 64 immediate self-wakes (possible livelock)"
                            ),
                        ));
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

    async fn poll_all_active(&mut self, reverse: bool) -> Result<(), Violation> {
        let mut order: Vec<usize> = (0..self.scenario.runs.len())
            .filter(|&i| self.started[i])
            .collect();
        if reverse {
            order.reverse();
        }
        for idx in order {
            self.poll_run(idx).await?;
            self.check_step_invariants(&format!("poll_all(r{idx})"))
                .await?;
        }
        self.poll_woken_until_rest().await
    }

    async fn poll_woken_until_rest(&mut self) -> Result<(), Violation> {
        for iter in 0..128 {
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
                self.check_step_invariants(&format!("woken#{iter}(r{idx})"))
                    .await?;
            }
        }
        Err(Violation::new(
            ViolationKind::Deadlock,
            "poll_woken_until_rest exceeded 128 iterations (possible livelock)",
        ))
    }

    async fn activate_due_resumes(&mut self) -> bool {
        let now = self.host.now();
        let due = self
            .host
            .transact(move |tx| tx.due_timers(now))
            .await
            .unwrap();
        let mut attached = false;
        for timer in due {
            if let TimerTarget::Resume { run } = timer.target
                && let Some(idx) = self.run_ids.iter().position(|id| id == &run)
                && !self.live_drives.contains_key(&idx)
                && self.run_state(idx).await == Some(RunState::Paused)
            {
                self.ensure_drive(idx);
                attached = true;
            }
        }
        attached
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

    /// Deterministically drains all remaining started Runs to settlement after explicit `ops`,
    /// recording and honoring restart-equivalence cut points along the way.
    async fn drain(
        &mut self,
        extra_restarts: &[(usize, bool)],
        clock_shift_secs: u64,
    ) -> Result<(), Violation> {
        // Honor a cut point recorded immediately after the final explicit `ScheduleOp` before
        // `drain` polls anything.
        self.maybe_inject_restarts(extra_restarts, clock_shift_secs)
            .await?;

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
                    self.check_step_invariants(&format!("drain#{step}(r{idx})"))
                        .await?;
                }
            }
            self.poll_woken_until_rest().await?;
            self.check_step_invariants(&format!("drain#{step}")).await?;
            self.observe_runtime_features().await;
            self.step_seq += 1;
            if self.is_equivalence_cut_point().await {
                self.equivalence_cuts.push(self.step_seq);
            }
            // Inject drain-phase equivalence restarts at the EXACT resting state just recorded
            // above (before releasing the next gate or advancing the clock).
            self.maybe_inject_restarts(extra_restarts, clock_shift_secs)
                .await?;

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
                    .map(|p| p.gate.clone())
                    .min()
                    .or_else(|| st.gated.iter().next().cloned())
            };
            if let Some(gate) = next_gate {
                self.release_exec(&gate);
                continue;
            }

            if let Some(due) = self.earliest_timer().await {
                let now = self.host.now();
                if due > now {
                    self.host.advance(Duration::from_millis((due - now) as u64));
                    self.coverage.sleep_waits += 1;
                    self.activate_due_resumes().await;
                    continue;
                }
                if self.activate_due_resumes().await {
                    continue;
                }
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
            return Err(Violation::new(
                ViolationKind::Deadlock,
                format!(
                    "DEADLOCK (Invariant 2): unresolved runs {unresolved:?}, paused {paused:?} with no pending execs or timers:\n{diagnostics}"
                ),
            ));
        }
        Err(Violation::new(
            ViolationKind::Deadlock,
            "DEADLOCK/LIVELOCK (Invariant 2): drain exceeded MAX_DRAIN_STEPS",
        ))
    }

    // --- Runtime-witness helpers (read real journal state, never scenario tags) ---

    async fn snapshot_pre_upgrade_held_pools(&mut self, run_idx: usize) {
        let id = self.run_ids[run_idx].clone();
        let all_ids = self.run_ids.clone();
        let (ver, held_pools) = self
            .host
            .transact(move |tx| {
                let ver = tx.run(&id)?.map(|r| r.version);
                let mut pools = Vec::new();
                for place in tx.run_pool_places(&id)? {
                    if place.held {
                        let waiting_peers: Vec<usize> = tx
                            .pool_places(&place.pool)?
                            .into_iter()
                            .filter(|p| p.run != id && !p.held)
                            .filter_map(|p| all_ids.iter().position(|rid| rid == &p.run))
                            .collect();
                        if let Some(pid) = PoolId::from_name(&place.pool) {
                            pools.push((pid, waiting_peers));
                        }
                    }
                }
                Ok((ver, pools))
            })
            .await
            .unwrap();
        if let Some(ver) = ver {
            let is_uncapped = self
                .compiled
                .version_concurrency_by_hash
                .get(&ver)
                .copied()
                .flatten()
                .is_none();
            for (pid, waiting_peers) in held_pools {
                if !waiting_peers.is_empty() {
                    self.witness
                        .dropped_pool_candidates
                        .insert((run_idx, pid), (ver.clone(), waiting_peers));
                }
                if is_uncapped {
                    self.witness.uncapped_pool_holders.insert((run_idx, pid));
                }
            }
        }
    }

    async fn snapshot_pre_resume_calls(&mut self, run_idx: usize, unchanged: bool) {
        let id = self.run_ids[run_idx].clone();
        let (run_ver, calls) = self
            .host
            .transact(move |tx| Ok((tx.run(&id)?.map(|r| r.version), tx.calls(&id)?)))
            .await
            .unwrap();
        for call in calls {
            match &call.settled {
                Some(settled) => match &settled.outcome {
                    CallOutcome::Failed { retry: true, .. } => {
                        self.witness
                            .retried_call_orders
                            .insert((run_idx, call.name.clone()), settled.order);
                        if call.kind == CallKind::Pool {
                            self.witness
                                .retried_pools
                                .entry((run_idx, call.name))
                                .or_insert(call.entered_order);
                        } else if unchanged && call.on_end {
                            self.witness
                                .pre_resume_retried_steps
                                .insert((run_idx, call.name), settled.order);
                        }
                    }
                    CallOutcome::Done { .. } | CallOutcome::Failed { retry: false, .. } => {
                        if call.kind == CallKind::Pool {
                            let is_failed = matches!(settled.outcome, CallOutcome::Failed { .. });
                            if unchanged
                                && call.on_end
                                && let Some(ver) = &run_ver
                            {
                                self.witness
                                    .unchanged_on_end_settled_pools
                                    .entry((run_idx, call.name.clone()))
                                    .or_insert((ver.clone(), settled.order, is_failed));
                            }
                            self.witness
                                .prior_pool_settled
                                .insert((run_idx, call.name), (settled.order, is_failed));
                        }
                    }
                },
                None => {
                    if unchanged && call.on_end {
                        if call.kind == CallKind::Pool && call.entered_order.is_none() {
                            self.witness
                                .pre_resume_unentered_pools
                                .insert((run_idx, call.name.clone()));
                        } else if call.kind == CallKind::Sleep {
                            self.witness
                                .pre_resume_unsettled_sleeps
                                .insert((run_idx, call.name.clone()));
                        }
                    }
                    self.witness
                        .unsettled_on_resume
                        .insert((run_idx, call.name));
                }
            }
        }
    }

    async fn snapshot_pre_restart_witnesses(&mut self) {
        for idx in 0..self.scenario.runs.len() {
            if !self.started[idx] {
                continue;
            }
            let id = self.run_ids[idx].clone();
            let (calls, places, all_pool_holders) = self
                .host
                .transact(move |tx| {
                    let calls = tx.calls(&id)?;
                    let places = tx.run_pool_places(&id)?;
                    let mut holders = BTreeMap::new();
                    for p in PoolId::ALL {
                        let ps = tx.pool_places(p.name())?;
                        holders.insert(p, ps);
                    }
                    Ok((calls, places, holders))
                })
                .await
                .unwrap();
            // R4-1 witness: Run holds an unsettled inner Pool while an outer Pool in its journal is
            // already settled AND held by another Run!
            let held_unsettled: Vec<PoolId> = places
                .iter()
                .filter(|p| p.held)
                .filter(|p| {
                    calls.iter().any(|c| {
                        c.name == p.pool && c.kind == CallKind::Pool && c.settled.is_none()
                    })
                })
                .filter_map(|p| PoolId::from_name(&p.pool))
                .collect();
            for inner in held_unsettled {
                for outer in PoolId::ALL {
                    if outer == inner {
                        continue;
                    }
                    let outer_settled = calls.iter().any(|c| {
                        c.name == outer.name()
                            && c.kind == CallKind::Pool
                            && matches!(
                                c.settled.as_ref().map(|s| &s.outcome),
                                Some(CallOutcome::Done { .. })
                            )
                    });
                    let peer_holds_outer = all_pool_holders[&outer]
                        .iter()
                        .any(|p| p.run != self.run_ids[idx] && p.held);
                    if outer_settled && peer_holds_outer {
                        self.witness
                            .unawaited_inner_on_restart
                            .insert(idx, (outer, inner));
                    }
                }
            }
            // R6-2 witness: Run holds a Pool place whose CallRecord is already permanently settled
            // (`Done` or `Failed { retry: false }`, i.e. `Held { reacquiring: true }`) at restart.
            let holds_settled_pool = places.iter().any(|p| {
                p.held
                    && calls.iter().any(|c| {
                        c.name == p.pool
                            && c.kind == CallKind::Pool
                            && matches!(
                                c.settled.as_ref().map(|s| &s.outcome),
                                Some(
                                    CallOutcome::Done { .. }
                                        | CallOutcome::Failed { retry: false, .. }
                                )
                            )
                    })
            });
            if holds_settled_pool {
                self.witness.held_reacquire_on_restart.insert(idx);
            }
        }
    }

    async fn observe_runtime_features(&mut self) {
        let ids = self.run_ids.clone();
        let snap = self
            .host
            .transact(move |tx| {
                let mut runs = Vec::new();
                for id in &ids {
                    runs.push((tx.run(id)?, tx.calls(id)?, tx.run_pool_places(id)?));
                }
                let mut pools = BTreeMap::new();
                for p in PoolId::ALL {
                    pools.insert(p, tx.pool_places(p.name())?);
                }
                let cplaces = tx.concurrency_places("example")?;
                Ok((runs, pools, cplaces))
            })
            .await
            .unwrap();
        let (runs, pools, cplaces) = snap;

        // DroppedHeldPoolAfterCrash (B4/R2-1b): candidate switched to a new version whose AST
        // genuinely dropped `pid`, has been polled, stays `Waiting` without holding `pid`, AND a
        // previously waiting peer acquired (or entered) `pid`!
        let mut resolved_dropped = Vec::new();
        for (&(idx, pid), (old_ver, waiting_peers)) in &self.witness.dropped_pool_candidates {
            if let Some(run) = &runs[idx].0
                && self.has_polled[idx]
                && &run.version != old_ver
                && run.state == RunState::Waiting
                && !runs[idx].2.iter().any(|p| p.pool == pid.name() && p.held)
            {
                let role = &self.scenario.runs[idx].role;
                let pool_dropped = self
                    .compiled
                    .role_ast
                    .get(&(run.version.clone(), role.clone(), run.end.is_some()))
                    .is_some_and(|ast| !ast.pools.contains(&pid));
                let peer_acquired = pools[&pid].iter().any(|p| p.run != run.id && p.held)
                    || waiting_peers.iter().any(|&peer_idx| {
                        runs[peer_idx].1.iter().any(|c| {
                            c.name == pid.name()
                                && c.kind == CallKind::Pool
                                && c.entered_order.is_some()
                        })
                    });
                if pool_dropped && peer_acquired {
                    self.coverage
                        .record_feature(ObservedFeature::DroppedHeldPoolAfterCrash);
                    resolved_dropped.push((idx, pid));
                }
            }
        }
        for key in resolved_dropped {
            self.witness.dropped_pool_candidates.remove(&key);
        }

        // UncappedToConcurrencyUpgrade (B4/R2-1c): uncapped Pool holder moved to a capped version,
        // queued on concurrency (`held: false`), and released its held Pool!
        let mut resolved_uncapped = Vec::new();
        for &(idx, pid) in &self.witness.uncapped_pool_holders {
            if let Some(run) = &runs[idx].0
                && self
                    .compiled
                    .version_concurrency_by_hash
                    .get(&run.version)
                    .copied()
                    .flatten()
                    .is_some()
                && cplaces.iter().any(|c| c.run == run.id && !c.held)
                && !runs[idx].2.iter().any(|p| p.pool == pid.name() && p.held)
            {
                self.coverage
                    .record_feature(ObservedFeature::UncappedToConcurrencyUpgrade);
                resolved_uncapped.push((idx, pid));
            }
        }
        for key in resolved_uncapped {
            self.witness.uncapped_pool_holders.remove(&key);
        }

        let (resume_epochs, active_exec_tags, active_on_end_direct_pools): (
            Vec<u32>,
            Vec<Vec<String>>,
            Vec<Vec<PoolId>>,
        ) = {
            let st = self.exec_state.borrow();
            let mut by_run = vec![Vec::new(); self.scenario.runs.len()];
            for &(r, ref tag) in st.active_exec_runs.values() {
                by_run[r].push(tag.clone());
            }
            let mut direct_pools = vec![Vec::new(); self.scenario.runs.len()];
            for (r, pools) in st.active_on_end_direct_execs.values() {
                direct_pools[*r].extend_from_slice(pools);
            }
            (st.resume_epoch.clone(), by_run, direct_pools)
        };
        let now = self.host.now();

        // CancelledQueuedReacquire (R5-1b): track runs queued (`!held`) to reacquire a `Done` Pool
        // behind a peer, and observe when that queued place is cancelled while the peer still holds
        // the Pool (on `PoolEnded`).
        let mut resolved_cancelled_reacquire = Vec::new();
        for &(idx, pid) in &self.witness.queued_done_pool_reacquire {
            if let Some(run) = &runs[idx].0
                && self.has_polled[idx]
                && run.state != RunState::Cancelled
                && !runs[idx].2.iter().any(|p| p.pool == pid.name())
                && pools[&pid].iter().any(|p| p.run != run.id && p.held)
            {
                self.coverage
                    .record_feature(ObservedFeature::CancelledQueuedReacquire);
                resolved_cancelled_reacquire.push((idx, pid));
            }
        }
        for key in resolved_cancelled_reacquire {
            self.witness.queued_done_pool_reacquire.remove(&key);
        }

        for (idx, (run_opt, calls, places)) in runs.iter().enumerate() {
            let Some(run) = run_opt else {
                continue;
            };
            if !self.has_polled[idx] {
                continue;
            }

            // Record queued `!held` reacquisition on a `Done` Pool behind a peer (for R5-1b).
            for place in places.iter().filter(|p| !p.held) {
                if let Some(pid) = PoolId::from_name(&place.pool)
                    && calls.iter().any(|c| {
                        c.name == place.pool
                            && c.kind == CallKind::Pool
                            && matches!(
                                c.settled.as_ref().map(|s| &s.outcome),
                                Some(CallOutcome::Done { .. })
                            )
                    })
                    && pools[&pid].iter().any(|q| q.run != run.id && q.held)
                {
                    self.witness.queued_done_pool_reacquire.insert((idx, pid));
                }
            }

            // ReacquireEnclosingOuterFirst (R6-1): Run with retried inner Pool queued on `outer`
            // behind a peer without holding/queuing on `inner`.
            let has_retried_inner = calls.iter().any(|c| {
                c.kind == CallKind::Pool
                    && matches!(
                        c.settled.as_ref().map(|s| &s.outcome),
                        Some(CallOutcome::Failed { retry: true, .. })
                    )
            });
            if has_retried_inner {
                let waiting_outer = places.iter().any(|p| {
                    !p.held
                        && calls.iter().any(|c| {
                            c.name == p.pool
                                && c.kind == CallKind::Pool
                                && matches!(
                                    c.settled.as_ref().map(|s| &s.outcome),
                                    Some(CallOutcome::Done { .. })
                                )
                        })
                        && PoolId::from_name(&p.pool).is_some_and(|pid| {
                            pools[&pid].iter().any(|q| q.run != run.id && q.held)
                        })
                });
                let inner_absent = calls.iter().any(|c| {
                    c.kind == CallKind::Pool
                        && matches!(
                            c.settled.as_ref().map(|s| &s.outcome),
                            Some(CallOutcome::Failed { retry: true, .. })
                        )
                        && !places.iter().any(|p| p.pool == c.name)
                });
                if waiting_outer && inner_absent {
                    self.witness.outer_before_inner_reacquire.insert(idx);
                }
            }

            // EndedReplayingPoolRetry (B4/R2-1a) & RetriedUnawaitedHandle (R5-1a):
            // Both require `has_polled[idx]`, post-resume `Running` state, a live active `exec`
            // currently in flight for a call that was retried/unsettled on resume, AND an
            // already-settled `Done` Pool in the same Run currently held by a peer (without this
            // Run holding or queuing on it).
            if resume_epochs[idx] > 0
                && run.state == RunState::Running
                && !active_exec_tags[idx].is_empty()
            {
                let peer_held_done_pool_order = calls.iter().find_map(|c| {
                    if c.kind != CallKind::Pool || places.iter().any(|p| p.pool == c.name) {
                        return None;
                    }
                    let settled = c.settled.as_ref()?;
                    if !matches!(settled.outcome, CallOutcome::Done { .. }) {
                        return None;
                    }
                    let pid = PoolId::from_name(&c.name)?;
                    pools[&pid]
                        .iter()
                        .any(|p| p.run != run.id && p.held)
                        .then_some(settled.order)
                });
                if let Some(outer_order) = peer_held_done_pool_order {
                    let has_other_held_pool = places.iter().any(|p| p.held);
                    let role = &self.scenario.runs[idx].role;
                    let unawaited_set = self
                        .compiled
                        .role_ast
                        .get(&(run.version.clone(), role.clone(), run.end.is_some()))
                        .map(|ast| &ast.unawaited_calls);
                    if has_other_held_pool {
                        let has_retried_unawaited_exec = active_exec_tags[idx].iter().any(|tag| {
                            unawaited_set.is_some_and(|set| set.contains(tag))
                                && (self
                                    .witness
                                    .retried_call_orders
                                    .get(&(idx, tag.clone()))
                                    .is_some_and(|&ord| ord > outer_order)
                                    || self
                                        .witness
                                        .unsettled_on_resume
                                        .contains(&(idx, tag.clone())))
                        });
                        if has_retried_unawaited_exec {
                            self.coverage
                                .record_feature(ObservedFeature::RetriedUnawaitedHandle);
                        }
                    } else {
                        let has_retried_exec = active_exec_tags[idx].iter().any(|tag| {
                            self.witness
                                .retried_call_orders
                                .contains_key(&(idx, tag.clone()))
                        });
                        if has_retried_exec {
                            self.coverage
                                .record_feature(ObservedFeature::EndedReplayingPoolRetry);
                        }
                    }
                }
            }

            // OnEndSettledPoolDirectHostCallReplay & OnEndSettledPoolDefersLiveAndRetriedCalls
            // (PR #888 R1/R2-1): observe an in-flight `onEnd` direct host call inside an unchanged
            // settled `onEnd` `within` Pool (not held) concurrently with higher-order recorded
            // calls or deferred live/retried calls.
            if resume_epochs[idx] > 0
                && run.state == RunState::Running
                && !active_on_end_direct_pools[idx].is_empty()
            {
                let replaying_settled_order = active_on_end_direct_pools[idx]
                    .iter()
                    .filter_map(|pid| {
                        let name = pid.name();
                        let (pre_ver, pre_order, _) = self
                            .witness
                            .unchanged_on_end_settled_pools
                            .get(&(idx, name.to_owned()))?;
                        if &run.version != pre_ver || run.upgrade_to.is_some() {
                            return None;
                        }
                        if places.iter().any(|p| p.pool == name && p.held) {
                            return None;
                        }
                        calls.iter().find_map(|c| {
                            (c.on_end && c.kind == CallKind::Pool && c.name == name)
                                .then_some(c.settled.as_ref()?.order)
                                .filter(|&ord| ord == *pre_order)
                        })
                    })
                    .min();
                if let Some(outer_order) = replaying_settled_order {
                    let has_higher_order_recorded = calls.iter().any(|c| {
                        c.on_end
                            && c.settled.as_ref().is_some_and(|s| {
                                s.order > outer_order
                                    && matches!(
                                        s.outcome,
                                        CallOutcome::Done { .. }
                                            | CallOutcome::Failed { retry: false, .. }
                                    )
                            })
                    });
                    if has_higher_order_recorded {
                        self.coverage
                            .record_feature(ObservedFeature::OnEndSettledPoolDirectHostCallReplay);
                    }
                    let has_deferred_unentered_pool = calls.iter().any(|c| {
                        c.on_end
                            && c.kind == CallKind::Pool
                            && c.entered_order.is_none()
                            && c.settled.is_none()
                            && self
                                .witness
                                .pre_resume_unentered_pools
                                .contains(&(idx, c.name.clone()))
                    });
                    let has_deferred_elapsed_sleep = calls.iter().any(|c| {
                        c.on_end
                            && c.kind == CallKind::Sleep
                            && c.settled.is_none()
                            && c.due_at.is_some_and(|due| due <= now)
                            && self
                                .witness
                                .pre_resume_unsettled_sleeps
                                .contains(&(idx, c.name.clone()))
                    });
                    let has_deferred_retried_step = calls.iter().any(|c| {
                        c.on_end
                            && c.kind != CallKind::Pool
                            && self
                                .witness
                                .pre_resume_retried_steps
                                .get(&(idx, c.name.clone()))
                                .is_some_and(|&pre_ord| pre_ord > outer_order)
                            && c.settled.as_ref().is_some_and(|s| {
                                matches!(s.outcome, CallOutcome::Failed { retry: true, .. })
                            })
                            && !active_exec_tags[idx].contains(&c.name)
                    });
                    if has_deferred_unentered_pool
                        || has_deferred_elapsed_sleep
                        || has_deferred_retried_step
                    {
                        self.coverage.record_feature(
                            ObservedFeature::OnEndSettledPoolDefersLiveAndRetriedCalls,
                        );
                    }
                }
            }
        }
    }

    async fn observe_post_settle_features(&mut self) {
        for (idx, (outer, inner)) in std::mem::take(&mut self.witness.unawaited_inner_on_restart) {
            if self.run_state(idx).await == Some(RunState::Completed) {
                let id = self.run_ids[idx].clone();
                let calls = self.host.transact(move |tx| tx.calls(&id)).await.unwrap();
                let both_done = [outer.name(), inner.name()].into_iter().all(|name| {
                    calls.iter().any(|c| {
                        c.name == name
                            && matches!(
                                c.settled.as_ref().map(|s| &s.outcome),
                                Some(CallOutcome::Done { .. })
                            )
                    })
                });
                if both_done {
                    self.coverage
                        .record_feature(ObservedFeature::UnawaitedHeldInnerPoolRestart);
                }
            }
        }

        for idx in std::mem::take(&mut self.witness.outer_before_inner_reacquire) {
            if self.run_state(idx).await == Some(RunState::Completed) {
                self.coverage
                    .record_feature(ObservedFeature::ReacquireEnclosingOuterFirst);
            }
        }

        for idx in std::mem::take(&mut self.witness.held_reacquire_on_restart) {
            if self.run_state(idx).await == Some(RunState::Completed) {
                self.coverage
                    .record_feature(ObservedFeature::ReacquiringPoolReplayOrder);
            }
        }

        // Check R2-3 (genuinely retried Pool nested inside an outer Pool or interacting with a
        // higher-order external sibling/prefix across restart) & R6-2 (permanently settled
        // reacquiring Pool re-settled at higher order or flipped outcome).
        for idx in 0..self.scenario.runs.len() {
            if !self.started[idx] || self.exec_state.borrow().resume_epoch[idx] == 0 {
                continue;
            }
            let id = self.run_ids[idx].clone();
            let (run_opt, calls) = self
                .host
                .transact(move |tx| Ok((tx.run(&id)?, tx.calls(&id)?)))
                .await
                .unwrap();
            let Some(run) = run_opt else {
                continue;
            };
            let role = &self.scenario.runs[idx].role;
            let pool_calls: Vec<_> = calls.iter().filter(|c| c.kind == CallKind::Pool).collect();
            for p in &pool_calls {
                // R2-3: require `p` actually retried (`Failed { retry: true }` before resume),
                // survived at least one restart, and interacted with a call strictly OUTSIDE its
                // own `within` body (either an enclosing Pool or an external sibling/prefix Step).
                if let Some(&old_entered) = self.witness.retried_pools.get(&(idx, p.name.clone()))
                    && self.coverage.restarts > 0
                    && let Some(entered) = p.entered_order
                    && let Some(settled) = &p.settled
                    && matches!(settled.outcome, CallOutcome::Done { .. })
                    && let Some(pid) = PoolId::from_name(&p.name)
                {
                    let inner_names = self
                        .compiled
                        .role_ast
                        .get(&(run.version.clone(), role.clone(), p.on_end))
                        .and_then(|ast| ast.pool_inner_calls.get(&pid));
                    let is_external = |name: &str| {
                        name != p.name && inner_names.is_none_or(|set| !set.contains(name))
                    };
                    let nested_inside_enclosing_pool = pool_calls.iter().any(|other| {
                        is_external(&other.name)
                            && other.entered_order.is_some_and(|oe| oe < entered)
                            && other
                                .settled
                                .as_ref()
                                .is_some_and(|os| os.order > settled.order)
                    });
                    let preserved_ahead_of_external_sibling = calls.iter().any(|s| {
                        s.kind != CallKind::Pool
                            && is_external(&s.name)
                            && s.settled.as_ref().is_some_and(|st| st.order > entered)
                    });
                    let recomputed_after_higher_external_step = old_entered.is_some_and(|old| {
                        entered > old
                            && calls.iter().any(|s| {
                                s.kind != CallKind::Pool
                                    && is_external(&s.name)
                                    && s.settled
                                        .as_ref()
                                        .is_some_and(|st| st.order > old && st.order < entered)
                            })
                    });
                    if nested_inside_enclosing_pool
                        || preserved_ahead_of_external_sibling
                        || recomputed_after_higher_external_step
                    {
                        self.coverage
                            .record_feature(ObservedFeature::NestedPostHigherOrderRetriedPool);
                    }
                }
                // R6-2: permanently settled (`Done` or `Failed { retry: false }`) Pool re-settled
                // at a strictly higher order or flipped outcome during reacquisition.
                if let Some(&(old_order, old_failed)) =
                    self.witness.prior_pool_settled.get(&(idx, p.name.clone()))
                    && let Some(settled) = &p.settled
                {
                    let new_failed = matches!(settled.outcome, CallOutcome::Failed { .. });
                    if settled.order > old_order || new_failed != old_failed {
                        self.coverage
                            .record_feature(ObservedFeature::ReacquiringPoolReplayOrder);
                    }
                }
            }
        }
    }

    /// Checks Invariant 1 (Pool & concurrency capacity) and engine stuck errors at every step.
    async fn check_step_invariants(&mut self, context: &str) -> Result<(), Violation> {
        if let Some(v) = self.exec_state.borrow().violation.clone() {
            return Err(Violation::new(
                v.kind,
                format!(
                    "CAPACITY/EXCLUSION (Invariant 1) at {context}: {}",
                    v.message
                ),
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
                    return Err(Violation::new(
                        ViolationKind::Capacity,
                        format!(
                            "CAPACITY (Invariant 1) at {context}: duplicate PoolPlace in '{}': {places:?}",
                            pool.name()
                        ),
                    ));
                }
                if place.held {
                    held += 1;
                }
            }
            if held > pool.limit() as usize {
                return Err(Violation::new(
                    ViolationKind::Capacity,
                    format!(
                        "CAPACITY (Invariant 1) at {context}: Pool '{}' has {held} held places > limit {}: {places:?}",
                        pool.name(),
                        pool.limit()
                    ),
                ));
            }
            if pool.limit() == 1 && places.len() >= 2 {
                self.coverage.pool_limit_1_contended += 1;
            }
            if pool.limit() == 2 && held >= 2 {
                self.coverage.pool_limit_2_parallel_holders += 1;
            }
        }

        for (idx, id) in self.run_ids.iter().enumerate() {
            if !self.started[idx] {
                continue;
            }
            let id_c = id.clone();
            let (run_opt, places) = self
                .host
                .transact(move |tx| Ok((tx.run(&id_c)?, tx.run_pool_places(&id_c)?)))
                .await
                .unwrap();
            let held_places: Vec<_> = places.iter().filter(|p| p.held).collect();
            if held_places.len() >= 2 {
                self.coverage.nested_pools_held += 1;
            }
            // Mid-run dropped-Pool leak check (Invariant 3 / B4/R2-1b): once a Run has been polled
            // to rest on a version without an unapplied `upgrade_to` and has no in-flight `onEnd`
            // direct host call (`open_top_level_host_calls > 0` in `engine.rs:2228-2233`, R3-1), it
            // must not keep holding a Pool absent from its current WorkflowVersion AST.
            let polled_and_resting = self.has_polled[idx]
                && self
                    .live_drives
                    .get(&idx)
                    .is_none_or(|d| !d.waker_flag.0.load(Ordering::SeqCst));
            if polled_and_resting
                && let Some(run) = run_opt
                && !run.state.is_finished()
                && run.upgrade_to.is_none()
            {
                let has_live_on_end_direct = self
                    .exec_state
                    .borrow()
                    .active_on_end_direct_execs
                    .values()
                    .any(|&(r, _)| r == idx);
                if !has_live_on_end_direct {
                    let role = &self.scenario.runs[idx].role;
                    if let Some(ast) = self.compiled.role_ast.get(&(
                        run.version.clone(),
                        role.clone(),
                        run.end.is_some(),
                    )) {
                        for place in &held_places {
                            if let Some(pid) = PoolId::from_name(&place.pool)
                                && !ast.pools.contains(&pid)
                            {
                                return Err(Violation::new(
                                    ViolationKind::Leak,
                                    format!(
                                        "LEAK (Invariant 3) at {context}: Run '{id}' still holds dropped Pool '{}' after resting on its current version (places={places:?})",
                                        place.pool
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
        }

        let cplaces = self
            .host
            .transact(|tx| tx.concurrency_places("example"))
            .await
            .unwrap();
        let mut seen_c = BTreeSet::new();
        let mut held_capped_caps = Vec::new();
        let mut waiting_c = 0usize;
        for place in &cplaces {
            if !seen_c.insert(place.run.clone()) {
                return Err(Violation::new(
                    ViolationKind::Capacity,
                    format!(
                        "CAPACITY (Invariant 1) at {context}: duplicate ConcurrencyPlace: {cplaces:?}"
                    ),
                ));
            }
            if place.held {
                let id = place.run.clone();
                let run_info = self
                    .host
                    .transact(move |tx| Ok(tx.run(&id)?.map(|r| (r.version, r.state))))
                    .await
                    .unwrap();
                if let Some((ver, state)) = run_info {
                    match self
                        .compiled
                        .version_concurrency_by_hash
                        .get(&ver)
                        .copied()
                        .flatten()
                    {
                        Some(cap) => held_capped_caps.push(cap),
                        None => {
                            // An uncapped Run that has already been polled and rested must never
                            // leak a `ConcurrencyPlace` (only an unpolled newly-repinned Run may
                            // still hold one before `release_unused_concurrency` runs).
                            let run_idx = self.run_ids.iter().position(|r| r == &place.run);
                            let polled_and_resting = run_idx.is_some_and(|i| {
                                self.has_polled[i]
                                    && self
                                        .live_drives
                                        .get(&i)
                                        .is_none_or(|d| !d.waker_flag.0.load(Ordering::SeqCst))
                            });
                            if polled_and_resting && !state.is_finished() {
                                return Err(Violation::new(
                                    ViolationKind::Leak,
                                    format!(
                                        "LEAK (Invariant 3) at {context}: uncapped Run '{}' still holds ConcurrencyPlace: {cplaces:?}",
                                        place.run
                                    ),
                                ));
                            }
                        }
                    }
                }
            } else {
                waiting_c += 1;
            }
        }
        let held_capped = held_capped_caps.len();
        if let Some(&max_cap) = held_capped_caps.iter().max()
            && held_capped > max_cap as usize
        {
            return Err(Violation::new(
                ViolationKind::Capacity,
                format!(
                    "CAPACITY (Invariant 1) at {context}: workflow concurrency has {held_capped} capped holders > max cap {max_cap}: {cplaces:?}"
                ),
            ));
        }
        let total_held = cplaces.iter().filter(|p| p.held).count();
        if waiting_c > 0 && total_held > 0 {
            self.coverage.concurrency_contended += 1;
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
            return Err(Violation::new(
                ViolationKind::Deadlock,
                format!(
                    "DEADLOCK (Invariant 2) at {context}: Run '{id}' stalled with engine error: {msg}"
                ),
            ));
        }
        self.check_unchanged_on_end_pool_invariants(context, true)
            .await?;
        Ok(())
    }

    /// Verifies PR #888 R1/R2-1 invariants across unchanged `Resume`:
    /// 1. Every permanently settled `onEnd` `within` Pool retains its raw pre-`Resume`
    ///    `settled.order` (and outcome classification, unless a `fail_epochs` rule > 0 flips it)
    ///    with zero spurious re-settlement commits masked by dense-rank compression.
    /// 2. When `check_live_deferral` is true and a direct `onEnd` host call is currently in flight
    ///    inside an unchanged settled `onEnd` `within` Pool (not held), non-enclosed unentered
    ///    Pools stay `entered_order: None`, elapsed `Sleep`s stay unsettled, and higher-order
    ///    retried `Step`s neither launch while the barrier is active nor settle before it clears.
    async fn check_unchanged_on_end_pool_invariants(
        &self,
        context: &str,
        check_live_deferral: bool,
    ) -> Result<(), Violation> {
        let (active_direct_pools, launched_during_direct, has_post_resume_fail_rule): (
            BTreeMap<usize, Vec<PoolId>>,
            Vec<(usize, String, Vec<PoolId>)>,
            Vec<bool>,
        ) = {
            let mut st = self.exec_state.borrow_mut();
            let mut direct: BTreeMap<usize, Vec<PoolId>> = BTreeMap::new();
            for (r, pools) in st.active_on_end_direct_execs.values() {
                direct.entry(*r).or_default().extend_from_slice(pools);
            }
            let launched = std::mem::take(&mut st.execs_launched_during_on_end_direct);
            let fail_rules = st
                .rules
                .iter()
                .map(|m| m.values().any(|r| r.fail_epochs.iter().any(|&e| e > 0)))
                .collect();
            (direct, launched, fail_rules)
        };
        if self.witness.unchanged_on_end_settled_pools.is_empty() {
            return Ok(());
        }
        let now = self.host.now();
        let mut by_run: BTreeMap<usize, Vec<(&str, &VersionHash, u64, bool)>> = BTreeMap::new();
        for ((idx, pool_name), (pre_ver, pre_order, pre_failed)) in
            &self.witness.unchanged_on_end_settled_pools
        {
            by_run.entry(*idx).or_default().push((
                pool_name.as_str(),
                pre_ver,
                *pre_order,
                *pre_failed,
            ));
        }

        for (idx, pools) in by_run {
            let id = self.run_ids[idx].clone();
            let (run_opt, calls, places) = self
                .host
                .transact(move |tx| Ok((tx.run(&id)?, tx.calls(&id)?, tx.run_pool_places(&id)?)))
                .await
                .unwrap();
            let Some(run) = run_opt else {
                continue;
            };
            if run.upgrade_to.is_some() {
                continue;
            }
            let mut unchanged_pool_orders: BTreeMap<&str, u64> = BTreeMap::new();
            for &(pool_name, pre_ver, pre_order, pre_failed) in &pools {
                if &run.version != pre_ver {
                    continue;
                }
                let call = calls
                    .iter()
                    .find(|c| c.on_end && c.kind == CallKind::Pool && c.name == pool_name);
                let Some(settled) = call.and_then(|c| c.settled.as_ref()) else {
                    return Err(Violation::new(
                        ViolationKind::RestartEquivalence,
                        format!(
                            "ON-END REPLAY (Invariant 4) at {context}: settled onEnd Pool '{pool_name}' on Run '{}' lost its settled record across unchanged Resume (was order {pre_order})",
                            run.id
                        ),
                    ));
                };
                let new_failed = matches!(settled.outcome, CallOutcome::Failed { .. });
                let retried_now =
                    matches!(settled.outcome, CallOutcome::Failed { retry: true, .. });
                let flipped_by_rule =
                    has_post_resume_fail_rule[idx] && (retried_now || new_failed != pre_failed);
                if flipped_by_rule {
                    continue;
                }
                if settled.order != pre_order || new_failed != pre_failed || retried_now {
                    return Err(Violation::new(
                        ViolationKind::RestartEquivalence,
                        format!(
                            "ON-END REPLAY (Invariant 4) at {context}: unchanged settled onEnd Pool '{pool_name}' on Run '{}' re-settled across Resume: raw settled_order {pre_order} -> {}, failed {pre_failed} -> {new_failed} (outcome={:?})",
                            run.id, settled.order, settled.outcome
                        ),
                    ));
                }
                unchanged_pool_orders.insert(pool_name, pre_order);
            }

            if !check_live_deferral {
                continue;
            }
            for (l_idx, call_tag, direct_pools) in &launched_during_direct {
                if *l_idx != idx {
                    continue;
                }
                let Some(outer_order) = direct_pools
                    .iter()
                    .filter(|pid| !places.iter().any(|p| p.pool == pid.name() && p.held))
                    .filter_map(|pid| unchanged_pool_orders.get(pid.name()).copied())
                    .min()
                else {
                    continue;
                };
                if let Some(&pre_ord) = self
                    .witness
                    .pre_resume_retried_steps
                    .get(&(idx, call_tag.clone()))
                    && pre_ord > outer_order
                {
                    return Err(Violation::new(
                        ViolationKind::RestartEquivalence,
                        format!(
                            "ON-END BARRIER (Invariant 4) at {context}: retried onEnd Step '{call_tag}' (pre_order={pre_ord}) on Run '{}' launched while an in-flight direct host call held barrier {outer_order}",
                            run.id
                        ),
                    ));
                }
            }
            let Some(direct_pools) = active_direct_pools.get(&idx) else {
                continue;
            };
            let barrier = direct_pools
                .iter()
                .filter(|pid| !places.iter().any(|p| p.pool == pid.name() && p.held))
                .filter_map(|pid| unchanged_pool_orders.get(pid.name()).copied())
                .min();
            let Some(outer_order) = barrier else {
                continue;
            };
            for call in &calls {
                if !call.on_end {
                    continue;
                }
                if call.kind == CallKind::Pool
                    && self
                        .witness
                        .pre_resume_unentered_pools
                        .contains(&(idx, call.name.clone()))
                    && call.entered_order.is_some()
                {
                    return Err(Violation::new(
                        ViolationKind::RestartEquivalence,
                        format!(
                            "ON-END BARRIER (Invariant 4) at {context}: unsettled onEnd Pool '{}' on Run '{}' entered (entered_order={:?}) while an in-flight direct host call held barrier {outer_order}",
                            call.name, run.id, call.entered_order
                        ),
                    ));
                }
                if call.kind == CallKind::Sleep
                    && self
                        .witness
                        .pre_resume_unsettled_sleeps
                        .contains(&(idx, call.name.clone()))
                    && call.due_at.is_some_and(|due| due <= now)
                    && call.settled.is_some()
                {
                    return Err(Violation::new(
                        ViolationKind::RestartEquivalence,
                        format!(
                            "ON-END BARRIER (Invariant 4) at {context}: elapsed onEnd Sleep '{}' on Run '{}' settled ({:?}) while an in-flight direct host call held barrier {outer_order}",
                            call.name, run.id, call.settled
                        ),
                    ));
                }
                if call.kind != CallKind::Pool
                    && let Some(&pre_ord) = self
                        .witness
                        .pre_resume_retried_steps
                        .get(&(idx, call.name.clone()))
                    && pre_ord > outer_order
                {
                    // Note: a parallel retried Step with no earlier prerequisite may legitimately
                    // start in `next_retry()` before `outer` starts replaying (leaving it
                    // `settled: None` in `Drive::ending`), so `launched_during_direct` checks
                    // launches while the barrier is active, and here we ensure it never settles.
                    let settled_prematurely = call.settled.as_ref().is_some_and(|s| {
                        s.order != pre_ord
                            || !matches!(s.outcome, CallOutcome::Failed { retry: true, .. })
                    });
                    if settled_prematurely {
                        return Err(Violation::new(
                            ViolationKind::RestartEquivalence,
                            format!(
                                "ON-END BARRIER (Invariant 4) at {context}: retried onEnd Step '{}' (pre_order={pre_ord}) on Run '{}' settled prematurely ({:?}) while an in-flight direct host call held barrier {outer_order}",
                                call.name, run.id, call.settled
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Checks Invariant 3 (Zero slot leaks) once all Runs have settled.
    async fn check_post_settle_invariants(&self) -> Result<(), Violation> {
        for pool in PoolId::ALL {
            let places = self
                .host
                .transact(move |tx| tx.pool_places(pool.name()))
                .await
                .unwrap();
            if !places.is_empty() {
                return Err(Violation::new(
                    ViolationKind::Leak,
                    format!(
                        "LEAK (Invariant 3): Pool '{}' still has places after all Runs settled: {places:?}",
                        pool.name()
                    ),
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
                return Err(Violation::new(
                    ViolationKind::Leak,
                    format!(
                        "LEAK (Invariant 3): Run '{id}' still has run_pool_places after settlement: {places:?}"
                    ),
                ));
            }
        }
        let cplaces = self
            .host
            .transact(|tx| tx.concurrency_places("example"))
            .await
            .unwrap();
        if !cplaces.is_empty() {
            return Err(Violation::new(
                ViolationKind::Leak,
                format!(
                    "LEAK (Invariant 3): workflow concurrency still has places after settlement: {cplaces:?}"
                ),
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
                    return Err(Violation::new(
                        ViolationKind::Leak,
                        format!(
                            "LEAK (Invariant 3): call timer '{call}' for Run '{run}' still armed after settlement: {timers:?}"
                        ),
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
                        return Err(Violation::new(
                            ViolationKind::Leak,
                            format!(
                                "LEAK (Invariant 3): Resume timer for settled Run '{run}' ({state:?}) still armed"
                            ),
                        ));
                    }
                }
                TimerTarget::Trigger { .. } => {}
            }
        }
        self.check_unchanged_on_end_pool_invariants("post_settle", false)
            .await?;
        Ok(())
    }
}

fn install_exec_script(host: &Rc<MemoryHost>, state: Rc<RefCell<ExecState>>) {
    let host_ref = Rc::clone(host);
    host.script_exec(move |request: ExecRequest| {
        let host = Rc::clone(&host_ref);
        let state = Rc::clone(&state);
        async move {
            let run_idx: usize = request.args[0].parse().unwrap();
            let meta: ExecMeta = serde_json::from_str(&request.args[1]).unwrap();
            let call_tag = meta.tag;
            let awaited_pools = meta.awaited_pools;
            let exec_kind = meta.kind;
            let version_tag = meta.version_tag;
            let phase = meta.phase;

            let (exec_id, run_id, version_cap, restarted_once) = state
                .borrow_mut()
                .begin_exec(run_idx, phase, exec_kind, &version_tag);

            let check_id = run_id.clone();
            let check_awaited = awaited_pools.clone();
            let check_tag = call_tag.clone();
            let check_version = version_tag.clone();
            let (retrying_failed, ownership_err, witness_r31, must_hold_awaited) = host
                .transact(move |tx| {
                    let calls = tx.calls(&check_id)?;
                    let retrying_failed = calls
                        .iter()
                        .find(|c| c.name == check_tag)
                        .and_then(|c| c.retrying.as_ref())
                        .map_or(0, |r| r.failed);

                    // R3-1 runtime witness: after a Restart, a direct `onEnd` host call executes
                    // while this Run holds a Pool ahead of a queued peer!
                    let mut witness_r31 = false;
                    if restarted_once
                        && phase == ExecPhase::OnEnd
                        && exec_kind == ExecKind::Direct
                        && check_awaited.is_empty()
                    {
                        for place in tx.run_pool_places(&check_id)? {
                            if place.held
                                && tx
                                    .pool_places(&place.pool)?
                                    .iter()
                                    .any(|p| p.run != check_id && !p.held)
                            {
                                witness_r31 = true;
                            }
                        }
                    }

                    let must_hold_awaited = if exec_kind == ExecKind::Step {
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
                                        "Run '{check_id}' executed '{check_tag}' ({exec_kind:?}) inside awaited Pool '{}' without holding it (places={places:?})",
                                        pool.name()
                                    )),
                                    witness_r31,
                                    must_hold_awaited,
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
                                witness_r31,
                                must_hold_awaited,
                            ));
                        }
                    }
                    Ok((retrying_failed, None, witness_r31, must_hold_awaited))
                })
                .await
                .unwrap();

            // Matches `engine.rs:2228-2233` (`open_top_level_host_calls` counts every direct host
            // call with `step: None`, including inside `within` in `onEnd`).
            let is_top_level_on_end_direct =
                phase == ExecPhase::OnEnd && exec_kind == ExecKind::Direct;
            let tracked_awaited_pools = if must_hold_awaited {
                awaited_pools.clone()
            } else {
                Vec::new()
            };

            let _guard = ActiveExecGuard {
                state: Rc::clone(&state),
                exec_id,
                awaited_pools: tracked_awaited_pools.clone(),
                has_concurrency: version_cap.is_some(),
                is_top_level_on_end_direct,
            };

            state.borrow_mut().register_live_exec(LiveExecInfo {
                exec_id,
                run_idx,
                call_tag: call_tag.clone(),
                is_top_level_on_end_direct,
                enclosing_awaited_pools: &awaited_pools,
                tracked_awaited_pools: &tracked_awaited_pools,
                version_cap,
                retrying_failed,
                witness_r31,
                ownership_err,
            });

            let gate = GateKey::new(run_idx, call_tag.clone());
            std::future::poll_fn(|cx| {
                let mut st = state.borrow_mut();
                if !st.gated.contains(&gate) {
                    st.pending.remove(&exec_id);
                    return Poll::Ready(());
                }
                st.pending.insert(
                    exec_id,
                    PendingExec {
                        gate: gate.clone(),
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
                    r.fail_epochs.contains(&epoch) || retrying_failed < r.fail_step_attempts_below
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
// Scenario Execution, Restart Equivalence, Shared Suite Runner, and Minimizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum EquivalenceMode {
    /// Check representative resting cut points (first + last, plus uninterrupted baseline when
    /// explicit `Restart` ops are present) on every generated schedule.
    Sampled,
    /// Check every reachable resting prefix cut point across ops & drain (forward + reverse),
    /// plus multi-cut and clock-shifted restarts.
    AllPrefixes,
}

fn map_equivalence_err(context: &str, v: Violation) -> Violation {
    Violation::new(
        ViolationKind::RestartEquivalence,
        format!("RESTART EQUIVALENCE (Invariant 4) {context}: {}", v.message),
    )
}

fn normalize_title_clock(title: &str) -> String {
    title
        .split(':')
        .map(|seg| {
            if seg.len() >= 12 && seg.bytes().all(|b| b.is_ascii_digit()) {
                "<ts>"
            } else {
                seg
            }
        })
        .collect::<Vec<_>>()
        .join(":")
}

fn normalize_metadata_clock(meta: &MetadataSnapshot) -> MetadataSnapshot {
    let mut normalized = meta.clone();
    if let MetadataChange::Title(ref title) = normalized.change {
        normalized.change = MetadataChange::Title(normalize_title_clock(title));
    }
    normalized
}

/// Compares two [`RunSnapshot`]s for full causal/journal equality while tolerating only raw
/// wall-clock `Date.now()` value shifts (in `clock_reads` values and embedded epoch-ms timestamps
/// in `title` / `MetadataChange::Title`).
fn run_matches_up_to_clock(expected: &RunSnapshot, actual: &RunSnapshot) -> bool {
    expected.state == actual.state
        && expected.end == actual.end
        && expected.result == actual.result
        && expected.error_name == actual.error_name
        && expected.error_message == actual.error_message
        && expected.title.as_deref().map(normalize_title_clock)
            == actual.title.as_deref().map(normalize_title_clock)
        && expected.tags == actual.tags
        && expected.subject == actual.subject
        && expected.calls == actual.calls
        && expected.metadata_updates.len() == actual.metadata_updates.len()
        && expected
            .metadata_updates
            .iter()
            .zip(&actual.metadata_updates)
            .all(|(e, a)| normalize_metadata_clock(e) == normalize_metadata_clock(a))
        && expected.clock_reads.len() == actual.clock_reads.len()
        && expected.clock_reads.keys().eq(actual.clock_reads.keys())
}

fn check_store_and_run_set<'a>(
    context: &str,
    expected: &'a JournalSnapshot,
    actual: &'a JournalSnapshot,
) -> Result<Vec<(&'a String, &'a RunSnapshot, &'a RunSnapshot)>, Violation> {
    if expected.store != actual.store {
        return Err(Violation::new(
            ViolationKind::RestartEquivalence,
            format!(
                "RESTART EQUIVALENCE (Invariant 4) {context} store mismatch:\n  expected: {:?}\n  actual:   {:?}",
                expected.store, actual.store
            ),
        ));
    }
    if expected.runs.len() != actual.runs.len() {
        return Err(Violation::new(
            ViolationKind::RestartEquivalence,
            format!(
                "RESTART EQUIVALENCE (Invariant 4) {context} Run set mismatch:\n  expected: {:?}\n  actual:   {:?}",
                expected.runs.keys().collect::<Vec<_>>(),
                actual.runs.keys().collect::<Vec<_>>()
            ),
        ));
    }
    let mut pairs = Vec::with_capacity(expected.runs.len());
    for (id, exp_run) in &expected.runs {
        let Some(act_run) = actual.runs.get(id) else {
            return Err(Violation::new(
                ViolationKind::RestartEquivalence,
                format!("RESTART EQUIVALENCE (Invariant 4) {context} snapshot missing Run '{id}'"),
            ));
        };
        pairs.push((id, exp_run, act_run));
    }
    Ok(pairs)
}

async fn run_and_verify(
    scenario: &Scenario,
    cache: &mut BTreeMap<String, LoadedFolder>,
    eq_mode: EquivalenceMode,
) -> Result<RunOutcomeReport, Violation> {
    let compiled = compile_scenario(scenario, cache).await;
    let mut baseline = Runner::new(scenario, &compiled).run_all(&[], 0).await?;

    // When `scenario` contains explicit `Restart` ops at resting boundaries (and no crash-only
    // transition), verify against the true uninterrupted (0-restart) baseline so replay-order
    // divergences inside `scenario`'s own restarts (such as R2-3, R3-1, or R6-2) are caught
    // directly.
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
            .map_err(|v| map_equivalence_err("uninterrupted reference failed", v))?;
        if !baseline.restarted_during_unawaited_shutdown.is_empty() {
            // An explicit Restart killed an in-flight unawaited host call after an affected Run's
            // body had already closed (`engine.rs:1045`), so relative order/trace between that
            // unawaited call and the closing call legitimately differs on affected Runs only.
            // Keep full causal `RunSnapshot` equality (up to shared-clock `Date.now()` values) for
            // unaffected peer Runs, and on affected Runs still verify `state`, `end`, `error_name`,
            // `error_message`, and settled call outcomes.
            let affected_ids: BTreeSet<&str> = baseline
                .restarted_during_unawaited_shutdown
                .iter()
                .map(|&idx| scenario.runs[idx].id.as_str())
                .collect();
            for (id, u_run, b_run) in check_store_and_run_set(
                "uninterrupted vs restarted",
                &uninterrupted.snapshot,
                &baseline.snapshot,
            )? {
                if affected_ids.contains(id.as_str()) {
                    let outcomes_match = u_run.calls.len() == b_run.calls.len()
                        && u_run.calls.iter().all(|(name, uc)| {
                            b_run.calls.get(name).is_some_and(|bc| {
                                uc.kind == bc.kind
                                    && uc.on_end == bc.on_end
                                    && uc.outcome == bc.outcome
                            })
                        });
                    if u_run.state != b_run.state
                        || u_run.end != b_run.end
                        || u_run.error_name != b_run.error_name
                        || u_run.error_message != b_run.error_message
                        || !outcomes_match
                    {
                        return Err(Violation::new(
                            ViolationKind::RestartEquivalence,
                            format!(
                                "RESTART EQUIVALENCE (Invariant 4) uninterrupted vs restarted settled outcome mismatch on Run '{id}':\n  uninterrupted: {u_run:?}\n  restarted:     {b_run:?}"
                            ),
                        ));
                    }
                } else if !run_matches_up_to_clock(u_run, b_run) {
                    // An unaffected peer Run shares the host clock (`AdvanceNextTimer` may fire on
                    // the affected Run's earlier `Resume` timer) and shared Pools, so wall-clock
                    // `Date.now()` values can shift while every causal field (`state`, `end`,
                    // `result`, `error_name`, `error_message`, `tags`, `subject`, full `calls`,
                    // metadata structure, and `ClockKey`s) must still match identically.
                    return Err(Violation::new(
                        ViolationKind::RestartEquivalence,
                        format!(
                            "RESTART EQUIVALENCE (Invariant 4) uninterrupted vs restarted snapshot mismatch on unaffected Run '{id}':\n  uninterrupted: {u_run:?}\n  restarted:     {b_run:?}"
                        ),
                    ));
                }
            }
        } else if uninterrupted.snapshot != baseline.snapshot {
            return Err(Violation::new(
                ViolationKind::RestartEquivalence,
                format!(
                    "RESTART EQUIVALENCE (Invariant 4) uninterrupted vs restarted snapshot mismatch:\n  uninterrupted: {:?}\n  restarted:     {:?}",
                    uninterrupted.snapshot, baseline.snapshot
                ),
            ));
        }
        baseline.coverage.uninterrupted_vs_restarted += 1;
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
            .map_err(|v| {
                map_equivalence_err(&format!("failed at cut {cut} (reverse={reverse})"), v)
            })?;
        if restarted.snapshot != baseline.snapshot {
            return Err(Violation::new(
                ViolationKind::RestartEquivalence,
                format!(
                    "RESTART EQUIVALENCE (Invariant 4) snapshot mismatch at cut {cut} (reverse={reverse}):\n  baseline:  {:?}\n  restarted: {:?}",
                    baseline.snapshot, restarted.snapshot
                ),
            ));
        }
        baseline.coverage.restart_equivalence_cuts += 1;
    }

    if matches!(eq_mode, EquivalenceMode::AllPrefixes) {
        if baseline.equivalence_cuts.len() >= 2 {
            let first = baseline.equivalence_cuts[0];
            let last = *baseline.equivalence_cuts.last().unwrap();
            let multi = Runner::new(scenario, &compiled)
                .run_all(&[(first, false), (last, true)], 0)
                .await
                .map_err(|v| {
                    map_equivalence_err(&format!("failed on multi-cut [{first}, {last}]"), v)
                })?;
            if multi.snapshot != baseline.snapshot {
                return Err(Violation::new(
                    ViolationKind::RestartEquivalence,
                    format!(
                        "RESTART EQUIVALENCE (Invariant 4) multi-cut [{first}, {last}] mismatch:\n  baseline:  {:?}\n  restarted: {:?}",
                        baseline.snapshot, multi.snapshot
                    ),
                ));
            }
            baseline.coverage.restart_equivalence_cuts += 1;
        }

        if let Some(&cut) = baseline.equivalence_cuts.last() {
            let shifted = Runner::new(scenario, &compiled)
                .run_all(&[(cut, false)], 5)
                .await
                .map_err(|v| {
                    map_equivalence_err(&format!("failed on clock-shifted cut {cut}"), v)
                })?;
            for (id, base_run, shift_run) in check_store_and_run_set(
                &format!("clock-shifted at cut {cut}"),
                &baseline.snapshot,
                &shifted.snapshot,
            )? {
                if !run_matches_up_to_clock(base_run, shift_run) {
                    return Err(Violation::new(
                        ViolationKind::RestartEquivalence,
                        format!(
                            "RESTART EQUIVALENCE (Invariant 4) clock-shifted divergence on Run '{id}' at cut {cut}:\n  baseline: {base_run:?}\n  shifted:  {shift_run:?}"
                        ),
                    ));
                }
            }
            baseline.coverage.restart_equivalence_cuts += 1;
        }
    }

    Ok(baseline)
}

async fn minimize_scenario(
    scenario: &Scenario,
    cache: &mut BTreeMap<String, LoadedFolder>,
    eq_mode: EquivalenceMode,
    original: &Violation,
) -> (Scenario, Violation) {
    let mut best = scenario.clone();
    let mut best_err = original.clone();

    let mut len = best.ops.len();
    while len > 1 {
        let mut candidate = best.clone();
        candidate.ops.truncate(len - 1);
        if let Err(err) = run_and_verify(&candidate, cache, eq_mode).await
            && err.kind == original.kind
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
            && err.kind == original.kind
        {
            best = candidate;
            best_err = err;
        } else {
            idx += 1;
        }
    }

    (best, best_err)
}

/// Plays a suite of generated scenarios, panicking with the minimized failing schedule on any
/// invariant violation.
async fn play_suite(scenarios: &[Scenario], eq_mode: EquivalenceMode) -> RuntimeCoverage {
    let mut cache = BTreeMap::new();
    let mut total = RuntimeCoverage::default();

    for scenario in scenarios {
        match run_and_verify(scenario, &mut cache, eq_mode).await {
            Ok(report) => {
                // Every schedule that enters at least one resting wait/gate/sleep/Pool must check
                // restart/replay equivalence (never silently skipping Invariant 4).
                if !report.equivalence_cuts.is_empty() {
                    assert!(
                        report.coverage.restart_equivalence_cuts > 0,
                        "schedule {:#018x} had resting cuts but checked 0 restart-equivalence cuts",
                        scenario.seed
                    );
                }
                if matches!(eq_mode, EquivalenceMode::AllPrefixes) {
                    assert!(
                        report.equivalence_cuts.len() >= 2,
                        "AllPrefixes schedule {:#018x} had only {} resting cut(s) {:?}; expected >= 2 so multi-cut runs",
                        scenario.seed,
                        report.equivalence_cuts.len(),
                        report.equivalence_cuts
                    );
                }
                total.merge(&report.coverage);
            }
            Err(orig) => {
                let (minimized, min_err) =
                    minimize_scenario(scenario, &mut cache, eq_mode, &orig).await;
                panic!(
                    "generated schedule failed invariant check ({:?}):\n\noriginal error:\n{}\n\nminimized error:\n{}\n\nminimized schedule:\n{}",
                    orig.kind,
                    orig.message,
                    min_err.message,
                    minimized.format_readable()
                );
            }
        }
    }

    total
}

// ---------------------------------------------------------------------------
// Compositional Program & Schedule Generators
// ---------------------------------------------------------------------------

struct NameGen(usize);

impl NameGen {
    fn new() -> Self {
        Self(0)
    }

    fn next(&mut self, prefix: &str) -> String {
        let id = self.0;
        self.0 += 1;
        format!("{prefix}{id}")
    }
}

fn pool_holder_role(pool: PoolId, sleep_secs: u32, inner_pool: Option<PoolId>) -> RoleProgram {
    let mut body = vec![sleep_op("hold", sleep_secs)];
    if let Some(inner) = inner_pool {
        body.push(within_op(inner, vec![step_op("peer_inner")]));
    } else {
        body.push(step_op("peer_work"));
    }
    RoleProgram::body_only(vec![within_op(pool, body)])
}

fn pool_waiter_role(pool: PoolId) -> RoleProgram {
    RoleProgram::body_only(vec![within_op(pool, vec![step_op("waiter_work")])])
}

/// Compositional block generator emitting nested Pools (`limit: 1` & `limit: 2`), awaited/caught/
/// unawaited `within`/`step`/`step.try`, Step retry/backoff, `sleep`, `Parallel` siblings,
/// `onEnd` direct host calls, `Store` writes, and metadata updates.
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
        let mut deferred_awaits = Vec::new();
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
                // Occasionally spawn an unawaited inner `within` inside an outer `within` and
                // defer awaiting its handle past subsequent sibling ops!
                let mut body = if depth == 0 && !nested_slice.is_empty() && self.rng.chance(1, 4) {
                    let inner = nested_slice[0];
                    let s_inner = self.names.next("us");
                    let s_outer = self.names.next("oa");
                    self.gated_tags.push(s_inner.clone());
                    deferred_awaits.push(await_h(inner.name()));
                    vec![
                        within_unawaited(inner, true, vec![seen_step(s_inner)]),
                        seen_step(s_outer),
                    ]
                } else {
                    self.gen_block(nested_slice, depth + 1)
                };
                if body.is_empty() {
                    body.push(seen_step(self.names.next("s")));
                }
                let mode = if self.rng.chance(1, 5) {
                    AwaitMode::Caught
                } else {
                    AwaitMode::Awaited
                };
                let clock = ClockHooks {
                    on_enter: self.rng.chance(2, 3),
                    on_exit: self.rng.chance(1, 3),
                    on_catch: matches!(mode, AwaitMode::Caught),
                };
                ops.push(Op::Within {
                    pool,
                    mode,
                    clock,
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
                let spawn_unawaited = depth == 0 && self.rng.chance(1, 5);
                let spawn_detached = spawn_unawaited && self.rng.chance(1, 4);
                let mode = if spawn_detached {
                    AwaitMode::Unawaited { detached: true }
                } else if spawn_unawaited {
                    AwaitMode::Unawaited { detached: false }
                } else if kind == StepKind::Step && self.rng.chance(1, 4) {
                    AwaitMode::Caught
                } else {
                    AwaitMode::Awaited
                };
                ops.push(Op::Step {
                    name: sname.clone(),
                    kind,
                    retry,
                    mode,
                    sets_seen: !spawn_detached && self.rng.chance(1, 2),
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
                if spawn_unawaited && !spawn_detached {
                    deferred_awaits.push(Op::AwaitHandle {
                        handle: sname,
                        caught: kind == StepKind::Step,
                        sets_seen: true,
                    });
                }
            } else if choice < 9 {
                let slname = self.names.next("sl");
                let duration_secs = self.rng.pick(&[0, 10, 60, 300]);
                ops.push(sleep_op(slname, duration_secs));
            } else if self.is_on_end {
                let tag = self.names.next("direct_");
                if self.rng.chance(1, 2) {
                    self.gated_tags.push(tag.clone());
                }
                ops.push(direct_exec(
                    tag,
                    if self.rng.chance(1, 2) {
                        Some(format!("oe/{}/{}", self.role_tag, self.names.next("m")))
                    } else {
                        None
                    },
                ));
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
                    vec![sleep_op(right_name, self.rng.pick(&[0, 30, 120]))]
                } else {
                    vec![step_op(right_name)]
                };
                ops.push(Op::Parallel {
                    branches: vec![left, right],
                });
            }
        }

        ops.extend(deferred_awaits);

        if !self.is_on_end && self.rng.chance(1, 3) {
            ops.push(Op::SetTags(vec!["gen".to_owned(), format!("d{depth}")]));
        }
        if !self.is_on_end && depth == 0 && self.rng.chance(1, 5) {
            ops.push(Op::SetSubject("https://example.test/pr/1".to_owned()));
        }
        ops
    }
}

/// Strips the outermost `Op::Within` wrapper in `ops`, preserving its inner steps (for upgrade
/// mutations that drop a Pool).
fn drop_first_within(ops: &[Op]) -> Vec<Op> {
    let mut out = Vec::new();
    let mut dropped = false;
    for op in ops {
        if !dropped && let Op::Within { body, .. } = op {
            dropped = true;
            out.extend(body.iter().cloned());
        } else {
            out.push(op.clone());
        }
    }
    out
}

/// Suite 1: Fully random compositional multi-Run schedules combining nested Pools (`limit: 1` &
/// `limit: 2`), awaited/unawaited calls, retries, `sleep`, `onEnd` direct host calls, `concurrency`,
/// upgrades, cancellations, and restarts.
fn gen_general_multi_run_scenario(seed: u64) -> Scenario {
    let mut rng = Rng(seed);
    let run_count = 3 + rng.below(2);
    let concurrency = rng.pick(&[None, None, Some(1), Some(2)]);
    let resume_after_secs = if rng.chance(1, 2) {
        vec![30, 60]
    } else {
        vec![]
    };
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
            let gate = GateKey::new(r, tag);
            initial_gates.insert(gate.clone());
            all_gates.push(gate);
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
        resume_after_secs: resume_after_secs.clone(),
        roles: roles.clone(),
    };
    let with_upgrade = rng.chance(1, 3);
    let mut versions = vec![v0];
    if with_upgrade {
        let mut v1_roles = roles;
        if let Some(r0) = v1_roles.get_mut("r0") {
            r0.body = drop_first_within(&r0.body);
        }
        let v1_conc = match concurrency {
            None => Some(2),
            Some(1) => Some(2),
            Some(_) => None,
        };
        versions.push(WorkflowVersion {
            tag: "v1".to_owned(),
            concurrency: v1_conc,
            resume_after_secs,
            roles: v1_roles,
        });
    }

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

    let mut upgraded = false;
    let interleave_steps = 4 + rng.below(5);
    for _ in 0..interleave_steps {
        match rng.below(8) {
            0..=1 if !all_gates.is_empty() => {
                let idx = rng.below(all_gates.len());
                let gate = all_gates.remove(idx);
                ops.push(ScheduleOp::ReleaseExec(gate));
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
            5 if with_upgrade && !upgraded => {
                upgraded = true;
                ops.push(ScheduleOp::DeployVersion { version: 1 });
                if rng.chance(1, 3) {
                    ops.push(ScheduleOp::ResumeLatest { run: 0 });
                } else {
                    ops.push(ScheduleOp::Upgrade { run: 0 });
                }
                ops.push(ScheduleOp::PollAll { reverse: false });
            }
            6 if rng.chance(1, 3) => {
                let run = rng.below(run_count);
                ops.push(ScheduleOp::Cancel {
                    run,
                    reason: format!("cancel-r{run}"),
                });
                // Poll in either order to stress cancellation handoff against queued Pool waiters.
                ops.push(ScheduleOp::PollAll {
                    reverse: rng.chance(1, 2),
                });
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
        suite: "general_multi_run",
        versions,
        runs,
        initial_gates,
        ops,
        allow_held_end: true,
        compare_without_restarts: !with_upgrade,
    }
}

/// Suite 2: Parameterized generator over unawaited handles (`within`, `step`, `step.try`,
/// detached `step`), settled outer Pools, AB-BA peers, queued reacquisition cancellation, and
/// `resume_latest` moving unawaited handles inside `outer` (covers B4/R2-1a, R4-1, R5-1, R6-1).
fn gen_unawaited_reacquisition_scenario(seed: u64, bucket: usize) -> Scenario {
    let mut rng = Rng(seed);
    let concurrency = rng.pick(&[None, Some(2), Some(3)]);
    let reverse_poll = rng.chance(1, 2);

    match bucket % 6 {
        // 0: Detached failing step inside already-ended `within`, retried while peer holds Pool.
        0 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1, PoolId::P2]);
            let peer_sleep = rng.pick(&[120, 300]);
            let v0 = WorkflowVersion::new(
                "v0",
                concurrency,
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram::body_only(vec![within_clock(
                            pool,
                            ClockHooks {
                                on_enter: true,
                                ..ClockHooks::default()
                            },
                            vec![unawaited_step("detached", StepKind::Step, true)],
                        )]),
                    ),
                    ("r1".to_owned(), pool_holder_role(pool, peer_sleep, None)),
                ],
            );
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::GateExec(GateKey::new(0, "detached")),
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 },
            ];
            if rng.chance(1, 2) {
                ops.push(ScheduleOp::Restart {
                    reverse_reattach: reverse_poll,
                });
            }
            ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "detached")));
            ops.push(ScheduleOp::PollRun { run: 0 });
            Scenario {
                seed,
                suite: "unawaited_and_reacquisition",
                versions: vec![v0],
                runs: run_plans(
                    2,
                    [(0, BTreeMap::from([("detached".to_owned(), fail_epoch(0))]))],
                ),
                initial_gates: BTreeSet::new(),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 1: Unawaited held inner Pool inside settled outer Pool on crash/restart (body or onEnd
        //    with direct host call, varying Pool pairs & optional extra FIFO waiter).
        1 => {
            let in_on_end = rng.chance(1, 2);
            let (outer, inner) = rng.pick(&[
                (PoolId::P0, PoolId::P1),
                (PoolId::P1, PoolId::P0),
                (PoolId::P0, PoolId::P2),
            ]);
            let extra_waiter = rng.chance(1, 2);
            let outer_body = vec![
                within_unawaited(inner, true, vec![seen_step("slow")]),
                if in_on_end {
                    direct_exec("outer_direct", None)
                } else {
                    seen_step("a")
                },
            ];
            let r1_outer_body = if inner.limit() == 1 && rng.chance(1, 2) {
                vec![within_op(inner, vec![step_op("r1_work")])]
            } else {
                vec![sleep_op("hold_outer", 120)]
            };
            let mut roles = vec![
                (
                    "r0".to_owned(),
                    RoleProgram::placed(
                        in_on_end,
                        vec![within_op(outer, outer_body), await_h(inner.name())],
                    ),
                ),
                (
                    "r1".to_owned(),
                    RoleProgram::placed(in_on_end, vec![within_op(outer, r1_outer_body)]),
                ),
            ];
            if extra_waiter {
                roles.push((
                    "r2".to_owned(),
                    RoleProgram::placed(
                        in_on_end,
                        vec![within_op(inner, vec![step_op("r2_work")])],
                    ),
                ));
            }
            let run_count = roles.len();
            let v0 = WorkflowVersion::new("v0", concurrency, vec![], roles);
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
            ];
            if extra_waiter {
                ops.push(ScheduleOp::StartRun { run: 2 });
                ops.push(ScheduleOp::PollRun { run: 2 });
            }
            if in_on_end {
                ops.push(ScheduleOp::GateExec(GateKey::new(0, "outer_direct")));
            }
            ops.push(ScheduleOp::Restart {
                reverse_reattach: reverse_poll,
            });
            ops.push(ScheduleOp::Advance {
                secs: rng.pick(&[30, 60, 120]),
            });
            ops.push(ScheduleOp::PollAll { reverse: true });
            if in_on_end {
                ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")));
                ops.push(ScheduleOp::PollAll { reverse: false });
            }
            ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "slow")));
            ops.push(ScheduleOp::PollAll { reverse: false });
            Scenario {
                seed,
                suite: "unawaited_and_reacquisition",
                versions: vec![v0],
                runs: run_plans(run_count, []),
                initial_gates: BTreeSet::from([GateKey::new(0, "slow")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: !in_on_end,
            }
        }
        // 2 & 3: Retried/unsettled unawaited `within` / `step` / `step.try` inside `other -> outer`
        //        with `order(outer) < order(unawaited)` and an AB-BA peer holding `outer -> other`.
        2 | 3 => {
            let (other, outer, inner) = rng.pick(&[
                (PoolId::P0, PoolId::P1, PoolId::P2),
                (PoolId::P1, PoolId::P0, PoolId::P3),
            ]);
            let kind_pick = if bucket % 6 == 3 { 2 } else { rng.below(3) };
            let (unawaited_op, handle_name, fail_tag, is_step_try) = match kind_pick {
                0 => (
                    within_unawaited(inner, true, vec![seen_step("slow")]),
                    inner.name().to_owned(),
                    "slow".to_owned(),
                    false,
                ),
                1 => (
                    unawaited_step("slow", StepKind::Step, false),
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
            let mut inner_body = vec![within_op(outer, vec![unawaited_op, seen_step("a")])];
            if is_step_try {
                inner_body.push(step_op("after_try"));
            }
            inner_body.push(await_h(handle_name));
            let v0 = WorkflowVersion::new(
                "v0",
                concurrency,
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram::body_only(vec![within_op(other, inner_body)]),
                    ),
                    ("r1".to_owned(), pool_holder_role(outer, 120, Some(other))),
                ],
            );
            let mut r0_rules = BTreeMap::new();
            let mut initial_gates = BTreeSet::new();
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
            ];
            if is_step_try {
                r0_rules.insert(fail_tag.clone(), fail_step_attempts(1));
                r0_rules.insert("after_try".to_owned(), fail_epoch(0));
            } else {
                r0_rules.insert(fail_tag.clone(), fail_epoch(0));
                initial_gates.insert(GateKey::new(0, fail_tag.clone()));
                ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, fail_tag.clone())));
                ops.push(ScheduleOp::PollRun { run: 0 });
            }
            ops.extend([
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::GateExec(GateKey::new(0, fail_tag.clone())),
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 },
            ]);
            if is_step_try {
                ops.push(ScheduleOp::Advance { secs: 30 });
                ops.push(ScheduleOp::PollRun { run: 0 });
                ops.push(ScheduleOp::Advance { secs: 90 });
            } else {
                ops.push(ScheduleOp::Advance { secs: 120 });
            }
            ops.extend([
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::ReleaseExec(GateKey::new(0, fail_tag)),
                ScheduleOp::PollAll {
                    reverse: reverse_poll,
                },
            ]);
            Scenario {
                seed,
                suite: "unawaited_and_reacquisition",
                versions: vec![v0],
                runs: run_plans(2, [(0, r0_rules)]),
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 4: Fast-failing unawaited step (`order(slow) < order(outer)`) cancelling queued
        //    reacquisition on `PoolEnded` (both `Done` in body with AB-BA peer and `Error` in onEnd).
        4 => {
            let error_in_on_end = rng.chance(1, 2);
            let (other, outer) = rng.pick(&[(PoolId::P0, PoolId::P1), (PoolId::P1, PoolId::P0)]);
            let mut r0_rules = BTreeMap::from([("slow".to_owned(), fail_epoch(0))]);
            if error_in_on_end {
                r0_rules.insert("after_a".to_owned(), fail_epoch(1));
                let v0 = WorkflowVersion::new(
                    "v0",
                    concurrency,
                    vec![],
                    [
                        (
                            "r0".to_owned(),
                            RoleProgram::on_end_only(vec![
                                within_op(
                                    outer,
                                    vec![
                                        unawaited_step("slow", StepKind::Step, false),
                                        seen_step("a"),
                                        direct_exec("after_a", None),
                                    ],
                                ),
                                await_h("slow"),
                            ]),
                        ),
                        (
                            "r1".to_owned(),
                            RoleProgram::on_end_only(vec![within_op(
                                outer,
                                vec![sleep_op("hold", 300)],
                            )]),
                        ),
                        (
                            "r2".to_owned(),
                            RoleProgram::on_end_only(vec![within_op(
                                outer,
                                vec![step_op("r2_work")],
                            )]),
                        ),
                    ],
                );
                let ops = vec![
                    ScheduleOp::StartRun { run: 0 },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "a")),
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::StartRun { run: 1 },
                    ScheduleOp::PollRun { run: 1 },
                    ScheduleOp::GateExec(GateKey::new(0, "after_a")),
                    ScheduleOp::Resume { run: 0 },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::StartRun { run: 2 },
                    ScheduleOp::PollRun { run: 2 },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "after_a")),
                    ScheduleOp::PollRun { run: 0 },
                ];
                Scenario {
                    seed,
                    suite: "unawaited_and_reacquisition",
                    versions: vec![v0],
                    runs: run_plans(3, [(0, r0_rules)]),
                    initial_gates: BTreeSet::from([GateKey::new(0, "a")]),
                    ops,
                    allow_held_end: true,
                    compare_without_restarts: true,
                }
            } else {
                let v0 = WorkflowVersion::new(
                    "v0",
                    concurrency,
                    vec![],
                    [
                        (
                            "r0".to_owned(),
                            RoleProgram::body_only(vec![within_op(
                                other,
                                vec![
                                    within_op(
                                        outer,
                                        vec![
                                            unawaited_step("slow", StepKind::Step, false),
                                            seen_step("a"),
                                        ],
                                    ),
                                    await_h("slow"),
                                ],
                            )]),
                        ),
                        ("r1".to_owned(), pool_holder_role(outer, 120, Some(other))),
                    ],
                );
                let ops = vec![
                    ScheduleOp::StartRun { run: 0 },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "a")),
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::StartRun { run: 1 },
                    ScheduleOp::PollRun { run: 1 },
                    ScheduleOp::GateExec(GateKey::new(0, "slow")),
                    ScheduleOp::Resume { run: 0 },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::Advance { secs: 120 },
                    ScheduleOp::PollRun { run: 1 },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "slow")),
                    ScheduleOp::PollAll {
                        reverse: reverse_poll,
                    },
                ];
                Scenario {
                    seed,
                    suite: "unawaited_and_reacquisition",
                    versions: vec![v0],
                    runs: run_plans(2, [(0, r0_rules)]),
                    initial_gates: BTreeSet::from([GateKey::new(0, "a")]),
                    ops,
                    allow_held_end: false,
                    compare_without_restarts: true,
                }
            }
        }
        // 5: `resume_latest` moving `await h_inner` inside `within(outer)` — must reacquire `outer`
        //    before `inner` (body AB-BA AND onEnd direct-exec limit:1 mutual exclusion).
        _ => {
            let in_on_end = rng.chance(1, 2);
            let (outer, inner) = (PoolId::P0, PoolId::P1);
            let inner_work = if in_on_end {
                direct_exec("inner_exec", None)
            } else {
                seen_step("inner_exec")
            };
            let v0_r0 = vec![
                within_op(
                    outer,
                    vec![
                        within_unawaited(inner, false, vec![inner_work.clone()]),
                        seen_step("a"),
                    ],
                ),
                await_h(inner.name()),
            ];
            let v1_r0 = vec![within_op(
                outer,
                vec![
                    within_unawaited(inner, false, vec![inner_work]),
                    seen_step("a"),
                    await_h(inner.name()),
                ],
            )];
            let r1_ops = vec![within_op(
                outer,
                vec![
                    sleep_op("hold", rng.pick(&[180, 300])),
                    if in_on_end {
                        direct_exec("r1_done", None)
                    } else {
                        within_op(inner, vec![step_op("r1_inner")])
                    },
                ],
            )];
            let mk_v = |tag: &str, r0_ops: Vec<Op>| {
                WorkflowVersion::new(
                    tag,
                    concurrency,
                    vec![],
                    [
                        ("r0".to_owned(), RoleProgram::placed(in_on_end, r0_ops)),
                        (
                            "r1".to_owned(),
                            RoleProgram::placed(in_on_end, r1_ops.clone()),
                        ),
                    ],
                )
            };
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "inner_exec")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::AdvanceNextTimer,
                ScheduleOp::PollAll {
                    reverse: reverse_poll,
                },
            ];
            Scenario {
                seed,
                suite: "unawaited_and_reacquisition",
                versions: vec![mk_v("v0", v0_r0), mk_v("v1", v1_r0)],
                runs: run_plans(
                    2,
                    [(
                        0,
                        BTreeMap::from([("inner_exec".to_owned(), fail_epoch(0))]),
                    )],
                ),
                initial_gates: BTreeSet::from([GateKey::new(0, "inner_exec")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
    }
}

/// Suite 3: Parameterized generator over workflow upgrades & concurrency transitions
/// (dropped held Pools across crash/repin, uncapped -> concurrency-capped AB-BA avoidance,
/// concurrency cap changes, and 3-version reacquisition upgrades).
fn gen_upgrade_and_concurrency_scenario(seed: u64, bucket: usize) -> Scenario {
    let mut rng = Rng(seed);
    match bucket % 4 {
        // 0: Dropped held Pool on `Upgrade+Restart` or `RepinAfterCrash` (post-`Loaded::begin`).
        0 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let use_repin = rng.chance(2, 3);
            let conc = rng.pick(&[None, Some(2)]);
            let v0 = WorkflowVersion::new(
                "v0",
                conc,
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram::body_only(vec![within_clock(
                            pool,
                            ClockHooks {
                                on_enter: true,
                                ..ClockHooks::default()
                            },
                            vec![seen_step("a"), seen_step("b")],
                        )]),
                    ),
                    ("r1".to_owned(), pool_waiter_role(pool)),
                ],
            );
            let v1 = WorkflowVersion::new(
                "v1",
                conc,
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram::body_only(vec![seen_step("a"), sleep_op("v1_nap", 3600)]),
                    ),
                    ("r1".to_owned(), pool_waiter_role(pool)),
                ],
            );
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::DeployVersion { version: 1 },
            ];
            if use_repin {
                ops.push(ScheduleOp::RepinAfterCrash { run: 0, version: 1 });
            } else {
                ops.push(ScheduleOp::Upgrade { run: 0 });
                ops.push(ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                });
            }
            ops.push(ScheduleOp::PollRun { run: 0 });
            ops.push(ScheduleOp::PollRun { run: 1 });
            Scenario {
                seed,
                suite: "upgrade_and_concurrency",
                versions: vec![v0, v1],
                runs: run_plans(2, []),
                initial_gates: BTreeSet::from([GateKey::new(0, "b")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
            }
        }
        // 1: Uncapped Pool holder upgraded to `concurrency: 1|2` while peers hold concurrency and
        //    queue on the same Pool.
        1 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let cap = rng.pick(&[1, 1, 2]);
            let run_count = (cap as usize) + 1;
            let body = vec![within_clock(
                pool,
                ClockHooks {
                    on_enter: true,
                    ..ClockHooks::default()
                },
                vec![seen_step("a"), seen_step("b")],
            )];
            let mk_roles = || {
                (0..run_count)
                    .map(|i| (format!("r{i}"), RoleProgram::body_only(body.clone())))
                    .collect::<Vec<_>>()
            };
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::DeployVersion { version: 1 },
            ];
            for r in 1..run_count {
                ops.push(ScheduleOp::StartRun { run: r });
                ops.push(ScheduleOp::PollRun { run: r });
            }
            ops.push(ScheduleOp::Upgrade { run: 0 });
            ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "a")));
            ops.push(ScheduleOp::PollRun { run: 0 });
            ops.push(ScheduleOp::PollAll {
                reverse: rng.chance(1, 2),
            });
            Scenario {
                seed,
                suite: "upgrade_and_concurrency",
                versions: vec![
                    WorkflowVersion::new("v0", None, vec![], mk_roles()),
                    WorkflowVersion::new("v1", Some(cap), vec![], mk_roles()),
                ],
                runs: run_plans(run_count, []),
                initial_gates: BTreeSet::from([GateKey::new(0, "a")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
            }
        }
        // 2: Concurrency-waiting Run upgraded to uncapped or higher cap (`1 -> 2`).
        2 => {
            let to_uncapped = rng.chance(1, 2);
            let pool = rng.pick(&[PoolId::P0, PoolId::P2]);
            let mk_roles = || {
                (0..3)
                    .map(|i| {
                        (
                            format!("r{i}"),
                            RoleProgram::body_only(vec![within_op(pool, vec![seen_step("work")])]),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let use_repin_uncapped = to_uncapped && rng.chance(1, 2);
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::StartRun { run: 2 },
            ];
            if use_repin_uncapped {
                // Exercises `RepinAfterCrash` from concurrency-capped -> uncapped while `r0`
                // still holds a `ConcurrencyPlace` (validating `drop_live_engine` resets
                // `has_polled` before `release_unused_concurrency` runs on next drive).
                ops.push(ScheduleOp::RepinAfterCrash { run: 0, version: 1 });
                ops.push(ScheduleOp::PollRun { run: 0 });
                ops.push(ScheduleOp::PollRun { run: 1 });
            } else {
                ops.push(ScheduleOp::Upgrade { run: 1 });
                ops.push(ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                });
            }
            ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "work")));
            ops.push(ScheduleOp::PollAll { reverse: false });
            Scenario {
                seed,
                suite: "upgrade_and_concurrency",
                versions: vec![
                    WorkflowVersion::new("v0", Some(1), vec![], mk_roles()),
                    WorkflowVersion::new(
                        "v1",
                        if to_uncapped { None } else { Some(2) },
                        vec![],
                        mk_roles(),
                    ),
                ],
                runs: run_plans(3, []),
                initial_gates: BTreeSet::from([GateKey::new(0, "work")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
            }
        }
        // 3: 3-version (`v0 -> v1 -> v2`) crash while holding a reacquired settled Pool beside a
        //    higher-order sibling, then removing the added step or dropping the Pool in `v2`.
        _ => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let drop_in_v2 = rng.chance(1, 2);
            let mk_v = |tag: &str, within_body: Option<Vec<Op>>, tail_throw: bool| {
                let left = match within_body {
                    Some(inner) => vec![within_clock(
                        pool,
                        ClockHooks {
                            on_exit: true,
                            ..ClockHooks::default()
                        },
                        inner,
                    )],
                    None => vec![seen_step("a")],
                };
                let mut r0_body = vec![Op::Parallel {
                    branches: vec![left, vec![seen_step("late_sib")]],
                }];
                if tail_throw {
                    r0_body.push(Op::Throw("boom after".to_owned()));
                }
                WorkflowVersion::new(
                    tag,
                    None,
                    vec![],
                    [
                        ("r0".to_owned(), RoleProgram::body_only(r0_body)),
                        ("r1".to_owned(), pool_waiter_role(pool)),
                    ],
                )
            };
            let v0 = mk_v("v0", Some(vec![seen_step("a")]), true);
            let v1 = mk_v("v1", Some(vec![seen_step("a"), seen_step("b")]), false);
            let v2 = if drop_in_v2 {
                mk_v("v2", None, false)
            } else {
                mk_v("v2", Some(vec![seen_step("a")]), false)
            };
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "late_sib")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                },
                ScheduleOp::Advance { secs: 300 },
                ScheduleOp::DeployVersion { version: 2 },
                ScheduleOp::Upgrade { run: 0 },
                ScheduleOp::PollAll { reverse: true },
            ];
            Scenario {
                seed,
                suite: "upgrade_and_concurrency",
                versions: vec![v0, v1, v2],
                runs: run_plans(2, []),
                initial_gates: BTreeSet::from([GateKey::new(0, "late_sib"), GateKey::new(0, "b")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: false,
            }
        }
    }
}

/// Suite 4: Parameterized generator over `onEnd` direct host calls + held Pools across restarts
/// (R3-1), cancellations into `onEnd` under `concurrency`, `Waiting -> Running` `onEnd` upgrades,
/// and unchanged `Resume` replay of settled `onEnd` `within` Pools alongside gated direct host
/// calls and concurrent recorded, live, and retried calls (PR #888 R1/R2-1).
fn gen_on_end_scenario(seed: u64, bucket: usize) -> Scenario {
    let mut rng = Rng(seed);
    let sub = bucket / 6;
    match bucket % 6 {
        // 0: R3-1 — restart while direct `onEnd` exec (+ Store) stays gated ahead of a held Pool
        //    with a queued peer, both keeping and dropping the Pool on upgrade.
        0 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let drop_on_v1 = rng.chance(1, 2);
            let conc = rng.pick(&[None, Some(2)]);
            let v0 = WorkflowVersion::new(
                "v0",
                conc,
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram::on_end_only(vec![
                            direct_exec("prep", Some("r31/r0/marker".to_owned())),
                            Op::Parallel {
                                branches: vec![
                                    vec![within_clock(
                                        pool,
                                        ClockHooks {
                                            on_enter: true,
                                            ..ClockHooks::default()
                                        },
                                        vec![seen_step("s")],
                                    )],
                                    vec![seen_step("fast")],
                                ],
                            },
                        ]),
                    ),
                    (
                        "r1".to_owned(),
                        RoleProgram::on_end_only(vec![within_op(pool, vec![step_op("r1_s")])]),
                    ),
                ],
            );
            let mut versions = vec![v0];
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::GateExec(GateKey::new(0, "prep")),
            ];
            if drop_on_v1 {
                versions.push(WorkflowVersion::new(
                    "v1",
                    conc,
                    vec![],
                    [
                        (
                            "r0".to_owned(),
                            RoleProgram::on_end_only(vec![
                                direct_exec("prep", None),
                                sleep_op("v1_wait", 3600),
                            ]),
                        ),
                        (
                            "r1".to_owned(),
                            RoleProgram::on_end_only(vec![within_op(pool, vec![step_op("r1_s")])]),
                        ),
                    ],
                ));
                ops.extend([
                    ScheduleOp::DeployVersion { version: 1 },
                    ScheduleOp::RepinAfterCrash { run: 0, version: 1 },
                    ScheduleOp::PollAll { reverse: true },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "prep")),
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::PollRun { run: 1 },
                ]);
            } else {
                ops.extend([
                    ScheduleOp::Advance {
                        secs: rng.pick(&[60, 180]),
                    },
                    ScheduleOp::Restart {
                        reverse_reattach: true,
                    },
                    ScheduleOp::PollRun { run: 1 },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "prep")),
                    ScheduleOp::ReleaseExec(GateKey::new(0, "s")),
                    ScheduleOp::PollAll { reverse: false },
                ]);
            }
            Scenario {
                seed,
                suite: "on_end_direct_host_calls",
                versions,
                runs: run_plans(2, []),
                initial_gates: BTreeSet::from([GateKey::new(0, "s")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: !drop_on_v1,
            }
        }
        // 1: Cancel during body holding a Pool -> runs `onEnd` direct host call + Pool under
        //    Workflow `concurrency` cap.
        1 => {
            let cap = rng.pick(&[Some(1), Some(2)]);
            let body_pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let cleanup_pool = rng.pick(&[PoolId::P2, PoolId::P3]);
            let v0 = WorkflowVersion::new(
                "v0",
                cap,
                vec![],
                (0..3).map(|i| {
                    (
                        format!("r{i}"),
                        RoleProgram {
                            body: vec![within_clock(
                                body_pool,
                                ClockHooks {
                                    on_enter: true,
                                    ..ClockHooks::default()
                                },
                                vec![seen_step("body_work")],
                            )],
                            on_end: Some(vec![
                                direct_exec("cleanup_direct", Some(format!("cancel/r{i}"))),
                                within_op(cleanup_pool, vec![step_op("cleanup_step")]),
                            ]),
                        },
                    )
                }),
            );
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
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::PollAll {
                    reverse: rng.chance(1, 2),
                },
                ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                },
                ScheduleOp::ReleaseExec(GateKey::new(0, "cleanup_direct")),
                ScheduleOp::PollAll { reverse: false },
            ];
            Scenario {
                seed,
                suite: "on_end_direct_host_calls",
                versions: vec![v0],
                runs: run_plans(3, []),
                initial_gates: BTreeSet::from([
                    GateKey::new(0, "body_work"),
                    GateKey::new(0, "cleanup_direct"),
                ]),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 2: Upgrading a Waiting `onEnd` to a direct host call OR resuming a paused `onEnd` under
        //    Workflow `concurrency: 1`.
        2 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let hold_secs = rng.pick(&[120, 180]);
            let v0 = WorkflowVersion::new(
                "v0",
                Some(2),
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram {
                            body: vec![within_op(pool, vec![sleep_op("hold", hold_secs)])],
                            on_end: Some(vec![]),
                        },
                    ),
                    (
                        "r1".to_owned(),
                        RoleProgram::on_end_only(vec![within_op(
                            pool,
                            vec![direct_exec("v0_clean", None)],
                        )]),
                    ),
                ],
            );
            let v1 = WorkflowVersion::new(
                "v1",
                Some(2),
                vec![],
                [
                    ("r0".to_owned(), v0.roles["r0"].clone()),
                    (
                        "r1".to_owned(),
                        RoleProgram::on_end_only(vec![direct_exec(
                            "direct_clean",
                            Some("oe/r1/direct".to_owned()),
                        )]),
                    ),
                ],
            );
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::Upgrade { run: 1 },
                ScheduleOp::Advance {
                    secs: hold_secs as u64,
                },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                },
                ScheduleOp::ReleaseExec(GateKey::new(1, "direct_clean")),
                ScheduleOp::PollAll { reverse: false },
            ];
            Scenario {
                seed,
                suite: "on_end_direct_host_calls",
                versions: vec![v0, v1],
                runs: run_plans(2, []),
                initial_gates: BTreeSet::from([GateKey::new(1, "direct_clean")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 3: PR #888 R1 (a) — unchanged `Resume` with a gated `DirectExec` inside an
        //    already-settled `onEnd` `within` Pool concurrently with recorded sibling/enclosed
        //    `Step` and `within` calls (`Candidate::Call`, `PoolReplayStart`, `PoolLiveStart`,
        //    and `PoolAcquiredStart`).
        3 => {
            let store_key = rng.chance(1, 2).then(|| "r1/direct/marker".to_owned());
            let with_restart = rng.chance(1, 2);
            match sub % 4 {
                // `Candidate::Call`: enclosed higher-order settled `Step` (`late`).
                0 => {
                    let outer = rng.pick(&[PoolId::P0, PoolId::P1, PoolId::P2]);
                    let v0 = WorkflowVersion::new(
                        "v0",
                        None,
                        vec![],
                        [(
                            "r0".to_owned(),
                            RoleProgram::on_end_only(vec![
                                within_clock(
                                    outer,
                                    ClockHooks {
                                        on_exit: true,
                                        ..ClockHooks::default()
                                    },
                                    vec![
                                        unawaited_step("late", StepKind::Step, false),
                                        direct_exec("outer_direct", store_key),
                                    ],
                                ),
                                await_h("late"),
                                step_op("boom"),
                            ]),
                        )],
                    );
                    let mut ops = vec![
                        ScheduleOp::StartRun { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "late")),
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::GateExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::Resume { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                    ];
                    if with_restart {
                        ops.push(ScheduleOp::Restart {
                            reverse_reattach: rng.chance(1, 2),
                        });
                    }
                    ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")));
                    ops.push(ScheduleOp::PollAll { reverse: false });
                    Scenario {
                        seed,
                        suite: "on_end_direct_host_calls",
                        versions: vec![v0],
                        runs: run_plans(
                            1,
                            [(0, BTreeMap::from([("boom".to_owned(), fail_epoch(0))]))],
                        ),
                        initial_gates: BTreeSet::from([GateKey::new(0, "late")]),
                        ops,
                        allow_held_end: false,
                        compare_without_restarts: true,
                    }
                }
                // `Candidate::PoolReplayStart`: enclosed higher-order settled `within(inner)`.
                1 => {
                    let (outer, inner) =
                        rng.pick(&[(PoolId::P0, PoolId::P1), (PoolId::P2, PoolId::P0)]);
                    let v0 = WorkflowVersion::new(
                        "v0",
                        None,
                        vec![],
                        [
                            (
                                "r0".to_owned(),
                                RoleProgram::on_end_only(vec![
                                    within_clock(
                                        outer,
                                        ClockHooks {
                                            on_exit: true,
                                            ..ClockHooks::default()
                                        },
                                        vec![
                                            within_unawaited(
                                                inner,
                                                false,
                                                vec![step_op("inner_s")],
                                            ),
                                            direct_exec("outer_direct", store_key),
                                        ],
                                    ),
                                    await_h(inner.name()),
                                    step_op("boom"),
                                ]),
                            ),
                            (
                                "r1".to_owned(),
                                RoleProgram::on_end_only(vec![within_op(
                                    inner,
                                    vec![step_op("hold_inner")],
                                )]),
                            ),
                        ],
                    );
                    let mut ops = vec![
                        ScheduleOp::StartRun { run: 1 },
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::StartRun { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(1, "hold_inner")),
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::GateExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::Resume { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                    ];
                    if with_restart {
                        ops.push(ScheduleOp::Restart {
                            reverse_reattach: rng.chance(1, 2),
                        });
                    }
                    ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")));
                    ops.push(ScheduleOp::PollAll { reverse: false });
                    Scenario {
                        seed,
                        suite: "on_end_direct_host_calls",
                        versions: vec![v0],
                        runs: run_plans(
                            2,
                            [(0, BTreeMap::from([("boom".to_owned(), fail_epoch(0))]))],
                        ),
                        initial_gates: BTreeSet::from([GateKey::new(1, "hold_inner")]),
                        ops,
                        allow_held_end: false,
                        compare_without_restarts: true,
                    }
                }
                // `Candidate::PoolLiveStart`: non-enclosed sibling `within(sib_pool)` held
                // unsettled across `Restart` and retried across unchanged `Resume`.
                2 => {
                    let (outer, sib_pool) =
                        rng.pick(&[(PoolId::P0, PoolId::P1), (PoolId::P1, PoolId::P0)]);
                    let v0 = WorkflowVersion::new(
                        "v0",
                        None,
                        vec![],
                        [
                            (
                                "r0".to_owned(),
                                RoleProgram::on_end_only(vec![Op::Parallel {
                                    branches: vec![
                                        vec![within_op(
                                            outer,
                                            vec![direct_exec("outer_direct", store_key)],
                                        )],
                                        vec![within_op(
                                            sib_pool,
                                            vec![
                                                direct_exec("sib_direct", None),
                                                step_op("sib_work"),
                                            ],
                                        )],
                                    ],
                                }]),
                            ),
                            (
                                "r1".to_owned(),
                                RoleProgram::on_end_only(vec![within_op(
                                    sib_pool,
                                    vec![step_op("hold_sib")],
                                )]),
                            ),
                        ],
                    );
                    let ops = vec![
                        ScheduleOp::StartRun { run: 1 },
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::StartRun { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(1, "hold_sib")),
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::GateExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::Restart {
                            reverse_reattach: rng.chance(1, 2),
                        },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::ReleaseExec(GateKey::new(0, "sib_direct")),
                        ScheduleOp::PollAll { reverse: false },
                        ScheduleOp::GateExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::Resume { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::PollAll { reverse: false },
                    ];
                    Scenario {
                        seed,
                        suite: "on_end_direct_host_calls",
                        versions: vec![v0],
                        runs: run_plans(
                            2,
                            [(0, BTreeMap::from([("sib_work".to_owned(), fail_epoch(0))]))],
                        ),
                        initial_gates: BTreeSet::from([
                            GateKey::new(1, "hold_sib"),
                            GateKey::new(0, "sib_direct"),
                        ]),
                        ops,
                        allow_held_end: false,
                        compare_without_restarts: true,
                    }
                }
                // `Candidate::PoolAcquiredStart`: waiting sibling `within(sib_pool)` with
                // `entered_order > outer.settled.order` acquires in `poll_waiting_pools` while
                // `outer_direct` is still in flight on unchanged `Resume`.
                _ => {
                    let (outer, sib_pool) =
                        rng.pick(&[(PoolId::P0, PoolId::P1), (PoolId::P2, PoolId::P1)]);
                    let v0 = WorkflowVersion::new(
                        "v0",
                        None,
                        vec![],
                        [
                            (
                                "r0".to_owned(),
                                RoleProgram::on_end_only(vec![Op::Parallel {
                                    branches: vec![
                                        vec![within_op(
                                            outer,
                                            vec![direct_exec("outer_direct", store_key)],
                                        )],
                                        vec![within_op(sib_pool, vec![step_op("sib_work")])],
                                    ],
                                }]),
                            ),
                            (
                                "r1".to_owned(),
                                RoleProgram::on_end_only(vec![within_op(
                                    sib_pool,
                                    vec![step_op("hold_sib")],
                                )]),
                            ),
                            (
                                "r2".to_owned(),
                                RoleProgram::on_end_only(vec![within_op(
                                    sib_pool,
                                    vec![step_op("hold_sib2")],
                                )]),
                            ),
                        ],
                    );
                    let ops = vec![
                        ScheduleOp::StartRun { run: 1 },
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::StartRun { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(1, "hold_sib")),
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "sib_work")),
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::GateExec(GateKey::new(2, "hold_sib2")),
                        ScheduleOp::StartRun { run: 2 },
                        ScheduleOp::PollRun { run: 2 },
                        ScheduleOp::GateExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::Resume { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(2, "hold_sib2")),
                        ScheduleOp::PollRun { run: 2 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::PollAll { reverse: false },
                    ];
                    Scenario {
                        seed,
                        suite: "on_end_direct_host_calls",
                        versions: vec![v0],
                        runs: run_plans(
                            3,
                            [(0, BTreeMap::from([("sib_work".to_owned(), fail_epoch(0))]))],
                        ),
                        initial_gates: BTreeSet::from([
                            GateKey::new(1, "hold_sib"),
                            GateKey::new(0, "sib_work"),
                        ]),
                        ops,
                        allow_held_end: false,
                        compare_without_restarts: true,
                    }
                }
            }
        }
        // 4: PR #888 R1 `Candidate::PoolEnd` + R2-1 (b) — unchanged `Resume` with a gated
        //    `DirectExec` inside settled `outer1` while a second settled `onEnd` `within` Pool
        //    (`outer2`) finishes first into `Replaying { ended: true }` with an enclosed retry
        //    (`late`).
        4 => {
            let (outer1, outer2) = rng.pick(&[
                (PoolId::P0, PoolId::P1),
                (PoolId::P1, PoolId::P2),
                (PoolId::P2, PoolId::P3),
            ]);
            let store_key = rng.chance(1, 2).then(|| "r1/outer1/marker".to_owned());
            let with_restart = sub % 2 == 1;
            let v0 = WorkflowVersion::new(
                "v0",
                None,
                vec![],
                [(
                    "r0".to_owned(),
                    RoleProgram::on_end_only(vec![
                        Op::Parallel {
                            branches: vec![
                                vec![within_op(
                                    outer1,
                                    vec![direct_exec("outer1_direct", store_key)],
                                )],
                                vec![
                                    within_clock(
                                        outer2,
                                        ClockHooks {
                                            on_exit: true,
                                            ..ClockHooks::default()
                                        },
                                        vec![
                                            unawaited_step("late", StepKind::Step, false),
                                            direct_exec("outer2_direct", None),
                                        ],
                                    ),
                                    step_op("before_late"),
                                ],
                            ],
                        },
                        await_h("late"),
                    ]),
                )],
            );
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "outer2_direct")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "late")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::GateExec(GateKey::new(0, "outer1_direct")),
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 },
            ];
            if with_restart {
                ops.push(ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                });
            }
            ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "outer1_direct")));
            ops.push(ScheduleOp::PollAll { reverse: false });
            Scenario {
                seed,
                suite: "on_end_direct_host_calls",
                versions: vec![v0],
                runs: run_plans(
                    1,
                    [(0, BTreeMap::from([("late".to_owned(), fail_epoch(0))]))],
                ),
                initial_gates: BTreeSet::from([
                    GateKey::new(0, "outer2_direct"),
                    GateKey::new(0, "late"),
                ]),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 5: PR #888 R2-1 (c) — unchanged `Resume` with a gated `DirectExec` inside an
        //    already-settled `onEnd` `within` Pool concurrently with:
        //    (0) a non-enclosed unsettled `Pool` (`entered_order: None`),
        //    (1) an elapsed `Sleep`, and
        //    (2) a retried `Step` queued behind an earlier replayed `Step`.
        _ => {
            let store_key = rng.chance(1, 2).then(|| "r21/direct/marker".to_owned());
            let with_restart = rng.chance(1, 2);
            match sub % 3 {
                // Non-enclosed unsettled `Pool` (`entered_order: None`).
                0 => {
                    let (outer, sib_pool) =
                        rng.pick(&[(PoolId::P0, PoolId::P1), (PoolId::P2, PoolId::P0)]);
                    let v0 = WorkflowVersion::new(
                        "v0",
                        None,
                        vec![],
                        [
                            (
                                "r0".to_owned(),
                                RoleProgram::on_end_only(vec![Op::Parallel {
                                    branches: vec![
                                        vec![
                                            within_op(
                                                outer,
                                                vec![direct_exec("outer_direct", store_key)],
                                            ),
                                            step_op("boom"),
                                        ],
                                        vec![within_op(sib_pool, vec![step_op("sib_work")])],
                                    ],
                                }]),
                            ),
                            (
                                "r1".to_owned(),
                                RoleProgram::on_end_only(vec![within_op(
                                    sib_pool,
                                    vec![step_op("hold_sib")],
                                )]),
                            ),
                        ],
                    );
                    let mut ops = vec![
                        ScheduleOp::StartRun { run: 1 },
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::StartRun { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "boom")),
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(1, "hold_sib")),
                        ScheduleOp::PollRun { run: 1 },
                        ScheduleOp::GateExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::Resume { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                    ];
                    if with_restart {
                        ops.push(ScheduleOp::Restart {
                            reverse_reattach: rng.chance(1, 2),
                        });
                    }
                    ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")));
                    ops.push(ScheduleOp::PollAll { reverse: false });
                    Scenario {
                        seed,
                        suite: "on_end_direct_host_calls",
                        versions: vec![v0],
                        runs: run_plans(
                            2,
                            [(0, BTreeMap::from([("boom".to_owned(), fail_epoch(0))]))],
                        ),
                        initial_gates: BTreeSet::from([
                            GateKey::new(1, "hold_sib"),
                            GateKey::new(0, "boom"),
                        ]),
                        ops,
                        allow_held_end: false,
                        compare_without_restarts: true,
                    }
                }
                // Non-enclosed elapsed `Sleep` (`due_at <= now` on unchanged `Resume`).
                1 => {
                    let outer = rng.pick(&[PoolId::P0, PoolId::P1, PoolId::P2]);
                    let sleep_secs = rng.pick(&[60, 90]);
                    let v0 = WorkflowVersion::new(
                        "v0",
                        None,
                        vec![],
                        [(
                            "r0".to_owned(),
                            RoleProgram::on_end_only(vec![Op::Parallel {
                                branches: vec![
                                    vec![
                                        within_op(
                                            outer,
                                            vec![direct_exec("outer_direct", store_key)],
                                        ),
                                        step_op("boom"),
                                    ],
                                    vec![sleep_op("nap", sleep_secs)],
                                ],
                            }]),
                        )],
                    );
                    let mut ops = vec![
                        ScheduleOp::StartRun { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "boom")),
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::Advance {
                            secs: (sleep_secs + 60) as u64,
                        },
                        ScheduleOp::GateExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::Resume { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                    ];
                    if with_restart {
                        ops.push(ScheduleOp::Restart {
                            reverse_reattach: rng.chance(1, 2),
                        });
                    }
                    ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")));
                    ops.push(ScheduleOp::PollAll { reverse: false });
                    Scenario {
                        seed,
                        suite: "on_end_direct_host_calls",
                        versions: vec![v0],
                        runs: run_plans(
                            1,
                            [(0, BTreeMap::from([("boom".to_owned(), fail_epoch(0))]))],
                        ),
                        initial_gates: BTreeSet::from([GateKey::new(0, "boom")]),
                        ops,
                        allow_held_end: false,
                        compare_without_restarts: true,
                    }
                }
                // Non-enclosed retried `Step` queued behind an earlier replayed `Step`.
                _ => {
                    let outer = rng.pick(&[PoolId::P0, PoolId::P1, PoolId::P2]);
                    let v0 = WorkflowVersion::new(
                        "v0",
                        None,
                        vec![],
                        [(
                            "r0".to_owned(),
                            RoleProgram::on_end_only(vec![Op::Parallel {
                                branches: vec![
                                    vec![within_op(
                                        outer,
                                        vec![direct_exec("outer_direct", store_key)],
                                    )],
                                    vec![seen_step("s0"), seen_step("late_step")],
                                ],
                            }]),
                        )],
                    );
                    let mut ops = vec![
                        ScheduleOp::StartRun { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::ReleaseExec(GateKey::new(0, "late_step")),
                        ScheduleOp::PollRun { run: 0 },
                        ScheduleOp::GateExec(GateKey::new(0, "outer_direct")),
                        ScheduleOp::Resume { run: 0 },
                        ScheduleOp::PollRun { run: 0 },
                    ];
                    if with_restart {
                        ops.push(ScheduleOp::Restart {
                            reverse_reattach: rng.chance(1, 2),
                        });
                    }
                    ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "outer_direct")));
                    ops.push(ScheduleOp::PollAll { reverse: false });
                    Scenario {
                        seed,
                        suite: "on_end_direct_host_calls",
                        versions: vec![v0],
                        runs: run_plans(
                            1,
                            [(0, BTreeMap::from([("late_step".to_owned(), fail_epoch(0))]))],
                        ),
                        initial_gates: BTreeSet::from([
                            GateKey::new(0, "outer_direct"),
                            GateKey::new(0, "late_step"),
                        ]),
                        ops,
                        allow_held_end: false,
                        compare_without_restarts: true,
                    }
                }
            }
        }
    }
}

/// Suite 5: Parameterized generator over nested / post-higher-order retried Pools (R2-3) and
/// reacquiring Pool replay order / outcome transitions (R6-2), always verified against true
/// uninterrupted baselines!
fn gen_retried_pool_order_scenario(seed: u64, bucket: usize) -> Scenario {
    let mut rng = Rng(seed);
    let advance_secs = rng.pick(&[30, 60, 120]);
    match bucket % 5 {
        // 0: R2-3a — nested retried `within(inner)` beside settled sibling inside `within(outer)`
        //    that waited behind a holder on resume, followed by crash/restart.
        0 => {
            let (outer, inner) = rng.pick(&[(PoolId::P0, PoolId::P1), (PoolId::P0, PoolId::P2)]);
            let v0 = WorkflowVersion::new(
                "v0",
                None,
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram::body_only(vec![within_op(
                            outer,
                            vec![Op::Parallel {
                                branches: vec![
                                    vec![within_clock(
                                        inner,
                                        ClockHooks {
                                            on_enter: true,
                                            ..ClockHooks::default()
                                        },
                                        vec![seen_step("slow")],
                                    )],
                                    vec![seen_step("fast")],
                                ],
                            }],
                        )]),
                    ),
                    ("r1".to_owned(), pool_holder_role(outer, 180, None)),
                ],
            );
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::GateExec(GateKey::new(0, "slow")),
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::Advance { secs: 180 },
                ScheduleOp::PollAll { reverse: false },
                ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                },
                ScheduleOp::Advance { secs: advance_secs },
                ScheduleOp::ReleaseExec(GateKey::new(0, "slow")),
                ScheduleOp::PollRun { run: 0 },
            ];
            Scenario {
                seed,
                suite: "nested_retried_pool_order",
                versions: vec![v0],
                runs: run_plans(
                    2,
                    [(0, BTreeMap::from([("slow".to_owned(), fail_epoch(0))]))],
                ),
                initial_gates: BTreeSet::new(),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 1: R2-3b — `resume_latest` prepends a higher-order `prep` step before
        //    `Promise.all([within(p), step(fast)])`, surviving consecutive restarts.
        1 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1, PoolId::P2]);
            let par = Op::Parallel {
                branches: vec![
                    vec![within_clock(
                        pool,
                        ClockHooks {
                            on_enter: true,
                            ..ClockHooks::default()
                        },
                        vec![seen_step("slow")],
                    )],
                    vec![seen_step("fast")],
                ],
            };
            let v0 = WorkflowVersion::new(
                "v0",
                None,
                vec![],
                [("r0".to_owned(), RoleProgram::body_only(vec![par.clone()]))],
            );
            let v1 = WorkflowVersion::new(
                "v1",
                None,
                vec![],
                [(
                    "r0".to_owned(),
                    RoleProgram::body_only(vec![seen_step("prep"), par]),
                )],
            );
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::Advance { secs: advance_secs },
                ScheduleOp::GateExec(GateKey::new(0, "slow")),
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::Advance { secs: advance_secs },
                ScheduleOp::Restart {
                    reverse_reattach: false,
                },
                ScheduleOp::ReleaseExec(GateKey::new(0, "slow")),
                ScheduleOp::PollRun { run: 0 },
            ];
            Scenario {
                seed,
                suite: "nested_retried_pool_order",
                versions: vec![v0, v1],
                runs: run_plans(
                    1,
                    [(0, BTreeMap::from([("slow".to_owned(), fail_epoch(0))]))],
                ),
                initial_gates: BTreeSet::new(),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 2: R2-3c — live settlement of sibling `live` while retried `within(inner)` is blocked
        //    waiting on `outer` (per-call `seen_order`).
        2 => {
            let (outer, inner) = rng.pick(&[(PoolId::P0, PoolId::P1), (PoolId::P1, PoolId::P2)]);
            let v0 = WorkflowVersion::new(
                "v0",
                None,
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram::body_only(vec![
                            Op::Parallel {
                                branches: vec![
                                    vec![within_op(
                                        outer,
                                        vec![within_caught(
                                            inner,
                                            ClockHooks {
                                                on_enter: true,
                                                ..ClockHooks::default()
                                            },
                                            vec![seen_step("slow")],
                                        )],
                                    )],
                                    vec![caught_step("live", true)],
                                ],
                            },
                            Op::ThrowIfFlagUnset {
                                flag_step: "slow".to_owned(),
                                message: "unclear retry".to_owned(),
                            },
                        ]),
                    ),
                    ("r1".to_owned(), pool_holder_role(outer, 120, None)),
                ],
            );
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::GateExec(GateKey::new(0, "slow")),
                ScheduleOp::Resume { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::Advance { secs: 120 },
                ScheduleOp::PollAll { reverse: false },
                ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                },
                ScheduleOp::Advance { secs: advance_secs },
                ScheduleOp::ReleaseExec(GateKey::new(0, "slow")),
                ScheduleOp::PollRun { run: 0 },
            ];
            Scenario {
                seed,
                suite: "nested_retried_pool_order",
                versions: vec![v0],
                runs: run_plans(
                    2,
                    [(
                        0,
                        BTreeMap::from([
                            ("slow".to_owned(), fail_epoch(0)),
                            ("live".to_owned(), fail_epoch(0)),
                        ]),
                    )],
                ),
                initial_gates: BTreeSet::new(),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 3: R6-2a — cancelling queued reacquiring Pool with changed outcome replays earlier
        //    settled sibling before re-settling `outer`.
        3 => {
            let outer = rng.pick(&[PoolId::P0, PoolId::P1]);
            let mk_v = |tag: &str, v1_throw: bool| {
                let mut inner = vec![
                    unawaited_step("slow", StepKind::Step, false),
                    seen_step("a"),
                ];
                if v1_throw {
                    inner.push(Op::Throw("v1 boom after a".to_owned()));
                } else {
                    inner.push(seen_step("a2"));
                }
                WorkflowVersion::new(
                    tag,
                    None,
                    vec![],
                    [
                        (
                            "r0".to_owned(),
                            RoleProgram::body_only(vec![
                                Op::Parallel {
                                    branches: vec![
                                        vec![within_caught(
                                            outer,
                                            ClockHooks {
                                                on_catch: true,
                                                ..ClockHooks::default()
                                            },
                                            inner,
                                        )],
                                        vec![seen_step("sibling")],
                                    ],
                                },
                                await_h("slow"),
                            ]),
                        ),
                        ("r1".to_owned(), pool_holder_role(outer, 300, None)),
                        ("r2".to_owned(), pool_waiter_role(outer)),
                    ],
                )
            };
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "a")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "sibling")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "a2")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::GateExec(GateKey::new(0, "slow")),
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 2 },
                ScheduleOp::PollRun { run: 2 },
                ScheduleOp::Restart {
                    reverse_reattach: rng.chance(1, 2),
                },
                ScheduleOp::ReleaseExec(GateKey::new(0, "slow")),
                ScheduleOp::PollAll { reverse: false },
            ];
            Scenario {
                seed,
                suite: "nested_retried_pool_order",
                versions: vec![mk_v("v0", false), mk_v("v1", true)],
                runs: run_plans(
                    3,
                    [(0, BTreeMap::from([("slow".to_owned(), fail_epoch(0))]))],
                ),
                initial_gates: BTreeSet::from([
                    GateKey::new(0, "a"),
                    GateKey::new(0, "sibling"),
                    GateKey::new(0, "a2"),
                ]),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        // 4: R6-2b — changed error/calls attribution (`late_throw_on_marker`) OR higher-order
        //    inner settlement inside a reacquiring Pool followed by lower-order sibling replay.
        _ => {
            let outer = rng.pick(&[PoolId::P0, PoolId::P1]);
            if rng.chance(1, 2) {
                let peer = pool_holder_role(outer, 180, None);
                let v0 = WorkflowVersion::new(
                    "v0",
                    None,
                    vec![],
                    [
                        (
                            "r0".to_owned(),
                            RoleProgram::body_only(vec![
                                caught_step("caught", false),
                                within_caught(
                                    outer,
                                    ClockHooks::default(),
                                    vec![
                                        Op::Step {
                                            name: "slow".to_owned(),
                                            kind: StepKind::Step,
                                            retry: None,
                                            mode: AwaitMode::Unawaited { detached: true },
                                            sets_seen: false,
                                            store_write: None,
                                            late_throw_on_marker: true,
                                        },
                                        step_op("x"),
                                    ],
                                ),
                            ]),
                        ),
                        ("r1".to_owned(), peer.clone()),
                    ],
                );
                let v1 = WorkflowVersion::new(
                    "v1",
                    None,
                    vec![],
                    [
                        (
                            "r0".to_owned(),
                            RoleProgram::body_only(vec![
                                caught_step("caught", false),
                                within_op(
                                    outer,
                                    vec![
                                        unawaited_step("slow", StepKind::Step, true),
                                        caught_step("x", false),
                                        Op::Throw("e2".to_owned()),
                                    ],
                                ),
                            ]),
                        ),
                        ("r1".to_owned(), peer.clone()),
                    ],
                );
                let v2 = WorkflowVersion::new(
                    "v2",
                    None,
                    vec![],
                    [
                        (
                            "r0".to_owned(),
                            RoleProgram::body_only(vec![seen_step("caught")]),
                        ),
                        ("r1".to_owned(), peer),
                    ],
                );
                let r0_rules = BTreeMap::from([
                    ("caught".to_owned(), fail_epoch(0)),
                    ("x".to_owned(), fail_epoch(0)),
                    (
                        "slow".to_owned(),
                        ExecRule {
                            emit_late_on_epoch0: true,
                            ..ExecRule::default()
                        },
                    ),
                ]);
                let ops = vec![
                    ScheduleOp::StartRun { run: 0 },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "x")),
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::StartRun { run: 1 },
                    ScheduleOp::PollRun { run: 1 },
                    ScheduleOp::DeployVersion { version: 1 },
                    ScheduleOp::ResumeLatest { run: 0 },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::DeployVersion { version: 2 },
                    ScheduleOp::ResumeLatest { run: 0 },
                    ScheduleOp::PollAll { reverse: false },
                ];
                Scenario {
                    seed,
                    suite: "nested_retried_pool_order",
                    versions: vec![v0, v1, v2],
                    runs: run_plans(2, [(0, r0_rules)]),
                    initial_gates: BTreeSet::from([GateKey::new(0, "x")]),
                    ops,
                    allow_held_end: false,
                    compare_without_restarts: true,
                }
            } else {
                let v0 = WorkflowVersion::new(
                    "v0",
                    None,
                    vec![],
                    [(
                        "r0".to_owned(),
                        RoleProgram::body_only(vec![
                            Op::Parallel {
                                branches: vec![
                                    vec![
                                        within_clock(
                                            outer,
                                            ClockHooks {
                                                on_exit: true,
                                                ..ClockHooks::default()
                                            },
                                            vec![caught_step("slow", false), seen_step("a")],
                                        ),
                                        seen_step("after"),
                                    ],
                                    vec![seen_step("late_sib")],
                                ],
                            },
                            Op::ThrowIfFlagUnset {
                                flag_step: "slow".to_owned(),
                                message: "slow did not succeed".to_owned(),
                            },
                        ]),
                    )],
                );
                let ops = vec![
                    ScheduleOp::StartRun { run: 0 },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "late_sib")),
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::Advance { secs: advance_secs },
                    ScheduleOp::GateExec(GateKey::new(0, "after")),
                    ScheduleOp::Resume { run: 0 },
                    ScheduleOp::PollRun { run: 0 },
                    ScheduleOp::Restart {
                        reverse_reattach: false,
                    },
                    ScheduleOp::Advance { secs: advance_secs },
                    ScheduleOp::ReleaseExec(GateKey::new(0, "after")),
                    ScheduleOp::PollRun { run: 0 },
                ];
                Scenario {
                    seed,
                    suite: "nested_retried_pool_order",
                    versions: vec![v0],
                    runs: run_plans(
                        1,
                        [(0, BTreeMap::from([("slow".to_owned(), fail_epoch(0))]))],
                    ),
                    initial_gates: BTreeSet::from([GateKey::new(0, "late_sib")]),
                    ops,
                    allow_held_end: false,
                    compare_without_restarts: true,
                }
            }
        }
    }
}

/// Suite 6: Diverse deterministic schedules (zero built-in restarts) swept across EVERY reachable
/// resting prefix cut point (both forward & reverse reattach), multi-cut, and clock-shifted restarts.
fn gen_all_prefix_equivalence_scenario(seed: u64, bucket: usize) -> Scenario {
    let mut rng = Rng(seed);
    match bucket % 4 {
        0 => {
            let conc = rng.pick(&[None, Some(1), Some(2)]);
            let p_outer = rng.pick(&[PoolId::P0, PoolId::P2]);
            let p_inner = if p_outer == PoolId::P0 {
                PoolId::P1
            } else {
                PoolId::P3
            };
            let p_sib = if p_outer == PoolId::P0 {
                PoolId::P2
            } else {
                PoolId::P0
            };
            let mut roles = Vec::new();
            let mut rules_by_run = Vec::new();
            let mut initial_gates = BTreeSet::new();
            let mut gate_list = Vec::new();
            for r in 0..2 {
                let role = format!("r{r}");
                let body = vec![
                    within_clock(
                        p_outer,
                        ClockHooks {
                            on_enter: true,
                            on_exit: true,
                            on_catch: false,
                        },
                        vec![
                            within_clock(
                                p_inner,
                                ClockHooks {
                                    on_enter: true,
                                    ..ClockHooks::default()
                                },
                                vec![Op::Step {
                                    name: "s0".to_owned(),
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
                            ),
                            sleep_op("sl1", rng.pick(&[15, 25])),
                        ],
                    ),
                    Op::Parallel {
                        branches: vec![
                            vec![within_clock(
                                p_sib,
                                ClockHooks {
                                    on_enter: true,
                                    ..ClockHooks::default()
                                },
                                vec![seen_step("s2")],
                            )],
                            vec![seen_step("sib")],
                        ],
                    },
                    Op::SetTitle(format!("done-{role}")),
                ];
                rules_by_run.push((
                    r,
                    BTreeMap::from([("s0".to_owned(), fail_step_attempts(1))]),
                ));
                for tag in ["s0", "s2"] {
                    let g = GateKey::new(r, tag);
                    initial_gates.insert(g.clone());
                    gate_list.push(g);
                }
                roles.push((
                    role.clone(),
                    RoleProgram {
                        body,
                        on_end: if rng.chance(1, 2) {
                            Some(vec![direct_exec("oe_done", Some(format!("eq/{role}/oe")))])
                        } else {
                            None
                        },
                    },
                ));
            }
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
            ];
            for gate in gate_list {
                ops.push(ScheduleOp::ReleaseExec(gate));
                ops.push(ScheduleOp::PollAll { reverse: false });
                ops.push(ScheduleOp::AdvanceNextTimer);
                ops.push(ScheduleOp::PollAll { reverse: false });
            }
            Scenario {
                seed,
                suite: "restart_replay_equivalence",
                versions: vec![WorkflowVersion::new("v0", conc, vec![], roles)],
                runs: run_plans(2, rules_by_run),
                initial_gates,
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        1 => {
            let pool = rng.pick(&[PoolId::P0, PoolId::P1, PoolId::P2]);
            let mk_v = |tag: &str, extra: bool| {
                WorkflowVersion::new(
                    tag,
                    None,
                    vec![],
                    [(
                        "r0".to_owned(),
                        RoleProgram::body_only(vec![
                            Op::Parallel {
                                branches: vec![
                                    vec![within_clock(
                                        pool,
                                        ClockHooks {
                                            on_enter: true,
                                            on_exit: true,
                                            on_catch: false,
                                        },
                                        if extra {
                                            vec![seen_step("a"), seen_step("b")]
                                        } else {
                                            vec![seen_step("a")]
                                        },
                                    )],
                                    vec![seen_step("sib")],
                                ],
                            },
                            if extra {
                                seen_step("finish")
                            } else {
                                Op::Throw("pause v0".to_owned())
                            },
                        ]),
                    )],
                )
            };
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "a")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "sib")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::DeployVersion { version: 1 },
                ScheduleOp::ResumeLatest { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "b")),
                ScheduleOp::PollRun { run: 0 },
            ];
            Scenario {
                seed,
                suite: "restart_replay_equivalence",
                versions: vec![mk_v("v0", false), mk_v("v1", true)],
                runs: run_plans(1, []),
                initial_gates: BTreeSet::from([
                    GateKey::new(0, "a"),
                    GateKey::new(0, "b"),
                    GateKey::new(0, "sib"),
                ]),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        2 => {
            let (outer, inner, oe_pool) = rng.pick(&[
                (PoolId::P0, PoolId::P1, PoolId::P2),
                (PoolId::P0, PoolId::P2, PoolId::P3),
            ]);
            let v0 = WorkflowVersion::new(
                "v0",
                rng.pick(&[None, Some(1)]),
                vec![],
                [(
                    "r0".to_owned(),
                    RoleProgram {
                        body: vec![
                            within_clock(
                                outer,
                                ClockHooks {
                                    on_enter: true,
                                    ..ClockHooks::default()
                                },
                                vec![
                                    within_unawaited(inner, true, vec![seen_step("inner_s")]),
                                    unawaited_step("try_s", StepKind::StepTry, false),
                                    seen_step("outer_s"),
                                ],
                            ),
                            await_h(inner.name()),
                            await_h("try_s"),
                        ],
                        on_end: Some(vec![
                            direct_exec("oe_prep", Some("eq/unawaited/oe".to_owned())),
                            within_clock(
                                oe_pool,
                                ClockHooks {
                                    on_enter: true,
                                    ..ClockHooks::default()
                                },
                                vec![seen_step("oe_step")],
                            ),
                        ]),
                    },
                )],
            );
            let ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "outer_s")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "inner_s")),
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "oe_step")),
                ScheduleOp::PollRun { run: 0 },
            ];
            Scenario {
                seed,
                suite: "restart_replay_equivalence",
                versions: vec![v0],
                runs: run_plans(
                    1,
                    [(0, BTreeMap::from([("try_s".to_owned(), fail_epoch(0))]))],
                ),
                initial_gates: BTreeSet::from([
                    GateKey::new(0, "inner_s"),
                    GateKey::new(0, "outer_s"),
                    GateKey::new(0, "oe_step"),
                ]),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
        _ => {
            let use_cancel = rng.chance(1, 2);
            let pool = rng.pick(&[PoolId::P0, PoolId::P1]);
            let v0 = WorkflowVersion::new(
                "v0",
                Some(2),
                vec![],
                [
                    (
                        "r0".to_owned(),
                        RoleProgram {
                            body: vec![within_clock(
                                pool,
                                ClockHooks {
                                    on_enter: true,
                                    ..ClockHooks::default()
                                },
                                vec![
                                    seen_step("s0"),
                                    if use_cancel {
                                        sleep_op("nap", 60)
                                    } else {
                                        Op::EndBody {
                                            kind: StopKind::Stop,
                                            reason: "early stop".to_owned(),
                                        }
                                    },
                                ],
                            )],
                            on_end: Some(vec![
                                direct_exec("oe_after", Some("eq/cancel/oe".to_owned())),
                                seen_step("oe_s"),
                            ]),
                        },
                    ),
                    ("r1".to_owned(), pool_waiter_role(pool)),
                ],
            );
            let mut ops = vec![
                ScheduleOp::StartRun { run: 0 },
                ScheduleOp::PollRun { run: 0 },
                ScheduleOp::StartRun { run: 1 },
                ScheduleOp::PollRun { run: 1 },
                ScheduleOp::ReleaseExec(GateKey::new(0, "s0")),
                ScheduleOp::PollRun { run: 0 },
            ];
            if use_cancel {
                ops.push(ScheduleOp::Cancel {
                    run: 0,
                    reason: "cancel during sleep".to_owned(),
                });
                ops.push(ScheduleOp::PollAll { reverse: false });
            }
            ops.push(ScheduleOp::ReleaseExec(GateKey::new(0, "oe_s")));
            ops.push(ScheduleOp::PollAll { reverse: false });
            Scenario {
                seed,
                suite: "restart_replay_equivalence",
                versions: vec![v0],
                runs: run_plans(2, []),
                initial_gates: BTreeSet::from([GateKey::new(0, "s0"), GateKey::new(0, "oe_s")]),
                ops,
                allow_held_end: false,
                compare_without_restarts: true,
            }
        }
    }
}

fn suite_general(seed: u64, count: usize) -> Vec<Scenario> {
    let mut rng = Rng(seed);
    (0..count)
        .map(|_| gen_general_multi_run_scenario(rng.derive()))
        .collect()
}

fn suite_unawaited_and_reacquisition() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0002);
    (0..24)
        .map(|i| gen_unawaited_reacquisition_scenario(rng.derive(), i))
        .collect()
}

fn suite_upgrade_and_concurrency() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0003);
    (0..20)
        .map(|i| gen_upgrade_and_concurrency_scenario(rng.derive(), i))
        .collect()
}

fn suite_on_end() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0004);
    (0..30)
        .map(|i| gen_on_end_scenario(rng.derive(), i))
        .collect()
}

fn suite_retried_pool_order() -> Vec<Scenario> {
    let mut rng = Rng(0x8750_0005);
    (0..20)
        .map(|i| gen_retried_pool_order_scenario(rng.derive(), i))
        .collect()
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
async fn general_multi_run_schedules() {
    let scenarios = suite_general(0x8750_0001, 16);
    let cov = play_suite(&scenarios, EquivalenceMode::Sampled).await;

    assert!(cov.nested_pools_held > 0, "expected nested Pool holding");
    assert!(
        cov.pool_limit_1_contended > 0,
        "expected limit:1 Pool contention"
    );
    assert!(
        cov.pool_limit_2_parallel_holders > 0,
        "expected limit:2 simultaneous Pool holders"
    );
    assert!(
        cov.concurrency_contended > 0,
        "expected concurrency cap contention"
    );
    assert!(
        cov.step_retry_backoff > 0,
        "expected Step-level retry/backoff execution"
    );
    assert!(
        cov.run_pause_resume > 0,
        "expected Run-level pause/resume execution"
    );
    assert!(cov.sleep_waits > 0, "expected durable sleep waits");
    assert!(
        cov.on_end_direct_exec > 0,
        "expected onEnd direct host calls"
    );
    assert!(cov.restarts > 0, "expected crash/restarts");
    assert!(cov.upgrades > 0, "expected workflow upgrades");
    assert!(
        cov.uninterrupted_vs_restarted > 0,
        "expected uninterrupted vs restarted snapshot checks"
    );
}

#[tokio::test]
async fn general_multi_run_high_contention_schedules() {
    let scenarios = suite_general(0x8750_0011, 16);
    let cov = play_suite(&scenarios, EquivalenceMode::Sampled).await;

    assert!(cov.nested_pools_held > 0, "expected nested Pool holding");
    assert!(
        cov.pool_limit_1_contended > 0,
        "expected limit:1 Pool contention"
    );
    assert!(
        cov.pool_limit_2_parallel_holders > 0,
        "expected limit:2 simultaneous Pool holders"
    );
    assert!(cov.cancellations > 0, "expected cancellations");
    assert!(
        cov.uninterrupted_vs_restarted > 0,
        "expected uninterrupted vs restarted snapshot checks"
    );
}

const SUITE_UNAWAITED_FEATURES: &[ObservedFeature] = &[
    ObservedFeature::EndedReplayingPoolRetry,
    ObservedFeature::UnawaitedHeldInnerPoolRestart,
    ObservedFeature::RetriedUnawaitedHandle,
    ObservedFeature::CancelledQueuedReacquire,
    ObservedFeature::ReacquireEnclosingOuterFirst,
];

const SUITE_UPGRADE_FEATURES: &[ObservedFeature] = &[
    ObservedFeature::DroppedHeldPoolAfterCrash,
    ObservedFeature::UncappedToConcurrencyUpgrade,
    ObservedFeature::ReacquiringPoolReplayOrder,
];

const SUITE_ON_END_FEATURES: &[ObservedFeature] = &[
    ObservedFeature::OnEndDirectHostCallHeldPool,
    ObservedFeature::OnEndSettledPoolDirectHostCallReplay,
    ObservedFeature::OnEndSettledPoolDefersLiveAndRetriedCalls,
];

const SUITE_RETRIED_FEATURES: &[ObservedFeature] = &[
    ObservedFeature::NestedPostHigherOrderRetriedPool,
    ObservedFeature::ReacquiringPoolReplayOrder,
];

#[tokio::test]
async fn unawaited_handles_and_reacquisition_schedules() {
    let scenarios = suite_unawaited_and_reacquisition();
    let cov = play_suite(&scenarios, EquivalenceMode::Sampled).await;

    for &feat in SUITE_UNAWAITED_FEATURES {
        assert!(
            cov.features.get(&feat).copied().unwrap_or(0) > 0,
            "feature {feat:?} was not observed from journal/runtime state"
        );
    }
}

#[tokio::test]
async fn upgrade_and_concurrency_transition_schedules() {
    let scenarios = suite_upgrade_and_concurrency();
    let cov = play_suite(&scenarios, EquivalenceMode::Sampled).await;

    for &feat in SUITE_UPGRADE_FEATURES {
        assert!(
            cov.features.get(&feat).copied().unwrap_or(0) > 0,
            "feature {feat:?} was not observed from journal/runtime state"
        );
    }
    assert!(cov.upgrades > 0, "expected workflow upgrades");
}

#[tokio::test]
async fn on_end_direct_host_call_schedules() {
    let scenarios = suite_on_end();
    let cov = play_suite(&scenarios, EquivalenceMode::Sampled).await;

    for &feat in SUITE_ON_END_FEATURES {
        assert!(
            cov.features.get(&feat).copied().unwrap_or(0) > 0,
            "feature {feat:?} was not observed at runtime"
        );
    }
    assert!(
        cov.on_end_direct_exec > 0,
        "expected onEnd direct host calls"
    );
    assert!(
        cov.uninterrupted_vs_restarted > 0,
        "expected R3-1 uninterrupted vs restarted equivalence checks"
    );
}

#[tokio::test]
async fn nested_retried_pool_order_schedules() {
    let scenarios = suite_retried_pool_order();
    let cov = play_suite(&scenarios, EquivalenceMode::Sampled).await;

    for &feat in SUITE_RETRIED_FEATURES {
        assert!(
            cov.features.get(&feat).copied().unwrap_or(0) > 0,
            "feature {feat:?} was not observed from journal/runtime state"
        );
    }
    assert!(
        cov.uninterrupted_vs_restarted >= 16,
        "expected uninterrupted vs restarted verification on R2-3/R6-2 schedules, got {}",
        cov.uninterrupted_vs_restarted
    );
}

#[tokio::test]
async fn restart_replay_equivalence_all_prefixes() {
    let scenarios = suite_all_prefix_equivalence();
    let cov = play_suite(&scenarios, EquivalenceMode::AllPrefixes).await;

    assert!(
        cov.restart_equivalence_cuts >= 80,
        "expected thorough all-prefix restart equivalence coverage, got {}",
        cov.restart_equivalence_cuts
    );
}

/// Verifies that the generated schedule suites collectively cover every required workflow/schedule
/// primitive structurally (without self-declared tags) and that every [`ObservedFeature`] in
/// [`ObservedFeature::ALL`] is required by at least one runtime test suite.
#[test]
fn generated_grammar_covers_all_required_primitives() {
    let mut cov = GrammarCoverage::default();
    let suites: [Vec<Scenario>; 7] = [
        suite_general(0x8750_0001, 16),
        suite_general(0x8750_0011, 16),
        suite_unawaited_and_reacquisition(),
        suite_upgrade_and_concurrency(),
        suite_on_end(),
        suite_retried_pool_order(),
        suite_all_prefix_equivalence(),
    ];
    for suite in &suites {
        for scenario in suite {
            scenario.scan_grammar(&mut cov);
        }
    }

    assert!(cov.scenarios >= 100, "expected >= 100 generated scenarios");
    let asserted_features: BTreeSet<ObservedFeature> = SUITE_UNAWAITED_FEATURES
        .iter()
        .chain(SUITE_UPGRADE_FEATURES)
        .chain(SUITE_ON_END_FEATURES)
        .chain(SUITE_RETRIED_FEATURES)
        .copied()
        .collect();
    let all_features: BTreeSet<ObservedFeature> = ObservedFeature::ALL.into_iter().collect();
    assert_eq!(
        asserted_features, all_features,
        "every ObservedFeature::ALL variant must be asserted by a runtime test suite"
    );
    assert!(cov.nested_pools > 0, "missing nested within Pools");
    assert!(cov.pool_limit_1 > 0, "missing limit:1 Pools");
    assert!(cov.pool_limit_2 > 0, "missing limit:2 Pools");
    assert!(cov.awaited_within > 0, "missing awaited within");
    assert!(cov.unawaited_within > 0, "missing unawaited within");
    assert!(cov.awaited_step > 0, "missing awaited step");
    assert!(cov.unawaited_step > 0, "missing unawaited step");
    assert!(cov.step_try > 0, "missing step.try");
    assert!(cov.unawaited_step_try > 0, "missing unawaited step.try");
    assert!(cov.sleep > 0, "missing sleep");
    assert!(cov.on_end_direct_exec > 0, "missing onEnd direct exec");
    assert!(cov.concurrency_versions > 0, "missing concurrency caps");
    assert!(cov.restarts > 0, "missing restarts");
    assert!(cov.upgrades > 0, "missing upgrades");
    assert!(cov.cancellations > 0, "missing cancellations");
    assert!(cov.stops_or_skips > 0, "missing stop/skip");
}

#[tokio::test]
async fn cancelling_pool_holder_and_polling_waiter_first_preserves_exclusion() {
    let mut cache = BTreeMap::new();
    let v0 = WorkflowVersion::new(
        "v0",
        None,
        vec![],
        ["r0", "r1"].into_iter().map(|role| {
            (
                role.to_owned(),
                RoleProgram::body_only(vec![within_op(PoolId::P0, vec![seen_step("work")])]),
            )
        }),
    );
    let scenario = Scenario {
        seed: 0x8750_dead,
        suite: "cancel_waiter_first_regression",
        versions: vec![v0],
        runs: run_plans(2, []),
        initial_gates: BTreeSet::from([GateKey::new(0, "work")]),
        ops: vec![
            ScheduleOp::StartRun { run: 0 },
            ScheduleOp::PollRun { run: 0 },
            ScheduleOp::StartRun { run: 1 },
            ScheduleOp::PollRun { run: 1 },
            ScheduleOp::Cancel {
                run: 0,
                reason: "cancel holder".to_owned(),
            },
            // Poll waiter r1 before cancelled holder r0 drops its in-flight exec.
            ScheduleOp::PollRun { run: 1 },
        ],
        allow_held_end: false,
        compare_without_restarts: false,
    };
    let report = run_and_verify(&scenario, &mut cache, EquivalenceMode::Sampled)
        .await
        .expect("polling a queued waiter before the cancelled holder stops must keep Pool mutual exclusion");
    assert_eq!(report.snapshot.runs["r0"].state, RunState::Cancelled);
    assert_eq!(report.snapshot.runs["r1"].state, RunState::Completed);
}

/// Exercises the real [`minimize_scenario`] delta-shrinker end-to-end on a padded failing scenario,
/// proving redundant ops are stripped while preserving [`ViolationKind`] and printing the seed.
#[tokio::test]
async fn minimizer_shrinks_real_failing_schedule_and_formats_seed() {
    let mut cache = BTreeMap::new();
    let v0 = WorkflowVersion::new(
        "v0",
        None,
        vec![],
        [
            (
                "r0".to_owned(),
                RoleProgram::body_only(vec![within_op(
                    PoolId::P0,
                    vec![
                        seen_step("g0"),
                        within_op(PoolId::P1, vec![seen_step("end0")]),
                    ],
                )]),
            ),
            (
                "r1".to_owned(),
                RoleProgram::body_only(vec![within_op(
                    PoolId::P1,
                    vec![
                        seen_step("g1"),
                        within_op(PoolId::P0, vec![seen_step("end1")]),
                    ],
                )]),
            ),
        ],
    );
    let padded = Scenario {
        seed: 0xdead_beef,
        suite: "minimizer_self_test",
        versions: vec![v0],
        runs: run_plans(2, []),
        initial_gates: BTreeSet::from([GateKey::new(0, "g0"), GateKey::new(1, "g1")]),
        ops: vec![
            ScheduleOp::Advance { secs: 10 },
            ScheduleOp::StartRun { run: 0 },
            ScheduleOp::Advance { secs: 5 },
            ScheduleOp::PollRun { run: 0 },
            ScheduleOp::StartRun { run: 1 },
            ScheduleOp::PollRun { run: 1 },
            ScheduleOp::Advance { secs: 5 },
            ScheduleOp::ReleaseExec(GateKey::new(0, "g0")),
            ScheduleOp::ReleaseExec(GateKey::new(1, "g1")),
            ScheduleOp::Advance { secs: 20 },
            ScheduleOp::PollAll { reverse: false },
        ],
        allow_held_end: false,
        compare_without_restarts: false,
    };
    let orig = run_and_verify(&padded, &mut cache, EquivalenceMode::Sampled)
        .await
        .expect_err("padded scenario must fail");
    let (minimized, min_err) =
        minimize_scenario(&padded, &mut cache, EquivalenceMode::Sampled, &orig).await;

    assert_eq!(min_err.kind, orig.kind);
    assert!(
        minimized.ops.len() < padded.ops.len(),
        "expected minimizer to shrink {} ops, got {}",
        padded.ops.len(),
        minimized.ops.len()
    );
    let text = minimized.format_readable();
    assert!(text.contains("0x00000000deadbeef"), "{text}");
    assert!(text.contains("ops ("), "{text}");
}

/// Regression check for `runs_in_uncaught_failure_shutdown` and per-Run shutdown tracking:
/// ensures healthy resting cuts are never dropped by failing `StepTry` handles, detached steps,
/// unawaited `within` inner failures, or not-yet-reached `AwaitHandle`s, and that explicit
/// restarts during unawaited shutdown relax only the affected Run.
#[tokio::test]
async fn uncaught_shutdown_detection_preserves_healthy_cuts() {
    let mut cache = BTreeMap::new();

    // 1. Suite 6 bucket 2 (`StepTry` via `await_h("try_s")`): must preserve both body cuts
    //    (op 1 nested Pools at seq 2, op 3 settled-outer/unawaited-inner at seq 4) and onEnd (seq 6).
    let bucket2 = gen_all_prefix_equivalence_scenario(0x747d_d514_3692_3325, 2);
    let report = run_and_verify(&bucket2, &mut cache, EquivalenceMode::AllPrefixes)
        .await
        .expect("Suite 6 bucket 2 must pass AllPrefixes");
    assert!(
        report.equivalence_cuts.contains(&2)
            && report.equivalence_cuts.contains(&4)
            && report.equivalence_cuts.contains(&6),
        "expected Suite 6 bucket 2 body + onEnd cuts [2, 4, 6], got {:?}",
        report.equivalence_cuts
    );

    // 2. Detached failing step and failing inner step of `within_unawaited` while another step is
    //    gated must NOT mark the Run as in closed shutdown or drop resting cuts.
    let detached_and_unawaited_within = Scenario {
        seed: 0x8750_c001,
        suite: "shutdown_regression",
        versions: vec![WorkflowVersion::new(
            "v0",
            None,
            vec![],
            [(
                "r0".to_owned(),
                RoleProgram::body_only(vec![
                    unawaited_step("det", StepKind::Step, true),
                    within_unawaited(PoolId::P1, false, vec![seen_step("in_u")]),
                    seen_step("gated_ok"),
                    Op::AwaitHandle {
                        handle: PoolId::P1.name().to_owned(),
                        caught: true,
                        sets_seen: false,
                    },
                ]),
            )],
        )],
        runs: run_plans(
            1,
            [(
                0,
                BTreeMap::from([
                    ("det".to_owned(), fail_epoch(0)),
                    ("in_u".to_owned(), fail_epoch(0)),
                ]),
            )],
        ),
        initial_gates: BTreeSet::from([GateKey::new(0, "gated_ok")]),
        ops: vec![
            ScheduleOp::StartRun { run: 0 },
            ScheduleOp::PollRun { run: 0 },
            ScheduleOp::Restart {
                reverse_reattach: false,
            },
            ScheduleOp::ReleaseExec(GateKey::new(0, "gated_ok")),
            ScheduleOp::PollRun { run: 0 },
            ScheduleOp::Resume { run: 0 },
            ScheduleOp::PollRun { run: 0 },
        ],
        allow_held_end: false,
        compare_without_restarts: true,
    };
    let report = run_and_verify(
        &detached_and_unawaited_within,
        &mut cache,
        EquivalenceMode::Sampled,
    )
    .await
    .expect("detached / unawaited-within healthy cuts must pass");
    assert!(
        report.equivalence_cuts.contains(&2),
        "expected resting cut at seq 2 before gated_ok settles, got {:?}",
        report.equivalence_cuts
    );
    assert!(
        report.restarted_during_unawaited_shutdown.is_empty(),
        "detached / unawaited-within failures must not flip restarted_during_unawaited_shutdown: {:?}",
        report.restarted_during_unawaited_shutdown
    );

    // 3. Unreached `AwaitHandle { caught: false }` (Suite 2 bucket 4 & Suite 5 bucket 3):
    //    must preserve body cuts while earlier awaited ops (`a`, `sibling`, `a2`) are still gated.
    let suite2_b4 = gen_unawaited_reacquisition_scenario(0x8750_c002, 4);
    let report = run_and_verify(&suite2_b4, &mut cache, EquivalenceMode::Sampled)
        .await
        .expect("Suite 2 bucket 4 must pass");
    assert!(
        report.equivalence_cuts.contains(&2),
        "expected Suite 2 bucket 4 cut at seq 2 while `a` is gated, got {:?}",
        report.equivalence_cuts
    );
    let suite5_b3 = gen_retried_pool_order_scenario(0x8750_c003, 3);
    let report = run_and_verify(&suite5_b3, &mut cache, EquivalenceMode::Sampled)
        .await
        .expect("Suite 5 bucket 3 must pass");
    assert!(
        report.equivalence_cuts.contains(&2)
            && report.equivalence_cuts.contains(&4)
            && report.equivalence_cuts.contains(&6),
        "expected Suite 5 bucket 3 cuts [2, 4, 6] while `a`/`sibling`/`a2` are gated, got {:?}",
        report.equivalence_cuts
    );

    // 4. Per-Run shutdown tracking: only the Run actually closed with a pending unawaited call
    //    (r0) is recorded in `restarted_during_unawaited_shutdown`; unaffected peer (r1) is not.
    let per_run_shutdown = Scenario {
        seed: 0x8750_c004,
        suite: "shutdown_regression",
        versions: vec![WorkflowVersion::new(
            "v0",
            None,
            vec![],
            [
                (
                    "r0".to_owned(),
                    RoleProgram::body_only(vec![
                        unawaited_step("bg", StepKind::Step, false),
                        seen_step("boom"),
                        Op::AwaitHandle {
                            handle: "bg".to_owned(),
                            caught: true,
                            sets_seen: true,
                        },
                    ]),
                ),
                (
                    "r1".to_owned(),
                    RoleProgram::body_only(vec![seen_step("peer_a"), seen_step("peer_b")]),
                ),
            ],
        )],
        runs: run_plans(
            2,
            [(0, BTreeMap::from([("boom".to_owned(), fail_epoch(0))]))],
        ),
        initial_gates: BTreeSet::from([GateKey::new(0, "bg"), GateKey::new(1, "peer_a")]),
        ops: vec![
            ScheduleOp::StartRun { run: 0 },
            ScheduleOp::PollRun { run: 0 },
            ScheduleOp::StartRun { run: 1 },
            ScheduleOp::PollRun { run: 1 },
            ScheduleOp::Restart {
                reverse_reattach: false,
            },
            ScheduleOp::ReleaseExec(GateKey::new(1, "peer_a")),
            ScheduleOp::ReleaseExec(GateKey::new(0, "bg")),
            ScheduleOp::PollAll { reverse: false },
            ScheduleOp::Resume { run: 0 },
            ScheduleOp::PollAll { reverse: false },
        ],
        allow_held_end: false,
        compare_without_restarts: true,
    };
    let report = run_and_verify(&per_run_shutdown, &mut cache, EquivalenceMode::Sampled)
        .await
        .expect("per-Run unawaited shutdown scenario must pass");
    assert_eq!(
        report.restarted_during_unawaited_shutdown,
        BTreeSet::from([0]),
        "only r0 should be marked as restarted during unawaited shutdown"
    );
}
