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
    RunSubject, RunsFilter, WorkflowHost, load_folder,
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
        subject: None,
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
                subject: None,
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
        subject: None,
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

// Cross-Run calls: start key semantics, receipts, runs, cancel, and transactional Store

#[tokio::test]
async fn start_sets_subject_and_deduplicates_across_versions_and_all_states() {
    let steady = Steady::new();
    let v1 = load(
        r#"import { workflow, step, sleep, exec, stop, skip, start, s } from "stead";
const worker = workflow("worker", { resumeAfter: ["5m"] }, async (payload: any) => {
    if (payload.mode === "wait") {
        await sleep("nap", "10m");
        return "waited";
    }
    if (payload.mode === "pause") {
        throw new Error("boom");
    }
    if (payload.mode === "stop") {
        stop("stopped-reason");
    }
    if (payload.mode === "skip") {
        skip("skipped-reason");
    }
    if (payload.mode === "hang") {
        await step("hang", {}, () => exec("print", ["hang"]));
    }
    return payload;
});
const heldWorker = workflow("heldWorker", { resumeAfter: [] }, async () => {
    throw new Error("held-boom");
});
const twin = workflow("twin", {}, async (payload: any) => payload);
const starter = workflow("starter", {}, async (payload: any) => {
    return await step("go", {}, async () => {
        const target =
            payload.target === "heldWorker"
                ? heldWorker
                : payload.target === "twin"
                    ? twin
                    : worker;
        return await start(target, payload.data, payload.options);
    });
});
export default [worker, heldWorker, twin, starter];"#,
    )
    .await;
    steady.host.set_workflows(v1);
    steady.hang_programs(&["hang"]);

    let call_start = |id: &str, target: &str, data: Value, options: Value| NewRun {
        id: RunId::new(id),
        workflow: "starter".to_owned(),
        key: None,
        payload: json!({ "target": target, "data": data, "options": options }),
        subject: None,
    };

    // Start with URL subject and ThreadRef subject.
    let s_url = steady
        .engine
        .start(call_start(
            "s-url",
            "worker",
            json!({ "mode": "complete", "n": 1 }),
            json!({ "key": "k-completed", "subject": "https://github.com/soodoh/stead/issues/283" }),
        ))
        .await
        .unwrap();
    steady.drive_to(&s_url, RunState::Completed).await;
    let completed_id = RunId::new(
        steady.run(&s_url).await.result.unwrap()["runId"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(
        steady.run(&completed_id).await.subject,
        Some(RunSubject::Url(
            "https://github.com/soodoh/stead/issues/283".to_owned()
        ))
    );
    steady.drive_to(&completed_id, RunState::Completed).await;

    let s_thread = steady
        .engine
        .start(call_start(
            "s-thread",
            "twin",
            json!({ "n": 99 }),
            json!({ "key": "k-completed", "subject": { "threadId": "th-7" } }),
        ))
        .await
        .unwrap();
    steady.drive_to(&s_thread, RunState::Completed).await;
    let twin_id = RunId::new(
        steady.run(&s_thread).await.result.unwrap()["runId"]
            .as_str()
            .unwrap(),
    );
    assert_ne!(twin_id, completed_id, "keys are scoped per Workflow");
    assert_eq!(
        steady.run(&twin_id).await.subject,
        Some(RunSubject::Thread {
            thread_id: "th-7".to_owned()
        })
    );

    // Put Runs in every remaining state: running, waiting, paused, held, suspended, stopped,
    // skipped, cancelled.
    let make_worker = |id: &str, wf: &str, key: &str, data: Value| NewRun {
        id: RunId::new(id),
        workflow: wf.to_owned(),
        key: Some(key.to_owned()),
        payload: data,
        subject: None,
    };

    let running_id = steady
        .engine
        .start(make_worker(
            "r-running",
            "worker",
            "k-running",
            json!({ "mode": "hang" }),
        ))
        .await
        .unwrap();
    let mut running_drive = pin!(steady.engine.drive(&running_id));
    assert_waits(running_drive.as_mut());
    assert_eq!(steady.run(&running_id).await.state, RunState::Running);

    let waiting_id = steady
        .engine
        .start(make_worker(
            "r-waiting",
            "worker",
            "k-waiting",
            json!({ "mode": "wait" }),
        ))
        .await
        .unwrap();
    let mut waiting_drive = pin!(steady.engine.drive(&waiting_id));
    assert_waits(waiting_drive.as_mut());
    assert_eq!(steady.run(&waiting_id).await.state, RunState::Waiting);

    let paused_id = steady
        .engine
        .start(make_worker(
            "r-paused",
            "worker",
            "k-paused",
            json!({ "mode": "pause" }),
        ))
        .await
        .unwrap();
    steady.drive_to(&paused_id, RunState::Paused).await;

    let held_id = steady
        .engine
        .start(make_worker(
            "r-held",
            "heldWorker",
            "k-held",
            json!({ "v": 1 }),
        ))
        .await
        .unwrap();
    steady.drive_to(&held_id, RunState::Held).await;

    let suspended_id = steady
        .engine
        .start(make_worker(
            "r-suspended",
            "worker",
            "k-suspended",
            json!({ "v": 1 }),
        ))
        .await
        .unwrap();
    steady
        .host
        .transact({
            let suspended_id = suspended_id.clone();
            move |tx| {
                let mut run = tx.run(&suspended_id)?.unwrap();
                run.state = RunState::Suspended;
                tx.put_run(&run)
            }
        })
        .await
        .unwrap();

    let stopped_id = steady
        .engine
        .start(make_worker(
            "r-stopped",
            "worker",
            "k-stopped",
            json!({ "mode": "stop" }),
        ))
        .await
        .unwrap();
    steady.drive_to(&stopped_id, RunState::Stopped).await;

    let skipped_id = steady
        .engine
        .start(make_worker(
            "r-skipped",
            "worker",
            "k-skipped",
            json!({ "mode": "skip" }),
        ))
        .await
        .unwrap();
    steady.drive_to(&skipped_id, RunState::Skipped).await;

    let cancelled_id = steady
        .engine
        .start(make_worker(
            "r-cancelled",
            "worker",
            "k-cancelled",
            json!({ "mode": "hang" }),
        ))
        .await
        .unwrap();
    steady.engine.cancel(&cancelled_id, "done").await.unwrap();
    steady.drive_to(&cancelled_id, RunState::Cancelled).await;

    // Reload a new version of `worker` and `heldWorker` to prove uniqueness spans versions.
    let v2 = load(
        r#"import { workflow, step, start } from "stead";
const worker = workflow("worker", {}, async (payload: any) => ({ version: 2, payload }));
const heldWorker = workflow("heldWorker", {}, async () => "v2");
const starter = workflow("starter", {}, async (payload: any) => {
    return await step("go", {}, async () => {
        const target = payload.target === "heldWorker" ? heldWorker : worker;
        return await start(target, payload.data, payload.options);
    });
});
export default [worker, heldWorker, starter];"#,
    )
    .await;
    steady.host.set_workflows(v2);

    let cases = [
        ("worker", "k-completed", &completed_id),
        ("worker", "k-running", &running_id),
        ("worker", "k-waiting", &waiting_id),
        ("worker", "k-paused", &paused_id),
        ("heldWorker", "k-held", &held_id),
        ("worker", "k-suspended", &suspended_id),
        ("worker", "k-stopped", &stopped_id),
        ("worker", "k-skipped", &skipped_id),
        ("worker", "k-cancelled", &cancelled_id),
    ];

    for (idx, (wf, key, expected_id)) in cases.iter().enumerate() {
        let before = steady.run(expected_id).await;
        steady.host.take_woken();
        let probe = steady
            .engine
            .start(call_start(
                &format!("probe-{idx}"),
                wf,
                json!({ "replacement": true }),
                json!({ "key": key, "subject": "https://example.com/ignored" }),
            ))
            .await
            .unwrap();
        steady.host.take_woken();
        steady.drive_to(&probe, RunState::Completed).await;
        assert_eq!(
            steady.run(&probe).await.result,
            Some(json!({ "runId": expected_id })),
            "state {:?}",
            before.state
        );
        // Nothing new started, and original Run's payload, subject, version and state are unchanged.
        assert_eq!(steady.host.take_woken(), [], "state {:?}", before.state);
        let after = steady.run(expected_id).await;
        assert_eq!(after.payload, before.payload);
        assert_eq!(after.subject, before.subject);
        assert_eq!(after.version, before.version);
        assert_eq!(after.state, before.state);
    }
}

#[tokio::test]
async fn start_validates_payload_against_target_workflow_schema() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, start, s } from "stead";
const target = workflow(
    "target",
    { payload: s.object({ issue: s.number() }) },
    async (payload) => payload.issue,
);
const caller = workflow("caller", {}, async (payload: any) => {
    return await step("launch", {}, () => start(target, payload, { key: "k1" }));
});
export default [target, caller];"#,
    )
    .await;
    steady.host.set_workflows(folder);

    // JS start() rejects invalid payload.
    let bad = steady
        .engine
        .start(NewRun {
            id: RunId::new("bad"),
            workflow: "caller".to_owned(),
            key: None,
            payload: json!({ "issue": "not-a-number" }),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&bad, RunState::Paused).await;
    let err = steady.error(&bad).await;
    assert!(err.contains("$.issue"), "{err}");

    // Direct Engine::start rejects invalid payload with a typed error.
    let direct = steady
        .engine
        .start(NewRun {
            id: RunId::new("direct-bad"),
            workflow: "target".to_owned(),
            key: Some("k1".to_owned()),
            payload: json!({ "issue": "nope" }),
            subject: None,
        })
        .await;
    assert!(
        matches!(direct, Err(RunError::InvalidPayload { .. })),
        "{direct:?}"
    );
}

