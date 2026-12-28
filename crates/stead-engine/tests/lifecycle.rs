//! What can happen to a Run between its start and its end, on the in-memory host: retries, pauses,
//! `stop` and `skip`, `onEnd`, and what people and other Runs do to it.

mod common;

use std::cell::Cell;
use std::fs;
use std::future::pending;
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use stead_engine::{
    CallKind, CallOutcome, Engine, ExecOutput, ExecRequest, HostError, JournalStore, LoadedFolder,
    MemoryHost, MemoryJournalError, MemoryTx, NewRun, RunError, RunId, RunOutcome, RunState,
    WorkflowHost, load_folder,
};
use tempfile::tempdir;

use common::{Steady, assert_waits, load, load_body, polls, printed};

const MINUTE: i64 = 60_000;

fn minutes(count: u64) -> Duration {
    Duration::from_mins(count)
}

/// Loads a workflow named "example" with these options and this body.
async fn load_with(options: &str, body: &str) -> LoadedFolder {
    load(&format!(
        r#"import {{ workflow, step, exec, stop, skip, start, cancel, store, s }} from "stead";
export default workflow("example", {{ {options} }}, async (payload: any, run: any) => {{
{body}
}});"#
    ))
    .await
}

/// `onEnd` prints what it is told.
const TELL: &str = r#"async onEnd(payload: any, end: any) {
    await step("tell", {}, () => exec("print", [`${payload} ${end.id} ${end.outcome}: ${end.reason}`]));
},"#;

impl Steady {
    /// Has every program fail whose arguments are in `failing`.
    fn break_programs(&self, failing: &'static [&'static str]) {
        self.host.script_exec(move |request| async move {
            let name = request.args.join(" ");
            if failing.contains(&name.as_str()) {
                return Err(HostError::new(format!("{name} broke")));
            }
            Ok(printed(&name))
        });
    }

    /// Has every program run for ever whose arguments are in `hanging`.
    fn hang_programs(&self, hanging: &'static [&'static str]) {
        self.host.script_exec(move |request| async move {
            let name = request.args.join(" ");
            if hanging.contains(&name.as_str()) {
                pending::<()>().await;
            }
            Ok(printed(&name))
        });
    }

    /// Drives a Run, which has to end or pause in this state.
    async fn drive_to(&self, id: &RunId, expected: RunState) {
        let state = self.engine.drive(id).await.unwrap();
        let error = self.run(id).await.error;
        assert_eq!(state, expected, "{error:?}");
        assert_eq!(self.run(id).await.state, expected);
    }

    /// Starts a Run of a body and drives it until it completes. Returns its result.
    async fn result(&self, body: &str) -> Value {
        let id = self.start(&load_with("", body).await, json!(null)).await;
        self.drive_to(&id, RunState::Completed).await;
        self.run(&id).await.result.unwrap()
    }
}

/// The error of a Run whose body has to fail.
async fn error_of(body: &str) -> String {
    let steady = Steady::new();
    let id = steady.start(&load_with("", body).await, json!(null)).await;
    steady.drive_to(&id, RunState::Paused).await;
    steady.error(&id).await
}

// Retries

const FLAKY: &str = r#"
    return await step("flaky", { retry: { times: 3, backoff: "3 seconds" } }, async () => {
        console.log("attempt");
        return (await exec("print", ["flaky"])).stdout;
    });
"#;

#[tokio::test]
async fn a_failed_step_tries_again_after_waits_that_double() {
    let steady = Steady::new();
    steady.break_programs(&["flaky"]);
    let id = steady.start(&load_body(FLAKY).await, json!(null)).await;
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        for (seconds, attempts) in [(3, 2), (6, 3)] {
            steady
                .host
                .advance(Duration::from_millis(seconds * 1000 - 1));
            assert_waits(drive.as_mut());
            assert_eq!(steady.printed().len(), attempts - 1);
            steady.host.advance(Duration::from_millis(1));
            assert_waits(drive.as_mut());
            assert_eq!(steady.printed().len(), attempts);
        }
        assert_eq!(steady.run(&id).await.state, RunState::Running);
        steady.host.advance(Duration::from_secs(12));
        assert_eq!(drive.await, Ok(RunState::Paused));
    }
    assert_eq!(steady.printed().len(), 4);
    assert_eq!(steady.error(&id).await, "flaky broke");

    // A resumed Run has all its attempts again.
    let mut drive = pin!(steady.engine.drive(&id));
    assert_waits(drive.as_mut());
    steady.break_programs(&[]);
    steady.host.advance(Duration::from_secs(3));
    assert_eq!(drive.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("flaky")));
    assert_eq!(steady.printed().len(), 6);
}

#[tokio::test]
async fn a_restart_keeps_the_failed_attempts_and_their_output() {
    let mut steady = Steady::new();
    steady.break_programs(&["flaky"]);
    let id = steady.start(&load_body(FLAKY).await, json!(null)).await;
    let started = steady.host.now();
    steady.crash_while_waiting(&id);
    let call = steady.call(&id, "flaky").await;
    assert_eq!(call.settled, None);
    let retrying = call.retrying.unwrap();
    assert_eq!((retrying.failed, retrying.next_at), (1, started + 3000));
    assert_eq!(retrying.error.message, "flaky broke");

    steady.host.advance(Duration::from_secs(2));
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        assert_eq!(steady.printed().len(), 1);
        steady.host.advance(Duration::from_secs(1));
        assert_waits(drive.as_mut());
        assert_eq!(steady.printed().len(), 2);
        steady.break_programs(&[]);
        steady.host.advance(Duration::from_secs(6));
        assert_eq!(drive.await, Ok(RunState::Completed));
    }
    let call = steady.call(&id, "flaky").await;
    assert_eq!(call.console.lines.len(), 3);
    assert_eq!(call.retrying.unwrap().failed, 2);
}

#[tokio::test]
async fn a_result_that_does_not_fit_is_a_failed_attempt() {
    let steady = Steady::new();
    let result = steady
        .result(
            r#"
            let attempt = 0;
            return await step("typed", { returns: s.number(), retry: { times: 1, backoff: "0s" } }, () =>
                attempt++ === 0 ? ("one" as any) : 1);
            "#,
        )
        .await;
    assert_eq!(result, json!(1));
}

