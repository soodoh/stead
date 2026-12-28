//! Runs of real TypeScript workflows on the in-memory host: replay, durable-call names, the
//! journaled clock, the Step-only guards and console capture.

use std::fs;
use std::future::pending;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use serde_json::{Value, json};
use stead_engine::{
    CallOutcome, CallRecord, ClockSource, ConsoleLevel, Engine, ExecOutput, ExecRequest, HostError,
    JournalStore, LoadedFolder, MemoryHost, MemoryJournalError, NewRun, PoolPlace, Run, RunError,
    RunId, RunState, STEP_CONSOLE_CAP, StoreEntry, Timer, TimerTarget, VersionSource, WorkflowHost,
    load_folder,
};
use tempfile::tempdir;

/// A Steady that can be restarted: the host's journal stays, and the engine goes.
struct Steady {
    host: Rc<MemoryHost>,
    engine: Engine<MemoryHost>,
}

impl Steady {
    fn new() -> Self {
        let host = Rc::new(MemoryHost::new());
        host.script_exec(|request| async move { Ok(printed(&request.args.join(" "))) });
        let engine = Engine::new(Rc::clone(&host));
        Self { host, engine }
    }

    fn restart(&mut self) {
        self.engine = Engine::new(Rc::clone(&self.host));
    }

    async fn start(&self, folder: &LoadedFolder, payload: Value) -> RunId {
        self.engine
            .start(
                folder,
                NewRun {
                    id: RunId::new("run-1"),
                    workflow: "example".to_owned(),
                    key: Some("issue-7".to_owned()),
                    payload,
                },
            )
            .await
            .unwrap()
    }

    /// Drives a Run until its code can only wait for a program, then drops its live context.
    fn crash_while_waiting(&mut self, id: &RunId) {
        {
            let mut drive = pin!(self.engine.drive(id));
            let polled = drive.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            assert!(matches!(polled, Poll::Pending), "{polled:?}");
        }
        self.restart();
    }

    /// Moves a Run to the version of its workflow in `folder`.
    async fn repin(&self, id: &RunId, folder: &LoadedFolder) {
        let entry = folder.entry("example.ts").unwrap();
        let source = VersionSource {
            version: entry.version.clone(),
            entry_path: entry.path.clone(),
            sources: entry.sources.clone(),
        };
        let id = id.clone();
        let moved = self.host.transact(move |tx| {
            tx.put_version(&source)?;
            let mut run = tx.run(&id)?.unwrap();
            run.version = source.version;
            tx.put_run(&run)
        });
        moved.await.unwrap();
    }

    async fn run(&self, id: &RunId) -> Run {
        let id = id.clone();
        let run = self.host.transact(move |tx| tx.run(&id)).await;
        run.unwrap().unwrap()
    }

    async fn call(&self, id: &RunId, name: &str) -> CallRecord {
        let id = id.clone();
        let calls = self.host.transact(move |tx| tx.calls(&id)).await.unwrap();
        calls.into_iter().find(|call| call.name == name).unwrap()
    }

    async fn error(&self, id: &RunId) -> String {
        self.run(id)
            .await
            .error
            .expect("the Run has an error")
            .message
    }

    /// The arguments of every program that ran.
    fn printed(&self) -> Vec<String> {
        let execs = self.host.execs();
        execs.into_iter().map(|exec| exec.args.join(" ")).collect()
    }
}

fn printed(text: &str) -> ExecOutput {
    ExecOutput {
        code: Some(0),
        stdout: text.to_owned(),
        ..ExecOutput::default()
    }
}

/// Stays pending for `count` polls, like a program that takes a while.
async fn polls(mut count: u32) {
    std::future::poll_fn(|cx| {
        if count == 0 {
            return Poll::Ready(());
        }
        count -= 1;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Loads a workflow named "example" from the body of `workflow()`'s third argument.
async fn load_body(body: &str) -> LoadedFolder {
    load(&format!(
        r#"import {{ workflow, step, exec, s }} from "stead";
export default workflow("example", {{}}, async (payload: any, run: any) => {{
{body}
}});"#
    ))
    .await
}

async fn load(source: &str) -> LoadedFolder {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("example.ts"), source).unwrap();
    load_folder(dir.path()).await.unwrap()
}

/// Runs a workflow body to its end, which has to be `completed`, and returns its result.
async fn result_of(body: &str) -> Value {
    let steady = Steady::new();
    let id = steady.start(&load_body(body).await, json!(null)).await;
    let state = steady.engine.drive(&id).await.unwrap();
    let run = steady.run(&id).await;
    assert_eq!(state, RunState::Completed, "{:?}", run.error);
    run.result.unwrap()
}

/// Runs a workflow body that has to pause its Run, and returns the error's message.
async fn error_of(body: &str) -> String {
    let steady = Steady::new();
    let id = steady.start(&load_body(body).await, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    steady.error(&id).await
}

#[tokio::test]
async fn a_run_calls_its_body_with_the_payload_and_records_the_result() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        const greeting = await step("greet", { returns: s.string() }, async () => {
            const { stdout } = await exec("echo", ["hello", payload.name], { cwd: "/tmp" });
            return stdout;
        });
        return { greeting, id: run.id, key: run.key };
        "#,
    )
    .await;
    let id = steady.start(&folder, json!({ "name": "Ada" })).await;
    assert_eq!(steady.run(&id).await.state, RunState::Running);

    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));

    let run = steady.run(&id).await;
    assert_eq!(run.state, RunState::Completed);
    assert_eq!(
        run.result,
        Some(json!({ "greeting": "hello Ada", "id": "run-1", "key": "issue-7" }))
    );
    assert_eq!(
        steady.host.execs(),
        [ExecRequest {
            cmd: "echo".to_owned(),
            args: vec!["hello".to_owned(), "Ada".to_owned()],
            cwd: Some("/tmp".to_owned()),
            env: [].into(),
            input: None,
        }]
    );
    assert_eq!(
        steady.engine.drive(&id).await,
        Err(RunError::Finished(RunState::Completed))
    );
}

#[tokio::test]
async fn starting_a_key_again_returns_the_run_that_has_it() {
    let steady = Steady::new();
    let folder = load_body("return payload;").await;
    let first = steady.start(&folder, json!(1)).await;
    let again = steady
        .engine
        .start(
            &folder,
            NewRun {
                id: RunId::new("run-2"),
                workflow: "example".to_owned(),
                key: Some("issue-7".to_owned()),
                payload: json!(2),
            },
        )
        .await;
    assert_eq!(again, Ok(first.clone()));
    assert_eq!(steady.run(&first).await.payload, json!(1));
    assert_eq!(
        steady.engine.drive(&RunId::new("run-2")).await,
        Err(RunError::UnknownRun(RunId::new("run-2")))
    );
}

/// `kept` lives only in the JS context, so the second Step shows whether that is still the one the
/// first Step ran in.
const LIVE_CONTEXT: &str = r#"
    let kept = "lost";
    const first = await step("first", {}, async () => {
        kept = "kept";
        return (await exec("print", ["first"])).stdout;
    });
    const second = await step("second", {}, async () => (await exec("print", [kept])).stdout);
    return [first, second];
"#;

#[tokio::test]
async fn a_live_context_stays_between_durable_calls() {
    assert_eq!(result_of(LIVE_CONTEXT).await, json!(["first", "kept"]));
}