#[tokio::test]
async fn concurrent_starts_racing_on_the_same_key_create_one_run_and_return_its_id() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, exec, start } from "stead";
const worker = workflow("worker", {}, async (payload: any) => payload);
const racer = workflow("racer", {}, async (payload: any) => {
    return await step("race", {}, async () => {
        const { runId } = await start(worker, payload.data, {
            key: "shared-key",
            subject: payload.subject,
        });
        await exec("print", [payload.gate]);
        return runId;
    });
});
export default [worker, racer];"#,
    )
    .await;
    steady.host.set_workflows(folder);

    // Gate both racers inside their Step after calling start() so both buffer a new Run.
    let gate_a = Rc::new(std::cell::RefCell::new((
        false,
        Vec::<std::task::Waker>::new(),
    )));
    let gate_b = Rc::new(std::cell::RefCell::new((
        false,
        Vec::<std::task::Waker>::new(),
    )));
    let ga = Rc::clone(&gate_a);
    let gb = Rc::clone(&gate_b);
    steady.host.script_exec(move |request| {
        let ga = Rc::clone(&ga);
        let gb = Rc::clone(&gb);
        async move {
            let gate = if request.args[0] == "a" { ga } else { gb };
            std::future::poll_fn(|cx| {
                let mut state = gate.borrow_mut();
                if state.0 {
                    std::task::Poll::Ready(())
                } else {
                    state.1.push(cx.waker().clone());
                    std::task::Poll::Pending
                }
            })
            .await;
            Ok(printed(&request.args[0]))
        }
    });

    let a = steady
        .engine
        .start(NewRun {
            id: RunId::new("racer-a"),
            workflow: "racer".to_owned(),
            key: None,
            payload: json!({ "data": "from-a", "subject": "https://example.com/a", "gate": "a" }),
            subject: None,
        })
        .await
        .unwrap();
    let b = steady
        .engine
        .start(NewRun {
            id: RunId::new("racer-b"),
            workflow: "racer".to_owned(),
            key: None,
            payload: json!({ "data": "from-b", "subject": "https://example.com/b", "gate": "b" }),
            subject: None,
        })
        .await
        .unwrap();
    steady.host.take_woken();

    let mut drive_a = pin!(steady.engine.drive(&a));
    let mut drive_b = pin!(steady.engine.drive(&b));
    assert_waits(drive_a.as_mut());
    assert_waits(drive_b.as_mut());

    // Release A first so it commits the Run, then release B so B sees the key conflict and retries.
    {
        let mut state = gate_a.borrow_mut();
        state.0 = true;
        for waker in state.1.drain(..) {
            waker.wake();
        }
    }
    assert_eq!(drive_a.await, Ok(RunState::Completed));
    {
        let mut state = gate_b.borrow_mut();
        state.0 = true;
        for waker in state.1.drain(..) {
            waker.wake();
        }
    }
    assert_eq!(drive_b.await, Ok(RunState::Completed));

    let id_a = steady.run(&a).await.result.unwrap();
    let id_b = steady.run(&b).await.result.unwrap();
    assert_eq!(id_a, id_b);
    let winner = RunId::new(id_a.as_str().unwrap());
    assert_eq!(steady.host.take_woken(), std::slice::from_ref(&winner));
    let winner_run = steady.run(&winner).await;
    assert_eq!(winner_run.payload, json!("from-a"));
    assert_eq!(
        winner_run.subject,
        Some(RunSubject::Url("https://example.com/a".to_owned()))
    );

    // Also test direct concurrent Engine::start calls racing on one key.
    let (r1, r2) = tokio::join!(
        steady.engine.start(NewRun {
            id: RunId::new("direct-1"),
            workflow: "worker".to_owned(),
            key: Some("direct-race".to_owned()),
            payload: json!("first"),
            subject: Some(RunSubject::Url("https://example.com/1".to_owned())),
        }),
        steady.engine.start(NewRun {
            id: RunId::new("direct-2"),
            workflow: "worker".to_owned(),
            key: Some("direct-race".to_owned()),
            payload: json!("second"),
            subject: Some(RunSubject::Url("https://example.com/2".to_owned())),
        }),
    );
    let id1 = r1.unwrap();
    let id2 = r2.unwrap();
    assert_eq!(id1, id2);
    assert_eq!(steady.host.take_woken(), std::slice::from_ref(&id1));
    assert_eq!(steady.run(&id1).await.payload, json!("first"));
    assert_eq!(
        steady.run(&id1).await.subject,
        Some(RunSubject::Url("https://example.com/1".to_owned()))
    );
}

#[tokio::test]
async fn deleting_a_run_leaves_a_key_receipt_that_refuses_subsequent_starts_with_typed_error() {
    let mut steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, exec, start, skip, DeletedKeyError } from "stead";