/// The first attempt leaves code behind that goes on while the second one runs, and after it.
#[tokio::test]
async fn code_left_over_from_a_failed_attempt_cannot_touch_the_next() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let name = request.args.concat();
        polls(u32::try_from(name.len()).unwrap()).await;
        Ok(printed(&name))
    });
    let result = steady
        .result(
            r#"
            const gate = step("gate", {}, () => exec("print", ["gate"]));
            let attempt = 0;
            const value = await step("work", { retry: { times: 1, backoff: "0s" } }, async () => {
                attempt += 1;
                if (attempt === 1) {
                    gate.then(() => { console.log("left over"); exec("print", ["left over"]); });
                    gate.then(() => { throw new Error("left over"); });
                    throw new Error("first");
                }
                await exec("print", ["a longer name"]);
                return "second";
            });
            return value;
            "#,
        )
        .await;
    assert_eq!(result, json!("second"));
    assert_eq!(steady.printed(), ["gate", "a longer name"]);
    let work = steady.call(&RunId::new("run-1"), "work").await;
    assert_eq!(work.console.lines, []);
}

#[tokio::test]
async fn a_pause_does_not_wait_for_a_step_to_back_off() {
    let steady = Steady::new();
    steady.break_programs(&["flaky", "other"]);
    let folder = load_body(
        r#"
        await Promise.all([
            step("flaky", { retry: { times: 1, backoff: "1 hour" } }, () => exec("print", ["flaky"])),
            step("other", {}, () => exec("print", ["other"])),
        ]);
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(steady.error(&id).await, "other broke");
    assert_eq!(steady.call(&id, "flaky").await.settled, None);

    steady.break_programs(&[]);
    let mut drive = pin!(steady.engine.drive(&id));
    assert_waits(drive.as_mut());
    assert_eq!(steady.printed(), ["flaky", "other", "other"]);
    steady.host.advance(minutes(60));
    assert_eq!(drive.await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["flaky", "other", "other", "flaky"]);
}

#[tokio::test]
async fn a_step_that_backed_off_beside_a_failure_is_retried_with_it() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let name = request.args.concat();
        if name == "a" {
            polls(3).await;
        }
        Err(HostError::new(format!("{name} broke")))
    });
    let folder = load_body(
        r#"
        const results = await Promise.allSettled([
            step("a", {}, () => exec("print", ["a"])),
            step("b", { retry: { times: 1, backoff: "1s" } }, () => exec("print", ["b"])),
        ]);
        for (const result of results) if (result.status === "rejected") throw result.reason;
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    {
        let mut drive = pin!(steady.engine.drive(&id));
        // "b" backs off by the time that "a" fails.
        for _ in 0..8 {
            assert_waits(drive.as_mut());
        }
        assert!(steady.call(&id, "a").await.settled.is_some());
        steady.host.advance(Duration::from_secs(1));
        assert_eq!(drive.await, Ok(RunState::Paused));
    }
    steady.break_programs(&[]);
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.printed(), ["a", "b", "b", "a", "b"]);
}

#[tokio::test]
async fn retry_options_are_checked() {
    for (retry, expected) in [
        (
            r#"{ times: 1.5, backoff: "1s" }"#,
            "step() retry 'times' must be a whole number",
        ),
        (
            r#"{ times: -1, backoff: "1s" }"#,
            "step() retry 'times' must be a whole number",
        ),
        (
            r#"{ times: 1, backoff: "soon" }"#,
            "step() retry 'backoff' must be a length of time",
        ),
        (
            r#"{ times: 1 }"#,
            "step() retry 'backoff' must be a length of time",
        ),
        (
            r#"{ times: 1, backoff: "1s", max: 1 }"#,
            "unknown step() retry option 'max'",
        ),
    ] {
        let message = error_of(&format!(
            r#"await step("a", {{ retry: {retry} as any }}, () => 1);"#
        ))
        .await;
        assert!(message.starts_with(expected), "{retry}: {message}");
    }
}

// step.try

#[tokio::test]
async fn step_try_hands_back_the_outcome() {
    let steady = Steady::new();
    steady.break_programs(&["bad"]);
    let result = steady
        .result(
            r#"
            const options = { returns: s.string() };
            return [
                await step.try("good", options, async () => (await exec("print", ["good"])).stdout),
                await step.try("bad", options, async () => (await exec("print", ["bad"])).stdout),
                await step.try("misfit", options, () => 1 as any),
            ];
            "#,
        )
        .await;
    assert_eq!(result[0], json!({ "outcome": "done", "value": "good" }));
    assert_eq!(
        result[1],
        json!({ "outcome": "failed", "reason": "bad broke" })
    );
    assert_eq!(result[2]["outcome"], "failed");
    let reason = result[2]["reason"].as_str().unwrap();
    assert!(reason.contains("its schema refuses: $: "), "{reason}");
}

#[tokio::test]
async fn step_try_uses_up_its_retries_first() {
    let steady = Steady::new();
    steady.break_programs(&["bad"]);
    let result = steady
        .result(
            r#"
            return await step.try("bad", { retry: { times: 2, backoff: "0s" } }, () => exec("print", ["bad"]));
            "#,
        )
        .await;
    assert_eq!(
        result,
        json!({ "outcome": "failed", "reason": "bad broke" })
    );
    assert_eq!(steady.printed(), ["bad", "bad", "bad"]);
}

const TRY_THEN_FAIL: &str = r#"
    const tried = await step.try("merge", {}, () => exec("print", ["merge"]));
    if (tried.outcome === "failed") {
        await step("comment", {}, () => exec("print", [tried.reason]));
    }
    await step("report", {}, () => exec("print", ["report"]));
    if (payload) throw new Error("a bug that names no call");
    return tried.outcome;
"#;

/// Neither an error that names no call nor a Step that fails twice makes it run again.
#[tokio::test]
async fn a_failure_that_step_try_handed_back_is_final() {
    let steady = Steady::new();
    steady.break_programs(&["merge", "report"]);
    let id = steady
        .start(&load_body(TRY_THEN_FAIL).await, json!(false))
        .await;
    for _ in 0..2 {
        steady.drive_to(&id, RunState::Paused).await;
    }
    steady.break_programs(&[]);
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.run(&id).await.result, Some(json!("failed")));
    let expected = ["merge", "merge broke", "report", "report", "report"];
    assert_eq!(steady.printed(), expected);

    let steady = Steady::new();
    steady.break_programs(&["merge"]);
    let id = steady
        .start(&load_body(TRY_THEN_FAIL).await, json!(true))
        .await;
    for _ in 0..3 {
        steady.drive_to(&id, RunState::Paused).await;
    }
    assert_eq!(steady.printed(), ["merge", "merge broke", "report"]);
}