#[tokio::test]
async fn a_restart_replays_from_the_top_and_reuses_finished_steps() {
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        if request.args == ["kept"] {
            pending::<()>().await;
        }
        Ok(printed(&request.args.join(" ")))
    });
    let id = steady
        .start(&load_body(LIVE_CONTEXT).await, json!(null))
        .await;
    steady.crash_while_waiting(&id);
    assert_eq!(steady.run(&id).await.state, RunState::Running);
    assert_eq!(steady.call(&id, "second").await.settled, None);

    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));

    assert_eq!(steady.run(&id).await.result, Some(json!(["first", "lost"])));
    assert_eq!(steady.printed(), ["first", "kept", "lost"]);
}

#[tokio::test]
async fn a_new_version_reuses_steps_by_name_wherever_they_are() {
    let steady = Steady::new();
    let old = load_body(
        r#"
        const a = await step("a", {}, async () => (await exec("print", ["old a"])).stdout);
        const b = await step("b", {}, async () => (await exec("print", ["old b"])).stdout);
        throw new Error("a bug");
        "#,
    )
    .await;
    let id = steady.start(&old, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "a bug");

    let new = load_body(
        r#"
        const added = await step("added", {}, async () => (await exec("print", ["new"])).stdout);
        const b = await step("b", {}, async () => (await exec("print", ["new b"])).stdout);
        const a = await step("a", {}, async () => (await exec("print", ["new a"])).stdout);
        return [added, b, a];
        "#,
    )
    .await;
    steady.repin(&id, &new).await;

    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    let run = steady.run(&id).await;
    assert_eq!(run.result, Some(json!(["new", "old b", "old a"])));
    assert_eq!(run.error, None);
    assert_eq!(steady.printed(), ["old a", "old b", "new"]);
}

#[tokio::test]
async fn a_pinned_run_replays_imports_from_the_journal() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("_lib")).unwrap();
    fs::write(
        dir.path().join("_lib/words.ts"),
        r#"export const word: string = "pinned";"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("example.ts"),
        r#"import { workflow } from "stead";
import { word } from "./_lib/words";
export default [
    workflow("other", {}, async () => "other"),
    workflow("example", {}, async () => word),
];"#,
    )
    .unwrap();
    let folder = load_folder(dir.path()).await.unwrap();
    drop(dir);

    let steady = Steady::new();
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("pinned")));
}

#[tokio::test]
async fn a_pinned_run_has_the_files_its_body_imports() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("_lib")).unwrap();
    fs::write(
        dir.path().join("_lib/door.ts"),
        r#"export const open = async () => (await import("./room")).word;"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("_lib/room.ts"),
        r#"export const word: string = "pinned";"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("example.ts"),
        r#"import { workflow, step } from "stead";
export default workflow("example", {}, async () => {
    const { open } = await import("./_lib/door");
    return [await open(), await step("again", {}, async () => await open())];
});"#,
    )
    .unwrap();
    let folder = load_folder(dir.path()).await.unwrap();
    drop(dir);

    let steady = Steady::new();
    let id = steady.start(&folder, json!(null)).await;
    let state = steady.engine.drive(&id).await.unwrap();
    let run = steady.run(&id).await;
    assert_eq!(state, RunState::Completed, "{:?}", run.error);
    assert_eq!(run.result, Some(json!(["pinned", "pinned"])));
}

#[tokio::test]
async fn a_name_can_be_used_once_in_a_run() {
    let message = error_of(
        r#"
        await step("build", {}, () => 1);
        await step("build", {}, () => 2);
        "#,
    )
    .await;
    assert_eq!(
        message,
        "the name 'build' is already used in this Run; every durable call needs its own"
    );

    // Nobody waits for the second call here, and the Run still doesn't complete.
    let message = error_of(
        r#"
        const twice = async () => { await null; step("build", {}, () => 1); };
        twice();
        twice();
        "#,
    )
    .await;
    assert!(message.contains("'build' is already used"), "{message}");
}

#[tokio::test]
async fn a_resumed_run_keeps_done_steps_and_runs_the_failed_one_again() {
    let mut steady = Steady::new();
    let failing = |request: ExecRequest| async move {
        match request.args.concat().as_str() {
            "flaky" => Err(HostError::new("the network is down")),
            other => Ok(printed(other)),
        }
    };
    steady.host.script_exec(failing);
    let folder = load_body(
        r#"
        const solid = await step("solid", {}, async () => (await exec("print", ["solid"])).stdout);
        const flaky = await step("flaky", {}, async () => (await exec("print", ["flaky"])).stdout);
        return [solid, flaky];
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    let error = steady.run(&id).await.error.unwrap();
    assert_eq!(error.message, "the network is down");
    let Some(CallOutcome::Failed { error, .. }) = steady
        .call(&id, "flaky")
        .await
        .settled
        .map(|settled| settled.outcome)
    else {
        panic!("the journal keeps the failure");
    };
    assert_eq!(error.message, "the network is down");

    steady
        .host
        .script_exec(|request| async move { Ok(printed(&request.args.concat())) });
    steady.restart();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    let run = steady.run(&id).await;
    assert_eq!(run.result, Some(json!(["solid", "flaky"])));
    assert_eq!(run.error, None);
    assert_eq!(steady.printed(), ["solid", "flaky", "flaky"]);
}

#[tokio::test]
async fn a_failure_the_workflow_caught_replays_after_a_restart() {
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        match request.args.concat().as_str() {
            "risky" => Err(HostError::new("no")),
            _ => pending().await,
        }
    });
    let folder = load_body(
        r#"
        class Refused extends Error {}
        let caught: any;
        try {
            await step("risky", {}, async () => {
                try { await exec("print", ["risky"]); } catch { throw new Refused("refused"); }
            });
        } catch (error) {
            caught = error;
        }
        await step("wait", {}, async () => { await exec("print", ["wait"]); });
        return [caught.name, caught.message, caught instanceof Refused];
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.crash_while_waiting(&id);

    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.result,
        Some(json!(["Error", "refused", false]))
    );
    assert_eq!(steady.printed(), ["risky", "wait", "wait"]);
}

#[tokio::test]
async fn an_error_keeps_the_line_that_threw_it() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        interface Unused { a: string; b: string }
        await step("fails", {}, () => {
            throw new RangeError("too far");
        });
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    let error = steady.run(&id).await.error.unwrap();
    assert_eq!(error.name.as_deref(), Some("RangeError"));
    let thrown = error
        .frames
        .iter()
        .find(|frame| frame.file == "example.ts")
        .unwrap();
    assert_eq!(thrown.line, Some(6), "{}", error.stack);
}

const CLOCK: &str = r#"
    const first = [Date.now(), Math.random()];
    const before = [Date.now(), new Date().getTime(), Math.random(), Math.random()];
    const { stdout } = await step("one", {}, () => exec("print", ["one"]));
    const between = [Date.now(), Math.random()];
    await step("two", {}, () => exec("print", ["two"]));
    return [first, before, between, Date.now(), Math.random()];
"#;