const worker = workflow("worker", {}, async (payload: any) => {
    if (payload === "skip") skip("nothing to do");
    return payload;
});
const other = workflow("other", {}, async (payload: any) => payload);
const catchInside = workflow("catchInside", {}, async (payload: any) => {
    return await step("try-start", {}, async () => {
        try {
            await start(worker, "again", { key: payload.key });
            return { caught: false };
        } catch (err) {
            return {
                caught: err instanceof DeletedKeyError,
                name: err instanceof Error ? err.name : null,
                code: (err as any)?.code ?? null,
                workflow: (err as any)?.workflow ?? null,
                key: (err as any)?.key ?? null,
            };
        }
    });
});
const catchOutside = workflow("catchOutside", {}, async (payload: any) => {
    let caught: any = null;
    try {
        await step("launch", {}, () => start(worker, "again", { key: payload.key }));
    } catch (err) {
        caught = {
            isDeletedKey: err instanceof DeletedKeyError,
            name: err instanceof Error ? err.name : null,
            code: (err as any)?.code ?? null,
            workflow: (err as any)?.workflow ?? null,
            key: (err as any)?.key ?? null,
        };
    }
    await step("hang-after", {}, () => exec("print", ["hang-after"]));
    return caught;
});
const raceDelete = workflow("raceDelete", {}, async () => {
    return await step("race", {}, async () => {
        try {
            const { runId } = await start(worker, "mine", { key: "raced-delete" });
            await exec("print", ["trigger-delete"]);
            return { status: "started", runId };
        } catch (err) {
            if (err instanceof DeletedKeyError) {
                return { status: "deleted", workflow: err.workflow, key: err.key };
            }
            throw err;
        }
    });
});
const startOther = workflow("startOther", {}, async (payload: any) => {
    return await step("go", {}, () => start(other, "ok", { key: payload.key }));
});
export default [worker, other, catchInside, catchOutside, raceDelete, startOther];"#,
    )
    .await;
    steady.host.set_workflows(folder);

    // An unfinished Run can't be deleted.
    let active = steady
        .engine
        .start(NewRun {
            id: RunId::new("active"),
            workflow: "worker".to_owned(),
            key: Some("k-active".to_owned()),
            payload: json!("ok"),
            subject: None,
        })
        .await
        .unwrap();
    assert_eq!(
        steady.engine.delete_run(&active).await,
        Err(RunError::WrongState(RunState::Running))
    );

    // Finish a skipped Run, then delete it: receipt stays, Run is gone.
    let skipped = steady
        .engine
        .start(NewRun {
            id: RunId::new("old-skipped"),
            workflow: "worker".to_owned(),
            key: Some("pr/1".to_owned()),
            payload: json!("skip"),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&skipped, RunState::Skipped).await;
    steady.engine.delete_run(&skipped).await.unwrap();
    assert_eq!(
        steady
            .host
            .transact({
                let skipped = skipped.clone();
                move |tx| tx.run(&skipped)
            })
            .await
            .unwrap(),
        None
    );

    // Deleting an unknown Run fails with UnknownRun.
    assert_eq!(
        steady.engine.delete_run(&skipped).await,
        Err(RunError::UnknownRun(skipped.clone()))
    );

    // Direct Engine::start on the deleted key fails with RunError::DeletedKey.
    steady.host.take_woken();
    assert_eq!(
        steady
            .engine
            .start(NewRun {
                id: RunId::new("recreate"),
                workflow: "worker".to_owned(),
                key: Some("pr/1".to_owned()),
                payload: json!("again"),
                subject: None,
            })
            .await,
        Err(RunError::DeletedKey {
            workflow: "worker".to_owned(),
            key: "pr/1".to_owned(),
        })
    );
    assert_eq!(steady.host.take_woken(), []);

    // A different Workflow can still use the same key.
    let ok_other = steady
        .engine
        .start(NewRun {
            id: RunId::new("other-starter"),
            workflow: "startOther".to_owned(),
            key: None,
            payload: json!({ "key": "pr/1" }),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&ok_other, RunState::Completed).await;

    // Catching DeletedKeyError inside a Step.
    let inside = steady
        .engine
        .start(NewRun {
            id: RunId::new("inside"),
            workflow: "catchInside".to_owned(),
            key: None,
            payload: json!({ "key": "pr/1" }),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&inside, RunState::Completed).await;
    assert_eq!(
        steady.run(&inside).await.result,
        Some(json!({
            "caught": true,
            "name": "DeletedKeyError",
            "code": "deleted_key",
            "workflow": "worker",
            "key": "pr/1",
        }))
    );

    // Catching DeletedKeyError outside a Step AND replaying across a restart preserves its type!
    steady.hang_programs(&["hang-after"]);
    let outside = steady
        .engine
        .start(NewRun {
            id: RunId::new("outside"),
            workflow: "catchOutside".to_owned(),
            key: None,
            payload: json!({ "key": "pr/1" }),
            subject: None,
        })
        .await
        .unwrap();
    steady.crash_while_waiting(&outside);
    steady.hang_programs(&[]);
    steady.drive_to(&outside, RunState::Completed).await;
    assert_eq!(
        steady.run(&outside).await.result,
        Some(json!({
            "isDeletedKey": true,
            "name": "DeletedKeyError",
            "code": "deleted_key",
            "workflow": "worker",
            "key": "pr/1",
        }))
    );

    // Racing against a rival that creates and deletes the key before the Step commits:
    // the Step retries and observes DeletedKeyError instead of recreating the work.
    let raced = steady
        .engine
        .start(NewRun {
            id: RunId::new("raced"),
            workflow: "raceDelete".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    let host = Rc::downgrade(&steady.host);
    steady.host.script_exec(move |_| {
        let engine = Engine::new(host.upgrade().unwrap());
        async move {
            let rival = engine
                .start(NewRun {
                    id: RunId::new("rival-deleted"),
                    workflow: "worker".to_owned(),
                    key: Some("raced-delete".to_owned()),
                    payload: json!("skip"),
                    subject: None,
                })
                .await
                .unwrap();
            engine.drive(&rival).await.unwrap();
            engine.delete_run(&rival).await.unwrap();
            Ok(printed("ok"))
        }
    });
    steady.drive_to(&raced, RunState::Completed).await;
    assert_eq!(
        steady.run(&raced).await.result,
        Some(json!({
            "status": "deleted",
            "workflow": "worker",
            "key": "raced-delete",
        }))
    );
    steady
        .host
        .script_exec(|r| async move { Ok(printed(&r.args.join(" "))) });
}

#[tokio::test]
async fn runs_filters_sorts_clamps_limit_paginates_and_includes_skipped() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, title, tags, subject, skip, stop, runs } from "stead";
const alpha = workflow("alpha", { resumeAfter: [] }, async (payload: any) => {
    if (payload.title) await title(payload.title);
    if (payload.tags) await tags(payload.tags);
    if (payload.subject) await subject(payload.subject);
    if (payload.mode === "skip") skip(payload.reason);
    if (payload.mode === "stop") stop(payload.reason);
    if (payload.mode === "fail") throw new Error(payload.reason);
    return "ok";
});
const beta = workflow("beta", {}, async () => "beta");
const query = workflow("query", {}, async (payload: any) => {
    return await step("list", {}, () => {
        if (payload.byDef) {
            return runs({ ...payload.filter, workflow: alpha });
        }
        return runs(payload.filter);
    });
});
const outside = workflow("outside", {}, async () => {
    await runs();
});
export default [alpha, beta, query, outside];"#,
    )
    .await;
    steady.host.set_workflows(folder);

    // runs() outside a Step or onEnd is refused.
    let bad_scope = steady
        .engine
        .start(NewRun {
            id: RunId::new("outside-1"),
            workflow: "outside".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&bad_scope, RunState::Paused).await;
    assert_eq!(
        steady.error(&bad_scope).await,
        "runs() can only be called inside a Step or onEnd"
    );

    // Seed Runs across distinct timestamps, workflows, statuses, keys (including SQL wildcards),
    // tags, and subjects.
    let start_and_drive = |id: &str, wf: &str, key: Option<&str>, payload: Value| NewRun {
        id: RunId::new(id),
        workflow: wf.to_owned(),
        key: key.map(str::to_owned),
        payload,
        subject: None,
    };

    steady.host.advance(Duration::from_secs(10));
    let r1 = steady
        .engine
        .start(start_and_drive(
            "r1",
            "alpha",
            Some("impl/a_b%c/1"),
            json!({
                "title": "First",
                "tags": ["triage", "repo-a"],
                "subject": "https://github.com/soodoh/stead/issues/1",
                "mode": "complete"
            }),
        ))
        .await
        .unwrap();
    steady.drive_to(&r1, RunState::Completed).await;

    steady.host.advance(Duration::from_secs(10));
    let r2 = steady
        .engine
        .start(start_and_drive(
            "r2",
            "alpha",
            Some("impl/axbXc/2"),
            json!({
                "title": "Skipped",
                "tags": ["repo-a"],
                "subject": { "threadId": "th-9" },
                "mode": "skip",
                "reason": "already handled"
            }),
        ))
        .await
        .unwrap();
    steady.drive_to(&r2, RunState::Skipped).await;

    steady.host.advance(Duration::from_secs(10));
    let r3 = steady
        .engine
        .start(start_and_drive(
            "r3",
            "alpha",
            Some("impl/a_b%c/3"),
            json!({
                "title": "Held",
                "tags": ["repo-b"],
                "subject": "https://github.com/soodoh/stead/issues/1",
                "mode": "fail",
                "reason": "network down"
            }),
        ))
        .await
        .unwrap();
    steady.drive_to(&r3, RunState::Held).await;

    steady.host.advance(Duration::from_secs(10));
    let r4 = steady
        .engine
        .start(start_and_drive("r4", "beta", None, json!(null)))
        .await
        .unwrap();
    steady.drive_to(&r4, RunState::Completed).await;

    // Query helper via JS `runs()` inside a Step.
    let run_query = |id: &str, by_def: bool, filter: Value| {
        let steady = &steady;
        let id = id.to_owned();
        async move {
            let q = steady
                .engine
                .start(NewRun {
                    id: RunId::new(id),
                    workflow: "query".to_owned(),
                    key: None,
                    payload: json!({ "byDef": by_def, "filter": filter }),
                    subject: None,
                })
                .await
                .unwrap();
            steady.drive_to(&q, RunState::Completed).await;
            steady.run(&q).await.result.unwrap()
        }
    };

    // Workflow definition filter: newest first, includes skipped, exact summary fields.
    let alpha_runs = run_query("q1", true, json!({})).await;
    let ids: Vec<&str> = alpha_runs
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["r3", "r2", "r1"]);
    assert_eq!(alpha_runs[0]["status"], "held");
    assert_eq!(alpha_runs[0]["detail"], "network down");
    assert_eq!(alpha_runs[0]["title"], "Held");
    assert_eq!(alpha_runs[0]["tags"], json!(["repo-b"]));
    assert_eq!(alpha_runs[0]["endedAt"], Value::Null);
    assert!(alpha_runs[0].get("endedAt").is_none());

    assert_eq!(alpha_runs[1]["status"], "skipped");
    assert_eq!(alpha_runs[1]["detail"], "already handled");
    assert_eq!(alpha_runs[1]["subject"], json!({ "threadId": "th-9" }));
    assert!(alpha_runs[1]["endedAt"].as_str().is_some());

    // Literal keyPrefix: `%` and `_` are NOT wildcards, and keyless Runs are excluded.
    let literal = run_query("q2", false, json!({ "keyPrefix": "impl/a_b%c/" })).await;
    let literal_ids: Vec<&str> = literal
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(literal_ids, vec!["r3", "r1"]);

    // Filter by status, tag, and subject (URL and ThreadRef).
    let skipped_only = run_query(
        "q3",
        false,
        json!({ "workflow": "alpha", "status": "skipped" }),
    )
    .await;
    assert_eq!(skipped_only.as_array().unwrap().len(), 1);
    assert_eq!(skipped_only[0]["id"], "r2");

    let by_tag = run_query("q4", false, json!({ "tag": "repo-a" })).await;
    assert_eq!(
        by_tag
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["r2", "r1"]
    );

    let by_url = run_query(
        "q5",
        false,
        json!({ "subject": "https://github.com/soodoh/stead/issues/1" }),
    )
    .await;
    assert_eq!(
        by_url
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["r3", "r1"]
    );

    let by_thread = run_query("q6", false, json!({ "subject": { "threadId": "th-9" } })).await;
    assert_eq!(by_thread.as_array().unwrap().len(), 1);
    assert_eq!(by_thread[0]["id"], "r2");

    // Limit clamping (<= 0 clamps to 1) and cursor pagination with `before`.
    let clamped_low = run_query("q7", true, json!({ "limit": 0 })).await;
    assert_eq!(clamped_low.as_array().unwrap().len(), 1);
    assert_eq!(clamped_low[0]["id"], "r3");

    let clamped_neg = run_query("q8", true, json!({ "limit": -10 })).await;
    assert_eq!(clamped_neg.as_array().unwrap().len(), 1);
    assert_eq!(clamped_neg[0]["id"], "r3");

    let page1 = run_query("q9", true, json!({ "limit": 2 })).await;
    assert_eq!(
        page1
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["r3", "r2"]
    );
    let page2 = run_query("q10", true, json!({ "limit": 2, "before": "r2" })).await;
    assert_eq!(
        page2
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["r1"]
    );
    let page3 = run_query("q11", true, json!({ "limit": 2, "before": "r1" })).await;
    assert_eq!(page3, json!([]));

    // Unknown `before` cursor returns empty list.
    let missing_cursor = run_query("q12", true, json!({ "before": "does-not-exist" })).await;
    assert_eq!(missing_cursor, json!([]));

    // Default limit 500 and clamping > 500 to 500.
    for i in 0..505 {
        steady.host.advance(Duration::from_millis(1));
        steady
            .engine
            .start(NewRun {
                id: RunId::new(format!("bulk-{i:04}")),
                workflow: "beta".to_owned(),
                key: None,
                payload: json!(null),
                subject: None,
            })
            .await
            .unwrap();
    }
    let default_page = steady
        .engine
        .runs(RunsFilter {
            workflow: Some("beta".to_owned()),
            ..RunsFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(default_page.len(), 500);
    assert_eq!(default_page[0].id, RunId::new("bulk-0504"));

    let clamped_high = run_query("q13", false, json!({ "workflow": "beta", "limit": 999 })).await;
    assert_eq!(clamped_high.as_array().unwrap().len(), 500);
}

#[tokio::test]
async fn runs_inside_a_step_observes_the_steps_own_uncommitted_starts_and_cancels() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, start, cancel, runs } from "stead";
const child = workflow("child", { resumeAfter: [] }, async (payload: any) => {
    if (payload === "fail") throw new Error("held");
    return payload;
});
const coordinator = workflow("coordinator", {}, async (payload: any) => {
    const failed = await step.try("uncommitted-and-rolled-back", {}, async () => {
        const { runId } = await start(child, "ghost", {
            key: "ghost-1",
            subject: "https://example.com/ghost",
        });
        await cancel(payload.heldId, "temp-cancel");
        const visibleStarts = await runs({ workflow: child, keyPrefix: "ghost-" });
        const visibleHeld = await runs({ workflow: child, status: "held" });
        const visibleRunning = await runs({ workflow: child, status: "running" });
        if (
            visibleStarts.length !== 1 ||
            visibleStarts[0].id !== runId ||
            visibleStarts[0].subject !== "https://example.com/ghost"
        ) {
            throw new Error(`missing uncommitted start: ${JSON.stringify(visibleStarts)}`);
        }
        if (visibleHeld.some((r) => r.id === payload.heldId)) {
            throw new Error("cancelled held Run still appeared as held");
        }
        const cancelledView = visibleRunning.find((r) => r.id === payload.heldId);
        if (!cancelledView || cancelledView.detail !== "temp-cancel") {
            throw new Error(`unexpected cancelled view: ${JSON.stringify(cancelledView)}`);
        }
        throw new Error("rollback-now");
    });
    return failed;
});
export default [child, coordinator];"#,
    )
    .await;
    steady.host.set_workflows(folder);

    let held = steady
        .engine
        .start(NewRun {
            id: RunId::new("held-1"),
            workflow: "child".to_owned(),
            key: Some("held-key".to_owned()),
            payload: json!("fail"),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&held, RunState::Held).await;

    let coord = steady
        .engine
        .start(NewRun {
            id: RunId::new("coord-1"),
            workflow: "coordinator".to_owned(),
            key: None,
            payload: json!({ "heldId": "held-1" }),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&coord, RunState::Completed).await;
    // The Step saw its own uncommitted start & cancel, and reached "rollback-now" (not an assertion failure).
    assert_eq!(
        steady.run(&coord).await.result,
        Some(json!({ "outcome": "failed", "reason": "rollback-now" }))
    );

    // Because the Step failed, neither the start nor the cancel committed.
    let ghosts = steady
        .engine
        .runs(RunsFilter {
            workflow: Some("child".to_owned()),
            key_prefix: Some("ghost-".to_owned()),
            ..RunsFilter::default()
        })
        .await
        .unwrap();
    assert_eq!(ghosts, []);
    assert_eq!(steady.run(&held).await.state, RunState::Held);
    assert_eq!(steady.run(&held).await.end, None);
}

#[tokio::test]
async fn store_entries_lists_prefix_validates_schema_observes_buffered_writes_and_keeps_monotonic_revisions()
 {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, store, s } from "stead";
const numSchema = s.object({ n: s.number() });
const seed = workflow("seed", {}, async () => {
    await step("write", {}, async () => {
        await store.entry("claim/repo#1", numSchema).set({ n: 1 });
        await store.entry("claim/repo#2", numSchema).set({ n: 2 });
        await store.entry("other/x", numSchema).set({ n: 99 });
    });
});
const mutate = workflow("mutate", {}, async () => {
    return await step("edit-and-list", {}, async () => {
        await store.entry("claim/repo#1", numSchema).set({ n: 10 });
        await store.entry("claim/repo#2", numSchema).delete();
        await store.entry("claim/repo#3", numSchema).set({ n: 30 });
        await store.entry("claim/repo#2", numSchema).set({ n: 20 });
        const list = await store.entries("claim/repo#", numSchema);
        const all = await store.entries("", numSchema);
        return { list, allCount: all.length };
    });
});
const badRead = workflow("badRead", {}, async () => {
    await step("read", {}, () => store.entries("claim/", s.object({ n: s.string() })));
});
const outside = workflow("outside", {}, async () => {
    await store.entries("claim/", numSchema);
});
export default [seed, mutate, badRead, outside];"#,
    )
    .await;
    steady.host.set_workflows(folder);

    // store.entries() outside a Step or onEnd is refused.
    let out = steady
        .engine
        .start(NewRun {
            id: RunId::new("out"),
            workflow: "outside".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&out, RunState::Paused).await;
    assert_eq!(
        steady.error(&out).await,
        "store.entries() can only be called inside a Step or onEnd"
    );

    let t1 = steady.host.now();
    let r_seed = steady
        .engine
        .start(NewRun {
            id: RunId::new("seed-1"),
            workflow: "seed".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&r_seed, RunState::Completed).await;

    let e2_before = steady.store_entry("claim/repo#2").await.unwrap();
    assert_eq!(e2_before.revision, 1);
    assert_eq!(e2_before.writer, Some(r_seed.clone()));
    assert_eq!(e2_before.updated_at, t1);

    steady.host.advance(Duration::from_secs(30));
    let t2 = steady.host.now();
    let r_mut = steady
        .engine
        .start(NewRun {
            id: RunId::new("mutate-1"),
            workflow: "mutate".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&r_mut, RunState::Completed).await;
    assert_eq!(
        steady.run(&r_mut).await.result,
        Some(json!({
            "list": [
                { "key": "claim/repo#1", "value": { "n": 10 } },
                { "key": "claim/repo#2", "value": { "n": 20 } },
                { "key": "claim/repo#3", "value": { "n": 30 } },
            ],
            "allCount": 4,
        }))
    );

    // Deleting then re-setting claim/repo#2 bumps its revision to 2 instead of resetting to 1,
    // and records the new writer and updated_at timestamp.
    let e2_after = steady.store_entry("claim/repo#2").await.unwrap();
    assert_eq!(e2_after.value, json!({ "n": 20 }));
    assert_eq!(e2_after.revision, 2);
    assert_eq!(e2_after.writer, Some(r_mut.clone()));
    assert_eq!(e2_after.updated_at, t2);

    // Schema mismatch on store.entries() read fails with the entry key and path.
    let r_bad = steady
        .engine
        .start(NewRun {
            id: RunId::new("bad-read"),
            workflow: "badRead".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&r_bad, RunState::Paused).await;
    let err = steady.error(&r_bad).await;
    assert!(
        err.contains("the Store entry 'claim/repo#1' doesn't fit its schema: $.n:"),
        "{err}"
    );
}

#[tokio::test]
async fn store_entry_update_validates_schemas_observes_buffered_writes_and_prevents_lost_updates() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, exec, store, s } from "stead";
const counter = () => store.entry("passes", s.number());
const basic = workflow("basic", {}, async () => {
    return await step("bump", {}, async () => {
        const first = await counter().update((n) => (n ?? 0) + 1);
        const [a, b] = await Promise.all([
            counter().update((n) => (n ?? 0) + 10),
            counter().update((n) => (n ?? 0) + 100),
        ]);
        return { first, a, b, seen: await counter().get() };
    });
});
const racer = workflow("racer", {}, async (payload: any) => {
    return await step("inc", {}, async () => {
        const next = await store.entry(payload.key, s.number()).update((n) => (n ?? 0) + payload.add);
        await exec("print", [payload.gate]);
        return next;
    });
});
const abaMutator = workflow("abaMutator", {}, async () => {
    await step("delete-and-reset", {}, async () => {
        await store.entry("aba", s.number()).delete();
        await store.entry("aba", s.number()).set(50);
    });
});
const badWrite = workflow("badWrite", {}, async () => {
    await step("bad", {}, () => counter().update(() => ("nope" as any)));
});
const badUndef = workflow("badUndef", {}, async () => {
    await step("bad", {}, () => store.entry("any", s.unknown()).update(() => undefined));
});
const badRead = workflow("badRead", {}, async () => {
    await step("bad", {}, () => store.entry("passes", s.string()).update((v) => v ?? "x"));
});
const outside = workflow("outside", {}, async () => {
    await counter().update((n) => (n ?? 0) + 1);
});
const onEndUpdate = workflow(
    "onEndUpdate",
    {
        async onEnd(payload: any) {
            await store.entry("onend-count", s.number()).update((n) => (n ?? 0) + payload.add);
        },
    },
    async () => "done",
);
export default [basic, racer, abaMutator, badWrite, badUndef, badRead, outside, onEndUpdate];"#,
    )
    .await;
    steady.host.set_workflows(folder);

    // Outside a Step or onEnd is refused.
    let out = steady
        .engine
        .start(NewRun {
            id: RunId::new("u-out"),
            workflow: "outside".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&out, RunState::Paused).await;
    assert_eq!(
        steady.error(&out).await,
        "store.entry().update() can only be called inside a Step or onEnd"
    );

    // Basic sequential + concurrent Promise.all updates inside one Step commit atomically.
    let r_basic = steady
        .engine
        .start(NewRun {
            id: RunId::new("u-basic"),
            workflow: "basic".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&r_basic, RunState::Completed).await;
    let res = steady.run(&r_basic).await.result.unwrap();
    assert_eq!(res["first"], json!(1));
    assert_eq!(res["seen"], json!(111));
    let entry = steady.store_entry("passes").await.unwrap();
    assert_eq!(entry.value, json!(111));
    assert_eq!(entry.revision, 3);
    assert_eq!(entry.writer, Some(r_basic.clone()));

    // Schema validation on write, undefined refusal, and schema validation on read.
    for (id, wf, expected) in [
        (
            "u-bad-write",
            "badWrite",
            "the Store entry 'passes' doesn't fit its schema: $:",
        ),
        (
            "u-bad-undef",
            "badUndef",
            "the Store entry 'any' can't be undefined; delete() removes it",
        ),
        (
            "u-bad-read",
            "badRead",
            "the Store entry 'passes' doesn't fit its schema: $:",
        ),
    ] {
        let r = steady
            .engine
            .start(NewRun {
                id: RunId::new(id),
                workflow: wf.to_owned(),
                key: None,
                payload: json!(null),
                subject: None,
            })
            .await
            .unwrap();
        steady.drive_to(&r, RunState::Paused).await;
        let msg = steady.error(&r).await;
        assert!(msg.starts_with(expected), "{wf}: {msg}");
    }

    // Two concurrent Runs racing on `update()`: neither update is lost!
    let gate_a = Rc::new(std::cell::RefCell::new((
        false,
        Vec::<std::task::Waker>::new(),
    )));
    let gate_b = Rc::new(std::cell::RefCell::new((
        false,
        Vec::<std::task::Waker>::new(),
    )));
    let ga = Rc::clone(&gate_a);
    let gb = Rc::clone(&gate_b);
    steady.host.script_exec(move |request| {
        let ga = Rc::clone(&ga);
        let gb = Rc::clone(&gb);
        async move {
            let gate = if request.args[0] == "a" { ga } else { gb };
            std::future::poll_fn(|cx| {
                let mut state = gate.borrow_mut();
                if state.0 {
                    std::task::Poll::Ready(())
                } else {
                    state.1.push(cx.waker().clone());
                    std::task::Poll::Pending
                }
            })
            .await;
            Ok(printed(&request.args[0]))
        }
    });

    let ra = steady
        .engine
        .start(NewRun {
            id: RunId::new("racer-u-a"),
            workflow: "racer".to_owned(),
            key: None,
            payload: json!({ "key": "shared", "add": 1, "gate": "a" }),
            subject: None,
        })
        .await
        .unwrap();
    let rb = steady
        .engine
        .start(NewRun {
            id: RunId::new("racer-u-b"),
            workflow: "racer".to_owned(),
            key: None,
            payload: json!({ "key": "shared", "add": 2, "gate": "b" }),
            subject: None,
        })
        .await
        .unwrap();
    let mut da = pin!(steady.engine.drive(&ra));
    let mut db = pin!(steady.engine.drive(&rb));
    assert_waits(da.as_mut());
    assert_waits(db.as_mut());
    {
        let mut s = gate_a.borrow_mut();
        s.0 = true;
        for w in s.1.drain(..) {
            w.wake();
        }
    }
    assert_eq!(da.await, Ok(RunState::Completed));
    {
        let mut s = gate_b.borrow_mut();
        s.0 = true;
        for w in s.1.drain(..) {
            w.wake();
        }
    }
    assert_eq!(db.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&ra).await.result, Some(json!(1)));
    assert_eq!(steady.run(&rb).await.result, Some(json!(3)));
    let shared = steady.store_entry("shared").await.unwrap();
    assert_eq!(shared.value, json!(3));
    assert_eq!(shared.revision, 2);
    assert_eq!(shared.writer, Some(rb.clone()));

    // ABA race: entry at rev 1 is deleted and re-set (rev 2) while another Run holds rev 1.
    // The other Run must detect the revision change and retry against value 50!
    steady
        .host
        .transact(|tx| {
            tx.put_store_entry(&stead_engine::StoreEntry {
                key: "aba".to_owned(),
                value: json!(10),
                revision: 1,
                writer: None,
                updated_at: 0,
            })
        })
        .await
        .unwrap();
    gate_a.borrow_mut().0 = false;
    let r_aba = steady
        .engine
        .start(NewRun {
            id: RunId::new("aba-reader"),
            workflow: "racer".to_owned(),
            key: None,
            payload: json!({ "key": "aba", "add": 5, "gate": "a" }),
            subject: None,
        })
        .await
        .unwrap();
    let mut d_aba = pin!(steady.engine.drive(&r_aba));
    assert_waits(d_aba.as_mut());

    let mutator = steady
        .engine
        .start(NewRun {
            id: RunId::new("aba-mut"),
            workflow: "abaMutator".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&mutator, RunState::Completed).await;
    assert_eq!(steady.store_entry("aba").await.unwrap().revision, 2);

    {
        let mut s = gate_a.borrow_mut();
        s.0 = true;
        for w in s.1.drain(..) {
            w.wake();
        }
    }
    assert_eq!(d_aba.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r_aba).await.result, Some(json!(55)));
    let aba = steady.store_entry("aba").await.unwrap();
    assert_eq!(aba.value, json!(55));
    assert_eq!(aba.revision, 3);

    // Direct onEnd update works and bumps revision with the Run as writer.
    let oe1 = steady
        .engine
        .start(NewRun {
            id: RunId::new("oe-1"),
            workflow: "onEndUpdate".to_owned(),
            key: None,
            payload: json!({ "add": 4 }),
            subject: None,
        })
        .await
        .unwrap();
    let oe2 = steady
        .engine
        .start(NewRun {
            id: RunId::new("oe-2"),
            workflow: "onEndUpdate".to_owned(),
            key: None,
            payload: json!({ "add": 6 }),
            subject: None,
        })
        .await
        .unwrap();
    let (s1, s2) = tokio::join!(steady.engine.drive(&oe1), steady.engine.drive(&oe2));
    assert_eq!(s1, Ok(RunState::Completed));
    assert_eq!(s2, Ok(RunState::Completed));
    let oe_entry = steady.store_entry("onend-count").await.unwrap();
    assert_eq!(oe_entry.value, json!(10));
    assert_eq!(oe_entry.revision, 2);
}

#[tokio::test]
async fn step_commits_store_writes_starts_and_cancels_atomically_and_rolls_back_on_crash() {
    let mut steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, sleep, exec, start, cancel, runs, store, s, DeletedKeyError } from "stead";
const child = workflow("child", {
    async onEnd(_payload: any, end: any) {
        await step("record-end", {}, () =>
            store.entry(`ended/${end.id}`, s.string()).set(`${end.outcome}:${end.reason ?? ""}`),
        );
    },
}, async (payload: any) => {
    if (payload === "sleep") {
        await sleep("long-nap", "1 hour");
    }
    return payload;
});
const orchestrator = workflow("orchestrator", {
    async onEnd(payload: any) {
        await step("onend-atomic", {}, async () => {
            await store.entry("orch/final", s.string()).set("done");
            try {
                await start(child, "bad", { key: payload.deletedKey });
            } catch (err) {
                if (err instanceof DeletedKeyError) {
                    await store.entry("orch/deleted-check", s.string()).set(`${err.workflow}:${err.key}`);
                } else {
                    throw err;
                }
            }
        });
    },
}, async (payload: any) => {
    return await step("atomic-batch", {}, async () => {
        await store.entry("batch/a", s.number()).set(1);
        await store.entry("batch/b", s.number()).update((n) => (n ?? 0) + 5);
        await store.entry("batch/old", s.string()).delete();
        const { runId } = await start(child, "fresh", {
            key: "child/fresh",
            subject: "https://example.com/fresh",
        });
        await cancel(payload.victimId, "replaced by fresh");
        // Reads inside the Step observe all uncommitted writes before the Step commits.
        const entries = await store.entries("batch/", s.number());
        const started = await runs({ workflow: child, keyPrefix: "child/" });
        await exec("print", ["commit-gate"]);
        return { runId, entryCount: entries.length, startedCount: started.length };
    });
});
export default [child, orchestrator];"#,
    )
    .await;
    steady.host.set_workflows(folder);

    // Seed an entry to be deleted, a sleeping victim Run to cancel, and a deleted-key receipt.
    steady
        .host
        .transact(|tx| {
            tx.put_store_entry(&stead_engine::StoreEntry {
                key: "batch/old".to_owned(),
                value: json!("stale"),
                revision: 1,
                writer: None,
                updated_at: 0,
            })
        })
        .await
        .unwrap();

    let victim = steady
        .engine
        .start(NewRun {
            id: RunId::new("victim-sleep"),
            workflow: "child".to_owned(),
            key: Some("victim-key".to_owned()),
            payload: json!("sleep"),
            subject: None,
        })
        .await
        .unwrap();
    {
        let mut victim_drive = pin!(steady.engine.drive(&victim));
        assert_waits(victim_drive.as_mut());
    }
    assert_eq!(steady.run(&victim).await.state, RunState::Waiting);

    let pruned = steady
        .engine
        .start(NewRun {
            id: RunId::new("pruned-child"),
            workflow: "child".to_owned(),
            key: Some("retired-key".to_owned()),
            payload: json!("quick"),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&pruned, RunState::Completed).await;
    steady.engine.delete_run(&pruned).await.unwrap();

    // Crash while the Step is waiting on `commit-gate`: NOTHING may have committed!
    steady.hang_programs(&["commit-gate"]);
    let orch = steady
        .engine
        .start(NewRun {
            id: RunId::new("orch-1"),
            workflow: "orchestrator".to_owned(),
            key: None,
            payload: json!({ "victimId": "victim-sleep", "deletedKey": "retired-key" }),
            subject: None,
        })
        .await
        .unwrap();
    steady.host.take_woken();
    steady.crash_while_waiting(&orch);

    assert_eq!(steady.store_entry("batch/a").await, None);
    assert_eq!(steady.store_entry("batch/b").await, None);
    assert!(steady.store_entry("batch/old").await.is_some());
    assert_eq!(
        steady
            .engine
            .runs(RunsFilter {
                workflow: Some("child".to_owned()),
                key_prefix: Some("child/".to_owned()),
                ..RunsFilter::default()
            })
            .await
            .unwrap(),
        []
    );
    assert_eq!(steady.run(&victim).await.state, RunState::Waiting);
    assert_eq!(steady.run(&victim).await.end, None);

    // Unblock `commit-gate` and drive to completion: Store, start, cancel, and onEnd Step commit!
    steady.hang_programs(&[]);
    steady.drive_to(&orch, RunState::Completed).await;

    let res = steady.run(&orch).await.result.unwrap();
    assert_eq!(res["entryCount"], json!(2));
    assert_eq!(res["startedCount"], json!(1));
    let fresh_id = RunId::new(res["runId"].as_str().unwrap());

    assert_eq!(steady.store_entry("batch/a").await.unwrap().value, json!(1));
    assert_eq!(steady.store_entry("batch/b").await.unwrap().value, json!(5));
    assert_eq!(steady.store_entry("batch/old").await, None);
    assert_eq!(
        steady.store_entry("orch/final").await.unwrap().value,
        json!("done")
    );
    assert_eq!(
        steady
            .store_entry("orch/deleted-check")
            .await
            .unwrap()
            .value,
        json!("child:retired-key")
    );

    // Both the newly started Run and the cancelled victim were woken.
    let woken = steady.host.take_woken();
    assert!(woken.contains(&fresh_id), "{woken:?}");
    assert!(woken.contains(&victim), "{woken:?}");

    steady.drive_to(&victim, RunState::Cancelled).await;
    assert_eq!(
        steady
            .store_entry("ended/victim-sleep")
            .await
            .unwrap()
            .value,
        json!("cancelled:replaced by fresh")
    );
    steady.drive_to(&fresh_id, RunState::Completed).await;
    assert_eq!(steady.run(&fresh_id).await.result, Some(json!("fresh")));
}

#[tokio::test]
async fn trigger_does_not_recreate_run_for_a_deleted_key_receipt_and_advances_timer() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, every, skip, s } from "stead";
export default workflow(
    "poll",
    {
        payload: s.object({ scheduledAt: s.string() }),
        triggers: [every("5m")],
    },
    async () => {
        skip("nothing ready");
    },
);"#,
    )
    .await;
    steady.host.set_workflows(folder);
    steady.engine.sync_triggers(true).await.unwrap();

    // Advance to the first due slot, fire, finish (skipped), and delete the Run (leaving a receipt).
    steady.host.advance(minutes(5));
    let first = steady.engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(first.len(), 1);
    let first_id = first[0].clone();
    steady.drive_to(&first_id, RunState::Skipped).await;
    let first_key = steady.run(&first_id).await.key.unwrap();
    steady.engine.delete_run(&first_id).await.unwrap();

    // Re-arm the trigger timer back to that same past slot to simulate a duplicate fire attempt:
    // the receipt stops it from recreating the deleted Run, and the timer still advances cleanly.
    let slot_ts = steady.host.now();
    steady
        .host
        .transact(move |tx| {
            tx.put_timer(&stead_engine::Timer {
                target: stead_engine::TimerTarget::Trigger {
                    workflow: "poll".to_owned(),
                    trigger: "every:300000".to_owned(),
                },
                due_at: slot_ts,
            })
        })
        .await
        .unwrap();

    let refired = steady.engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(refired, []);
    assert_eq!(
        steady
            .engine
            .start(NewRun {
                id: RunId::new("manual-retry"),
                workflow: "poll".to_owned(),
                key: Some(first_key.clone()),
                payload: json!({ "scheduledAt": "2026-01-01T00:05:00Z" }),
                subject: None,
            })
            .await,
        Err(RunError::DeletedKey {
            workflow: "poll".to_owned(),
            key: first_key,
        })
    );

    // Next slot still fires normally.
    steady.host.advance(minutes(5));
    let next = steady.engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(next.len(), 1);
}