#[tokio::test]
async fn newer_source_decides_whether_a_recorded_failure_throws() {
    let steady = Steady::new();
    steady.break_programs(&["merge"]);
    let folder = load_body(
        r#"
        await step.try("merge", {}, () => exec("print", ["merge"]));
        throw new Error("a bug");
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Paused).await;

    let strict = load_body(r#"await step("merge", {}, () => exec("print", ["merge"]));"#).await;
    steady.host.set_workflows(strict);
    steady.engine.resume_latest(&id).await.unwrap();
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(steady.error(&id).await, "merge broke");
    assert_eq!(steady.printed(), ["merge"]);
    steady.break_programs(&[]);
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.printed(), ["merge", "merge"]);
    assert_eq!(steady.call(&id, "merge").await.kind, CallKind::Step);
}

// Pauses

#[tokio::test]
async fn a_run_pauses_for_the_default_waits_and_is_then_held() {
    let steady = Steady::new();
    steady.break_programs(&["a"]);
    let folder =
        load_body(r#"return (await step("a", {}, () => exec("print", ["a"]))).stdout;"#).await;
    let id = steady.start(&folder, json!(null)).await;
    for wait in [5, 10, 30, 60] {
        steady.drive_to(&id, RunState::Paused).await;
        let due = steady.host.now() + wait * MINUTE;
        assert_eq!(steady.resumes_at(&id).await, Some(due));
        steady.host.advance(minutes(wait.unsigned_abs()));
    }
    steady.drive_to(&id, RunState::Held).await;
    assert_eq!(steady.resumes_at(&id).await, None);
    assert_eq!(steady.error(&id).await, "a broke");
    assert_eq!(steady.run(&id).await.finished_at, None);
    assert_eq!(steady.printed().len(), 5);

    // The owner is there when a held Run goes on, so it is held again at once.
    steady.engine.resume(&id).await.unwrap();
    steady.drive_to(&id, RunState::Held).await;
    steady.break_programs(&[]);
    steady.engine.resume(&id).await.unwrap();
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.run(&id).await.result, Some(json!("a")));
}

#[tokio::test]
async fn a_workflow_sets_its_own_waits() {
    let steady = Steady::new();
    let folder = load_with(r#"resumeAfter: ["2 minutes"]"#, r#"throw new Error("no");"#).await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Paused).await;
    let due = steady.host.now() + 2 * MINUTE;
    assert_eq!(steady.resumes_at(&id).await, Some(due));
    steady.drive_to(&id, RunState::Held).await;

    let steady = Steady::new();
    let folder = load_with("resumeAfter: []", r#"throw new Error("no");"#).await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Held).await;
}

#[tokio::test]
async fn waits_that_are_no_lengths_of_time_are_refused() {
    let dir = tempdir().unwrap();
    let source = r#"import { workflow } from "stead";
export default workflow("example", { resumeAfter: ["5 minutes", "later"] }, async () => 1);"#;
    fs::write(dir.path().join("example.ts"), source).unwrap();
    let error = load_folder(dir.path()).await.unwrap_err().to_string();
    let expected = "workflow option 'resumeAfter' entry must be a length of time";
    assert!(error.contains(expected), "{error}");
}

#[tokio::test]
async fn a_run_that_got_further_has_all_its_waits_again() {
    let mut steady = Steady::new();
    steady.break_programs(&["a"]);
    let folder = load_with(
        r#"resumeAfter: ["1m", "2m"]"#,
        r#"
        await step("a", {}, () => exec("print", ["a"]));
        await step("b", {}, () => exec("print", ["b"]));
        await step("c", {}, () => exec("print", ["c"]));
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Paused).await;
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(steady.run(&id).await.resumes, 2);

    // "a" works now, and a restart doesn't make the Run forget that.
    steady.hang_programs(&["b"]);
    steady.crash_while_waiting(&id);
    steady.break_programs(&["b"]);
    steady.drive_to(&id, RunState::Paused).await;
    let due = steady.host.now() + MINUTE;
    assert_eq!(steady.resumes_at(&id).await, Some(due));
    steady.drive_to(&id, RunState::Paused).await;
    steady.drive_to(&id, RunState::Held).await;
}

/// Its Step works each time, and only then does its code fail.
#[tokio::test]
async fn a_step_that_runs_again_and_again_gets_the_run_no_further() {
    let steady = Steady::new();
    let folder = load_with(
        r#"resumeAfter: ["1m", "1m"]"#,
        r#"
        let release: any;
        const gate = new Promise((resolve) => { release = resolve; });
        await step("a", {}, () => { gate.then(() => { throw new Error("late"); }); });
        release();
        await null;
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Paused).await;
    steady.drive_to(&id, RunState::Paused).await;
    steady.drive_to(&id, RunState::Held).await;
    assert_eq!(steady.error(&id).await, "late");
}

// stop and skip

#[tokio::test]
async fn stop_and_skip_end_the_run_with_a_reason() {
    for (call, state, outcome) in [
        ("stop", RunState::Stopped, RunOutcome::Stopped),
        ("skip", RunState::Skipped, RunOutcome::Skipped),
    ] {
        let steady = Steady::new();
        let folder = load_with(
            TELL,
            &format!(
                r#"
                await step("a", {{}}, () => exec("print", ["a"]));
                try {{
                    {call}("nothing to do");
                }} catch {{
                    // It can't be caught.
                    await step("b", {{}}, () => exec("print", ["b"]));
                }}
                return "never";
                "#
            ),
        )
        .await;
        let id = steady.start(&folder, json!("payload")).await;
        steady.drive_to(&id, state).await;
        let run = steady.run(&id).await;
        let end = run.end.unwrap();
        assert_eq!(
            (end.outcome, end.reason.as_deref()),
            (outcome, Some("nothing to do"))
        );
        assert_eq!((run.result, run.error), (None, None));
        assert_eq!(run.finished_at, Some(steady.host.now()));
        let told = format!(
            "payload run-1 {}: nothing to do",
            json!(outcome).as_str().unwrap()
        );
        assert_eq!(steady.printed(), ["a", told.as_str()]);
    }
}

#[tokio::test]
async fn stop_lets_running_steps_finish() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        polls(3).await;
        Ok(printed(&request.args.concat()))
    });
    let folder = load_with(
        "",
        r#"
        step("beside", {}, () => exec("print", ["beside"])).then(() =>
            step("next", {}, () => exec("print", ["next"])));
        await step("quick", {}, () => 1);
        stop("enough");
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Stopped).await;
    assert_eq!(steady.printed(), ["beside"]);
    assert!(steady.call(&id, "beside").await.settled.is_some());
}