#[tokio::test]
async fn a_replay_reads_the_same_clock_and_random_values() {
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        match request.args.concat().as_str() {
            "two" => pending().await,
            other => Ok(printed(other)),
        }
    });
    let id = steady.start(&load_body(CLOCK).await, json!(null)).await;
    let started = steady.host.now();
    steady.crash_while_waiting(&id);

    let reads = id.clone();
    let reads = steady.host.transact(move |tx| tx.clock_reads(&reads));
    let journaled = reads.await.unwrap();
    assert_eq!(journaled.len(), 8, "{journaled:?}");
    let random = |after: Option<&str>, ordinal: u32| {
        journaled
            .iter()
            .find(|read| {
                read.key.source == ClockSource::Random
                    && read.key.after.as_deref() == after
                    && read.key.ordinal == ordinal
            })
            .unwrap()
            .value
    };

    steady
        .host
        .script_exec(|request| async move { Ok(printed(&request.args.concat())) });
    steady.host.advance(Duration::from_secs(60));
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));

    let result = steady.run(&id).await.result.unwrap();
    assert_eq!(result[0], json!([started, random(None, 0)]));
    assert_eq!(
        result[1],
        json!([started, started, random(None, 1), random(None, 2)])
    );
    assert_eq!(result[2], json!([started, random(Some("one"), 0)]));
    // This was never read before the restart.
    assert_eq!(result[3], json!(started + 60_000));
    let fresh = result[4].as_f64().unwrap();
    assert!((0.0..1.0).contains(&fresh));
    assert!(journaled.iter().all(|read| read.value != fresh));
}

#[tokio::test]
async fn unrelated_changes_do_not_shift_the_journaled_clock() {
    let steady = Steady::new();
    let old = load_body(
        r#"
        await step("one", {}, () => 1);
        const at = Date.now();
        await step("seen", {}, () => exec("print", [String(at)]));
        throw new Error("a bug");
        "#,
    )
    .await;
    let id = steady.start(&old, json!(null)).await;
    let started = steady.host.now();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    steady.host.advance(Duration::from_secs(5));

    let new = load_body(
        r#"
        const earlier = [Date.now(), Math.random()];
        await step("added", {}, () => 0);
        Date.now();
        await step("one", {}, () => 1);
        Math.random();
        return [earlier[0], Date.now()];
        "#,
    )
    .await;
    steady.repin(&id, &new).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.result,
        Some(json!([started + 5_000, started]))
    );
}

#[tokio::test]
async fn a_step_reads_the_real_clock() {
    let mut steady = Steady::new();
    let folder = load_body(
        r#"
        return await step("times", {}, async () => {
            const first = Date.now();
            await exec("print", ["wait"]);
            return [first, new Date().getTime(), new Date(5).getTime(), new Date() instanceof Date];
        });
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.host.script_exec(|_| pending());
    steady.crash_while_waiting(&id);

    let host = Rc::downgrade(&steady.host);
    steady.host.script_exec(move |_| {
        host.upgrade().unwrap().advance(Duration::from_secs(1));
        async { Ok(printed("")) }
    });
    steady.host.advance(Duration::from_secs(60));
    let restarted = steady.host.now();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.result,
        Some(json!([restarted, restarted + 1_000, 5, true]))
    );
}

#[tokio::test]
async fn host_calls_work_only_inside_a_step_or_on_end() {
    let guard = "exec() can only be called inside a Step or onEnd";
    assert_eq!(error_of(r#"await exec("print", ["body"]);"#).await, guard);
    // The Step is over, although the call comes from its function.
    let late = r#"
        let release: any;
        const gate = new Promise((resolve) => { release = resolve; });
        let late: any;
        await step("over", {}, () => {
            late = gate.then(() => exec("print", ["late"]));
        });
        release();
        await late;
    "#;
    assert_eq!(error_of(late).await, guard);

    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, exec } from "stead";
export default workflow("example", {
    async onEnd(payload: any, end: any) {
        await exec("print", ["onEnd", payload, end.id, end.outcome, String(end.reason)]);
        await step("clean", {}, () => exec("print", ["a Step in onEnd"]));
        await exec("print", ["after it"]);
    },
}, async () => "result");"#,
    )
    .await;
    let id = steady.start(&folder, json!("payload")).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("result")));
    assert_eq!(
        steady.printed(),
        [
            "onEnd payload run-1 completed undefined",
            "a Step in onEnd",
            "after it"
        ]
    );
}

#[tokio::test]
async fn an_error_in_on_end_pauses_the_run() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow } from "stead";
export default workflow("example", { onEnd() { throw new Error("cleanup failed"); } }, async () => 1);"#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "cleanup failed");
}

#[tokio::test]
async fn durable_calls_do_not_nest_inside_a_step() {
    let nested = r#"
        await step("outer", {}, async () => {
            await exec("print", ["first"]);
            await step("inner", {}, () => 1);
        });
    "#;
    assert_eq!(
        error_of(nested).await,
        "step 'inner' was called inside Step 'outer'; durable calls don't nest"
    );
}

#[tokio::test]
async fn code_outside_a_run_cannot_make_calls() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("example.ts"),
        r#"import { workflow, step } from "stead";
console.log("a console is there while the folder loads");
step("early", {}, () => 1);
export default workflow("example", {}, async () => 1);"#,
    )
    .unwrap();
    let error = load_folder(dir.path()).await.unwrap_err().to_string();
    assert!(
        error.contains("step 'early' was called outside a Run"),
        "{error}"
    );
}

/// Two branches, whose first Steps end in the opposite order to their start.
const BRANCHES: &str = r#"
    const order: string[] = [];
    const branch = async (name: string) => {
        await step(name, {}, async () => {
            console.log(name, "starts");
            await exec("print", [name]);
            console.log(name, "ends");
        });
        order.push(name);
        const value = Math.random();
        await step(`${name} again`, {}, () => exec("print", [`${name} again`]));
        return value;
    };
    const first = await Promise.race([branch("slow"), branch("fast")]);
    const values = await Promise.all([first, Math.random()]);
    await step("last", {}, () => exec("print", ["last"]));
    return { order, values };
"#;

#[tokio::test]
async fn steps_run_at_the_same_time_and_replay_in_the_order_they_ended() {
    let mut steady = Steady::new();
    let folder = load_body(BRANCHES).await;
    let id = steady.start(&folder, json!(null)).await;

    // "slow" ends only after "fast again" has started.
    let slow = |held_back: &'static str| {
        move |request: ExecRequest| async move {
            let name = request.args.concat();
            if name == held_back {
                pending::<()>().await;
            }
            if name == "slow" {
                polls(8).await;
            }
            Ok(printed(&name))
        }
    };
    steady.host.script_exec(slow("last"));
    {
        let mut drive = pin!(steady.engine.drive(&id));
        for _ in 0..64 {
            let polled = drive.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            assert!(matches!(polled, Poll::Pending), "{polled:?}");
        }
    }
    steady.restart();
    let fast = steady.call(&id, "fast").await;
    let slow = steady.call(&id, "slow").await;
    assert!(fast.settled.as_ref().unwrap().order < slow.settled.as_ref().unwrap().order);
    for (call, name) in [(&fast, "fast"), (&slow, "slow")] {
        let lines: Vec<_> = call.console.lines.iter().map(|line| &line.text).collect();
        assert_eq!(lines, [&format!("{name} starts"), &format!("{name} ends")]);
    }
    let reads = id.clone();
    let reads = steady.host.transact(move |tx| tx.clock_reads(&reads));
    let reads = reads.await.unwrap();
    let after = |name: &str| {
        let read = reads
            .iter()
            .find(|read| read.key.after.as_deref() == Some(name));
        read.unwrap().value
    };

    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.result,
        Some(json!({ "order": ["fast", "slow"], "values": [after("fast"), after("fast again")] }))
    );
    assert_eq!(
        steady.printed(),
        ["slow", "fast", "fast again", "last", "slow again", "last"]
    );
}