#[tokio::test]
async fn start_checks_existing_key_and_deleted_receipt_even_after_workflow_removal() {
    let steady = Steady::new();
    let v1 = load(
        r#"import { workflow, step, start, DeletedKeyError } from "stead";
const worker = workflow("worker", {}, async (payload: any) => payload);
const caller = workflow("caller", {}, async (payload: any) => {
    return await step("go", {}, async () => {
        try {
            return { ok: true, ...(await start(worker, "new", { key: payload.key })) };
        } catch (err) {
            return {
                ok: false,
                deleted: err instanceof DeletedKeyError,
                message: err instanceof Error ? err.message : String(err),
            };
        }
    });
});
export default [worker, caller];"#,
    )
    .await;
    steady.host.set_workflows(v1);

    let kept = steady
        .engine
        .start(NewRun {
            id: RunId::new("kept-1"),
            workflow: "worker".to_owned(),
            key: Some("k-kept".to_owned()),
            payload: json!("orig"),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&kept, RunState::Completed).await;

    let doomed = steady
        .engine
        .start(NewRun {
            id: RunId::new("doomed-1"),
            workflow: "worker".to_owned(),
            key: Some("k-deleted".to_owned()),
            payload: json!("gone"),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&doomed, RunState::Completed).await;
    steady.engine.delete_run(&doomed).await.unwrap();

    // Create callers pinned to v1 BEFORE removing `worker` from the active folder.
    let c_kept = steady
        .engine
        .start(NewRun {
            id: RunId::new("c-kept"),
            workflow: "caller".to_owned(),
            key: None,
            payload: json!({ "key": "k-kept" }),
            subject: None,
        })
        .await
        .unwrap();
    let c_deleted = steady
        .engine
        .start(NewRun {
            id: RunId::new("c-deleted"),
            workflow: "caller".to_owned(),
            key: None,
            payload: json!({ "key": "k-deleted" }),
            subject: None,
        })
        .await
        .unwrap();
    let c_fresh = steady
        .engine
        .start(NewRun {
            id: RunId::new("c-fresh"),
            workflow: "caller".to_owned(),
            key: None,
            payload: json!({ "key": "k-fresh" }),
            subject: None,
        })
        .await
        .unwrap();

    // Remove all workflows from the active folder.
    steady.host.set_workflows(LoadedFolder::default());

    // Both Engine::start and JS start() still return the existing Run id and refuse the deleted key.
    assert_eq!(
        steady
            .engine
            .start(NewRun {
                id: RunId::new("direct-kept"),
                workflow: "worker".to_owned(),
                key: Some("k-kept".to_owned()),
                payload: json!("ignored"),
                subject: None,
            })
            .await,
        Ok(kept.clone())
    );
    assert_eq!(
        steady
            .engine
            .start(NewRun {
                id: RunId::new("direct-del"),
                workflow: "worker".to_owned(),
                key: Some("k-deleted".to_owned()),
                payload: json!("ignored"),
                subject: None,
            })
            .await,
        Err(RunError::DeletedKey {
            workflow: "worker".to_owned(),
            key: "k-deleted".to_owned(),
        })
    );
    assert_eq!(
        steady
            .engine
            .start(NewRun {
                id: RunId::new("direct-fresh"),
                workflow: "worker".to_owned(),
                key: Some("k-fresh".to_owned()),
                payload: json!("new"),
                subject: None,
            })
            .await,
        Err(RunError::UnknownWorkflow("worker".to_owned()))
    );

    steady.drive_to(&c_kept, RunState::Completed).await;
    assert_eq!(
        steady.run(&c_kept).await.result,
        Some(json!({ "ok": true, "runId": "kept-1" }))
    );
    steady.drive_to(&c_deleted, RunState::Completed).await;
    assert_eq!(
        steady.run(&c_deleted).await.result.unwrap()["deleted"],
        json!(true)
    );
    steady.drive_to(&c_fresh, RunState::Completed).await;
    assert_eq!(
        steady.run(&c_fresh).await.result,
        Some(json!({
            "ok": false,
            "deleted": false,
            "message": "there is no workflow named 'worker'",
        }))
    );
}

#[tokio::test]
async fn runs_overlay_respects_fifo_concurrency_waiters_when_cap_increases() {
    let steady = Steady::new();
    let v1 = load(
        r#"import { workflow, sleep } from "stead";
export default workflow("capped", { concurrency: 1 }, async () => {
    await sleep("hold", "10m");
});"#,
    )
    .await;
    steady.host.set_workflows(v1);

    let r1 = steady
        .engine
        .start(NewRun {
            id: RunId::new("cap-1"),
            workflow: "capped".to_owned(),
            key: Some("c1".to_owned()),
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    let r2 = steady
        .engine
        .start(NewRun {
            id: RunId::new("cap-2"),
            workflow: "capped".to_owned(),
            key: Some("c2".to_owned()),
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    assert_eq!(steady.run(&r1).await.state, RunState::Running);
    assert_eq!(steady.run(&r2).await.state, RunState::Waiting);

    // Raise concurrency cap to 2 while `cap-2` is still queued in FIFO behind `cap-1`.
    let v2 = load(
        r#"import { workflow, step, start, runs, sleep } from "stead";
const capped = workflow("capped", { concurrency: 2 }, async () => {
    await sleep("hold", "10m");
});
const inspector = workflow("inspector", {}, async () => {
    return await step("start-and-check", {}, async () => {
        const { runId } = await start(capped, null, { key: "c3" });
        const listed = await runs({ workflow: capped, keyPrefix: "c3" });
        return { runId, statusInStep: listed[0]?.status ?? null };
    });
});
export default [capped, inspector];"#,
    )
    .await;
    steady.host.set_workflows(v2);

    let insp = steady
        .engine
        .start(NewRun {
            id: RunId::new("insp-1"),
            workflow: "inspector".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.drive_to(&insp, RunState::Completed).await;
    let res = steady.run(&insp).await.result.unwrap();
    let c3 = RunId::new(res["runId"].as_str().unwrap());
    // Both the uncommitted overlay inside the Step AND the committed Run state must be `waiting`.
    assert_eq!(res["statusInStep"], json!("waiting"));
    assert_eq!(steady.run(&c3).await.state, RunState::Waiting);
}