#[tokio::test]
async fn stop_belongs_in_the_body() {
    assert_eq!(
        error_of(r#"await step("a", {}, () => stop("no"));"#).await,
        "stop() can only be called in a workflow's body"
    );
    assert_eq!(
        error_of("skip('');").await,
        "skip() reason must be a non-empty string"
    );
}

// onEnd

#[tokio::test]
async fn on_end_is_told_that_the_body_returned() {
    let steady = Steady::new();
    let id = steady
        .start(&load_with(TELL, "return 7;").await, json!("payload"))
        .await;
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.printed(), ["payload run-1 completed: undefined"]);
    let run = steady.run(&id).await;
    assert_eq!(run.result, Some(json!(7)));
    assert_eq!(run.end.unwrap().outcome, RunOutcome::Completed);
}

#[tokio::test]
async fn an_error_in_on_end_pauses_the_run_and_never_runs_the_body_again() {
    let steady = Steady::new();
    steady.break_programs(&["merge", "tidy"]);
    let folder = load_with(
        r#"
        resumeAfter: ["1m"],
        async onEnd() {
            await step("first", {}, () => exec("print", ["first"]));
            await exec("print", ["tidy"]);
        },"#,
        r#"
        await step.try("merge", {}, () => exec("print", ["merge"]));
        try { await step("push", {}, () => { throw new Error("no"); }); } catch {}
        stop("gave up");
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(steady.error(&id).await, "tidy broke");
    steady.drive_to(&id, RunState::Held).await;
    steady.break_programs(&[]);
    steady.engine.resume(&id).await.unwrap();
    steady.drive_to(&id, RunState::Stopped).await;
    assert_eq!(steady.printed(), ["merge", "first", "tidy", "tidy", "tidy"]);
    let push = steady.call(&id, "push").await;
    assert!(!push.on_end);
    let Some(CallOutcome::Failed { retry, .. }) = push.settled.map(|end| end.outcome) else {
        panic!("it failed");
    };
    assert!(!retry);
}

/// The first run of `onEnd` sees the same as one after a restart.
#[tokio::test]
async fn on_end_has_a_context_of_its_own() {
    let mut steady = Steady::new();
    steady.hang_programs(&["nothing 1767225600000"]);
    let folder = load(
        r#"import { workflow, step, exec } from "stead";
let left = "nothing";
export default workflow("example", {
    async onEnd() { await exec("print", [`${left} ${Date.now()}`]); },
}, async () => {
    left = "something";
    Date.now();
});"#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.crash_while_waiting(&id);
    steady.host.advance(minutes(1));
    steady.hang_programs(&[]);
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(
        steady.printed(),
        ["nothing 1767225600000", "nothing 1767225600000"]
    );
}

#[tokio::test]
async fn on_end_reads_a_clock_of_its_own() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, exec } from "stead";
export default workflow("example", {
    async onEnd() { await exec("print", [String(Date.now())]); },
}, async () => {
    const started = Date.now();
    await step("wait", {}, () => exec("print", ["wait"]));
    return started;
});"#,
    )
    .await;
    let host = Rc::downgrade(&steady.host);
    steady.host.script_exec(move |_| {
        host.upgrade().unwrap().advance(minutes(1));
        async { Ok(printed("")) }
    });
    let started = steady.host.now();
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(
        steady.printed(),
        ["wait".to_owned(), (started + MINUTE).to_string()]
    );
}

#[tokio::test]
async fn on_end_cannot_use_a_name_of_the_body() {
    let steady = Steady::new();
    let on_end = r#"async onEnd() { await step("a", {}, () => exec("print", ["onEnd"])); },"#;
    let folder = load_with(
        on_end,
        r#"await step("a", {}, () => exec("print", ["body"]));"#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(
        steady.error(&id).await,
        "the name 'a' is already used in this Run; every durable call needs its own"
    );
    assert_eq!(steady.printed(), ["body"]);
}

// Controls