#[tokio::test]
async fn console_output_is_captured_per_step() {
    let mut steady = Steady::new();
    let folder = load_body(
        r#"
        console.log("outside");
        await step("talks", {}, () => {
            console.log("plain", 1, { a: [true] }, undefined);
            console.warn(new TypeError("careful"));
            console.error("bad"); console.info("i"); console.debug("d"); console.trace("t");
        });
        await step("quiet", {}, () => {});
        await step("fails", {}, () => { console.log("last words"); throw new Error("dead"); });
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    steady.restart();

    let console = steady.call(&id, "talks").await.console;
    assert!(!console.truncated);
    let lines: Vec<_> = console
        .lines
        .iter()
        .map(|line| (line.level, line.text.lines().next().unwrap()))
        .collect();
    assert_eq!(
        lines,
        [
            (ConsoleLevel::Log, r#"plain 1 {"a":[true]} undefined"#),
            (ConsoleLevel::Warn, "TypeError: careful"),
            (ConsoleLevel::Error, "bad"),
            (ConsoleLevel::Info, "i"),
            (ConsoleLevel::Debug, "d"),
            (ConsoleLevel::Trace, "t"),
        ]
    );
    assert!(
        console.lines[1].text.contains("example.ts:7:"),
        "{console:?}"
    );
    assert_eq!(steady.call(&id, "quiet").await.console.lines, []);
    let fails = steady.call(&id, "fails").await;
    assert_eq!(fails.console.lines[0].text, "last words");
}

#[tokio::test]
async fn a_steps_console_output_is_capped() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        await step("fits", {}, () => console.log("x".repeat(65535)));
        await step("loud", {}, () => {
            console.log("start");
            console.log("é".repeat(40000));
            console.log("never kept");
        });
        await step("empty lines", {}, () => { for (let i = 0; i < 70000; i++) console.log(); });
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));

    assert_eq!(STEP_CONSOLE_CAP, 65536);
    let fits = steady.call(&id, "fits").await.console;
    assert!(!fits.truncated);
    assert_eq!(fits.lines[0].text.len(), 65535);

    let loud = steady.call(&id, "loud").await.console;
    assert!(loud.truncated);
    assert_eq!(loud.lines.len(), 2);
    assert_eq!(loud.lines[0].text, "start");
    // 65536 bytes, less "start", two line ends and half an "é".
    assert_eq!(loud.lines[1].text.len(), 65528);

    let empty = steady.call(&id, "empty lines").await.console;
    assert!(empty.truncated);
    assert_eq!(empty.lines.len(), 65536);
}

#[tokio::test]
async fn a_steps_result_is_its_json_form_on_the_first_run_too() {
    let result = result_of(
        r#"
        const shared = { at: new Date(0), gone: undefined, cut: "\ud83d" };
        const stored: any = await step("stored", {}, () => shared);
        const nothing = await step("nothing", {}, () => undefined);
        const none = await step("none", {}, () => null);
        let numbers: number[] = [];
        const same: any = await step("numbers", {}, () => {
            numbers = Array.from({ length: 500 }, () => Math.random());
            return numbers;
        });
        const exact = numbers.every((number, index) => number === same[index]);
        return [stored, stored === shared, nothing === undefined, none === null, exact];
        "#,
    )
    .await;
    assert_eq!(
        result,
        json!([
            { "at": "1970-01-01T00:00:00.000Z", "cut": "\u{fffd}" },
            false,
            true,
            true,
            true
        ])
    );
}

#[tokio::test]
async fn journal_records_keep_undefined_and_null_apart_as_json() {
    for value in [None, Some(json!(null)), Some(json!({ "a": 1 }))] {
        let outcome = CallOutcome::Done { value };
        let json = serde_json::to_string(&outcome).unwrap();
        assert_eq!(serde_json::from_str::<CallOutcome>(&json).unwrap(), outcome);
    }
}

#[tokio::test]
async fn a_step_result_has_to_fit_its_schema() {
    let message = error_of(
        r#"await step("typed", { returns: s.object({ n: s.number() }) }, () => ({ n: "1" } as any));"#,
    )
    .await;
    assert!(
        message.starts_with("Step 'typed' returned a value its schema refuses: $.n: "),
        "{message}"
    );
}

#[tokio::test]
async fn a_run_waits_for_steps_the_body_did_not() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        step("forgotten", {}, () => exec("print", ["done anyway"]));
        return "returned";
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["done anyway"]);
}

#[tokio::test]
async fn a_failing_run_lets_running_steps_finish_and_starts_no_others() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        match request.args.concat().as_str() {
            "fails" => Err(HostError::new("broken")),
            other => {
                polls(1).await;
                Ok(printed(other))
            }
        }
    });
    let folder = load_body(
        r#"
        const running = async () => {
            await step("running", {}, async () => {
                await exec("print", ["one"]);
                await exec("print", ["two"]);
            });
            await step("next", {}, () => exec("print", ["next"]));
        };
        await Promise.all([running(), step("fails", {}, () => exec("print", ["fails"]))]);
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "broken");
    assert_eq!(steady.printed(), ["one", "fails", "two"]);
    let running = steady.call(&id, "running").await;
    assert!(matches!(
        running.settled.unwrap().outcome,
        CallOutcome::Done { .. }
    ));
}

#[tokio::test]
async fn a_body_that_can_never_end_pauses_the_run() {
    assert_eq!(
        error_of("await new Promise(() => {});").await,
        "the workflow waits for a promise that nothing can settle"
    );
}

#[tokio::test]
async fn a_run_someone_else_moved_records_nothing_more() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        await step("one", {}, () => exec("print", ["one"]));
        await step("two", {}, () => exec("print", ["two"]));
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let cancel = id.clone();
    let host = Rc::downgrade(&steady.host);
    steady.host.script_exec(move |_| {
        let host = host.upgrade().unwrap();
        let id = cancel.clone();
        async move {
            let cancelled = host.transact(move |tx| {
                let mut run = tx.run(&id)?.unwrap();
                run.state = RunState::Cancelled;
                tx.put_run(&run)
            });
            cancelled.await.unwrap();
            Ok(printed(""))
        }
    });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Cancelled));
    assert_eq!(steady.run(&id).await.state, RunState::Cancelled);
    assert_eq!(steady.call(&id, "one").await.settled, None);
    assert_eq!(steady.printed(), ["one"]);
}

#[tokio::test]
async fn a_run_has_one_live_context() {
    let steady = Steady::new();
    steady.host.script_exec(|_| pending());
    let id = steady
        .start(&load_body(LIVE_CONTEXT).await, json!(null))
        .await;
    let mut first = Box::pin(steady.engine.drive(&id));
    let polled = first.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    assert!(matches!(polled, Poll::Pending));
    assert_eq!(
        steady.engine.drive(&id).await,
        Err(RunError::Live(id.clone()))
    );
    drop(first);
    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
}

#[test]
fn a_run_has_nine_states_and_none_of_them_is_failed() {
    let states = [
        (RunState::Running, "running", false),
        (RunState::Waiting, "waiting", false),
        (RunState::Paused, "paused", false),
        (RunState::Held, "held", false),
        (RunState::Suspended, "suspended", false),
        (RunState::Completed, "completed", true),
        (RunState::Stopped, "stopped", true),
        (RunState::Skipped, "skipped", true),
        (RunState::Cancelled, "cancelled", true),
    ];
    for (state, name, finished) in states {
        assert_eq!(serde_json::to_value(state).unwrap(), json!(name));
        assert_eq!(state.is_finished(), finished, "{name}");
    }
    assert!(serde_json::from_value::<RunState>(json!("failed")).is_err());
}

#[tokio::test]
async fn a_failed_transaction_leaves_nothing_behind() {
    let host = MemoryHost::new();
    let entry = StoreEntry {
        key: "a".to_owned(),
        value: json!(1),
        revision: 1,
        writer: None,
        updated_at: 0,
    };
    let failed: Result<(), _> = host
        .transact(move |tx| {
            tx.put_store_entry(&entry)?;
            assert!(tx.store_entry("a")?.is_some());
            Err(MemoryJournalError("disk full".to_owned()))
        })
        .await;
    assert_eq!(failed, Err(MemoryJournalError("disk full".to_owned())));
    let entry = host.transact(|tx| tx.store_entry("a")).await.unwrap();
    assert_eq!(entry, None);
}

#[tokio::test]
async fn the_memory_journal_keeps_pools_the_store_and_timers() {
    let host = MemoryHost::new();
    let place = |run: &str, held| PoolPlace {
        pool: "builds".to_owned(),
        run: RunId::new(run),
        call: "build".to_owned(),
        held,
    };
    let (z, a, a_held) = (place("z", true), place("a", false), place("a", true));
    let (queue, handed_on) = host
        .transact(move |tx| {
            tx.put_pool_place(&z)?;
            tx.put_pool_place(&a)?;
            tx.put_pool_place(&z)?;
            let queue = tx.pool_places("builds")?;
            tx.remove_pool_place("builds", &z.run, "build")?;
            tx.put_pool_place(&a_held)?;
            Ok((queue, tx.pool_places("builds")?))
        })
        .await
        .unwrap();
    assert_eq!(queue, [place("z", true), place("a", false)]);
    assert_eq!(handed_on, [place("a", true)]);

    let entries = host
        .transact(|tx| {
            for key in ["b/2", "b%", "b/1", "a"] {
                tx.put_store_entry(&StoreEntry {
                    key: key.to_owned(),
                    value: json!(key),
                    revision: 1,
                    writer: Some(RunId::new("run-1")),
                    updated_at: 0,
                })?;
            }
            tx.remove_store_entry("a")?;
            assert_eq!(tx.store_entry("a")?, None);
            tx.store_entries("b/")
        })
        .await
        .unwrap();
    let keys: Vec<_> = entries.iter().map(|entry| entry.key.as_str()).collect();
    assert_eq!(keys, ["b/1", "b/2"]);

    let sleep = |run: &str, due_at| Timer {
        target: TimerTarget::Call {
            run: RunId::new(run),
            call: "sleep".to_owned(),
        },
        due_at,
    };
    let (late, early, moved) = (sleep("a", 20), sleep("b", 10), sleep("c", 5));
    let due = host
        .transact(move |tx| {
            for timer in [&late, &early, &moved] {
                tx.put_timer(timer)?;
            }
            tx.put_timer(&Timer {
                due_at: 30,
                ..moved
            })?;
            let due = tx.due_timers(20)?;
            tx.remove_timer(&early.target)?;
            Ok((due, tx.due_timers(20)?))
        })
        .await
        .unwrap();
    assert_eq!(
        due,
        (vec![sleep("b", 10), sleep("a", 20)], vec![sleep("a", 20)])
    );
}

#[tokio::test]
async fn a_step_that_waits_for_another_call_is_still_a_step() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        const download = step("download", {}, async () => (await exec("print", ["file"])).stdout);
        const shared = download.then((file: any) => file.toUpperCase());
        const process = step("process", {}, async () => {
            const file = await download;
            console.log("got", file);
            Math.random();
            await exec("print", ["process", await shared]);
            return new Promise((resolve) => {
                shared.finally(() => { console.log("then"); resolve("processed"); });
            });
        });
        await download;
        const value = Math.random();
        return [await process, value === Math.random()];
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let state = steady.engine.drive(&id).await;
    assert_eq!(
        state,
        Ok(RunState::Completed),
        "{:?}",
        steady.run(&id).await.error
    );
    assert_eq!(
        steady.run(&id).await.result,
        Some(json!(["processed", false]))
    );
    assert_eq!(steady.printed(), ["file", "process FILE"]);
    let console = steady.call(&id, "process").await.console;
    let lines: Vec<_> = console.lines.iter().map(|line| &line.text).collect();
    assert_eq!(lines, ["got file", "then"]);
    let id = id.clone();
    let reads = steady.host.transact(move |tx| tx.clock_reads(&id));
    let reads = reads.await.unwrap();
    assert_eq!(
        reads.len(),
        2,
        "the Step's own read isn't journaled: {reads:?}"
    );

    let nested = r#"
        const first = step("first", {}, () => exec("print", ["first"]));
        await step("outer", {}, async () => {
            await first;
            await step("inner", {}, () => 1);
        });
    "#;
    assert_eq!(
        error_of(nested).await,
        "step 'inner' was called inside Step 'outer'; durable calls don't nest"
    );
}

#[tokio::test]
async fn a_callback_belongs_to_the_step_that_registered_it() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let name = request.args.concat();
        if name == "file" {
            polls(8).await;
        }
        Ok(printed(&name))
    });
    let folder = load_body(
        r#"
        const download = step("download", {}, () => exec("print", ["file"]));
        const after = step("after", {}, () => {
            queueMicrotask(() => console.log("queued"));
            return download.then(() => {
                console.log("called back");
                return exec("print", ["after"]);
            });
        });
        // The body is what ran last when the download ends.
        await step("quick", {}, () => exec("print", ["quick"]));
        await after;
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let state = steady.engine.drive(&id).await;
    let error = steady.run(&id).await.error;
    assert_eq!(state, Ok(RunState::Completed), "{error:?}");
    assert_eq!(steady.printed(), ["file", "quick", "after"]);
    let console = steady.call(&id, "after").await.console;
    let lines: Vec<_> = console.lines.iter().map(|line| &line.text).collect();
    assert_eq!(lines, ["queued", "called back"]);
}

#[tokio::test]
async fn steps_that_share_a_host_call_keep_their_own_output() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        let shared: any;
        const load = () => (shared ??= exec("print", ["shared"]));
        const work = (name: string) => step(name, {}, async () => {
            await load();
            console.log(name);
            if (name === "b") await exec("print", ["b alone"]);
        });
        await Promise.all([work("a"), work("b")]);
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    for name in ["a", "b"] {
        let console = steady.call(&id, name).await.console;
        assert_eq!(console.lines.len(), 1);
        assert_eq!(console.lines[0].text, name);
    }
}

#[tokio::test]
async fn a_pause_retries_only_the_calls_that_caused_it() {
    let steady = Steady::new();
    let failing = |request: ExecRequest| async move {
        match request.args.concat().as_str() {
            "merge" | "wrapped" => Err(HostError::new("refused")),
            other => Ok(printed(other)),
        }
    };
    steady.host.script_exec(failing);
    let folder = load_body(
        r#"
        let how = "merged";
        try {
            await step("merge", {}, () => exec("print", ["merge"]));
        } catch {
            how = "commented";
            await step("comment", {}, () => exec("print", ["comment"]));
        }
        try {
            await step("wrapped", {}, () => exec("print", ["wrapped"]));
        } catch (cause) {
            await step("clean", {}, () => exec("print", ["clean"]));
            throw new Error("it failed", { cause });
        }
        return how;
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "it failed");

    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("commented")));
    assert_eq!(
        steady.printed(),
        ["merge", "comment", "wrapped", "clean", "wrapped"]
    );
}