#[tokio::test]
async fn resume_is_for_paused_and_held_runs() {
    let steady = Steady::new();
    steady.break_programs(&["a"]);
    let folder = load_body(r#"await step("a", {}, () => exec("print", ["a"]));"#).await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.host.take_woken(), std::slice::from_ref(&id));
    let running = Err(RunError::WrongState(RunState::Running));
    assert_eq!(steady.engine.resume(&id).await, running);
    assert_eq!(steady.engine.resume_latest(&id).await, running);
    steady.drive_to(&id, RunState::Paused).await;

    steady.break_programs(&[]);
    steady.engine.resume(&id).await.unwrap();
    assert_eq!(steady.host.take_woken(), std::slice::from_ref(&id));
    assert_eq!(steady.resumes_at(&id).await, None);
    let run = steady.run(&id).await;
    assert_eq!((run.state, run.error), (RunState::Running, None));
    steady.drive_to(&id, RunState::Completed).await;
    let finished = Err(RunError::Finished(RunState::Completed));
    assert_eq!(steady.engine.resume(&id).await, finished);
    let unknown = RunId::new("nobody");
    assert_eq!(
        steady.engine.resume(&unknown).await,
        Err(RunError::UnknownRun(unknown))
    );
}

#[tokio::test]
async fn resume_latest_reuses_the_steps_whose_names_still_exist() {
    let steady = Steady::new();
    let old = load_with(
        "resumeAfter: []",
        r#"
        const a = await step("a", {}, async () => (await exec("print", ["old a"])).stdout);
        const b = await step("b", {}, async () => (await exec("print", ["old b"])).stdout);
        throw new Error("a bug");
        "#,
    )
    .await;
    let id = steady.start(&old, json!(null)).await;
    steady.drive_to(&id, RunState::Held).await;
    let pinned = steady.run(&id).await.version;

    let new = load_body(
        r#"
        const c = await step("c", {}, async () => (await exec("print", ["new c"])).stdout);
        const a = await step("a", {}, async () => (await exec("print", ["new a"])).stdout);
        return [c, a];
        "#,
    )
    .await;
    steady.host.set_workflows(new);
    // Resume stays on the source the Run started with.
    steady.engine.resume(&id).await.unwrap();
    steady.drive_to(&id, RunState::Held).await;
    assert_eq!(steady.run(&id).await.version, pinned);

    steady.engine.resume_latest(&id).await.unwrap();
    steady.drive_to(&id, RunState::Completed).await;
    let run = steady.run(&id).await;
    assert_eq!(run.result, Some(json!(["new c", "old a"])));
    assert_ne!(run.version, pinned);
    assert_eq!(steady.printed(), ["old a", "old b", "new c"]);
}

#[tokio::test]
async fn resume_latest_needs_the_workflow_to_exist() {
    let steady = Steady::new();
    let folder = load_with("resumeAfter: []", r#"throw new Error("no");"#).await;
    let id = steady.start(&folder, json!(null)).await;
    steady.drive_to(&id, RunState::Held).await;
    steady.host.set_workflows(LoadedFolder::default());
    assert_eq!(
        steady.engine.resume_latest(&id).await,
        Err(RunError::UnknownWorkflow("example".to_owned()))
    );
    assert_eq!(steady.run(&id).await.state, RunState::Held);
}

/// The version prints its own name with each Step.
async fn load_named(version: &str) -> LoadedFolder {
    load_body(&format!(
        r#"
        const go = (name: string) => step(name, {{}}, () => exec("print", [name, "{version}"]));
        await Promise.all([go("quick"), go("slow")]);
        await go("last");
        return "{version}";
        "#
    ))
    .await
}

#[tokio::test]
async fn upgrade_moves_a_live_run_at_its_next_durable_call() {
    let steady = Steady::new();
    let release = Rc::new(Cell::new(false));
    let gate = Rc::clone(&release);
    steady.host.script_exec(move |request| {
        let gate = Rc::clone(&gate);
        async move {
            if request.args[0] == "slow" {
                std::future::poll_fn(|_| {
                    if gate.get() {
                        std::task::Poll::Ready(())
                    } else {
                        std::task::Poll::Pending
                    }
                })
                .await;
            }
            Ok(printed(""))
        }
    });
    let id = steady.start(&load_named("old").await, json!(null)).await;
    let old = steady.run(&id).await.version;
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        steady.host.set_workflows(load_named("new").await);
        steady.engine.upgrade(&id).await.unwrap();
        assert_waits(drive.as_mut());
        // The Step that runs finishes on the old version.
        assert_eq!(steady.run(&id).await.version, old);
        release.set(true);
    }
    // Dropping the drive above would have cut "slow" off, so it runs once more here.
    steady.drive_to(&id, RunState::Completed).await;
    let run = steady.run(&id).await;
    assert_eq!(run.result, Some(json!("new")));
    assert_eq!(run.upgrade_to, None);
}

#[tokio::test]
async fn upgrade_lets_running_steps_finish_and_keeps_their_results() {
    let steady = Steady::new();
    let id = steady.start(&load_named("old").await, json!(null)).await;
    let new = load_named("new").await;
    let host = Rc::downgrade(&steady.host);
    let engine = Engine::new(Rc::clone(&steady.host));
    let engine = Rc::new(engine);
    let upgraded = id.clone();
    steady.host.script_exec(move |request| {
        let (host, engine, id) = (
            host.upgrade().unwrap(),
            Rc::clone(&engine),
            upgraded.clone(),
        );
        let new = new.clone();
        async move {
            if request.args == ["quick", "old"] {
                host.set_workflows(new);
                engine.upgrade(&id).await.unwrap();
            }
            if request.args[0] == "slow" {
                polls(5).await;
            }
            Ok(printed(""))
        }
    });
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.printed(), ["quick old", "slow old", "last new"]);
    assert_eq!(steady.run(&id).await.result, Some(json!("new")));
    // Break the cycle between the host and the engine in its script.
    steady.host.script_exec(|_| async { Ok(printed("")) });
}

#[tokio::test]
async fn upgrade_reaches_a_step_that_backs_off_with_its_next_attempt() {
    let steady = Steady::new();
    steady.break_programs(&["old"]);
    let version = |name: &str| {
        format!(
            r#"await step("a", {{ retry: {{ times: 5, backoff: "1m" }} }}, () => exec("print", ["{name}"]));"#
        )
    };
    let id = steady
        .start(&load_body(&version("old")).await, json!(null))
        .await;
    let mut drive = pin!(steady.engine.drive(&id));
    assert_waits(drive.as_mut());
    steady.host.set_workflows(load_body(&version("new")).await);
    steady.engine.upgrade(&id).await.unwrap();
    steady.host.advance(minutes(1));
    assert_eq!(drive.await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["old", "new"]);
    assert_eq!(steady.call(&id, "a").await.retrying.unwrap().failed, 1);
}

/// "merge" failed as the Run paused, so the resumed Run owes it another try. The upgrade comes before
/// that starts.
#[tokio::test]
async fn upgrade_does_not_replay_a_failure_that_the_run_still_has_to_retry() {
    let version = |name: &str| {
        format!(
            r#"
            const go = (name: string) => step(name, {{}}, () => exec("print", [name, "{name}"]));
            const a = async () => {{
                try {{ await go("lint"); }} catch {{ throw new Error("lint failed"); }}
            }};
            const b = async () => {{
                try {{ await go("slow"); }} catch {{}}
                try {{ await go("merge"); }} catch {{ stop("conflict"); }}
            }};
            await Promise.all([a(), b()]);
            return "{name}";
            "#
        )
    };
    let steady = Steady::new();
    let broken = Rc::new(Cell::new(true));
    let breaks = Rc::clone(&broken);
    steady.host.script_exec(move |request| {
        let broken = breaks.get();
        async move {
            // "slow" fails first, then "lint", and "merge" only once the body has failed.
            polls(match request.args[0].as_str() {
                "slow" => 2,
                "lint" => 4,
                _ => 8,
            })
            .await;
            if broken {
                return Err(HostError::new("broke"));
            }
            Ok(printed(""))
        }
    });
    let id = steady
        .start(&load_with("", &version("old")).await, json!(null))
        .await;
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(steady.error(&id).await, "lint failed");
    let merge = steady.call(&id, "merge").await.settled.unwrap().outcome;
    assert!(matches!(merge, CallOutcome::Failed { retry: true, .. }));

    broken.set(false);
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        steady
            .host
            .set_workflows(load_with("", &version("new")).await);
        steady.engine.upgrade(&id).await.unwrap();
        assert_eq!(drive.await, Ok(RunState::Completed));
    }
    assert_eq!(steady.run(&id).await.result, Some(json!("new")));
    assert_eq!(
        steady.printed()[3..],
        ["lint old", "slow old", "merge new"].map(str::to_owned)
    );
}

#[tokio::test]
async fn upgrade_is_not_for_paused_runs() {
    let steady = Steady::new();
    let folder = load_with(r#"resumeAfter: ["1m"]"#, r#"throw new Error("no");"#).await;
    let id = steady.start(&folder, json!(null)).await;
    for state in [RunState::Paused, RunState::Held] {
        steady.drive_to(&id, state).await;
        let refused = Err(RunError::WrongState(state));
        assert_eq!(steady.engine.upgrade(&id).await, refused);
    }
}

#[tokio::test]
async fn rerun_starts_a_new_run_with_the_same_payload() {
    let steady = Steady::new();
    let id = steady
        .start(&load_body("return ['old', payload];").await, json!(5))
        .await;
    steady.drive_to(&id, RunState::Completed).await;
    steady
        .host
        .set_workflows(load_body("return ['new', payload, run.key ?? null];").await);
    steady.host.take_woken();

    let again = RunId::new("run-2");
    steady.engine.rerun(&id, again.clone()).await.unwrap();
    assert_eq!(steady.host.take_woken(), std::slice::from_ref(&again));
    steady.drive_to(&again, RunState::Completed).await;
    assert_eq!(
        steady.run(&again).await.result,
        Some(json!(["new", 5, null]))
    );
    assert_eq!(steady.run(&id).await.result, Some(json!(["old", 5])));
    assert_eq!(steady.run(&id).await.key.as_deref(), Some("issue-7"));
}

// Cancelling

const TWO_STEPS: &str = r#"
    await step("one", {}, () => exec("print", ["one"]));
    await step("two", {}, () => exec("print", ["two"]));
"#;

#[tokio::test]
async fn cancel_cuts_off_a_live_run_and_runs_on_end() {
    let steady = Steady::new();
    steady.hang_programs(&["one"]);
    let id = steady
        .start(&load_with(TELL, TWO_STEPS).await, json!("payload"))
        .await;
    steady.host.take_woken();
    let mut drive = pin!(steady.engine.drive(&id));
    assert_waits(drive.as_mut());
    let cancelled = steady.engine.cancel(&id, "not needed").await;
    assert_eq!(cancelled, Ok(RunState::Running));
    assert_eq!(steady.host.take_woken(), std::slice::from_ref(&id));
    assert_eq!(drive.await, Ok(RunState::Cancelled));

    assert_eq!(
        steady.printed(),
        ["one", "payload run-1 cancelled: not needed"]
    );
    assert_eq!(steady.host.stopped_agents(), std::slice::from_ref(&id));
    let run = steady.run(&id).await;
    assert_eq!(run.finished_at, Some(steady.host.now()));
    let finished = Err(RunError::Finished(RunState::Cancelled));
    assert_eq!(steady.engine.cancel(&id, "again").await, finished);
}

#[tokio::test]
async fn cancel_of_a_paused_run_leaves_its_failed_steps_alone() {
    let steady = Steady::new();
    steady.break_programs(&["one"]);
    let id = steady
        .start(&load_with(TELL, TWO_STEPS).await, json!("payload"))
        .await;
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(
        steady.engine.cancel(&id, "never mind").await,
        Ok(RunState::Running)
    );
    assert_eq!(steady.resumes_at(&id).await, None);
    steady.drive_to(&id, RunState::Cancelled).await;
    assert_eq!(
        steady.printed(),
        ["one", "payload run-1 cancelled: never mind"]
    );
}

#[tokio::test]
async fn a_restart_goes_on_with_a_cancelled_run_where_it_was() {
    let mut steady = Steady::new();
    let told = "payload run-1 cancelled: enough";
    steady.hang_programs(&["payload run-1 cancelled: enough"]);
    let id = steady
        .start(&load_with(TELL, TWO_STEPS).await, json!("payload"))
        .await;
    assert_eq!(
        steady.engine.cancel(&id, "enough").await,
        Ok(RunState::Running)
    );
    steady.crash_while_waiting(&id);
    steady.hang_programs(&[]);
    steady.drive_to(&id, RunState::Cancelled).await;
    assert_eq!(steady.printed(), [told, told]);
    // Its agents were stopped before `onEnd`, which could have started some of its own.
    assert_eq!(steady.host.stopped_agents(), std::slice::from_ref(&id));
}

#[tokio::test]
async fn cancel_gives_up_an_on_end_that_failed_but_not_one_at_work() {
    let steady = Steady::new();
    steady.hang_programs(&["tidy"]);
    let on_end = r#"async onEnd() { await exec("print", ["tidy"]); },"#;
    let id = steady
        .start(&load_with(on_end, "return 1;").await, json!(null))
        .await;
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        assert_eq!(
            steady.engine.cancel(&id, "too late").await,
            Err(RunError::Ending(RunOutcome::Completed))
        );
        assert_waits(drive.as_mut());
    }
    assert_eq!(
        steady.run(&id).await.end.unwrap().outcome,
        RunOutcome::Completed
    );

    steady.break_programs(&["tidy"]);
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(
        steady.engine.cancel(&id, "leave it").await,
        Ok(RunState::Cancelled)
    );
    let run = steady.run(&id).await;
    assert_eq!(run.end.unwrap().reason.as_deref(), Some("leave it"));
    assert_eq!(run.finished_at, Some(steady.host.now()));
    assert_eq!(steady.resumes_at(&id).await, None);
    assert_eq!(steady.printed(), ["tidy", "tidy"]);
}