#[tokio::test]
async fn an_error_made_from_a_failed_calls_message_retries_that_call() {
    let steady = Steady::new();
    steady
        .host
        .script_exec(|_| async { Err(HostError::new("refused")) });
    let folder = load_body(
        r#"
        try {
            return await step("push", {}, async () => (await exec("print", ["push"])).stdout);
        } catch (error: any) {
            throw new Error(`push: ${error.message}`);
        }
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "push: refused");
    steady.host.script_exec(|_| async { Ok(printed("pushed")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("pushed")));
}

#[tokio::test]
async fn calls_that_fail_together_are_all_retried() {
    let steady = Steady::new();
    steady
        .host
        .script_exec(|_| async { Err(HostError::new("offline")) });
    let folder = load_body(
        r#"
        const go = (name: string) => step(name, {}, () => exec("print", [name]));
        await Promise.all([go("a"), go("b")]);
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["a", "b", "a", "b"]);
}

#[tokio::test]
async fn clock_values_are_journaled_before_on_end_can_use_them() {
    let mut steady = Steady::new();
    steady.host.script_exec(|_| pending());
    let folder = load(
        r#"import { workflow, exec } from "stead";
export default workflow("example", {
    async onEnd() { await exec("print", [String(Date.now()), String(Math.random())]); },
}, async () => 1);"#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    steady.crash_while_waiting(&id);
    steady.host.advance(Duration::from_secs(9));
    steady.crash_while_waiting(&id);
    let printed = steady.printed();
    assert_eq!(printed.len(), 2);
    assert_eq!(printed[0], printed[1]);
}

#[tokio::test]
async fn a_run_waits_for_host_calls_the_code_did_not() {
    let steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, exec } from "stead";
export default workflow("example", {
    onEnd() { exec("print", ["cleanup"]); },
}, async () => { await step("a", {}, () => { exec("print", ["from a"]); }); });"#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["from a", "cleanup"]);
}

#[tokio::test]
async fn an_unusable_result_or_message_is_reported() {
    let deep = r#"
        await step("deep", {}, () => {
            let value: any = null;
            for (let i = 0; i < 200; i++) value = [value];
            return value;
        });
    "#;
    let message = error_of(deep).await;
    assert!(message.contains("recursion limit"), "{message}");
    assert_eq!(
        error_of(r#"throw new Error("cut \ud83d");"#).await,
        "cut \u{fffd}"
    );
}

#[tokio::test]
async fn implicit_awaits_are_refused_when_the_folder_loads() {
    for (body, construct) in [
        ("for await (const x of [1]) {}", "`for await`"),
        ("async function* many() {}", "async generators"),
        ("({ async *many() {} });", "async generators"),
        ("await using file = payload;", "`await using`"),
    ] {
        let dir = tempdir().unwrap();
        let source = format!(
            r#"import {{ workflow }} from "stead";
export default workflow("example", {{}}, async (payload: any) => {{ {body} }});"#
        );
        fs::write(dir.path().join("example.ts"), source).unwrap();
        let error = load_folder(dir.path()).await.unwrap_err().to_string();
        assert!(error.contains(construct), "{body}: {error}");
        assert!(error.contains("example.ts:2:"), "{body}: {error}");
    }
}

/// Runs a body whose programs in `failing` fail, which has to pause the Run. Then they work, and
/// the Run has to complete within `resumes` drives. Returns its result and every program that ran.
async fn recover(body: &str, failing: &'static [&'static str], resumes: usize) -> (Value, String) {
    let steady = Steady::new();
    steady.host.script_exec(move |request| async move {
        let name = request.args.concat();
        if failing.contains(&name.as_str()) {
            return Err(HostError::new(format!("{name} broke")));
        }
        if name == "slow" {
            polls(4).await;
        }
        Ok(printed(&name))
    });
    let id = steady.start(&load_body(body).await, json!(null)).await;
    // The programs stay broken for one resume, too.
    for _ in 0..2 {
        assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    }
    steady
        .host
        .script_exec(|request| async move { Ok(printed(&request.args.concat())) });
    let mut state = RunState::Paused;
    for _ in 0..resumes {
        state = steady.engine.drive(&id).await.unwrap();
        if state != RunState::Paused {
            break;
        }
    }
    let run = steady.run(&id).await;
    assert_eq!(state, RunState::Completed, "{:?}", run.error);
    (run.result.unwrap(), steady.printed().join(" "))
}

#[tokio::test]
async fn a_new_error_after_a_later_call_retries_the_failed_one() {
    let (result, ran) = recover(
        r#"
        try {
            await step("push", {}, () => exec("print", ["push"]));
        } catch (error: any) {
            await step("cleanup", {}, () => exec("print", ["cleanup"]));
            throw new Error(`push: ${error.message}`);
        }
        return "pushed";
        "#,
        &["push"],
        1,
    )
    .await;
    assert_eq!(result, json!("pushed"));
    assert_eq!(ran, "push cleanup push push");
}

#[tokio::test]
async fn failures_that_all_settled_collected_are_retried() {
    let body = r#"
        const go = (name: string) => step(name, {}, () => exec("print", [name]));
        const results = await Promise.allSettled([go("a"), go("slow")]);
        if (results.some((result) => result.status === "rejected")) {
            throw new Error("some failed");
        }
        return results.length;
    "#;
    let (result, ran) = recover(body, &["a"], 1).await;
    assert_eq!(result, json!(2));
    assert_eq!(ran, "a slow a a");
    let (_, ran) = recover(body, &["a", "slow"], 1).await;
    assert_eq!(ran, "a slow a slow a slow");
}

#[tokio::test]
async fn a_step_that_failed_with_another_calls_error_retries_both() {
    let (result, ran) = recover(
        r#"
        const download = step("download", {}, () => exec("print", ["download"]));
        const unpack = step("unpack", {}, async () => { await download; });
        await step("process", {}, async () => {
            try { await unpack; } catch (cause) { throw new Error("no input", { cause }); }
        });
        return "processed";
        "#,
        &["download"],
        1,
    )
    .await;
    assert_eq!(result, json!("processed"));
    assert_eq!(ran, "download download download");
}

/// Nothing links these errors to the call that really failed.
#[tokio::test]
async fn a_call_that_fails_again_after_a_retry_retries_earlier_failures_too() {
    let (result, ran) = recover(
        r#"
        let built = true;
        try {
            await step("build", {}, () => exec("print", ["build"]));
        } catch {
            built = false;
        }
        await step("check", {}, () => { if (!built) throw new Error("nothing to check"); });
        return "checked";
        "#,
        &["build"],
        1,
    )
    .await;
    assert_eq!(result, json!("checked"));
    assert_eq!(ran, "build build");
}

#[tokio::test]
async fn a_step_fails_with_the_host_calls_it_did_not_wait_for() {
    for floating in [
        r#"exec("print", ["x"]);"#,
        r#"exec("print", ["x"]).then(() => 1);"#,
        r#"(async () => { await exec("print", ["first"]); await exec("print", ["x"]); })();"#,
        r#"quick.then(() => exec("print", ["x"])); return exec("print", ["slow"]);"#,
    ] {
        let body = format!(
            r#"
            const quick = step("quick", {{}}, () => 1);
            await step("a", {{}}, () => {{ {floating} }});
            return "done";
            "#
        );
        let (result, ran) = recover(&body, &["x"], 1).await;
        assert_eq!(result, json!("done"));
        assert_eq!(ran.matches('x').count(), 3, "{floating}: {ran}");
    }

    // The workflow can handle that failure like any other.
    let result = result_of(
        r#"
        try {
            await step("a", {}, () => { exec("print", []).then(() => { throw new Error("late"); }); });
        } catch (error: any) {
            return error.message;
        }
        "#,
    )
    .await;
    assert_eq!(result, json!("late"));
}

#[tokio::test]
async fn a_body_that_lost_a_failed_call_retries_it() {
    let (result, ran) = recover(
        r#"
        return await new Promise((resolve) => {
            step("lost", {}, async () => (await exec("print", ["lost"])).stdout).then(resolve);
        });
        "#,
        &["lost"],
        1,
    )
    .await;
    assert_eq!(result, json!("lost"));
    assert_eq!(ran, "lost lost lost");
}

#[tokio::test]
async fn an_error_in_on_end_keeps_the_failures_the_body_handled() {
    let steady = Steady::new();
    steady
        .host
        .script_exec(|_| async { Err(HostError::new("offline")) });
    let folder = load(
        r#"import { workflow, step, exec } from "stead";
export default workflow("example", {
    async onEnd() {
        const clean = step("clean", {}, () => exec("print", ["clean"]));
        if ((await Promise.allSettled([clean]))[0].status === "rejected") throw new Error("not clean");
    },
}, async () => {
    try { await step("merge", {}, () => exec("print", ["merge"])); } catch { return "commented"; }
});"#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "not clean");
    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("commented")));
    assert_eq!(steady.printed(), ["merge", "clean", "clean"]);
}