/// A host whose commits return a moment after they are made, and whose agents can refuse to stop.
struct SlowHost {
    inner: MemoryHost,
    agents_stuck: Cell<bool>,
}

impl WorkflowHost for SlowHost {
    type JournalError = MemoryJournalError;
    type Tx<'t> = MemoryTx;

    async fn transact<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut MemoryTx) -> Result<T, MemoryJournalError> + Send + 'static,
    ) -> Result<T, MemoryJournalError> {
        let done = self.inner.transact(work).await;
        polls(1).await;
        done
    }

    fn now(&self) -> i64 {
        self.inner.now()
    }

    async fn sleep_until(&self, due: i64) {
        self.inner.sleep_until(due).await;
    }

    fn random(&self) -> f64 {
        self.inner.random()
    }

    fn workflows(&self) -> Arc<LoadedFolder> {
        self.inner.workflows()
    }

    fn new_run_id(&self) -> RunId {
        self.inner.new_run_id()
    }

    fn wake(&self, run: &RunId) {
        self.inner.wake(run);
    }

    async fn stop_agents(&self, run: &RunId) -> Result<(), HostError> {
        self.inner.stop_agents(run).await?;
        if self.agents_stuck.get() {
            return Err(HostError::new("no answer"));
        }
        Ok(())
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput, HostError> {
        self.inner.exec(request).await
    }
}

/// A Run of `folder` on a [`SlowHost`] whose programs all work.
async fn start_slowly(folder: LoadedFolder) -> (Rc<SlowHost>, Engine<SlowHost>, RunId) {
    let host = Rc::new(SlowHost {
        inner: MemoryHost::new(),
        agents_stuck: Cell::new(false),
    });
    host.inner
        .script_exec(|request| async move { Ok(printed(&request.args.concat())) });
    host.inner.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));
    let new = NewRun {
        id: RunId::new("run-1"),
        workflow: "example".to_owned(),
        key: None,
        payload: json!(null),
    };
    let id = engine.start(new).await.unwrap();
    (host, engine, id)
}

/// The control finds the Run paused, and the scheduler then finds that it still has a live context.
#[tokio::test]
async fn a_control_that_comes_as_the_run_pauses_is_not_lost() {
    for (cancel, expected) in [(true, RunState::Cancelled), (false, RunState::Held)] {
        let folder = load_with(r#"resumeAfter: ["1m"]"#, r#"throw new Error("no");"#).await;
        let (host, engine, id) = start_slowly(folder).await;
        let mut drive = pin!(engine.drive(&id));
        let state = || {
            let id = id.clone();
            host.inner
                .transact(move |tx| Ok(tx.run(&id)?.unwrap().state))
        };
        while state().await.unwrap() != RunState::Paused {
            assert_waits(drive.as_mut());
        }
        if cancel {
            engine.cancel(&id, "enough").await.unwrap();
        } else {
            engine.resume(&id).await.unwrap();
        }
        assert_eq!(engine.drive(&id).await, Err(RunError::Live(id.clone())));
        assert_eq!(drive.await, Ok(expected));
        assert_eq!(state().await, Ok(expected));
    }
}

#[tokio::test]
async fn agents_that_do_not_stop_pause_the_run_before_on_end() {
    let on_end = r#"resumeAfter: [], async onEnd() { await exec("print", ["tidy"]); },"#;
    let (host, engine, id) = start_slowly(load_with(on_end, TWO_STEPS).await).await;
    host.agents_stuck.set(true);
    engine.cancel(&id, "enough").await.unwrap();
    assert_eq!(engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(host.inner.execs().len(), 0);

    // Another cancel has them stopped again, and doesn't leave them at work for a finished Run.
    assert_eq!(engine.cancel(&id, "again").await, Ok(RunState::Running));
    assert_eq!(engine.drive(&id).await, Ok(RunState::Held));
    host.agents_stuck.set(false);
    engine.resume(&id).await.unwrap();
    assert_eq!(engine.drive(&id).await, Ok(RunState::Cancelled));
    assert_eq!(host.inner.stopped_agents().len(), 3);
    assert_eq!(host.inner.execs().len(), 1);
}

#[tokio::test]
async fn cancel_stops_the_agents_even_if_the_source_no_longer_opens() {
    let steady = Steady::new();
    let id = steady
        .start(&load_with("", TWO_STEPS).await, json!(null))
        .await;
    let version = steady.run(&id).await.version;
    let broken = steady.host.transact(move |tx| {
        let mut source = tx.version(&version)?.unwrap();
        for text in source.sources.values_mut() {
            "throw new Error('refused');".clone_into(text);
        }
        tx.put_version(&source)
    });
    broken.await.unwrap();
    steady.engine.cancel(&id, "enough").await.unwrap();
    steady.drive_to(&id, RunState::Paused).await;
    assert_eq!(steady.error(&id).await, "refused");
    assert_eq!(steady.host.stopped_agents(), std::slice::from_ref(&id));
}

// What a Step changes outside its Run

#[tokio::test]
async fn store_writes_commit_with_their_step() {
    let steady = Steady::new();
    steady.hang_programs(&["wait"]);
    let folder = load_with(
        "",
        r#"
        const entry = store.entry("claims/1", s.object({ by: s.string() }));
        await step("claim", {}, async () => {
            await entry.set({ by: "me" });
            await exec("print", [JSON.stringify(await entry.get())]);
            await exec("print", ["wait"]);
        });
        await step("release", {}, async () => {
            await entry.set({ by: "nobody" });
            await entry.delete();
            await exec("print", [String(await entry.get())]);
        });
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        assert_eq!(steady.printed(), [r#"{"by":"me"}"#, "wait"]);
        assert_eq!(steady.store_entry("claims/1").await, None);
    }
    steady.hang_programs(&["undefined"]);
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        let entry = steady.store_entry("claims/1").await.unwrap();
        assert_eq!(entry.value, json!({ "by": "me" }));
        assert_eq!((entry.revision, entry.writer), (1, Some(id.clone())));
    }
    steady.hang_programs(&[]);
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.store_entry("claims/1").await, None);
}

#[tokio::test]
async fn a_failed_attempt_changes_nothing() {
    let steady = Steady::new();
    let result = steady
        .result(
            r#"
            const count = store.entry("count", s.number());
            const add = async () => { await count.set(((await count.get()) ?? 0) + 1); };
            await step("first", {}, add);
            await step.try("fails", {}, async () => { await add(); throw new Error("no"); });
            let attempt = 0;
            await step("second", { retry: { times: 1, backoff: "0s" } }, async () => {
                await add();
                if (attempt++ === 0) throw new Error("no");
            });
            return await step("read", {}, () => count.get());
            "#,
        )
        .await;
    assert_eq!(result, json!(2));
    assert_eq!(steady.store_entry("count").await.unwrap().revision, 2);
}

#[tokio::test]
async fn store_values_have_to_fit_their_schema() {
    let set = |value: &str| {
        format!(r#"await step("a", {{}}, () => store.entry("n", s.unknown()).set({value}));"#)
    };
    assert_eq!(
        error_of(&set("undefined")).await,
        "the Store entry 'n' can't be undefined; delete() removes it"
    );
    let message = error_of(
        r#"
        await step("a", {}, () => store.entry("n", s.string()).set("one"));
        await step("b", {}, () => store.entry("n", s.number()).get());
        "#,
    )
    .await;
    assert!(
        message.starts_with("the Store entry 'n' doesn't fit its schema: $: "),
        "{message}"
    );
}

/// "example" starts Runs of "other", which is in the same file.
async fn load_pair(body: &str) -> LoadedFolder {
    load(&format!(
        r#"import {{ workflow, step, exec, start, cancel, store, s }} from "stead";
const other = workflow("other", {{}}, async (payload: any) => payload);
export default [other, workflow("example", {{}}, async (payload: any) => {{ {body} }})];"#
    ))
    .await
}

#[tokio::test]
async fn a_started_run_commits_with_its_step() {
    let steady = Steady::new();
    steady.hang_programs(&["wait"]);
    let folder = load_pair(
        r#"
        return await step("fan out", {}, async () => {
            const [first, same] = await Promise.all([
                start(other, { n: 1 }, { key: "a" }),
                start(other, { n: 2 }, { key: "a" }),
            ]);
            const third = await start(other, { n: 3 }, { key: "b" });
            await exec("print", ["wait"]);
            return [first.runId === same.runId, first.runId, third.runId];
        });
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.host.take_woken();
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        assert_eq!(steady.host.take_woken(), []);
    }
    steady.hang_programs(&[]);
    steady.drive_to(&id, RunState::Completed).await;
    let result = steady.run(&id).await.result.unwrap();
    assert_eq!(result[0], json!(true));
    let started: Vec<RunId> = [&result[1], &result[2]]
        .map(|id| RunId::new(id.as_str().unwrap()))
        .into();
    assert_eq!(steady.host.take_woken(), started);
    for (id, payload) in started.iter().zip([json!({ "n": 1 }), json!({ "n": 3 })]) {
        steady.drive_to(id, RunState::Completed).await;
        assert_eq!(steady.run(id).await.result, Some(payload));
    }
}

#[tokio::test]
async fn a_step_whose_key_another_run_took_runs_again_with_that_runs_id() {
    let steady = Steady::new();
    let folder = load_pair(
        r#"
        return await step("start", {}, async () => {
            const { runId } = await start(other, 1, { key: "a" });
            await exec("print", [runId]);
            return runId;
        });
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let host = Rc::downgrade(&steady.host);
    steady.host.script_exec(move |_| {
        let engine = Engine::new(host.upgrade().unwrap());
        async move {
            let rival = NewRun {
                id: RunId::new("rival"),
                workflow: "other".to_owned(),
                key: Some("a".to_owned()),
                payload: json!(2),
            };
            engine.start(rival).await.unwrap();
            Ok(printed(""))
        }
    });
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.run(&id).await.result, Some(json!("rival")));
    assert_eq!(steady.printed(), ["started-1", "rival"]);
}

#[tokio::test]
async fn a_step_cancels_another_run() {
    let steady = Steady::new();
    let folder =
        load_pair(r#"await step("cancel", {}, () => cancel(payload, "superseded"));"#).await;
    steady.host.set_workflows(folder);
    let start = |id: &str, workflow: &str, payload: Value| NewRun {
        id: RunId::new(id),
        workflow: workflow.to_owned(),
        key: None,
        payload,
    };
    let victim = start("victim", "other", json!(null));
    let victim = steady.engine.start(victim).await.unwrap();
    let canceller = start("canceller", "example", json!("victim"));
    let canceller = steady.engine.start(canceller).await.unwrap();
    steady.host.take_woken();
    steady.drive_to(&canceller, RunState::Completed).await;
    assert_eq!(steady.host.take_woken(), std::slice::from_ref(&victim));
    let end = steady.run(&victim).await.end.unwrap();
    assert_eq!(end.reason.as_deref(), Some("superseded"));
    steady.drive_to(&victim, RunState::Cancelled).await;

    // A finished Run stays as it is.
    let late = start("late", "example", json!("victim"));
    let late = steady.engine.start(late).await.unwrap();
    steady.drive_to(&late, RunState::Completed).await;
    for (id, target, message) in [
        ("self", "self", "a Run can't cancel itself; stop() ends it"),
        ("lost", "nobody", "there is no Run 'nobody'"),
    ] {
        let run = steady
            .engine
            .start(start(id, "example", json!(target)))
            .await
            .unwrap();
        steady.drive_to(&run, RunState::Paused).await;
        assert_eq!(steady.error(&run).await, message);
    }
}

#[tokio::test]
async fn changes_outside_the_run_need_a_step_or_on_end() {
    for (call, label) in [
        (
            r#"store.entry("a", s.number()).set(1)"#,
            "store.entry().set()",
        ),
        (
            r#"store.entry("a", s.number()).get()"#,
            "store.entry().get()",
        ),
        (r#"cancel("a", "b")"#, "cancel()"),
    ] {
        assert_eq!(
            error_of(&format!("await {call};")).await,
            format!("{label} can only be called inside a Step or onEnd")
        );
    }
    let steady = Steady::new();
    let on_end = r#"async onEnd() {
        const entry = store.entry("a", s.number());
        await entry.set(1);
        await step("more", {}, async () => { await entry.set((await entry.get())! + 1); });
    },"#;
    let id = steady
        .start(&load_with(on_end, "").await, json!(null))
        .await;
    steady.drive_to(&id, RunState::Completed).await;
    assert_eq!(steady.store_entry("a").await.unwrap().value, json!(2));
}