/// Drives one Run of `folder` once for each entry of `failing`, which lists the programs that fail
/// in that drive. The last drive has to complete the Run, and the others have to pause it. Returns
/// the programs that each drive ran. A program with a longer name takes longer.
async fn drives(folder: &LoadedFolder, failing: &[&'static [&'static str]]) -> Vec<String> {
    let steady = Steady::new();
    let id = steady.start(folder, json!(null)).await;
    let mut ran = Vec::new();
    let mut before = 0;
    for (index, &failing_now) in failing.iter().enumerate() {
        steady.host.script_exec(move |request| async move {
            let name = request.args.concat();
            polls(u32::try_from(name.len()).unwrap()).await;
            if failing_now.contains(&name.as_str()) {
                return Err(HostError::new(format!("{name} broke")));
            }
            Ok(printed(&name))
        });
        let state = steady.engine.drive(&id).await.unwrap();
        let printed = steady.printed();
        ran.push(printed[before..].join(" "));
        before = printed.len();
        let expected = if index + 1 == failing.len() {
            RunState::Completed
        } else {
            RunState::Paused
        };
        let error = steady.run(&id).await.error;
        assert_eq!(state, expected, "drive {index}: {error:?}, ran {ran:?}");
    }
    ran
}

#[tokio::test]
async fn a_failure_that_a_later_drive_did_not_reach_leaves_finished_steps_alone() {
    let folder = load_body(
        r#"
        try {
            await step("push", {}, () => exec("print", ["push"]));
        } catch (cause) {
            await step("report", {}, () => { throw new Error("push failed", { cause }); });
        }
        await step("open-pr", {}, () => exec("print", ["open-pr"]));
        "#,
    )
    .await;
    assert_eq!(
        drives(&folder, &[&["push"], &["open-pr"], &["open-pr"], &[]]).await,
        ["push", "push open-pr", "open-pr", "open-pr"]
    );
}

/// "report" replays its failure, which came from "push", long after "push" has worked.
#[tokio::test]
async fn a_replayed_failure_leaves_the_finished_step_it_came_from_alone() {
    let folder = load_body(
        r#"
        let cause: any;
        try { await step("push", {}, () => exec("print", ["push"])); } catch (error) { cause = error; }
        try {
            await step("report", {}, () => { if (cause) throw new Error("no push", { cause }); });
        } catch {}
        if (cause) throw cause;
        await step("open-pr", {}, () => exec("print", ["open-pr"]));
        "#,
    )
    .await;
    // The second failure of "open-pr" in a row has the handled failure of "report" retried, too.
    assert_eq!(
        drives(&folder, &[&["push"], &["open-pr"], &["open-pr"], &[]]).await,
        ["push", "push open-pr", "open-pr", "open-pr"]
    );
}

#[tokio::test]
async fn a_later_failure_that_the_workflow_handled_stays_when_nothing_ran_beside_the_first() {
    let folder = load_body(
        r#"
        const go = (name: string) => step(name, {}, () => exec("print", [name]));
        let first: any;
        try { await go("test"); } catch (error) { first = error; }
        try { await go("merge"); } catch { await go("comment"); }
        if (first) throw first;
        "#,
    )
    .await;
    assert_eq!(
        drives(&folder, &[&["test", "merge"], &[]]).await,
        ["test merge comment", "test"]
    );
}

#[tokio::test]
async fn calls_that_fail_while_the_first_failure_is_handled_are_retried_with_it() {
    let folder = load_body(
        r#"
        const go = (name: string) => step(name, {}, () => exec("print", [name]));
        try {
            await Promise.all([go("a"), go("bb"), go("ccc")]);
        } catch (error) {
            await go("cleanup");
            throw error;
        }
        "#,
    )
    .await;
    assert_eq!(
        drives(&folder, &[&["a", "bb", "ccc"], &[]]).await,
        ["a bb ccc cleanup", "a bb ccc"]
    );
    // One of them stays broken for longer.
    assert_eq!(
        drives(&folder, &[&["a", "bb", "ccc"], &["bb"], &[]]).await,
        ["a bb ccc cleanup", "a bb ccc", "bb"]
    );
}

/// "b" is made only after the first failure, by code that has nothing to do with it.
#[tokio::test]
async fn a_call_that_fails_later_in_a_parallel_chain_is_retried_with_the_first() {
    let folder = load_body(
        r#"
        const go = (name: string) => step(name, {}, () => exec("print", [name]));
        try {
            await Promise.all([go("a"), go("xx").then(() => go("b"))]);
        } catch (error) {
            await go("cleanup");
            throw error;
        }
        "#,
    )
    .await;
    assert_eq!(
        drives(&folder, &[&["a", "b"], &[]]).await,
        ["a xx cleanup b", "a b"]
    );
}

#[tokio::test]
async fn a_retry_starts_before_a_journaled_result_can_end_the_body() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        const go = (name: string) => step(name, {}, () => exec("print", [name]));
        const check = go("slow").then(() => { throw new Error("too late"); });
        await Promise.race([go("work"), check]);
        "#,
    )
    .await;
    steady.host.script_exec(|request| async move {
        if request.args == ["slow"] {
            polls(4).await;
            return Ok(printed(""));
        }
        Err(HostError::new("offline"))
    });
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "offline");
    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "too late");
    assert_eq!(steady.printed(), ["slow", "work", "work"]);
}

/// The retried Step ends at once, and its result still comes after those the journal has.
#[tokio::test]
async fn a_replay_keeps_the_order_that_a_resume_handed_results_back_in() {
    let mut steady = Steady::new();
    let folder = load_body(
        r#"
        const order: string[] = [];
        const other = step("other", {}, () => exec("print", ["other"]));
        const flaky = step("flaky", {}, () => { if (Date.now() < payload) throw new Error("early"); });
        await Promise.all([
            other.then(() => order.push("other")),
            flaky.then(() => order.push("flaky")),
        ]);
        await step("wait", {}, () => exec("print", order));
        return order.join(" ");
        "#,
    )
    .await;
    let works_at = steady.host.now() + 1000;
    let id = steady.start(&folder, json!(works_at)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.error(&id).await, "early");

    steady.host.advance(Duration::from_secs(1));
    steady.host.script_exec(|_| pending());
    steady.crash_while_waiting(&id);
    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("other flaky")));
    assert_eq!(steady.printed(), ["other", "other flaky", "other flaky"]);
}

#[tokio::test]
async fn an_error_in_on_end_about_a_failure_in_the_body_retries_that() {
    let folder = load(
        r#"import { workflow, step, exec } from "stead";
let failed: string | undefined;
export default workflow("example", {
    onEnd() { if (failed) throw new Error(failed); },
}, async () => {
    try {
        await step("merge", {}, () => exec("print", ["merge"]));
    } catch (error: any) {
        failed = error.message;
    }
});"#,
    )
    .await;
    assert_eq!(
        drives(&folder, &[&["merge"], &["merge"], &[]]).await,
        ["merge", "merge", "merge"]
    );
}

/// Runs a Workflow whose body handles that "merge" failed and gives up. The clean-up program ends
/// as `broken` says, and `on_end` has to throw. After two drives every program works, and the third
/// has to complete the Run. Returns the result and every program that ran.
async fn clean_up_after_giving_up(on_end: &str, broken: Result<ExecOutput, HostError>) -> String {
    let steady = Steady::new();
    steady.host.script_exec(move |request| {
        let ended = match request.args.concat().as_str() {
            "merge" => Err(HostError::new("merge broke")),
            "clean" => broken.clone(),
            name => Ok(printed(name)),
        };
        async move { ended }
    });
    let folder = load(&format!(
        r#"import {{ workflow, step, exec }} from "stead";
let failed: any;
export default workflow("example", {{ async onEnd() {{ {on_end} }} }}, async () => {{
    try {{
        await step("merge", {{}}, () => exec("print", ["merge"]));
    }} catch (error) {{
        failed = error;
        await step("comment", {{}}, () => exec("print", ["comment"]));
        return "gave up";
    }}
    return "merged";
}});"#
    ))
    .await;
    let id = steady.start(&folder, json!(null)).await;
    for _ in 0..2 {
        assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    }
    steady
        .host
        .script_exec(|request| async move { Ok(printed(&request.args.concat())) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    let result = steady.run(&id).await.result.unwrap();
    format!(
        "{}: {}",
        result.as_str().unwrap(),
        steady.printed().join(" ")
    )
}

#[tokio::test]
async fn a_failed_host_call_in_on_end_keeps_the_failures_the_body_handled() {
    let offline = Err(HostError::new("offline"));
    assert_eq!(
        clean_up_after_giving_up(r#"await exec("print", ["clean"]);"#, offline).await,
        "gave up: merge comment clean clean clean"
    );
    let not_clean = ExecOutput {
        code: Some(1),
        ..ExecOutput::default()
    };
    let check = r#"
        const cleaned = await exec("print", ["clean"]);
        if (cleaned.code !== 0) throw new Error("not clean");
    "#;
    assert_eq!(
        clean_up_after_giving_up(check, Ok(not_clean)).await,
        "gave up: merge comment clean clean clean"
    );
}

#[tokio::test]
async fn an_error_in_on_end_that_has_a_failure_of_the_body_as_its_cause_retries_that() {
    let on_end = r#"
        await exec("print", ["clean"]);
        if (failed) throw new Error("not merged", { cause: failed });
    "#;
    assert_eq!(
        clean_up_after_giving_up(on_end, Ok(printed(""))).await,
        "merged: merge comment clean merge clean merge clean"
    );
}

#[tokio::test]
async fn an_error_in_on_end_about_a_finished_steps_result_keeps_the_failures_the_body_handled() {
    let on_end = |check: &str| {
        format!(
            r#"import {{ workflow, step, exec }} from "stead";
export default workflow("example", {{
    async onEnd() {{
        const code = await step("clean", {{}}, async () => (await exec("print", ["clean"])).code);
        {check}
    }},
}}, async () => {{
    try {{ await step("merge", {{}}, () => exec("print", ["merge"])); }} catch {{ return "gave up"; }}
    return "merged";
}});"#
        )
    };
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        match request.args.concat().as_str() {
            "merge" => Err(HostError::new("merge broke")),
            _ => Ok(ExecOutput {
                code: Some(1),
                ..ExecOutput::default()
            }),
        }
    });
    let strict = load(&on_end(r#"if (code !== 0) throw new Error("not clean");"#)).await;
    let id = steady.start(&strict, json!(null)).await;
    // The second drive answers "clean" from the journal, so no program runs in it.
    for _ in 0..2 {
        assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
        assert_eq!(steady.error(&id).await, "not clean");
    }
    steady.repin(&id, &load(&on_end("")).await).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("gave up")));
    assert_eq!(steady.printed(), ["merge", "clean"]);
}

#[tokio::test]
async fn a_retried_call_drops_the_clock_values_read_after_its_failure() {
    let steady = Steady::new();
    steady
        .host
        .script_exec(|_| async { Err(HostError::new("offline")) });
    let folder = load_body(
        r#"
        const started = Date.now();
        try {
            await step("a", {}, () => exec("print", ["a"]));
        } catch (error) {
            Date.now();
            throw error;
        }
        return [started, Date.now()];
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let started = steady.host.now();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    steady.host.advance(Duration::from_secs(3600));
    steady.host.script_exec(|_| async { Ok(printed("")) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.result,
        Some(json!([started, started + 3_600_000]))
    );
}

#[tokio::test]
async fn an_awaited_thenable_runs_where_it_is_awaited() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let name = request.args.concat();
        if name == "slow" {
            polls(8).await;
        }
        Ok(printed(&name))
    });
    let folder = load_body(
        r#"
        const first = step("first", {}, () => exec("print", ["slow"]));
        const lazy = () => ({ then(resolve: any) { resolve(exec("print", ["lazy"])); } });
        const second = step("second", {}, async () => { await first; await lazy(); });
        // The body then goes on after "second" when "first" ends, before `lazy` is called.
        await step("quick", {}, () => 1);
        await first;
        await second;
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let state = steady.engine.drive(&id).await.unwrap();
    let error = steady.run(&id).await.error;
    assert_eq!(state, RunState::Completed, "{error:?}");
    assert_eq!(steady.printed(), ["slow", "lazy"]);
}

#[tokio::test]
async fn a_step_whose_code_fails_after_its_end_runs_again() {
    let steady = Steady::new();
    let folder = load_body(
        r#"
        const download = step("download", {}, () => exec("print", ["download"]));
        // Not awaited, so the Step ends before the download does, and can't make calls any more.
        await step("a", {}, () => { download.then(() => exec("print", ["x"])); });
        return "done";
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(
        steady.error(&id).await,
        "exec() can only be called inside a Step or onEnd"
    );
    assert_eq!(steady.printed(), ["download"]);
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["download", "x"]);
}
