//! Durable waits, named Pools, workflow concurrency, and Run metadata on the in-memory host.

mod common;

use std::cell::Cell;
use std::future::poll_fn;
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::time::Duration;

#[derive(Clone, Default)]
struct ExecGate(Arc<Mutex<(bool, Vec<Waker>)>>);

impl ExecGate {
    fn open(&self) {
        let wakers = {
            let mut inner = self.0.lock().unwrap();
            inner.0 = true;
            std::mem::take(&mut inner.1)
        };
        for waker in wakers {
            waker.wake();
        }
    }

    async fn wait(&self) {
        poll_fn(|cx| {
            let mut inner = self.0.lock().unwrap();
            if inner.0 {
                Poll::Ready(())
            } else {
                inner.1.push(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }
}

use serde_json::json;
use stead_engine::{
    CallKind, CallOutcome, ConcurrencyPlace, Engine, ExecOutput, ExecRequest, HostError,
    JournalStore, LoadedFolder, MemoryHost, MemoryJournalError, MemoryTx, MetadataChange,
    MetadataUpdate, NewRun, PoolPlace, RunId, RunState, RunSubject, TimerTarget, WorkflowHost,
};

use common::{Steady, assert_waits, load};

async fn load_with(options: &str, body: &str) -> LoadedFolder {
    load(&format!(
        r#"import {{ workflow, step, sleep, within, title, tags, subject, exec, stop, skip, s }} from "stead";
export default workflow("example", {{ {options} }}, async (payload: any, run: any) => {{
{body}
}});"#
    ))
    .await
}

async fn call_timer_due(steady: &Steady, id: &stead_engine::RunId, call: &str) -> Option<i64> {
    let target = TimerTarget::Call {
        run: id.clone(),
        call: call.to_owned(),
    };
    let timers = steady
        .host
        .transact(|tx| tx.due_timers(i64::MAX))
        .await
        .unwrap();
    timers
        .into_iter()
        .find(|timer| timer.target == target)
        .map(|timer| timer.due_at)
}

#[tokio::test]
async fn sleep_suspends_on_a_durable_timer_and_resumes_when_elapsed() {
    let steady = Steady::new();
    let folder = load_with(
        "",
        r#"
        let kept = "lost";
        await step("before", { returns: s.string() }, async () => {
            kept = "kept";
            return (await exec("print", ["before"])).stdout;
        });
        await sleep("nap", "5 minutes");
        const after = await step("after", { returns: s.string() }, async () => {
            return (await exec("print", [kept])).stdout;
        });
        return after;
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let started = steady.host.now();

    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        assert_eq!(steady.printed(), ["before"]);
        assert_eq!(steady.run(&id).await.state, RunState::Waiting);
        assert_eq!(
            call_timer_due(&steady, &id, "nap").await,
            Some(started + 5 * 60_000)
        );

        steady.host.advance(Duration::from_millis(5 * 60_000 - 1));
        assert_waits(drive.as_mut());
        assert_eq!(steady.printed(), ["before"]);

        steady.host.advance(Duration::from_millis(1));
        assert_eq!(drive.await, Ok(RunState::Completed));
    }

    assert_eq!(steady.printed(), ["before", "kept"]);
    assert_eq!(steady.run(&id).await.result, Some(json!("kept")));
    assert_eq!(call_timer_due(&steady, &id, "nap").await, None);
    let call = steady.call(&id, "nap").await;
    assert_eq!(call.kind, CallKind::Sleep);
    assert_eq!(
        call.settled.unwrap().outcome,
        CallOutcome::Done { value: None }
    );
}

#[tokio::test]
async fn sleep_survives_restart_before_and_after_elapsing() {
    let mut steady = Steady::new();
    let folder = load_with(
        "",
        r#"
        await sleep("nap", "10 minutes");
        const first = await step("first", { returns: s.string() }, async () =>
            (await exec("print", ["first"])).stdout,
        );
        const second = await step("second", { returns: s.string() }, async () =>
            (await exec("print", ["second"])).stdout,
        );
        return [first, second];
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let started = steady.host.now();

    // Crash while waiting on the sleep timer.
    steady.crash_while_waiting(&id);
    assert_eq!(steady.run(&id).await.state, RunState::Waiting);
    assert_eq!(
        call_timer_due(&steady, &id, "nap").await,
        Some(started + 10 * 60_000)
    );

    // Advance 4 minutes (< 10m): replay keeps the original due time instead of sleeping 10m again.
    steady.host.advance(Duration::from_mins(4));
    steady.crash_while_waiting(&id);
    assert_eq!(steady.run(&id).await.state, RunState::Waiting);
    assert_eq!(
        call_timer_due(&steady, &id, "nap").await,
        Some(started + 10 * 60_000)
    );
    assert_eq!(steady.printed(), Vec::<String>::new());

    // Advance 8 more minutes (12m total > 10m) while down: replay returns immediately from sleep!
    steady.host.advance(Duration::from_mins(8));
    steady.host.script_exec(|request| async move {
        if request.args == ["second"] {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&request.args.join(" ")))
    });
    // Crash during step("second") after sleep has already settled.
    steady.crash_while_waiting(&id);
    assert_eq!(steady.printed(), ["first", "second"]);
    assert_eq!(call_timer_due(&steady, &id, "nap").await, None);
    assert!(steady.call(&id, "nap").await.settled.is_some());

    // Replay again once sleep is already settled: returns immediately and finishes step("second").
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.result,
        Some(json!(["first", "second"]))
    );
    assert_eq!(call_timer_due(&steady, &id, "nap").await, None);
}

#[tokio::test]
async fn sleep_zero_duration_rules_and_cancel() {
    // Zero duration completes immediately without waiting.
    let steady = Steady::new();
    let folder = load_with(
        "",
        r#"
        await sleep("instant", "0s");
        return "done";
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("done")));
    assert_eq!(call_timer_due(&steady, &id, "instant").await, None);

    // Duplicate name pauses the Run.
    let steady = Steady::new();
    let dup = load_with(
        "",
        r#"
        await sleep("same", "0s");
        await sleep("same", "0s");
        "#,
    )
    .await;
    let id = steady.start(&dup, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert!(steady.error(&id).await.contains("already used"));

    // Nesting inside a Step is refused.
    let steady = Steady::new();
    let nested = load_with(
        "",
        r#"
        await step("outer", { returns: s.null() }, async () => {
            await sleep("inner", "1s");
            return null;
        });
        "#,
    )
    .await;
    let id = steady.start(&nested, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert!(steady.error(&id).await.contains("durable calls don't nest"));

    // Invalid duration throws TypeError.
    let steady = Steady::new();
    let bad = load_with("", r#"await sleep("bad", "forever");"#).await;
    let id = steady.start(&bad, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert!(steady.error(&id).await.contains("length of time"));

    // Cancelling a Run waiting on a sleep clears its timer and runs onEnd.
    let steady = Steady::new();
    let cancellable = load_with(
        r#"async onEnd(_payload: any, end: any) {
            await step("bye", { returns: s.string() }, async () =>
                (await exec("print", [`${end.outcome}:${end.reason}`])).stdout,
            );
        }"#,
        r#"
        await sleep("long", "1 hour");
        return "never";
        "#,
    )
    .await;
    let id = steady.start(&cancellable, json!(null)).await;
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        assert_eq!(steady.run(&id).await.state, RunState::Waiting);
        assert!(call_timer_due(&steady, &id, "long").await.is_some());

        assert_eq!(
            steady.engine.cancel(&id, "no longer needed").await,
            Ok(RunState::Running)
        );
        assert_eq!(call_timer_due(&steady, &id, "long").await, None);
        assert_eq!(drive.await, Ok(RunState::Cancelled));
    }
    assert_eq!(steady.printed(), ["cancelled:no longer needed"]);
}

#[tokio::test]
async fn sleep_beside_a_failing_step_clears_timer_on_pause_and_keeps_due_time_on_resume() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        if request.args == ["boom"] {
            return Err(stead_engine::HostError::new("boom"));
        }
        Ok(common::printed(&request.args.join(" ")))
    });
    let folder = load_with(
        r#"resumeAfter: ["3 minutes"]"#,
        r#"
        await Promise.all([
            sleep("nap", "10 minutes"),
            step("work", { returns: s.string() }, async () => (await exec("print", ["boom"])).stdout),
        ]);
        return "ok";
        "#,
    )
    .await;
    let id = steady.start(&folder, json!(null)).await;
    let started = steady.host.now();

    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    // While paused, no Call timer remains armed that could spuriously wake the paused Run.
    assert_eq!(call_timer_due(&steady, &id, "nap").await, None);

    // Fix the program and resume at t = 3 minutes. Sleep should wait only the remaining 7 minutes.
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.host.advance(Duration::from_mins(3));
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());
        assert_eq!(steady.run(&id).await.state, RunState::Waiting);
        assert_eq!(
            call_timer_due(&steady, &id, "nap").await,
            Some(started + 10 * 60_000)
        );
        steady.host.advance(Duration::from_mins(7));
        assert_eq!(drive.await, Ok(RunState::Completed));
    }
    assert_eq!(steady.run(&id).await.result, Some(json!("ok")));
}

async fn start_run(
    steady: &Steady,
    folder: &LoadedFolder,
    id: &str,
    payload: serde_json::Value,
) -> RunId {
    steady.host.set_workflows(folder.clone());
    steady
        .engine
        .start(NewRun {
            id: RunId::new(id),
            workflow: "example".to_owned(),
            key: None,
            payload,
            subject: None,
        })
        .await
        .unwrap()
}

async fn pool_places(steady: &Steady, pool: &'static str) -> Vec<PoolPlace> {
    steady
        .host
        .transact(move |tx| tx.pool_places(pool))
        .await
        .unwrap()
}

async fn concurrency_places(steady: &Steady, workflow: &'static str) -> Vec<ConcurrencyPlace> {
    steady
        .host
        .transact(move |tx| tx.concurrency_places(workflow))
        .await
        .unwrap()
}

async fn metadata_updates(steady: &Steady, id: &RunId) -> Vec<MetadataUpdate> {
    let id = id.clone();
    steady
        .host
        .transact(move |tx| tx.metadata_updates(&id))
        .await
        .unwrap()
}

#[tokio::test]
async fn within_serializes_runs_in_fifo_order_and_allows_durable_calls_inside() {
    let steady = Steady::new();
    let folder = load_with(
        "",
        r#"
        return await within("repo", { limit: 1 }, async () => {
            await step("enter", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:enter`])).stdout,
            );
            await sleep("hold", "1 minute");
            return await step("exit", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:exit`])).stdout,
            );
        });
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "run-1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "run-2", json!("r2")).await;
    let r3 = start_run(&steady, &folder, "run-3", json!("r3")).await;

    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d3 = pin!(steady.engine.drive(&r3));

    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    assert_waits(d3.as_mut());

    assert_eq!(steady.printed(), ["r1:enter"]);
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(steady.run(&r2).await.state, RunState::Waiting);
    assert_eq!(steady.run(&r3).await.state, RunState::Waiting);
    assert_eq!(
        pool_places(&steady, "repo").await,
        vec![
            PoolPlace {
                pool: "repo".to_owned(),
                run: r1.clone(),
                call: "repo".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "repo".to_owned(),
                run: r2.clone(),
                call: "repo".to_owned(),
                held: false,
            },
            PoolPlace {
                pool: "repo".to_owned(),
                run: r3.clone(),
                call: "repo".to_owned(),
                held: false,
            },
        ]
    );

    // Run 1 finishes its sleep, runs its second Step, and releases the Pool.
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:exit")));

    // Polling run-3 BEFORE run-2 must NOT let run-3 cut in line ahead of run-2.
    assert_waits(d3.as_mut());
    assert_eq!(steady.printed(), ["r1:enter", "r1:exit"]);

    // Run 2 acquires the Pool and runs its enter Step.
    assert_waits(d2.as_mut());
    assert_eq!(steady.printed(), ["r1:enter", "r1:exit", "r2:enter"]);
    assert_eq!(
        pool_places(&steady, "repo").await,
        vec![
            PoolPlace {
                pool: "repo".to_owned(),
                run: r2.clone(),
                call: "repo".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "repo".to_owned(),
                run: r3.clone(),
                call: "repo".to_owned(),
                held: false,
            },
        ]
    );

    // Run 2 completes -> Run 3 acquires -> Run 3 completes.
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_waits(d3.as_mut());
    assert_eq!(
        steady.printed(),
        ["r1:enter", "r1:exit", "r2:enter", "r2:exit", "r3:enter"]
    );
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert_eq!(
        steady.printed(),
        [
            "r1:enter", "r1:exit", "r2:enter", "r2:exit", "r3:enter", "r3:exit"
        ]
    );
    assert!(pool_places(&steady, "repo").await.is_empty());
    assert_eq!(steady.call(&r1, "repo").await.kind, CallKind::Pool);
}

#[tokio::test]
async fn within_uses_caller_supplied_limit_for_multiple_holders_and_mixed_limits() {
    let steady = Steady::new();
    let folder = load_with(
        "",
        r#"
        return await within("shared", { limit: payload.limit }, async () => {
            await step("enter", { returns: s.string() }, async () =>
                (await exec("print", [`${payload.name}:enter`])).stdout,
            );
            await sleep("hold", "1 minute");
            return payload.name;
        });
        "#,
    )
    .await;

    // Limit 2 allows two concurrent holders while the third waits in FIFO order.
    let r1 = start_run(&steady, &folder, "r1", json!({ "name": "r1", "limit": 2 })).await;
    let r2 = start_run(&steady, &folder, "r2", json!({ "name": "r2", "limit": 2 })).await;
    let r3 = start_run(&steady, &folder, "r3", json!({ "name": "r3", "limit": 1 })).await;
    let r4 = start_run(&steady, &folder, "r4", json!({ "name": "r4", "limit": 2 })).await;

    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d3 = pin!(steady.engine.drive(&r3));
    let mut d4 = pin!(steady.engine.drive(&r4));

    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    assert_waits(d3.as_mut());
    assert_waits(d4.as_mut());
    assert_eq!(steady.printed(), ["r1:enter", "r2:enter"]);

    // Advance 1m so r1 finishes first (1 holder left: r2).
    // r3 asked for limit 1, so r3 MUST still wait while r2 holds!
    // And r4 asked for limit 2, but r3 is ahead of r4 in FIFO, so r4 MUST wait behind r3!
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_waits(d3.as_mut());
    assert_waits(d4.as_mut());
    assert_eq!(steady.printed(), ["r1:enter", "r2:enter"]);

    // Now r2 finishes too (0 holders left).
    // r3 acquires first (held becomes 1), and once r3 is holding, r4 (limit 2) can also acquire!
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_waits(d3.as_mut());
    assert_waits(d4.as_mut());
    assert_eq!(
        steady.printed(),
        ["r1:enter", "r2:enter", "r3:enter", "r4:enter"]
    );

    steady.host.advance(Duration::from_mins(1));
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert_eq!(d4.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "shared").await.is_empty());
}

#[tokio::test]
async fn within_releases_pool_on_pause_and_held_and_requeues_in_fifo_on_resume() {
    // 1) Pause (with resumeAfter) releases the Pool and re-queues behind waiting Runs on resume.
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:work" {
            return Err(stead_engine::HostError::new("r1 boom"));
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        r#"resumeAfter: ["5 minutes"]"#,
        r#"
        return await within("build", { limit: 1 }, async () => {
            await step("prep", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:prep`])).stdout,
            );
            if (payload !== "r1") {
                await sleep("hold", "10 minutes");
            }
            return await step("work", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:work`])).stdout,
            );
        });
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    let r3 = start_run(&steady, &folder, "r3", json!("r3")).await;

    // r1 fails, pauses, and releases Pool "build" so r2 can acquire it.
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_eq!(d1.as_mut().await, Ok(RunState::Paused));
    assert!(pool_places(&steady, "build").await.is_empty());

    // Now r2 acquires Pool "build" and holds it across its sleep; r3 queues behind r2.
    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d3 = pin!(steady.engine.drive(&r3));
    assert_waits(d2.as_mut());
    assert_waits(d3.as_mut());
    assert_eq!(steady.printed(), ["r1:prep", "r1:work", "r2:prep"]);

    // Fix the failure and resume r1 at t = 5 minutes while r2 still holds and r3 is waiting.
    // r1 must queue AFTER r3 in FIFO order!
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.host.advance(Duration::from_mins(5));
    let mut d1_resume = pin!(steady.engine.drive(&r1));
    assert_waits(d1_resume.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(
        pool_places(&steady, "build").await,
        vec![
            PoolPlace {
                pool: "build".to_owned(),
                run: r2.clone(),
                call: "build".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "build".to_owned(),
                run: r3.clone(),
                call: "build".to_owned(),
                held: false,
            },
            PoolPlace {
                pool: "build".to_owned(),
                run: r1.clone(),
                call: "build".to_owned(),
                held: false,
            },
        ]
    );

    // At t = 10m, r2 finishes -> r3 acquires (ahead of r1!).
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_waits(d1_resume.as_mut()); // r1 still waits behind r3!
    assert_waits(d3.as_mut());
    assert_eq!(
        steady.printed(),
        ["r1:prep", "r1:work", "r2:prep", "r2:work", "r3:prep"]
    );

    // At t = 20m, r3 finishes -> r1 acquires, reuses "prep" from journal, retries "work" inside Pool!
    steady.host.advance(Duration::from_mins(10));
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert_eq!(d1_resume.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:work")));
    // Note: "r1:prep" ran ONLY ONCE (reused from journal)!
    assert_eq!(
        steady.printed(),
        [
            "r1:prep", "r1:work", "r2:prep", "r2:work", "r3:prep", "r3:work", "r1:work"
        ]
    );
    assert!(pool_places(&steady, "build").await.is_empty());

    // 2) Held (resumeAfter: []) also releases the Pool immediately while another Run is queued.
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "h1:fail" {
            return Err(stead_engine::HostError::new("held boom"));
        }
        Ok(common::printed(&arg))
    });
    let held_folder = load_with(
        "resumeAfter: []",
        r#"
        return await within("deploy", { limit: 1 }, async () => {
            await step("s1", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:s1`])).stdout,
            );
            if (payload === "h1") {
                await sleep("pause-point", "1 minute");
                return await step("fail", { returns: s.string() }, async () =>
                    (await exec("print", ["h1:fail"])).stdout,
                );
            }
            return "h2-ok";
        });
        "#,
    )
    .await;

    let h1 = start_run(&steady, &held_folder, "h1", json!("h1")).await;
    let h2 = start_run(&steady, &held_folder, "h2", json!("h2")).await;
    let mut dh1 = pin!(steady.engine.drive(&h1));
    let mut dh2 = pin!(steady.engine.drive(&h2));
    assert_waits(dh1.as_mut());
    assert_waits(dh2.as_mut());
    assert_eq!(steady.printed(), ["h1:s1"]);

    // h1 wakes, hits fail, transitions to Held, and releases "deploy" so h2 can proceed!
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(dh1.await, Ok(RunState::Held));
    assert_eq!(dh2.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&h2).await.result, Some(json!("h2-ok")));
    assert!(pool_places(&steady, "deploy").await.is_empty());

    // Resuming held h1 re-acquires "deploy" and completes once fixed.
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&h1).await.unwrap();
    assert_eq!(steady.engine.drive(&h1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&h1).await.result, Some(json!("h1:fail")));
    assert!(pool_places(&steady, "deploy").await.is_empty());
}

#[tokio::test]
async fn within_keeps_place_across_restart_and_skips_pool_on_replay_after_finishing() {
    let mut steady = Steady::new();
    let folder = load_with(
        "",
        r#"
        let captured = "";
        const inside = await within("repo", { limit: 1 }, async () => {
            const a = await step("a", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:a`])).stdout,
            );
            captured = `cap:${a}`;
            await sleep("mid", "1 minute");
            return await step("b", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:b`])).stdout,
            );
        });
        const after = await step("after", { returns: s.string() }, async () =>
            (await exec("print", [`${payload}:after:${inside}:${captured}`])).stdout,
        );
        return after;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;

    // r1 enters Pool and sleeps; r2 queues behind r1.
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d1.as_mut());
        assert_waits(d2.as_mut());
    }
    // Restart Steady while r1 holds Pool "repo" and r2 waits!
    steady.restart();
    assert_eq!(pool_places(&steady, "repo").await.len(), 2);
    assert!(pool_places(&steady, "repo").await[0].held);

    // After restart, r2 still cannot steal r1's place; r1 keeps it, finishes "within", then hangs in "after".
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg.starts_with("r1:after") {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    steady.host.advance(Duration::from_mins(1));
    {
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut()); // r1 still holds!
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut()); // r1 finishes within, releases Pool, hangs in "after"!
        // Now r2 acquires Pool "repo" and holds it across its own sleep!
        assert_waits(d2.as_mut());
    }
    assert_eq!(
        pool_places(&steady, "repo").await,
        vec![PoolPlace {
            pool: "repo".to_owned(),
            run: r2.clone(),
            call: "repo".to_owned(),
            held: true,
        }]
    );

    // Restart Steady AGAIN while r1 is in step("after") and r2 holds Pool "repo"!
    // r1 must replay `within`'s body WITHOUT blocking on Pool "repo", restoring both `inside` and `captured`!
    steady.restart();
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&r1).await.result,
        Some(json!("r1:after:r1:b:cap:r1:a"))
    );
    // r2 STILL holds Pool "repo" untouched!
    assert_eq!(
        pool_places(&steady, "repo").await,
        vec![PoolPlace {
            pool: "repo".to_owned(),
            run: r2.clone(),
            call: "repo".to_owned(),
            held: true,
        }]
    );
    // Finish r2.
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(steady.engine.drive(&r2).await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "repo").await.is_empty());
}

#[tokio::test]
async fn within_caught_error_cancel_stop_nesting_and_validation() {
    // Caught error inside `within` releases Pool and does not re-acquire on later replay.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "bad" {
            return Err(stead_engine::HostError::new("inner failed"));
        }
        if arg == "hang" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        "",
        r#"
        let note = "ok";
        try {
            await within("p", { limit: 1 }, async () => {
                if (payload === "r1") {
                    await step("bad", { returns: s.string() }, async () =>
                        (await exec("print", ["bad"])).stdout,
                    );
                } else {
                    await sleep("hold", "5 minutes");
                }
            });
        } catch (err: any) {
            note = `caught:${err.message}`;
        }
        if (payload === "r1") {
            return await step("after", { returns: s.string() }, async () => {
                await exec("print", ["hang"]);
                return note;
            });
        }
        return note;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut()); // r1 caught error, released "p", now hangs in "after".
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut()); // r2 now holds "p"!
    }
    steady.restart();
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&r1).await.result,
        Some(json!("caught:inner failed"))
    );

    // Cancelling a holder releases the Pool for the next waiter, and cancelling a waiter unblocks behind it.
    let steady = Steady::new();
    let folder = load_with(
        "",
        r#"
        return await within("lane", { limit: 1 }, async () => {
            await step("go", { returns: s.string() }, async () =>
                (await exec("print", [payload])).stdout,
            );
            await sleep("hold", "1 hour");
            return payload;
        });
        "#,
    )
    .await;
    let c1 = start_run(&steady, &folder, "c1", json!("c1")).await;
    let c2 = start_run(&steady, &folder, "c2", json!("c2")).await;
    let c3 = start_run(&steady, &folder, "c3", json!("c3")).await;
    let mut dc1 = pin!(steady.engine.drive(&c1));
    let mut dc2 = pin!(steady.engine.drive(&c2));
    let mut dc3 = pin!(steady.engine.drive(&c3));
    assert_waits(dc1.as_mut());
    assert_waits(dc2.as_mut());
    assert_waits(dc3.as_mut());

    // Cancel queued waiter c2 first, then cancel holder c1 -> c3 immediately acquires!
    assert_eq!(
        steady.engine.cancel(&c2, "skip c2").await,
        Ok(RunState::Running)
    );
    assert_eq!(dc2.await, Ok(RunState::Cancelled));
    assert_eq!(
        steady.engine.cancel(&c1, "stop c1").await,
        Ok(RunState::Running)
    );
    assert_eq!(dc1.await, Ok(RunState::Cancelled));
    assert_waits(dc3.as_mut());
    assert_eq!(steady.printed(), ["c1", "c3"]);
    steady.host.advance(Duration::from_hours(1));
    assert_eq!(dc3.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "lane").await.is_empty());

    // stop() inside `within` releases the Pool, and nested `within` releases both.
    let steady = Steady::new();
    let nested = load_with(
        "",
        r#"
        return await within("outer", { limit: 2 }, async () => {
            return await within("inner", { limit: 1 }, async () => {
                if (payload === "stop") {
                    stop("done early");
                }
                return await step("leaf", { returns: s.string() }, () => "ok");
            });
        });
        "#,
    )
    .await;
    let s1 = start_run(&steady, &nested, "s1", json!("stop")).await;
    assert_eq!(steady.engine.drive(&s1).await, Ok(RunState::Stopped));
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());
    let s2 = start_run(&steady, &nested, "s2", json!("go")).await;
    assert_eq!(steady.engine.drive(&s2).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&s2).await.result, Some(json!("ok")));
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());

    // Validation & nesting rules.
    for (body, expected) in [
        (
            r#"await within("p", { limit: 0 }, () => 1);"#,
            "positive integer",
        ),
        (
            r#"await step("s", { returns: s.null() }, async () => { await within("p", { limit: 1 }, () => null); return null; });"#,
            "durable calls don't nest",
        ),
        (
            r#"await within("dup", { limit: 1 }, () => 1); await within("dup", { limit: 1 }, () => 2);"#,
            "already used",
        ),
    ] {
        let steady = Steady::new();
        let f = load_with("", body).await;
        let id = steady.start(&f, json!(null)).await;
        assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
        assert!(
            steady.error(&id).await.contains(expected),
            "expected '{expected}', got '{}'",
            steady.error(&id).await
        );
    }
}

#[tokio::test]
async fn workflow_concurrency_caps_active_runs_and_queues_additional_runs_in_fifo_order() {
    let steady = Steady::new();
    let folder = load_with(
        "concurrency: 2",
        r#"
        await step("enter", { returns: s.string() }, async () =>
            (await exec("print", [`${payload}:enter`])).stdout,
        );
        await sleep("work", "1 minute");
        return await step("exit", { returns: s.string() }, async () =>
            (await exec("print", [`${payload}:exit`])).stdout,
        );
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    let r3 = start_run(&steady, &folder, "r3", json!("r3")).await;
    let r4 = start_run(&steady, &folder, "r4", json!("r4")).await;

    assert_eq!(steady.host.take_woken(), vec![r1.clone(), r2.clone()]);
    assert_eq!(steady.run(&r1).await.state, RunState::Running);
    assert_eq!(steady.run(&r2).await.state, RunState::Running);
    assert_eq!(steady.run(&r3).await.state, RunState::Waiting);
    assert_eq!(steady.run(&r4).await.state, RunState::Waiting);
    assert_eq!(
        concurrency_places(&steady, "example").await,
        vec![
            ConcurrencyPlace {
                workflow: "example".to_owned(),
                run: r1.clone(),
                held: true,
            },
            ConcurrencyPlace {
                workflow: "example".to_owned(),
                run: r2.clone(),
                held: true,
            },
            ConcurrencyPlace {
                workflow: "example".to_owned(),
                run: r3.clone(),
                held: false,
            },
            ConcurrencyPlace {
                workflow: "example".to_owned(),
                run: r4.clone(),
                held: false,
            },
        ]
    );

    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d3 = pin!(steady.engine.drive(&r3));
    let mut d4 = pin!(steady.engine.drive(&r4));

    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    assert_waits(d3.as_mut());
    assert_waits(d4.as_mut());
    assert_eq!(steady.printed(), ["r1:enter", "r2:enter"]);
    assert_eq!(steady.run(&r3).await.started_at, None);
    assert_eq!(steady.run(&r4).await.started_at, None);

    // Finish r1 -> wakes r3; polling r4 first must not jump ahead of r3!
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.host.take_woken(), vec![r3.clone()]);
    assert_waits(d4.as_mut());
    assert_eq!(steady.printed(), ["r1:enter", "r2:enter", "r1:exit"]);
    assert_waits(d3.as_mut());
    assert_eq!(
        steady.printed(),
        ["r1:enter", "r2:enter", "r1:exit", "r3:enter"]
    );
    assert!(steady.run(&r3).await.started_at.is_some());

    // Finish r2 -> wakes r4!
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_waits(d4.as_mut());
    assert_eq!(
        steady.printed(),
        [
            "r1:enter", "r2:enter", "r1:exit", "r3:enter", "r2:exit", "r4:enter"
        ]
    );

    // Finish r3 and r4.
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert_eq!(d4.await, Ok(RunState::Completed));
    assert!(concurrency_places(&steady, "example").await.is_empty());
}

#[tokio::test]
async fn workflow_concurrency_releases_slot_on_held_and_cancel_and_requeues_in_fifo_on_resume() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:work" {
            return Err(stead_engine::HostError::new("r1 broke"));
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        "concurrency: 1, resumeAfter: []",
        r#"
        if (payload === "r2") {
            await step("r2-start", { returns: s.string() }, async () =>
                (await exec("print", ["r2:start"])).stdout,
            );
            await sleep("hold", "5 minutes");
            return "r2-done";
        }
        return await step("work", { returns: s.string() }, async () =>
            (await exec("print", [`${payload}:work`])).stdout,
        );
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    let r3 = start_run(&steady, &folder, "r3", json!("r3")).await;
    let r4 = start_run(&steady, &folder, "r4", json!("r4")).await;

    // r1 fails -> Held -> releases concurrency slot and wakes r2!
    steady.host.take_woken();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert_eq!(steady.host.take_woken(), vec![r2.clone()]);

    // r2 acquires the slot and sleeps; r3 and r4 stay queued.
    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d3 = pin!(steady.engine.drive(&r3));
    let mut d4 = pin!(steady.engine.drive(&r4));
    assert_waits(d2.as_mut());
    assert_waits(d3.as_mut());
    assert_waits(d4.as_mut());
    assert_eq!(steady.printed(), ["r1:work", "r2:start"]);

    // Fix program and resume r1 while r2 holds the slot -> r1 queues behind r3 and r4!
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    let mut d1_resume = pin!(steady.engine.drive(&r1));
    assert_waits(d1_resume.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(
        concurrency_places(&steady, "example").await,
        vec![
            ConcurrencyPlace {
                workflow: "example".to_owned(),
                run: r2.clone(),
                held: true,
            },
            ConcurrencyPlace {
                workflow: "example".to_owned(),
                run: r3.clone(),
                held: false,
            },
            ConcurrencyPlace {
                workflow: "example".to_owned(),
                run: r4.clone(),
                held: false,
            },
            ConcurrencyPlace {
                workflow: "example".to_owned(),
                run: r1.clone(),
                held: false,
            },
        ]
    );

    // Cancel queued r3 (no onEnd) -> leaves the queue and finishes Cancelled without waiting for r2!
    assert_eq!(
        steady.engine.cancel(&r3, "not needed").await,
        Ok(RunState::Running)
    );
    assert_eq!(d3.await, Ok(RunState::Cancelled));
    assert_eq!(steady.printed(), ["r1:work", "r2:start"]);

    // r2 finishes -> r4 acquires ahead of r1 -> r4 finishes -> r1 acquires and completes!
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_waits(d1_resume.as_mut()); // r1 still waits behind r4!
    assert_eq!(d4.await, Ok(RunState::Completed));
    assert_eq!(d1_resume.await, Ok(RunState::Completed));
    assert_eq!(
        steady.printed(),
        ["r1:work", "r2:start", "r4:work", "r1:work"]
    );
    assert!(concurrency_places(&steady, "example").await.is_empty());
}

#[tokio::test]
async fn workflow_concurrency_survives_restart_and_isolates_workflows() {
    let mut steady = Steady::new();
    let folder = load(
        r#"import { workflow, step, sleep, start, exec, s } from "stead";
const worker = workflow("worker", { concurrency: 1 }, async (payload: any) => {
    await step("begin", { returns: s.string() }, async () =>
        (await exec("print", [`w:${payload}`])).stdout,
    );
    await sleep("hold", "1 minute");
    return payload;
});
const other = workflow("other", { concurrency: 1 }, async (payload: any) => {
    return await step("go", { returns: s.string() }, async () =>
        (await exec("print", [`o:${payload}`])).stdout,
    );
});
const dispatcher = workflow("dispatcher", {}, async () => {
    return await step("spawn", { returns: s.array(s.string()) }, async () => {
        const a = await start(worker, "a", { key: "k-a" });
        const b = await start(worker, "b", { key: "k-b" });
        const c = await start(other, "c", { key: "k-c" });
        return [a.runId, b.runId, c.runId];
    });
});
export default [worker, other, dispatcher];
"#,
    )
    .await;

    steady.host.set_workflows(folder);
    let disp = steady
        .engine
        .start(NewRun {
            id: RunId::new("disp-1"),
            workflow: "dispatcher".to_owned(),
            key: None,
            payload: json!(null),
            subject: None,
        })
        .await
        .unwrap();
    steady.host.take_woken();
    assert_eq!(steady.engine.drive(&disp).await, Ok(RunState::Completed));
    let spawned: Vec<String> =
        serde_json::from_value(steady.run(&disp).await.result.unwrap()).unwrap();
    let (wa, wb, oc) = (
        RunId::new(&spawned[0]),
        RunId::new(&spawned[1]),
        RunId::new(&spawned[2]),
    );
    // Only wa (slot 1 of worker) and oc (slot 1 of other) are woken; wb is queued on worker!
    assert_eq!(steady.host.take_woken(), vec![wa.clone(), oc.clone()]);
    assert_eq!(steady.run(&wa).await.state, RunState::Running);
    assert_eq!(steady.run(&wb).await.state, RunState::Waiting);
    assert_eq!(steady.run(&oc).await.state, RunState::Running);

    // Start wa (sleeps inside worker) and run oc to completion (independent workflow!).
    {
        let mut dwa = pin!(steady.engine.drive(&wa));
        assert_waits(dwa.as_mut());
        assert_eq!(steady.engine.drive(&oc).await, Ok(RunState::Completed));
    }
    // Restart Steady while wa holds worker's slot and wb is queued!
    steady.restart();
    {
        let mut dwb = pin!(steady.engine.drive(&wb));
        assert_waits(dwb.as_mut()); // wa still holds!
        steady.host.advance(Duration::from_mins(1));
        assert_eq!(steady.engine.drive(&wa).await, Ok(RunState::Completed));
        assert_waits(dwb.as_mut()); // wb now acquires and sleeps!
        steady.host.advance(Duration::from_mins(1));
        assert_eq!(dwb.await, Ok(RunState::Completed));
    }
    assert_eq!(steady.printed(), ["w:a", "o:c", "w:b"]);
    assert!(concurrency_places(&steady, "worker").await.is_empty());
    assert!(concurrency_places(&steady, "other").await.is_empty());
}

#[tokio::test]
async fn run_metadata_updates_take_effect_immediately_anywhere_and_are_recorded_in_journal() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "hang" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        r#"async onEnd() {
            await title("Ended");
            await tags([]);
        }"#,
        r#"
        await title("Initial title");
        await tags(["implement", "soodoh/stead"]);
        await subject("https://github.com/soodoh/stead/issues/282");
        await within("meta-pool", { limit: 1 }, async () => {
            await title("Inside pool");
            await step("work", { returns: s.null() }, async () => {
                await title("Inside step");
                await tags(["working"]);
                await subject({ threadId: "thread-42" });
                await exec("print", ["hang"]);
                return null;
            });
        });
        return "done";
        "#,
    )
    .await;

    let id = steady.start(&folder, json!(null)).await;
    {
        let mut drive = pin!(steady.engine.drive(&id));
        assert_waits(drive.as_mut());

        // Even while the Step is still hanging, its metadata updates took effect immediately!
        let run = steady.run(&id).await;
        assert_eq!(run.title.as_deref(), Some("Inside step"));
        assert_eq!(run.tags, vec!["working"]);
        assert_eq!(
            run.subject,
            Some(RunSubject::Thread {
                thread_id: "thread-42".to_owned()
            })
        );

        let updates = metadata_updates(&steady, &id).await;
        let changes: Vec<_> = updates.iter().map(|u| (&u.step, &u.change)).collect();
        assert_eq!(
            changes,
            vec![
                (&None, &MetadataChange::Title("Initial title".to_owned())),
                (
                    &None,
                    &MetadataChange::Tags(vec!["implement".to_owned(), "soodoh/stead".to_owned()])
                ),
                (
                    &None,
                    &MetadataChange::Subject(RunSubject::Url(
                        "https://github.com/soodoh/stead/issues/282".to_owned()
                    ))
                ),
                (&None, &MetadataChange::Title("Inside pool".to_owned())),
                (
                    &Some("work".to_owned()),
                    &MetadataChange::Title("Inside step".to_owned())
                ),
                (
                    &Some("work".to_owned()),
                    &MetadataChange::Tags(vec!["working".to_owned()])
                ),
                (
                    &Some("work".to_owned()),
                    &MetadataChange::Subject(RunSubject::Thread {
                        thread_id: "thread-42".to_owned()
                    })
                ),
            ]
        );
    }

    // Now unblock the Step so the body and onEnd finish.
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    let run = steady.run(&id).await;
    assert_eq!(run.title.as_deref(), Some("Ended"));
    assert!(run.tags.is_empty());
    assert_eq!(
        run.subject,
        Some(RunSubject::Thread {
            thread_id: "thread-42".to_owned()
        })
    );
    let updates = metadata_updates(&steady, &id).await;
    assert!(updates.last().unwrap().on_end);
    assert_eq!(updates.last().unwrap().change, MetadataChange::Tags(vec![]));

    // rerun preserves the Run's latest subject (including ThreadRef).
    let again = RunId::new("run-rerun");
    steady.engine.rerun(&id, again.clone()).await.unwrap();
    assert_eq!(
        steady.run(&again).await.subject,
        Some(RunSubject::Thread {
            thread_id: "thread-42".to_owned()
        })
    );
}

#[tokio::test]
async fn run_metadata_replay_keeps_step_updates_and_resume_latest_applies_changed_values() {
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "hang" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        "",
        r#"
        await title("Phase 1");
        await tags(["initial"]);
        await step("s1", { returns: s.null() }, async () => {
            await title("From s1");
            await tags(["from-s1"]);
            return null;
        });
        await step("s2", { returns: s.string() }, async () =>
            (await exec("print", ["hang"])).stdout,
        );
        return "done";
        "#,
    )
    .await;

    let id = steady.start(&folder, json!(null)).await;
    steady.crash_while_waiting(&id);
    assert_eq!(steady.run(&id).await.title.as_deref(), Some("From s1"));
    assert_eq!(steady.run(&id).await.tags, vec!["from-s1"]);
    assert_eq!(metadata_updates(&steady, &id).await.len(), 4);

    // Replay after restart: Phase 1 title/tags must NOT overwrite "From s1" or duplicate records!
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.title.as_deref(), Some("From s1"));
    assert_eq!(steady.run(&id).await.tags, vec!["from-s1"]);
    assert_eq!(metadata_updates(&steady, &id).await.len(), 4);

    // resume_latest with a changed metadata value applies the new value and records it.
    let steady = Steady::new();
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        await title("Old title");
        throw new Error("stop here");
        "#,
    )
    .await;
    let id = steady.start(&v1, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(steady.run(&id).await.title.as_deref(), Some("Old title"));

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        await title("New title");
        return "fixed";
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&id).await.unwrap();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.title.as_deref(), Some("New title"));
    assert_eq!(metadata_updates(&steady, &id).await.len(), 2);
}

#[tokio::test]
async fn run_metadata_validates_inputs_and_refuses_calls_outside_a_run() {
    // Calling metadata helpers at load time (outside a Run) fails to load.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("bad.ts"),
        r#"import { workflow, title } from "stead";
title("too early");
export default workflow("bad", {}, async () => {});
"#,
    )
    .unwrap();
    assert!(stead_engine::load_folder(dir.path()).await.is_err());

    for (body, expected) in [
        (r#"await title("");"#, "non-empty string"),
        (r#"await title(42 as any);"#, "non-empty string"),
        (r#"await tags("nope" as any);"#, "array of strings"),
        (r#"await tags([""]);"#, "non-empty string"),
        (r#"await subject("");"#, "non-empty string"),
        (r#"await subject({} as any);"#, "non-empty string"),
        (r#"await subject({ threadId: "" });"#, "non-empty string"),
        (
            r#"await subject({ threadId: "t-1", extra: true } as any);"#,
            "unknown",
        ),
        (r#"await subject(123 as any);"#, "URL string or a ThreadRef"),
    ] {
        let steady = Steady::new();
        let f = load_with("", body).await;
        let id = steady.start(&f, json!(null)).await;
        assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
        assert!(
            steady.error(&id).await.contains(expected),
            "expected '{expected}', got '{}'",
            steady.error(&id).await
        );
    }
}

#[tokio::test]
async fn sleep_within_concurrency_and_metadata_compose_across_restarts() {
    let mut steady = Steady::new();
    let folder = load_with(
        "concurrency: 1",
        r#"
        await title(`Task ${payload}`);
        await tags(["batch", payload]);
        await subject(`https://github.com/soodoh/stead/issues/${payload}`);
        await sleep("cooldown", "2 minutes");
        return await within("repo:stead", { limit: 1 }, async () => {
            await title(`Working ${payload}`);
            const a = await step("first", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:first`])).stdout,
            );
            await sleep("settle", "1 minute");
            const b = await step("second", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:second`])).stdout,
            );
            return `${a}+${b}`;
        });
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("2")).await;
    assert_eq!(steady.run(&r1).await.state, RunState::Running);
    assert_eq!(steady.run(&r2).await.state, RunState::Waiting);

    // Drive r1 into its first sleep, then crash & restart.
    steady.crash_while_waiting(&r1);
    assert_eq!(steady.run(&r1).await.title.as_deref(), Some("Task 1"));
    assert_eq!(steady.run(&r1).await.tags, vec!["batch", "1"]);
    assert_eq!(
        steady.run(&r1).await.subject,
        Some(RunSubject::Url(
            "https://github.com/soodoh/stead/issues/1".to_owned()
        ))
    );

    // Advance past cooldown -> r1 enters Pool, runs "first", sleeps on "settle"; crash again!
    steady.host.advance(Duration::from_mins(2));
    steady.crash_while_waiting(&r1);
    assert_eq!(steady.run(&r1).await.title.as_deref(), Some("Working 1"));
    assert_eq!(steady.printed(), ["1:first"]);
    assert_eq!(pool_places(&steady, "repo:stead").await.len(), 1);
    assert_eq!(steady.run(&r2).await.started_at, None);

    // Advance past settle -> r1 completes, releases Pool and concurrency slot -> wakes r2!
    steady.host.advance(Duration::from_mins(1));
    steady.host.take_woken();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&r1).await.result,
        Some(json!("1:first+1:second"))
    );
    assert_eq!(steady.host.take_woken(), vec![r2.clone()]);
    assert!(pool_places(&steady, "repo:stead").await.is_empty());

    // Now drive r2 through cooldown and settle to completion!
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());
    steady.host.advance(Duration::from_mins(2));
    assert_waits(d2.as_mut());
    steady.host.advance(Duration::from_mins(1));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&r2).await.result,
        Some(json!("2:first+2:second"))
    );
    assert_eq!(steady.run(&r2).await.title.as_deref(), Some("Working 2"));
    assert!(concurrency_places(&steady, "example").await.is_empty());
}

#[tokio::test]
async fn resumed_on_end_respects_workflow_concurrency_cap() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:cleanup" {
            return Err(stead_engine::HostError::new("cleanup failed"));
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        r#"concurrency: 1, resumeAfter: [], async onEnd(payload: any) {
            await step("cleanup", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:cleanup`])).stdout,
            );
        }"#,
        r#"
        if (payload === "r2") {
            await step("r2-work", { returns: s.string() }, async () =>
                (await exec("print", ["r2:work"])).stdout,
            );
            await sleep("hold", "5 minutes");
        }
        return payload;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;

    // r1's body succeeds, then its onEnd fails -> Held -> releases concurrency slot for r2.
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());
    assert_eq!(steady.printed(), ["r1:cleanup", "r2:work"]);

    // Fix cleanup and resume r1 while r2 holds the concurrency: 1 slot.
    // r1's resumed onEnd MUST wait for r2 instead of running concurrently!
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    let mut d1_resume = pin!(steady.engine.drive(&r1));
    assert_waits(d1_resume.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(steady.printed(), ["r1:cleanup", "r2:work"]);

    // Once r2 completes (body + onEnd), r1 acquires the slot and finishes onEnd!
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(d1_resume.await, Ok(RunState::Completed));
    assert_eq!(
        steady.printed(),
        ["r1:cleanup", "r2:work", "r2:cleanup", "r1:cleanup"]
    );
    assert!(concurrency_places(&steady, "example").await.is_empty());
}

#[tokio::test]
async fn replaying_concurrent_settled_within_preserves_clock_and_metadata_order() {
    let mut steady = Steady::new();
    let folder = load_with(
        "",
        r#"
        if (payload === "blocker") {
            return await within("shared", { limit: 1 }, async () => {
                await sleep("block", "1 minute");
                return "unblocked";
            });
        }
        let observed = "";
        await Promise.all([
            step("first", { returns: s.string() }, async () =>
                (await exec("print", ["first"])).stdout,
            ).then((v) => { observed = v; }),
            within("shared", { limit: 1 }, async () => {
                const now = Date.now();
                await title(`at-${now}-${observed}`);
                return await step("inside", { returns: s.string() }, async () =>
                    (await exec("print", [`${now}:${observed}`])).stdout,
                );
            }),
        ]);
        return await step("after", { returns: s.string() }, async () =>
            (await exec("print", ["after"])).stdout,
        );
        "#,
    )
    .await;

    let blocker = start_run(&steady, &folder, "blocker", json!("blocker")).await;
    let runner = start_run(&steady, &folder, "runner", json!("runner")).await;

    {
        let mut db = pin!(steady.engine.drive(&blocker));
        let mut dr = pin!(steady.engine.drive(&runner));
        // blocker holds "shared" during its 1m sleep.
        assert_waits(db.as_mut());
        // runner finishes step("first") immediately (setting `observed = "first"` and `after = "first"`),
        // while `within("shared")` queues behind blocker!
        assert_waits(dr.as_mut());
        assert_eq!(steady.printed(), ["first"]);

        // Now advance 1m: blocker finishes and releases "shared".
        // Hang runner on step("after") so we can crash & replay!
        steady.host.script_exec(|request| async move {
            let arg = request.args.join(" ");
            if arg == "after" {
                std::future::pending::<()>().await;
            }
            Ok(common::printed(&arg))
        });
        steady.host.advance(Duration::from_mins(1));
        assert_eq!(db.await, Ok(RunState::Completed));
        assert_waits(dr.as_mut());
    }
    let title_before = steady.run(&runner).await.title.clone();
    let expected_now = steady.host.now();
    assert_eq!(
        title_before.as_deref(),
        Some(format!("at-{expected_now}-first").as_str())
    );
    assert_eq!(metadata_updates(&steady, &runner).await.len(), 1);

    // Advance the clock and restart Steady: replay must settle "first" BEFORE starting "shared",
    // hitting the exact journaled Date.now() and metadata record (no live clock, no duplicate update)!
    steady.host.advance(Duration::from_mins(5));
    steady.restart();
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&runner).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&runner).await.title, title_before);
    assert_eq!(metadata_updates(&steady, &runner).await.len(), 1);
}

#[tokio::test]
async fn resume_latest_adding_step_inside_settled_within_reacquires_pool() {
    let steady = Steady::new();
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder") {
            return await within("repo", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "held";
            });
        }
        await within("repo", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["a"])).stdout,
            );
        });
        throw new Error("boom after within");
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert_eq!(steady.printed(), ["a"]);
    assert!(pool_places(&steady, "repo").await.is_empty());

    // Now holder takes Pool "repo" and holds it across its sleep.
    let holder = start_run(&steady, &v1, "holder", json!("holder")).await;
    let mut dh = pin!(steady.engine.drive(&holder));
    assert_waits(dh.as_mut());

    // Upgrade r1 via resume_latest to a v2 that adds a new Step "b" INSIDE the settled `within("repo")`.
    let v2 = load_with(
        "resumeAfter: []",
        r#"
        await within("repo", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["a"])).stdout,
            );
            await step("b", { returns: s.string() }, async () =>
                (await exec("print", ["b"])).stdout,
            );
        });
        return "fixed";
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();

    // r1 replays "a" from journal, then MUST wait for Pool "repo" before executing new step "b"!
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(steady.printed(), ["a"]);

    // Once holder releases Pool "repo", r1 acquires it, runs "b", and releases it!
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(dh.await, Ok(RunState::Completed));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["a", "b"]);
    assert!(pool_places(&steady, "repo").await.is_empty());
}

#[tokio::test]
async fn upgrading_a_concurrency_waiting_run_to_uncapped_version_runs_as_running() {
    let steady = Steady::new();
    let v1 = load_with(
        "concurrency: 1",
        r#"
        await sleep("hold", "5 minutes");
        return "v1";
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    assert_eq!(steady.run(&r2).await.state, RunState::Waiting);

    // Upgrade r2 to v2 with NO concurrency cap, whose Step hangs so we can inspect r2.state!
    let v2 = load_with(
        "",
        r#"
        return await step("v2-step", { returns: s.string() }, async () =>
            (await exec("print", ["v2"])).stdout,
        );
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.upgrade(&r2).await.unwrap();
    steady.host.script_exec(|request| async move {
        if request.args == ["v2"] {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&request.args.join(" ")))
    });

    // Finish r1 so r2 wakes -> r2 reloads onto v2, releases unused concurrency, and executes as Running!
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_waits(d2.as_mut());
    assert_eq!(steady.run(&r2).await.state, RunState::Running);
    assert_eq!(steady.printed(), ["v2"]);
}

#[tokio::test]
async fn replaying_unsettled_held_within_beside_settled_sibling_keeps_entry_order() {
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        "",
        r#"
        let seen = "";
        await Promise.all([
            within("repo", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["slow"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return seen;
        "#,
    )
    .await;

    let id = steady.start(&folder, json!(null)).await;
    let t0 = steady.host.now();
    steady.crash_while_waiting(&id);
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);
    assert_eq!(steady.printed(), ["fast", "slow"]);

    // Advance the clock and replay: held `within("repo")` must re-enter at entered_order 0
    // BEFORE `step("fast")` settles at order 1, keeping the journaled clock and title intact.
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);
    assert!(pool_places(&steady, "repo").await.is_empty());
}

#[tokio::test]
async fn resume_latest_adding_step_inside_settled_within_keeps_entered_order_on_restart() {
    let mut steady = Steady::new();
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        await Promise.all([
            within("repo", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["a"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        throw new Error("boom after");
        "#,
    )
    .await;

    let id = steady.start(&v1, json!(null)).await;
    let t0 = steady.host.now();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);

    // Upgrade via resume_latest to add step("b") inside the settled `within("repo")`,
    // and crash while "b" is executing so "repo" is re-acquired and unsettled on restart.
    let v2 = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        await Promise.all([
            within("repo", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["a"])).stdout,
                );
                await step("b", { returns: s.string() }, async () =>
                    (await exec("print", ["b"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return "fixed";
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.host.script_exec(|request| async move {
        if request.args == ["b"] {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&request.args.join(" ")))
    });
    steady.engine.resume_latest(&id).await.unwrap();
    steady.crash_while_waiting(&id);
    assert_eq!(steady.call(&id, "repo").await.entered_order, Some(0));

    // Advance clock and finish "b": replay must still enter "repo" before settling "fast".
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);
}

#[tokio::test]
async fn pool_ending_while_reacquiring_pool_completes_without_deadlock() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "s1" {
            return Ok(common::printed("s1-late"));
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder") {
            return await within("repo", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "held";
            });
        }
        let release!: () => void;
        const gate = new Promise<void>((resolve) => {
            release = resolve;
        });
        await within("repo", { limit: 1 }, async () => {
            await Promise.race([
                step("s1", { returns: s.string() }, async () => {
                    const out = (await exec("print", ["s1"])).stdout;
                    if (out === "s1-late") {
                        gate.then(() => {
                            throw new Error("late from s1");
                        });
                    }
                    return out;
                }),
                step("s2", { returns: s.string() }, async () =>
                    (await exec("print", ["s2"])).stdout,
                ),
            ]);
        });
        release();
        await null;
        return "done";
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    let repo_order = steady.call(&r1, "repo").await.settled.unwrap().order;
    let s2_order = steady.call(&r1, "s2").await.settled.unwrap().order;
    assert!(repo_order < s2_order);
    assert!(pool_places(&steady, "repo").await.is_empty());

    // Another Run holds Pool "repo" when r1 resumes.
    let holder = start_run(&steady, &folder, "holder", json!("holder")).await;
    let mut dh = pin!(steady.engine.drive(&holder));
    assert_waits(dh.as_mut());

    // Fix s1 so it won't throw late, then resume r1 while holder holds "repo":
    // s1 triggers reacquire of "repo", s2 (settled after repo on Drive 1) replays and resolves
    // Promise.race -> PoolEnded arrives while "repo" is still waiting, so r1 releases its queued
    // reacquisition and settles "repo" after s2 without waiting for holder or deadlocking.
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert!(steady.call(&r1, "repo").await.settled.unwrap().order > s2_order);
    assert_eq!(steady.run(&r1).await.result, Some(json!("done")));
    assert_eq!(steady.printed(), ["s1", "s2", "s1"]);
    assert_eq!(
        pool_places(&steady, "repo").await,
        vec![PoolPlace {
            pool: "repo".to_owned(),
            run: holder.clone(),
            call: "repo".to_owned(),
            held: true,
        }]
    );

    // Holder still holds "repo" cleanly and completes when its sleep elapses.
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(dh.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "repo").await.is_empty());
}

#[tokio::test]
async fn late_rejection_from_step_inside_within_converges_to_held() {
    let steady = Steady::new();
    let folder = load_with(
        r#"resumeAfter: ["1 minute", "1 minute"]"#,
        r#"
        let release!: () => void;
        const gate = new Promise<void>((resolve) => {
            release = resolve;
        });
        await within("p", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () => {
                gate.then(() => {
                    throw new Error("late inside within");
                });
                return (await exec("print", ["a"])).stdout;
            });
        });
        release();
        await null;
        "#,
    )
    .await;

    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.run(&id).await.resumes, 1);

    steady.host.advance(Duration::from_mins(1));
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Paused));
    assert_eq!(steady.run(&id).await.resumes, 2);

    steady.host.advance(Duration::from_mins(1));
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(steady.run(&id).await.resumes, 2);
    assert_eq!(steady.printed(), ["a", "a", "a"]);
    assert!(pool_places(&steady, "p").await.is_empty());
}

#[tokio::test]
async fn upgrading_a_run_waiting_on_a_pool_upgrades_before_entering_fn() {
    let steady = Steady::new();
    let v1 = load_with(
        "",
        r#"
        if (payload === "r0") {
            return await within("repo", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "r0-done";
            });
        }
        return await within("repo", { limit: 1 }, async () => {
            return await step("v1-inside", { returns: s.string() }, async () =>
                (await exec("print", ["v1-inside"])).stdout,
            );
        });
        "#,
    )
    .await;

    let r0 = start_run(&steady, &v1, "r0", json!("r0")).await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let mut d0 = pin!(steady.engine.drive(&r0));
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d0.as_mut());
    assert_waits(d1.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);

    // Schedule upgrade on r1 while r1 is queued in "repo".
    let v2 = load_with(
        "",
        r#"
        return await step("v2-work", { returns: s.string() }, async () =>
            (await exec("print", ["v2-work"])).stdout,
        );
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.upgrade(&r1).await.unwrap();

    // When r0 finishes and frees "repo", r1 must upgrade to v2 instead of running v1's fn.
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d0.await, Ok(RunState::Completed));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("v2-work")));
    assert_eq!(steady.printed(), ["v2-work"]);
    assert!(pool_places(&steady, "repo").await.is_empty());
}

#[tokio::test]
async fn upgrading_a_run_cleans_up_dropped_pool_places_and_call_timers() {
    // 1) Dropping a queued unheld `within` on upgrade unblocks waiters behind it (no HOL deadlock).
    let steady = Steady::new();
    let gate_a = ExecGate::default();
    let wait_a = gate_a.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "a-hang" {
                wait_a.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let v1 = load_with(
        "",
        r#"
        if (payload === "r0") {
            return await within("repo", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "r0-done";
            });
        }
        if (payload === "r2") {
            return await within("repo", { limit: 1 }, async () =>
                await step("r2-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r2-work"])).stdout,
                ),
            );
        }
        await Promise.all([
            within("repo", { limit: 1 }, async () =>
                await step("v1-in-pool", { returns: s.string() }, async () =>
                    (await exec("print", ["v1-in-pool"])).stdout,
                ),
            ),
            (async () => {
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["a-hang"])).stdout,
                );
                await step("b", { returns: s.string() }, async () =>
                    (await exec("print", ["b"])).stdout,
                );
            })(),
        ]);
        return "v1";
        "#,
    )
    .await;

    let r0 = start_run(&steady, &v1, "r0", json!("r0")).await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let mut d0 = pin!(steady.engine.drive(&r0));
    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d0.as_mut());
    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    assert_eq!(pool_places(&steady, "repo").await.len(), 3);

    // Upgrade r1 to v2 which drops `within("repo")` and sleeps 1 hour after step("a").
    let v2 = load_with(
        "",
        r#"
        await step("a", { returns: s.string() }, async () =>
            (await exec("print", ["a-hang"])).stdout,
        );
        await sleep("v2-nap", "1 hour");
        return "v2";
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.upgrade(&r1).await.unwrap();

    // Unblock r1's step("a") -> r1 hits step("b"), reloads in-place onto v2, and releases "repo"!
    gate_a.open();
    assert_waits(d1.as_mut());
    // r1 is now on v2 sleeping 1 hour, and its queued "repo" place is gone!
    assert_eq!(
        pool_places(&steady, "repo").await,
        vec![
            PoolPlace {
                pool: "repo".to_owned(),
                run: r0.clone(),
                call: "repo".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "repo".to_owned(),
                run: r2.clone(),
                call: "repo".to_owned(),
                held: false,
            },
        ]
    );
    // When r0 finishes, r2 acquires "repo" immediately without waiting for r1's 1-hour sleep!
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d0.await, Ok(RunState::Completed));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r2).await.result, Some(json!("r2-work")));
    assert!(pool_places(&steady, "repo").await.is_empty());

    // Finish r1.
    steady.host.advance(Duration::from_mins(55));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("v2")));

    // 2) Dropping a held Pool and a concurrent sleep on upgrade releases the held Pool, clears the
    // dropped sleep's timer, and preserves a kept sleep's due_at.
    let steady = Steady::new();
    let gate = ExecGate::default();
    let wait_gate = gate.clone();
    steady.host.script_exec(move |request| {
        let wait_gate = wait_gate.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "gate" {
                wait_gate.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let v1 = load_with(
        "",
        r#"
        if (payload === "r2") {
            return await within("held-pool", { limit: 1 }, async () =>
                await step("r2-go", { returns: s.string() }, async () =>
                    (await exec("print", ["r2-go"])).stdout,
                ),
            );
        }
        await Promise.all([
            within("held-pool", { limit: 1 }, async () => {
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["gate"])).stdout,
                );
                await step("b", { returns: s.string() }, async () =>
                    (await exec("print", ["b"])).stdout,
                );
            }),
            sleep("dropped-sleep", "1 hour"),
            sleep("kept-sleep", "10 minutes"),
        ]);
        return "v1";
        "#,
    )
    .await;

    let started = steady.host.now();
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    assert!(
        call_timer_due(&steady, &r1, "dropped-sleep")
            .await
            .is_some()
    );
    assert_eq!(
        call_timer_due(&steady, &r1, "kept-sleep").await,
        Some(started + 10 * 60_000)
    );

    // Upgrade r1 to v2 which drops `within("held-pool")` and `sleep("dropped-sleep")`, keeping
    // `step("a")` and `sleep("kept-sleep")`.
    steady.host.advance(Duration::from_mins(3));
    let v2 = load_with(
        "",
        r#"
        await step("a", { returns: s.string() }, async () =>
            (await exec("print", ["gate"])).stdout,
        );
        await sleep("kept-sleep", "10 minutes");
        return "v2";
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.upgrade(&r1).await.unwrap();

    // Unblock step("a") -> r1 hits step("b"), reloads onto v2, releases "held-pool" (unblocking r2),
    // clears "dropped-sleep", and keeps "kept-sleep" due at started + 10m!
    gate.open();
    assert_waits(d1.as_mut());
    assert_eq!(call_timer_due(&steady, &r1, "dropped-sleep").await, None);
    assert_eq!(
        call_timer_due(&steady, &r1, "kept-sleep").await,
        Some(started + 10 * 60_000)
    );
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r2).await.result, Some(json!("r2-go")));
    assert!(pool_places(&steady, "held-pool").await.is_empty());

    // Advance the remaining 7 minutes -> r1 finishes on v2!
    steady.host.advance(Duration::from_mins(7));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("v2")));
}

#[tokio::test]
async fn wrapped_step_error_inside_within_retries_inner_step_on_first_resume() {
    // 1) Wrapping a Step failure inside `within` without `{ cause }` retries the Step on first resume.
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        if request.args == ["work"] {
            return Err(stead_engine::HostError::new("outage"));
        }
        Ok(common::printed(&request.args.join(" ")))
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        return await within("repo", { limit: 1 }, async () => {
            try {
                return await step("work", { returns: s.string() }, async () =>
                    (await exec("print", ["work"])).stdout,
                );
            } catch (e: any) {
                throw new Error(`work failed: ${e.message}`);
            }
        });
        "#,
    )
    .await;

    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(steady.printed(), ["work"]);

    // Fix the outage and resume: "work" MUST retry on the very first resume!
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&id).await.unwrap();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("work")));
    assert_eq!(steady.printed(), ["work", "work"]);
    assert!(pool_places(&steady, "repo").await.is_empty());

    // 2) An attributed Step failure propagating out of `within` still leaves an earlier caught Step unretried.
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "caught" || arg == "work" {
            return Err(stead_engine::HostError::new(format!("{arg} broke")));
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        try {
            await step("caught", { returns: s.string() }, async () =>
                (await exec("print", ["caught"])).stdout,
            );
        } catch {}
        return await within("repo", { limit: 1 }, async () =>
            await step("work", { returns: s.string() }, async () =>
                (await exec("print", ["work"])).stdout,
            ),
        );
        "#,
    )
    .await;

    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(steady.printed(), ["caught", "work"]);

    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&id).await.unwrap();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["caught", "work", "work"]);
}

#[tokio::test]
async fn metadata_replay_applies_subsequent_updates_after_divergence_or_step_retry() {
    // 1) resume_latest changes ordinal 0 then repeats ordinal 1's old value -> ordinal 1 MUST still apply!
    let steady = Steady::new();
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        await title("First");
        await title("Second");
        throw new Error("boom");
        "#,
    )
    .await;
    let id = steady.start(&v1, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(steady.run(&id).await.title.as_deref(), Some("Second"));

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        await title("Changed");
        await title("Second");
        return "done";
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&id).await.unwrap();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.title.as_deref(), Some("Second"));

    // 2) Retrying a failed Step ignores recorded metadata updates keyed after that retried Step.
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "work" || arg == "cleanup" {
            return Err(stead_engine::HostError::new(format!("{arg} failed")));
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        try {
            await step("work", { returns: s.string() }, async () =>
                (await exec("print", ["work"])).stdout,
            );
        } catch (err) {
            await title("Done");
            try {
                await step("cleanup", { returns: s.null() }, async () => {
                    await title("Cleanup failed");
                    await exec("print", ["cleanup"]);
                    return null;
                });
            } catch {}
            throw err;
        }
        await title("Done");
        return "ok";
        "#,
    )
    .await;

    let id = steady.start(&folder, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some("Cleanup failed")
    );

    // Fix "work" and resume: happy path's `title("Done")` (after "work", ordinal 0) must apply!
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&id).await.unwrap();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.title.as_deref(), Some("Done"));
}

#[tokio::test]
async fn in_flight_step_can_update_metadata_and_store_after_stop() {
    let steady = Steady::new();
    let gate = ExecGate::default();
    let wait_gate = gate.clone();
    steady.host.script_exec(move |request| {
        let wait_gate = wait_gate.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "slow" {
                wait_gate.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load(
        r#"import { workflow, step, title, store, exec, stop, s } from "stead";
const item = store.entry("items/k", s.string());
export default workflow("example", {}, async () => {
    void step("beside", { returns: s.string() }, async () => {
        await exec("print", ["slow"]);
        await title("beside done");
        await item.set("saved");
        return "finished";
    });
    await step("trigger", { returns: s.null() }, () => null);
    stop("enough");
});
"#,
    )
    .await;

    let id = steady.start(&folder, json!(null)).await;
    let mut drive = pin!(steady.engine.drive(&id));
    assert_waits(drive.as_mut());

    // Release "beside"'s exec after body already called stop("enough").
    gate.open();
    assert_eq!(drive.await, Ok(RunState::Stopped));
    assert_eq!(steady.run(&id).await.title.as_deref(), Some("beside done"));
    assert_eq!(
        steady.call(&id, "beside").await.settled.unwrap().outcome,
        CallOutcome::Done {
            value: Some(json!("finished"))
        }
    );
    let stored = steady
        .host
        .transact(|tx| tx.store_entry("items/k"))
        .await
        .unwrap();
    assert_eq!(stored.map(|e| e.value), Some(json!("saved")));
}

#[tokio::test]
async fn concurrency_acquisition_wakes_queued_run_with_higher_version_cap() {
    let steady = Steady::new();
    let v1 = load_with(
        "concurrency: 1",
        r#"
        await step("enter", { returns: s.string() }, async () =>
            (await exec("print", [`${payload}:v1`])).stdout,
        );
        await sleep("hold", "5 minutes");
        return `${payload}:v1`;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    assert_eq!(steady.printed(), ["r1:v1"]);

    // Reload workflow to v2 with concurrency: 2 and start r3 (queues behind r2 in FIFO order).
    let v2 = load_with(
        "concurrency: 2",
        r#"
        await step("enter", { returns: s.string() }, async () =>
            (await exec("print", [`${payload}:v2`])).stdout,
        );
        await sleep("hold", "5 minutes");
        return `${payload}:v2`;
        "#,
    )
    .await;
    let r3 = start_run(&steady, &v2, "r3", json!("r3")).await;
    let mut d3 = pin!(steady.engine.drive(&r3));
    assert_waits(d3.as_mut());
    assert_eq!(steady.run(&r3).await.state, RunState::Waiting);

    // Finish r1 -> wakes r2 -> r2 (v1, limit 1) acquires slot 1 and MUST wake r3 (v2, limit 2)!
    steady.host.take_woken();
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.host.take_woken(), vec![r2.clone()]);

    assert_waits(d2.as_mut());
    assert_eq!(steady.host.take_woken(), vec![r3.clone()]);

    // r3 acquires slot 2 concurrently while r2 still holds slot 1!
    assert_waits(d3.as_mut());
    assert_eq!(steady.printed(), ["r1:v1", "r2:v1", "r3:v2"]);

    // Finish both r2 and r3.
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert!(concurrency_places(&steady, "example").await.is_empty());
}

#[tokio::test]
async fn detached_step_inside_already_ended_within_retries_without_deadlock() {
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        if request.args == ["late"] {
            return Err(stead_engine::HostError::new("late boom"));
        }
        Ok(common::printed(&request.args.join(" ")))
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder") {
            return await within("repo", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "held";
            });
        }
        return await within("repo", { limit: 1 }, async () => {
            void step("late", { returns: s.string() }, async () =>
                (await exec("print", ["late"])).stdout,
            );
            return "immediate";
        });
        "#,
    )
    .await;

    let id = start_run(&steady, &folder, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert!(steady.call(&id, "repo").await.settled.is_some());
    assert!(pool_places(&steady, "repo").await.is_empty());

    // Another Run holds "repo" while r1 resumes: because "repo" already ended before "late" ran,
    // "late" must retry cleanly without reacquiring "repo" or deadlocking.
    let holder = start_run(&steady, &folder, "holder", json!("holder")).await;
    let mut dh = pin!(steady.engine.drive(&holder));
    assert_waits(dh.as_mut());

    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&id).await.unwrap();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&id).await.result, Some(json!("immediate")));
    assert_eq!(steady.printed(), ["late", "late"]);

    steady.host.advance(Duration::from_mins(5));
    assert_eq!(dh.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "repo").await.is_empty());
}

#[tokio::test]
async fn dropped_held_pool_is_released_even_after_crash_between_upgrade_and_replay() {
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "b" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let v1 = load_with(
        "",
        r#"
        if (payload === "r2") {
            return await within("held-pool", { limit: 1 }, async () =>
                await step("r2-go", { returns: s.string() }, async () =>
                    (await exec("print", ["r2-go"])).stdout,
                ),
            );
        }
        await within("held-pool", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["a"])).stdout,
            );
            await step("b", { returns: s.string() }, async () =>
                (await exec("print", ["b"])).stdout,
            );
        });
        return "v1";
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d1.as_mut());
        assert_waits(d2.as_mut());
    }
    steady.restart();
    assert_eq!(pool_places(&steady, "held-pool").await.len(), 2);
    assert!(pool_places(&steady, "held-pool").await[0].held);

    // Simulate a crash right after Loaded::begin switched run.version to v2 (dropping "held-pool")
    // and cleared upgrade_to, before release_dropped_held_pools() committed.
    let v2 = load_with(
        "",
        r#"
        await step("a", { returns: s.string() }, async () =>
            (await exec("print", ["a"])).stdout,
        );
        await sleep("v2-nap", "1 hour");
        return "v2";
        "#,
    )
    .await;
    steady.repin(&r1, &v2).await;

    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    let mut d1 = pin!(steady.engine.drive(&r1));
    let d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d1.as_mut());
    // r1 released "held-pool" even though this drive did not perform the version switch itself!
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r2).await.result, Some(json!("r2-go")));
    assert!(pool_places(&steady, "held-pool").await.is_empty());

    steady.host.advance(Duration::from_hours(1));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("v2")));
}

#[tokio::test]
async fn upgrading_uncapped_pool_holder_to_concurrency_capped_version_avoids_abba_deadlock() {
    let steady = Steady::new();
    let gate_r1_a = ExecGate::default();
    let wait_r1_a = gate_r1_a.clone();
    steady.host.script_exec(move |request| {
        let wait_r1_a = wait_r1_a.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:a" {
                wait_r1_a.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let body = r#"
        return await within("repo", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:a`])).stdout,
            );
            return await step("b", { returns: s.string() }, async () =>
                (await exec("print", [`${payload}:b`])).stdout,
            );
        });
    "#;
    let v1 = load_with("", body).await;
    let v2 = load_with("concurrency: 1", body).await;

    // r1 (v1, uncapped) acquires Pool "repo" and pauses inside step("a").
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    assert_eq!(
        pool_places(&steady, "repo").await,
        vec![PoolPlace {
            pool: "repo".to_owned(),
            run: r1.clone(),
            call: "repo".to_owned(),
            held: true,
        }]
    );

    // Reload to v2 (concurrency: 1); r0 acquires concurrency: 1 and queues on Pool "repo".
    let r0 = start_run(&steady, &v2, "r0", json!("r0")).await;
    let mut d0 = pin!(steady.engine.drive(&r0));
    assert_waits(d0.as_mut());
    assert_eq!(steady.run(&r0).await.state, RunState::Waiting);

    // Upgrade r1 to v2 and finish r1's step("a") -> r1 reloads onto v2, queues for concurrency: 1,
    // releases Pool "repo" to break the AB-BA cycle, and wakes r0!
    steady.engine.upgrade(&r1).await.unwrap();
    gate_r1_a.open();
    assert_waits(d1.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);

    assert_eq!(d0.await, Ok(RunState::Completed));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r0).await.result, Some(json!("r0:b")));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:b")));
    assert_eq!(steady.printed(), ["r1:a", "r0:a", "r0:b", "r1:b"]);
    assert!(pool_places(&steady, "repo").await.is_empty());
    assert!(concurrency_places(&steady, "example").await.is_empty());
}

#[tokio::test]
async fn upgrading_concurrency_capped_waiting_on_end_to_direct_host_call_runs_as_running() {
    // 1) Normal upgrade from Waiting onEnd to a direct exec() in onEnd sets RunState::Running.
    let steady = Steady::new();
    let gate = ExecGate::default();
    let wait_gate = gate.clone();
    steady.host.script_exec(move |request| {
        let wait_gate = wait_gate.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "direct-cleanup" {
                wait_gate.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let v1 = load_with(
        r#"concurrency: 2, async onEnd(payload: any) {
            if (payload === "r1") {
                await within("cleanup", { limit: 1 }, async () => {
                    await exec("print", ["v1-cleanup"]);
                });
            }
        }"#,
        r#"
        if (payload === "r0") {
            await within("cleanup", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
            });
        }
        return payload;
        "#,
    )
    .await;

    let r0 = start_run(&steady, &v1, "r0", json!("r0")).await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let mut d0 = pin!(steady.engine.drive(&r0));
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d0.as_mut());
    assert_waits(d1.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert!(steady.run(&r1).await.started_at.is_some());

    let v2 = load_with(
        r#"concurrency: 2, async onEnd(payload: any) {
            if (payload === "r1") {
                await exec("print", ["direct-cleanup"]);
            }
        }"#,
        r#"return payload;"#,
    )
    .await;
    steady.host.set_workflows(v2.clone());
    steady.engine.upgrade(&r1).await.unwrap();

    // r0 finishes and releases "cleanup" -> r1 upgrades to v2 and runs direct exec() in onEnd.
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d0.await, Ok(RunState::Completed));
    assert_waits(d1.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Running);

    gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["direct-cleanup"]);
    assert!(pool_places(&steady, "cleanup").await.is_empty());
    assert!(concurrency_places(&steady, "example").await.is_empty());

    // 2) Even after a crash between upgrade commit and onEnd execution (upgraded == false),
    // Drive::call_host transitions RunState::Waiting to RunState::Running before executing exec().
    let mut steady = Steady::new();
    let gate = ExecGate::default();
    let wait_gate = gate.clone();
    steady.host.script_exec(move |request| {
        let wait_gate = wait_gate.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "direct-cleanup" {
                wait_gate.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let r0 = start_run(&steady, &v1, "r0", json!("r0")).await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    {
        let mut d0 = pin!(steady.engine.drive(&r0));
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d0.as_mut());
        assert_waits(d1.as_mut());
    }
    steady.restart();
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    steady.repin(&r1, &v2).await;

    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Running);
    gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.printed(), ["direct-cleanup"]);
}

#[tokio::test]
async fn retried_failed_pool_beside_settled_sibling_preserves_replay_order_on_restart() {
    let body = r#"
        if (payload === "holder") {
            return await within("repo", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "held";
            });
        }
        let seen = "";
        await Promise.all([
            within("repo", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["slow"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return seen;
    "#;

    // 1) Pool is free on resume: preserves entered_order 0 across crash-restart in Drive 3.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            return Err(stead_engine::HostError::new("slow failed"));
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with("resumeAfter: []", body).await;

    let id = start_run(&steady, &folder, "r1", json!("r1")).await;
    let t0 = steady.host.now();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);

    // Advance clock, resume while "slow" hangs, and crash during Drive 2.
    steady.host.advance(Duration::from_mins(5));
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    steady.engine.resume(&id).await.unwrap();
    steady.crash_while_waiting(&id);
    assert_eq!(steady.call(&id, "repo").await.entered_order, Some(0));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);

    // Advance clock again and finish in Drive 3: must replay "repo" before "fast", keeping t0 and
    // zero duplicate metadata updates.
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);

    // 2) Pool is busy on resume: forced to wait after "fast" settles, so entered_order is cleared
    // while waiting and stamped after "fast" upon acquisition, matching replay after crash.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            return Err(stead_engine::HostError::new("slow failed"));
        }
        Ok(common::printed(&arg))
    });
    let id = start_run(&steady, &folder, "r1", json!("r1")).await;
    let t0 = steady.host.now();
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);

    let holder = start_run(&steady, &folder, "holder", json!("holder")).await;
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let t2;
    {
        let mut dh = pin!(steady.engine.drive(&holder));
        assert_waits(dh.as_mut());

        steady.engine.resume(&id).await.unwrap();
        let mut d1 = pin!(steady.engine.drive(&id));
        assert_waits(d1.as_mut());
        assert_eq!(steady.call(&id, "repo").await.entered_order, None);

        // Holder releases "repo" at t2: r1 acquires after "fast" already settled, runs fn with
        // seen == "fast", and hangs in "slow".
        steady.host.advance(Duration::from_mins(5));
        t2 = steady.host.now();
        assert_eq!(dh.await, Ok(RunState::Completed));
        assert_waits(d1.as_mut());
    }
    steady.restart();
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t2}:fast").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 2);
    assert!(
        steady.call(&id, "repo").await.entered_order.unwrap()
            > steady.call(&id, "fast").await.settled.unwrap().order
    );

    // Advance clock again and finish in Drive 3: must settle "fast" before entering "repo",
    // hitting the exact journaled t2 clock read and title with no duplicate update.
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t2}:fast").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 2);
    assert!(pool_places(&steady, "repo").await.is_empty());
}

#[tokio::test]
async fn crash_while_reacquiring_pool_is_waiting_preserves_replay_order_and_fifo() {
    let mut steady = Steady::new();
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder") {
            return await within("repo", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "held";
            });
        }
        if (payload === "r3") {
            return await within("repo", { limit: 1 }, async () =>
                await step("r3-step", { returns: s.string() }, async () =>
                    (await exec("print", ["r3"])).stdout,
                ),
            );
        }
        let seen = "";
        await Promise.all([
            within("repo", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["a"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        throw new Error("boom after");
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let t0 = steady.host.now();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    // Upgrade r1 via resume_latest to add step("b") inside settled within("repo"), while holder
    // holds "repo" and r3 queues behind r1.
    let v2 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder") {
            return await within("repo", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "held";
            });
        }
        if (payload === "r3") {
            return await within("repo", { limit: 1 }, async () =>
                await step("r3-step", { returns: s.string() }, async () =>
                    (await exec("print", ["r3"])).stdout,
                ),
            );
        }
        let seen = "";
        await Promise.all([
            within("repo", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["a"])).stdout,
                );
                await step("b", { returns: s.string() }, async () =>
                    (await exec("print", ["b"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return seen;
        "#,
    )
    .await;
    let holder = start_run(&steady, &v2, "holder", json!("holder")).await;
    let r3 = start_run(&steady, &v2, "r3", json!("r3")).await;
    steady.engine.resume_latest(&r1).await.unwrap();

    {
        let mut dh = pin!(steady.engine.drive(&holder));
        let mut d1 = pin!(steady.engine.drive(&r1));
        let mut d3 = pin!(steady.engine.drive(&r3));
        assert_waits(dh.as_mut());
        assert_waits(d1.as_mut());
        assert_waits(d3.as_mut());
    }
    // Crash & restart while holder STILL holds "repo" and r1 is queued ahead of r3!
    steady.restart();
    assert!(steady.call(&r1, "repo").await.settled.is_some());
    assert_eq!(steady.call(&r1, "repo").await.entered_order, Some(0));
    assert_eq!(
        pool_places(&steady, "repo").await,
        vec![
            PoolPlace {
                pool: "repo".to_owned(),
                run: holder.clone(),
                call: "repo".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "repo".to_owned(),
                run: r1.clone(),
                call: "repo".to_owned(),
                held: false,
            },
            PoolPlace {
                pool: "repo".to_owned(),
                run: r3.clone(),
                call: "repo".to_owned(),
                held: false,
            },
        ]
    );

    // Advance 2m (holder still holds) and restart drives for r1 and r3: r1 replays via
    // PoolReplayStart BEFORE "fast", keeping t0 and FIFO position ahead of r3.
    steady.host.advance(Duration::from_mins(2));
    let mut dh = pin!(steady.engine.drive(&holder));
    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d3 = pin!(steady.engine.drive(&r3));
    assert_waits(dh.as_mut());
    assert_waits(d1.as_mut());
    assert_waits(d3.as_mut());

    // Advance remaining 3m: holder releases -> r1 acquires ahead of r3, runs "b", then r3 runs.
    steady.host.advance(Duration::from_mins(3));
    assert_eq!(dh.await, Ok(RunState::Completed));
    // Polling r3 before r1 must not let r3 jump ahead of r1's preserved FIFO place!
    assert_waits(d3.as_mut());
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert_eq!(steady.printed(), ["fast", "a", "b", "r3"]);
    assert!(pool_places(&steady, "repo").await.is_empty());
}

#[tokio::test]
async fn restarting_on_end_with_direct_host_call_before_held_within_preserves_pool_fifo_and_order()
{
    // 1) Normal restart (no upgrade) with direct store + exec host calls before a held `within`
    // beside a settled sibling preserves the held Pool place, FIFO order ahead of r2, and
    // entered_order.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:s" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let v1 = load(
        r#"import { workflow, step, within, title, store, exec, s } from "stead";
const marker = store.entry("cleanup/marker", s.string());
export default workflow("example", {
    async onEnd(payload: any) {
        if (payload === "r2") {
            await within("cleanup", { limit: 1 }, async () => {
                await step("r2-s", { returns: s.string() }, async () =>
                    (await exec("print", ["r2:s"])).stdout,
                );
            });
            return;
        }
        await marker.set("ready");
        const m = await marker.get();
        await exec("print", [`prep:${m}`]);
        let seen = "";
        await Promise.all([
            within("cleanup", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("s", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:s"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let t0 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d1.as_mut());
        assert_waits(d2.as_mut());
    }
    steady.restart();
    assert_eq!(steady.call(&r1, "cleanup").await.entered_order, Some(0));
    assert_eq!(
        pool_places(&steady, "cleanup").await,
        vec![
            PoolPlace {
                pool: "cleanup".to_owned(),
                run: r1.clone(),
                call: "cleanup".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "cleanup".to_owned(),
                run: r2.clone(),
                call: "cleanup".to_owned(),
                held: false,
            },
        ]
    );
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    // Advance clock and restart both Runs while the direct `exec("print", ["prep:ready"])` in r1's
    // onEnd stays in flight behind `prep_gate`. While the top-level host call is open, r1 must NOT
    // prematurely release "cleanup" or clear its entered_order, and r2 must NOT jump ahead.
    steady.host.advance(Duration::from_mins(5));
    let prep_gate = ExecGate::default();
    let wait_prep = prep_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_prep = wait_prep.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "prep:ready" {
                wait_prep.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d1.as_mut());
    assert_eq!(steady.call(&r1, "cleanup").await.entered_order, Some(0));
    assert_eq!(
        pool_places(&steady, "cleanup").await,
        vec![
            PoolPlace {
                pool: "cleanup".to_owned(),
                run: r1.clone(),
                call: "cleanup".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "cleanup".to_owned(),
                run: r2.clone(),
                call: "cleanup".to_owned(),
                held: false,
            },
        ]
    );
    assert_waits(d2.as_mut());

    // Opening the prep gate lets r1 re-enter "cleanup" before "fast", preserve t0 and its title,
    // finish step("s"), release "cleanup", and then let r2 acquire "cleanup" and finish.
    prep_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert_eq!(
        steady.printed(),
        ["prep:ready", "fast", "r1:s", "prep:ready", "r1:s", "r2:s"]
    );
    assert!(pool_places(&steady, "cleanup").await.is_empty());

    // 2) An upgraded onEnd that drops `within("cleanup")` after a direct host call still releases
    // the held Pool once the direct host call finishes, unblocking r2 before sleeping.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:s" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d1.as_mut());
        assert_waits(d2.as_mut());
    }
    steady.restart();

    let v2 = load(
        r#"import { workflow, sleep, exec } from "stead";
export default workflow("example", {
    async onEnd(payload: any) {
        if (payload === "r1") {
            await exec("print", ["v2-prep"]);
            await sleep("v2-wait", "1 hour");
        }
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    steady.repin(&r1, &v2).await;

    let prep_gate = ExecGate::default();
    let wait_prep = prep_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_prep = wait_prep.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "v2-prep" {
                wait_prep.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());

    // Once v2-prep finishes and v2 reaches sleep("v2-wait"), dropped "cleanup" is released and r2
    // completes immediately without waiting for r1's 1-hour sleep.
    prep_gate.open();
    assert_waits(d1.as_mut());
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "cleanup").await.is_empty());

    steady.host.advance(Duration::from_hours(1));
    assert_eq!(d1.await, Ok(RunState::Completed));
}

#[tokio::test]
async fn nested_and_post_higher_order_retried_pools_preserve_replay_order_on_restart() {
    // 1) Nested retried `within("inner")` beside a settled sibling inside an outer `within("outer")`
    // that had to wait on resume: inner preserves entered_order 1 across crash-restart in Drive 3.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            return Err(stead_engine::HostError::new("slow failed"));
        }
        Ok(common::printed(&arg))
    });
    let nested = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "held";
            });
        }
        let seen = "";
        await within("outer", { limit: 1 }, async () => {
            await Promise.all([
                within("inner", { limit: 1 }, async () => {
                    const t = Date.now();
                    await title(`${t}:${seen}`);
                    await step("slow", { returns: s.string() }, async () =>
                        (await exec("print", ["slow"])).stdout,
                    );
                }),
                step("fast", { returns: s.string() }, async () =>
                    (await exec("print", ["fast"])).stdout,
                ).then((v) => {
                    seen = v;
                }),
            ]);
        });
        return seen;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &nested, "r1", json!("r1")).await;
    let t0 = steady.host.now();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert_eq!(steady.call(&r1, "outer").await.entered_order, Some(0));
    assert_eq!(steady.call(&r1, "inner").await.entered_order, Some(1));
    assert_eq!(steady.call(&r1, "fast").await.settled.unwrap().order, 2);
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    // Drive 2: holder holds "outer" while "inner" is free, and "slow" hangs.
    let holder = start_run(&steady, &nested, "holder", json!("holder")).await;
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    {
        let mut dh = pin!(steady.engine.drive(&holder));
        assert_waits(dh.as_mut());

        steady.engine.resume(&r1).await.unwrap();
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert_eq!(steady.call(&r1, "outer").await.entered_order, None);

        // Holder finishes: r1 acquires "outer" at entered_order 6, then enters "inner" before
        // "fast" (preserving inner.entered_order == 1), and hangs in "slow".
        steady.host.advance(Duration::from_mins(5));
        assert_eq!(dh.await, Ok(RunState::Completed));
        assert_waits(d1.as_mut());
    }
    steady.restart();
    assert_eq!(steady.call(&r1, "outer").await.entered_order, Some(6));
    assert_eq!(steady.call(&r1, "inner").await.entered_order, Some(1));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    // Drive 3: advance clock and let "slow" succeed; replay must still enter "inner" (1) before
    // settling "fast" (2), preserving t0 and writing no duplicate metadata update.
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("fast")));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());

    // 2) Sequential higher-order step added before `Promise.all([within("repo"), step("fast")])`
    // via resume_latest does not overwrite repo.entered_order across multiple crash-restarts.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            return Err(stead_engine::HostError::new("slow failed"));
        }
        Ok(common::printed(&arg))
    });
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        await Promise.all([
            within("repo", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["slow"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return seen;
        "#,
    )
    .await;
    let id = steady.start(&v1, json!(null)).await;
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Held));
    assert_eq!(steady.call(&id, "repo").await.entered_order, Some(0));
    assert_eq!(metadata_updates(&steady, &id).await.len(), 1);

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        await step("prep", { returns: s.string() }, async () =>
            (await exec("print", ["prep"])).stdout,
        );
        let seen = "";
        await Promise.all([
            within("repo", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["slow"])).stdout,
                );
            }),
            step("fast", { returns: s.string() }, async () =>
                (await exec("print", ["fast"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return seen;
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    steady.host.advance(Duration::from_mins(5));
    let t2 = steady.host.now();
    steady.engine.resume_latest(&id).await.unwrap();
    // Drive 2: prep settles at order 4 (setting after = "prep"), repo enters at 0 with t2, crashes
    // in slow.
    steady.crash_while_waiting(&id);
    assert_eq!(steady.call(&id, "prep").await.settled.unwrap().order, 4);
    assert_eq!(steady.call(&id, "repo").await.entered_order, Some(0));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t2}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 2);

    // Drive 3: replays prep (order 4), enters repo (must STILL keep entered_order 0), crashes again.
    steady.host.advance(Duration::from_mins(5));
    steady.crash_while_waiting(&id);
    assert_eq!(steady.call(&id, "repo").await.entered_order, Some(0));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t2}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 2);

    // Drive 4: finishes slow with repo replayed before fast, keeping t2 and zero duplicate updates.
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&id).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&id).await.title.as_deref(),
        Some(format!("{t2}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &id).await.len(), 2);

    // 3) Live settlement (`end_attempt`) while a retried Pool is blocked in `self.called` updates
    // its per-call `seen_order`, so it stamps a fresh `entered_order` after the live settlement
    // rather than keeping a stale lower `entered_order`.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" || arg == "live" {
            return Err(stead_engine::HostError::new(format!("{arg} failed")));
        }
        Ok(common::printed(&arg))
    });
    let blocked = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("hold", "5 minutes");
                return "held";
            });
        }
        let seen = "";
        let failed = false;
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                try {
                    await within("inner", { limit: 1 }, async () => {
                        const t = Date.now();
                        await title(`${t}:${seen}`);
                        await step("slow", { returns: s.string() }, async () =>
                            (await exec("print", ["slow"])).stdout,
                        );
                    });
                } catch {
                    failed = true;
                }
            }),
            step("live", { returns: s.string() }, async () =>
                (await exec("print", ["live"])).stdout,
            ).then((v) => {
                seen = v;
            }).catch(() => {
                failed = true;
            }),
        ]);
        if (failed) {
            throw new Error("unclear retry");
        }
        return seen;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &blocked, "r1", json!("r1")).await;
    let t0 = steady.host.now();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert_eq!(steady.call(&r1, "outer").await.entered_order, Some(0));
    assert!(steady.call(&r1, "outer").await.settled.is_some());
    assert_eq!(steady.call(&r1, "inner").await.entered_order, Some(1));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    // Drive 2: holder holds "outer"; "live" succeeds immediately while "inner" is blocked waiting
    // for "outer" to reacquire; then holder releases "outer" and "slow" hangs -> crash.
    let holder = start_run(&steady, &blocked, "holder", json!("holder")).await;
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let t2;
    {
        let mut dh = pin!(steady.engine.drive(&holder));
        assert_waits(dh.as_mut());

        steady.engine.resume(&r1).await.unwrap();
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        // "live" settled live while "inner" was blocked in self.called waiting for "outer"!
        assert!(matches!(
            steady.call(&r1, "live").await.settled.unwrap().outcome,
            CallOutcome::Done { .. }
        ));

        steady.host.advance(Duration::from_mins(5));
        t2 = steady.host.now();
        assert_eq!(dh.await, Ok(RunState::Completed));
        assert_waits(d1.as_mut());
    }
    steady.restart();
    let live_order = steady.call(&r1, "live").await.settled.unwrap().order;
    let inner_order = steady.call(&r1, "inner").await.entered_order.unwrap();
    assert!(
        inner_order > live_order,
        "expected inner.entered_order ({inner_order}) > live.settled.order ({live_order})"
    );
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t2}:live").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 2);

    // Drive 3: advance clock and finish "slow"; replay must settle "live" before entering "inner",
    // reading journaled t2 and producing zero duplicate metadata updates.
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("live")));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t2}:live").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 2);
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());
}

#[tokio::test]
async fn unawaited_held_inner_pool_after_settled_outer_preserves_place_and_fifo_on_restart() {
    // 1) Normal crash-restart (body): unawaited held `within("inner")` started inside a settled
    // `within("outer")` keeps its held place, preserved entered_order, and FIFO position ahead of
    // r3 without reacquiring already-finished "outer" (held by r2).
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let folder = load_with(
        "",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("hold-outer", "5 minutes");
                return "r2-done";
            });
        }
        if (payload === "r3") {
            return await within("inner", { limit: 1 }, async () =>
                await step("r3-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r3:work"])).stdout,
                ),
            );
        }
        let innerP: Promise<string> | undefined;
        let seen = "";
        await within("outer", { limit: 1 }, async () => {
            innerP = within("inner", { limit: 1 }, async () => {
                const t = Date.now();
                await title(`${t}:${seen}`);
                return await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                );
            });
            seen = await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
        });
        return `${seen}:${await innerP}`;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    let r3 = start_run(&steady, &folder, "r3", json!("r3")).await;
    let t0 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        let mut d2 = pin!(steady.engine.drive(&r2));
        let mut d3 = pin!(steady.engine.drive(&r3));
        assert_waits(d2.as_mut());
        assert_waits(d3.as_mut());
    }
    steady.restart();
    assert_eq!(steady.call(&r1, "outer").await.entered_order, Some(0));
    assert_eq!(steady.call(&r1, "inner").await.entered_order, Some(1));
    assert_eq!(steady.call(&r1, "a").await.settled.unwrap().order, 2);
    assert_eq!(steady.call(&r1, "outer").await.settled.unwrap().order, 3);
    assert!(steady.call(&r1, "inner").await.settled.is_none());
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![PoolPlace {
            pool: "outer".to_owned(),
            run: r2.clone(),
            call: "outer".to_owned(),
            held: true,
        }]
    );
    assert_eq!(
        pool_places(&steady, "inner").await,
        vec![
            PoolPlace {
                pool: "inner".to_owned(),
                run: r1.clone(),
                call: "inner".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "inner".to_owned(),
                run: r3.clone(),
                call: "inner".to_owned(),
                held: false,
            },
        ]
    );

    // Advance clock (less than r2's 5m sleep so r2 still holds "outer") and restart all three Runs
    // while r1's step("slow") waits behind a gate. r1 must NOT queue on "outer", must NOT drop
    // "inner" or let r3 jump FIFO, and must replay "inner" before "a" keeping t0 and 1 title update.
    steady.host.advance(Duration::from_mins(2));
    let slow_gate = ExecGate::default();
    let wait_slow = slow_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow = wait_slow.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d3 = pin!(steady.engine.drive(&r3));
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d2.as_mut());
    assert_waits(d1.as_mut());
    assert_waits(d3.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Running);
    assert_eq!(steady.call(&r1, "outer").await.settled.unwrap().order, 3);
    assert_eq!(steady.call(&r1, "inner").await.entered_order, Some(1));
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![PoolPlace {
            pool: "outer".to_owned(),
            run: r2.clone(),
            call: "outer".to_owned(),
            held: true,
        }]
    );
    assert_eq!(
        pool_places(&steady, "inner").await,
        vec![
            PoolPlace {
                pool: "inner".to_owned(),
                run: r1.clone(),
                call: "inner".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "inner".to_owned(),
                run: r3.clone(),
                call: "inner".to_owned(),
                held: false,
            },
        ]
    );

    // Unblock r1:slow -> r1 finishes and releases "inner" while r2 STILL holds "outer", then r3
    // acquires "inner" and completes, and finally r2 completes when its sleep elapses.
    slow_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:a:r1:slow")));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t0}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r3).await.result, Some(json!("r3:work")));
    assert_eq!(steady.printed(), ["r1:a", "r1:slow", "r1:slow", "r3:work"]);
    assert!(pool_places(&steady, "inner").await.is_empty());

    steady.host.advance(Duration::from_mins(3));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r2).await.result, Some(json!("r2-done")));
    assert!(pool_places(&steady, "outer").await.is_empty());

    // 2) Same pattern in `onEnd` with a direct `exec()` inside settled `within("outer")` and an
    // AB-BA waiter (r2 holds "outer" and waits on "inner", r3 waits behind r2 on "inner"):
    // r1 waits for the direct host call to finish closing "outer" before starting `step("slow")`
    // so it never spuriously reacquires "outer" or deadlocks with r2.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let on_end = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    async onEnd(payload: any) {
        if (payload === "r2") {
            await within("outer", { limit: 1 }, async () => {
                await within("inner", { limit: 1 }, async () => {
                    await step("r2-work", { returns: s.string() }, async () =>
                        (await exec("print", ["r2:work"])).stdout,
                    );
                });
            });
            return;
        }
        if (payload === "r3") {
            await within("inner", { limit: 1 }, async () => {
                await step("r3-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r3:work"])).stdout,
                );
            });
            return;
        }
        let innerP: Promise<string> | undefined;
        await within("outer", { limit: 1 }, async () => {
            innerP = within("inner", { limit: 1 }, async () =>
                await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                ),
            );
            await exec("print", ["outer:direct"]);
        });
        await innerP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &on_end, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &on_end, "r2", json!("r2")).await;
    let r3 = start_run(&steady, &on_end, "r3", json!("r3")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        let mut d2 = pin!(steady.engine.drive(&r2));
        let mut d3 = pin!(steady.engine.drive(&r3));
        assert_waits(d2.as_mut());
        assert_waits(d3.as_mut());
    }
    steady.restart();
    assert!(steady.call(&r1, "outer").await.settled.is_some());
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![PoolPlace {
            pool: "outer".to_owned(),
            run: r2.clone(),
            call: "outer".to_owned(),
            held: true,
        }]
    );
    assert_eq!(
        pool_places(&steady, "inner").await,
        vec![
            PoolPlace {
                pool: "inner".to_owned(),
                run: r1.clone(),
                call: "inner".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "inner".to_owned(),
                run: r2.clone(),
                call: "inner".to_owned(),
                held: false,
            },
            PoolPlace {
                pool: "inner".to_owned(),
                run: r3.clone(),
                call: "inner".to_owned(),
                held: false,
            },
        ]
    );

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d3 = pin!(steady.engine.drive(&r3));
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d2.as_mut());
    assert_waits(d3.as_mut());
    assert_waits(d1.as_mut());
    // While outer:direct is still open, r1 must NOT touch "outer" or release "inner".
    assert_eq!(pool_places(&steady, "outer").await.len(), 1);
    assert_eq!(pool_places(&steady, "inner").await[0].run, r1);
    assert!(pool_places(&steady, "inner").await[0].held);

    // Once outer:direct finishes, "outer" closes cleanly, r1 finishes step("slow") without touching
    // "outer", releases "inner", unblocking r2 first and then r3 in FIFO order.
    direct_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert_eq!(
        steady.printed(),
        [
            "outer:direct",
            "r1:slow",
            "outer:direct",
            "r1:slow",
            "r2:work",
            "r3:work"
        ]
    );
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());

    // 3) If an upgrade actually keeps settled "outer" open around held "inner", a live step inside
    // "inner" still triggers `reacquire_replaying_pool("outer")` and waits behind r2.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut());
    }
    steady.restart();

    let v2 = load_with(
        "",
        r#"
        let seen = "";
        const slow = await within("outer", { limit: 1 }, async () => {
            const innerP = within("inner", { limit: 1 }, async () =>
                await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                ),
            );
            seen = await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            return await innerP;
        });
        return `${seen}:${slow}`;
        "#,
    )
    .await;
    steady.repin(&r1, &v2).await;
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });

    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d2.as_mut());
    assert_waits(d1.as_mut());
    // r1 re-entered "inner", replayed "a", and since v2 awaits innerP inside "outer", r1 must wait
    // behind r2 to reacquire "outer" before running step("slow").
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(steady.printed(), ["r1:a", "r1:slow"]);
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r1.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );

    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:a:r1:slow")));
    assert_eq!(steady.printed(), ["r1:a", "r1:slow", "r1:slow"]);
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());
}

#[tokio::test]
async fn unawaited_retried_inner_pool_skips_settled_outer_on_resume() {
    // 1) Pause/resume for unawaited retried `within("inner")` inside outer `within("other")` with
    // AB-BA `r2` (holding "outer", then waiting on "other") and `r3` arriving on "inner": r1 skips
    // reacquiring already-settled "outer", acquires "inner" ahead of r3, preserves outer's settled
    // order, and avoids AB-BA deadlock with r2.
    let steady = Steady::new();
    let slow_fail_gate = ExecGate::default();
    let wait_slow_fail = slow_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow_fail = wait_slow_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow_fail.wait().await;
                return Err(stead_engine::HostError::new("slow boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                return await within("other", { limit: 1 }, async () =>
                    await step("r2-work", { returns: s.string() }, async () =>
                        (await exec("print", ["r2:work"])).stdout,
                    ),
                );
            });
        }
        if (payload === "r3") {
            return await within("inner", { limit: 1 }, async () =>
                await step("r3-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r3:work"])).stdout,
                ),
            );
        }
        return await within("other", { limit: 1 }, async () => {
            let innerP: Promise<string> | undefined;
            let a = "";
            await within("outer", { limit: 1 }, async () => {
                innerP = within("inner", { limit: 1 }, async () =>
                    await step("slow", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:slow"])).stdout,
                    ),
                );
                a = await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:a"])).stdout,
                );
            });
            return `${a}:${await innerP}`;
        });
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        // "a" and "outer" have settled while "slow" is still waiting behind slow_fail_gate.
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        slow_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    let inner_order = steady.call(&r1, "inner").await.settled.unwrap().order;
    assert!(outer_order < slow_order && slow_order < inner_order);
    assert!(pool_places(&steady, "other").await.is_empty());
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());

    // Drive 2: r2 holds "outer"; r1 resumes with slow gated so we can verify r1 holds "other" and
    // "inner" without queuing on "outer", r3 queues behind r1 on "inner", and r2 wakes to wait on
    // "other" (live AB-BA contention).
    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    let r3 = start_run(&steady, &folder, "r3", json!("r3")).await;
    let slow_gate = ExecGate::default();
    let wait_slow = slow_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow = wait_slow.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    steady.engine.resume(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());

    let mut d3 = pin!(steady.engine.drive(&r3));
    assert_waits(d3.as_mut());

    // Advance 5m so r2 wakes and queues on "other" behind r1 while holding "outer".
    steady.host.advance(Duration::from_mins(5));
    assert_waits(d2.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Running);
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![PoolPlace {
            pool: "outer".to_owned(),
            run: r2.clone(),
            call: "outer".to_owned(),
            held: true,
        }]
    );
    assert_eq!(
        pool_places(&steady, "other").await,
        vec![
            PoolPlace {
                pool: "other".to_owned(),
                run: r1.clone(),
                call: "other".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "other".to_owned(),
                run: r2.clone(),
                call: "other".to_owned(),
                held: false,
            },
        ]
    );
    assert_eq!(
        pool_places(&steady, "inner").await,
        vec![
            PoolPlace {
                pool: "inner".to_owned(),
                run: r1.clone(),
                call: "inner".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "inner".to_owned(),
                run: r3.clone(),
                call: "inner".to_owned(),
                held: false,
            },
        ]
    );

    slow_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:a:r1:slow")));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(
        steady.printed(),
        ["r1:a", "r1:slow", "r1:slow", "r3:work", "r2:work"]
    );
    assert!(pool_places(&steady, "other").await.is_empty());
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());

    // 2) When "outer" is free on resume, r1 still preserves outer.settled.order instead of wiping
    // and re-settling "outer".
    let steady = Steady::new();
    let slow_fail_gate = ExecGate::default();
    let wait_slow_fail = slow_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow_fail = wait_slow_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow_fail.wait().await;
                return Err(stead_engine::HostError::new("slow boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        slow_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );

    // 3) 3-level nesting: "outer" did not await "inner" (order(outer) < order(inner)), while
    // "grandparent" caught "inner" (order(inner) < order(grandparent)). On unclear retry, r1 skips
    // "outer" (held by r2) while still reacquiring "grandparent" (held by r4).
    let steady = Steady::new();
    let slow_fail_gate = ExecGate::default();
    let wait_slow_fail = slow_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow_fail = wait_slow_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow_fail.wait().await;
                return Err(stead_engine::HostError::new("slow boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let nested = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "hold-outer") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("hold-o", "10 minutes");
                return "outer-held";
            });
        }
        if (payload === "hold-gp") {
            return await within("grandparent", { limit: 1 }, async () => {
                await sleep("hold-g", "5 minutes");
                return "gp-held";
            });
        }
        let failed = false;
        let out = "";
        await within("grandparent", { limit: 1 }, async () => {
            let innerP: Promise<string> | undefined;
            await within("outer", { limit: 1 }, async () => {
                innerP = within("inner", { limit: 1 }, async () =>
                    await step("slow", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:slow"])).stdout,
                    ),
                );
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:a"])).stdout,
                );
            });
            try {
                out = await innerP!;
            } catch {
                failed = true;
            }
        });
        if (failed) {
            throw new Error("unclear retry");
        }
        return out;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &nested, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        slow_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let inner_order = steady.call(&r1, "inner").await.settled.unwrap().order;
    let gp_order = steady.call(&r1, "grandparent").await.settled.unwrap().order;
    assert!(outer_order < inner_order && inner_order < gp_order);

    let hold_outer = start_run(&steady, &nested, "hold-outer", json!("hold-outer")).await;
    let hold_gp = start_run(&steady, &nested, "hold-gp", json!("hold-gp")).await;
    let mut d_outer = pin!(steady.engine.drive(&hold_outer));
    let mut d_gp = pin!(steady.engine.drive(&hold_gp));
    assert_waits(d_outer.as_mut());
    assert_waits(d_gp.as_mut());

    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    // r1 must wait on "grandparent" (not "outer").
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(pool_places(&steady, "outer").await.len(), 1);
    assert_eq!(
        pool_places(&steady, "grandparent").await,
        vec![
            PoolPlace {
                pool: "grandparent".to_owned(),
                run: hold_gp.clone(),
                call: "grandparent".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "grandparent".to_owned(),
                run: r1.clone(),
                call: "grandparent".to_owned(),
                held: false,
            },
        ]
    );

    // Releasing "grandparent" at 5m lets r1 complete while hold_outer STILL holds "outer".
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d_gp.await, Ok(RunState::Completed));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:slow")));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d_outer.await, Ok(RunState::Completed));
}

#[tokio::test]
async fn unawaited_retried_step_skips_settled_outer_on_resume() {
    // 1) Pause/resume for unawaited retried `step("slow")` (order(outer) < order(slow)) inside
    // outer `within("other")` with AB-BA `r2` holding "outer" and waiting on "other": next_retry
    // defers "slow" until "outer" finishes closing, avoiding reacquisition and AB-BA deadlock.
    let steady = Steady::new();
    let slow_fail_gate = ExecGate::default();
    let wait_slow_fail = slow_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow_fail = wait_slow_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow_fail.wait().await;
                return Err(stead_engine::HostError::new("slow boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                return await within("other", { limit: 1 }, async () =>
                    await step("r2-work", { returns: s.string() }, async () =>
                        (await exec("print", ["r2:work"])).stdout,
                    ),
                );
            });
        }
        return await within("other", { limit: 1 }, async () => {
            let slowP: Promise<string> | undefined;
            let a = "";
            await within("outer", { limit: 1 }, async () => {
                slowP = step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                );
                a = await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:a"])).stdout,
                );
            });
            return `${a}:${await slowP}`;
        });
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        slow_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    assert!(outer_order < slow_order);

    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    let slow_gate = ExecGate::default();
    let wait_slow = slow_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow = wait_slow.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    steady.engine.resume(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    steady.host.advance(Duration::from_mins(5));
    assert_waits(d2.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Running);
    assert_eq!(pool_places(&steady, "outer").await.len(), 1);
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );

    slow_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:a:r1:slow")));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "other").await.is_empty());

    // 2) `onEnd` direct host call inside settled `within("outer")` with unawaited retried
    // `within("inner")` -> `step("slow")`, PLUS crash after `inner` re-entry before
    // `start_attempt("slow")` (so `inner` is in `unentered_held_pools` while `slow` still has
    // `Failed { retry: true }`) against AB-BA `r2` holding "outer" and waiting on "inner".
    let mut steady = Steady::new();
    let slow_fail_gate = ExecGate::default();
    let wait_slow_fail = slow_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow_fail = wait_slow_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow_fail.wait().await;
                return Err(stead_engine::HostError::new("slow boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let on_end = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "r2") {
            await within("outer", { limit: 1 }, async () => {
                await within("inner", { limit: 1 }, async () => {
                    await step("r2-work", { returns: s.string() }, async () =>
                        (await exec("print", ["r2:work"])).stdout,
                    );
                });
            });
            return;
        }
        let innerP: Promise<string> | undefined;
        await within("outer", { limit: 1 }, async () => {
            innerP = within("inner", { limit: 1 }, async () => {
                await exec("print", ["inner:direct"]);
                return await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                );
            });
            await exec("print", ["outer:direct"]);
        });
        await innerP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &on_end, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        slow_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;

    // Drive 2: resume r1 with inner:direct gated so outer:direct finishes and closes "outer"
    // first, then r1 acquires "inner" (committed as held) while "slow" still has
    // Failed { retry: true }, then crash r1! Meanwhile r2 holds "outer" and queues on "inner"
    // behind r1 (live AB-BA!).
    let r2 = start_run(&steady, &on_end, "r2", json!("r2")).await;
    let inner_gate = ExecGate::default();
    let wait_inner = inner_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_inner = wait_inner.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "inner:direct" {
                wait_inner.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut());
    }
    steady.restart();
    // Verify exact post-crash state: inner is held (unsettled), slow is still Failed { retry: true },
    // and r2 holds "outer" while waiting on "inner".
    assert!(steady.call(&r1, "inner").await.settled.is_none());
    assert!(matches!(
        steady.call(&r1, "slow").await.settled.unwrap().outcome,
        CallOutcome::Failed { retry: true, .. }
    ));
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![PoolPlace {
            pool: "outer".to_owned(),
            run: r2.clone(),
            call: "outer".to_owned(),
            held: true,
        }]
    );
    assert_eq!(
        pool_places(&steady, "inner").await,
        vec![
            PoolPlace {
                pool: "inner".to_owned(),
                run: r1.clone(),
                call: "inner".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "inner".to_owned(),
                run: r2.clone(),
                call: "inner".to_owned(),
                held: false,
            },
        ]
    );

    // Drive 3: restart both Runs with outer:direct gated -> r1 re-enters held "inner" without
    // touching "outer", defers retried "slow" until outer:direct closes "outer", then finishes
    // "slow" and releases "inner", unblocking r2 cleanly!
    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d2 = pin!(steady.engine.drive(&r2));
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d2.as_mut());
    assert_waits(d1.as_mut());
    assert_eq!(pool_places(&steady, "outer").await.len(), 1);
    direct_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());

    // 3) If an upgrade (v2) changes "outer" to await `slowP`, `next_runnable_call` fallback still
    // starts retried `step("slow")` and reacquires "outer" behind r2.
    let steady = Steady::new();
    let slow_fail_gate = ExecGate::default();
    let wait_slow_fail = slow_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow_fail = wait_slow_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow_fail.wait().await;
                return Err(stead_engine::HostError::new("slow boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                return "r2-done";
            });
        }
        let slowP: Promise<string> | undefined;
        let a = "";
        await within("outer", { limit: 1 }, async () => {
            slowP = step("slow", { returns: s.string() }, async () =>
                (await exec("print", ["r1:slow"])).stdout,
            );
            a = await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
        });
        return `${a}:${await slowP}`;
        "#,
    )
    .await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        slow_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let v2 = load_with(
        "resumeAfter: []",
        r#"
        let a = "";
        const slow = await within("outer", { limit: 1 }, async () => {
            const slowP = step("slow", { returns: s.string() }, async () =>
                (await exec("print", ["r1:slow"])).stdout,
            );
            a = await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            return await slowP;
        });
        return `${a}:${slow}`;
        "#,
    )
    .await;
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r1.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:a:r1:slow")));

    // 4) Unawaited `step.try("slow")` retried via `late_step` after `within("outer")` settles
    // (order(outer) < order(slow)) also defers in `next_retry` and skips reacquiring "outer".
    let steady = Steady::new();
    let slow_late_gate = ExecGate::default();
    let wait_slow_late = slow_late_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow_late = wait_slow_late.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow_late.wait().await;
                return Ok(common::printed("slow-late"));
            }
            Ok(common::printed(&arg))
        }
    });
    let step_try_folder = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                return "r2-done";
            });
        }
        let release!: () => void;
        const gate = new Promise<void>((resolve) => {
            release = resolve;
        });
        let slowP: Promise<any> | undefined;
        await within("outer", { limit: 1 }, async () => {
            slowP = step.try("slow", { returns: s.string() }, async () => {
                const out = (await exec("print", ["r1:slow"])).stdout;
                if (out === "slow-late") {
                    gate.then(() => {
                        throw new Error("late from step.try");
                    });
                }
                return out;
            });
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
        });
        const slow = await slowP!;
        release();
        await null;
        return slow.value;
        "#,
    )
    .await;
    let r1 = start_run(&steady, &step_try_folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        slow_late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let slow_call = steady.call(&r1, "slow").await;
    assert_eq!(slow_call.kind, CallKind::StepTry);
    assert!(outer_order < slow_call.settled.unwrap().order);

    let r2 = start_run(&steady, &step_try_folder, "r2", json!("r2")).await;
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:slow")));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(pool_places(&steady, "outer").await.len(), 1);
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "outer").await.is_empty());
}

#[tokio::test]
async fn reacquiring_pool_ended_while_waiting_cancels_reacquisition() {
    // 1) Fast-failing unawaited retried `step("slow")` (order(slow) < order(outer)) inside outer
    // `within("other")` with AB-BA `r2` holding "outer" and later waiting on "other": when `a`
    // replays and "outer" ends while `Waiting { reacquiring: true }`, r1 cancels the queued
    // reacquisition, preserves outer's settled order, runs "slow" while r2 still holds "outer",
    // and releases "other" so r2 completes without AB-BA deadlock.
    let steady = Steady::new();
    let a_gate = ExecGate::default();
    let wait_a = a_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast slow boom"));
            }
            if arg == "r1:a" {
                wait_a.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                return await within("other", { limit: 1 }, async () =>
                    await step("r2-work", { returns: s.string() }, async () =>
                        (await exec("print", ["r2:work"])).stdout,
                    ),
                );
            });
        }
        return await within("other", { limit: 1 }, async () => {
            let slowP: Promise<string> | undefined;
            let a = "";
            await within("outer", { limit: 1 }, async () => {
                slowP = step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                );
                a = await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:a"])).stdout,
                );
            });
            return `${a}:${await slowP}`;
        });
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        // "slow" already failed while "a" is waiting behind a_gate -> order(slow) < order(a) < order(outer).
        assert!(steady.call(&r1, "slow").await.settled.is_some());
        a_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    let a_order = steady.call(&r1, "a").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(slow_order < a_order && a_order < outer_order);

    let r2 = start_run(&steady, &folder, "r2", json!("r2")).await;
    let slow_gate = ExecGate::default();
    let wait_slow = slow_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow = wait_slow.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    steady.engine.resume(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    // Advance 5m so r2 wakes and waits on "other" while holding "outer".
    steady.host.advance(Duration::from_mins(5));
    assert_waits(d2.as_mut());
    // r1 already cancelled its queued reacquisition on "outer" and is running "slow".
    assert_eq!(steady.run(&r1).await.state, RunState::Running);
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![PoolPlace {
            pool: "outer".to_owned(),
            run: r2.clone(),
            call: "outer".to_owned(),
            held: true,
        }]
    );
    assert_eq!(
        pool_places(&steady, "other").await,
        vec![
            PoolPlace {
                pool: "other".to_owned(),
                run: r1.clone(),
                call: "other".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "other".to_owned(),
                run: r2.clone(),
                call: "other".to_owned(),
                held: false,
            },
        ]
    );

    slow_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:a:r1:slow")));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "other").await.is_empty());

    // 2) `PoolState::Waiting { reacquiring: true }` receiving `Request::PoolEnded { error: Some(_) }`
    // settles immediately via `end_pool` without waiting for r2, releases its unheld place, and
    // leaves r3 queued behind r2 cleanly.
    let steady = Steady::new();
    let a_gate = ExecGate::default();
    let wait_a = a_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast slow boom"));
            }
            if arg == "r1:a" {
                wait_a.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let on_end_err = load(
        r#"import { workflow, step, sleep, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "r2") {
            await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
            });
            return;
        }
        if (payload === "r3") {
            await within("outer", { limit: 1 }, async () => {
                await step("r3-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r3:work"])).stdout,
                );
            });
            return;
        }
        let slowP: Promise<string> | undefined;
        await within("outer", { limit: 1 }, async () => {
            slowP = step("slow", { returns: s.string() }, async () =>
                (await exec("print", ["r1:slow"])).stdout,
            );
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            await exec("print", ["after-a"]);
        });
        await slowP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &on_end_err, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        a_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    assert!(matches!(
        steady.call(&r1, "outer").await.settled.unwrap().outcome,
        CallOutcome::Done { .. }
    ));

    let r2 = start_run(&steady, &on_end_err, "r2", json!("r2")).await;
    let r3 = start_run(&steady, &on_end_err, "r3", json!("r3")).await;
    let after_a_gate = ExecGate::default();
    let wait_after_a = after_a_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_after_a = wait_after_a.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "after-a" {
                wait_after_a.wait().await;
                return Err(stead_engine::HostError::new("after-a boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    steady.engine.resume(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    // r1 is queued behind r2 on "outer" while waiting on exec("after-a").
    let mut d3 = pin!(steady.engine.drive(&r3));
    assert_waits(d3.as_mut());
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r1.clone(),
                call: "outer".to_owned(),
                held: false,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r3.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );

    // Fail exec("after-a") -> "outer" throws while Waiting { reacquiring: true } -> r1 settles
    // "outer" as Failed and pauses immediately while r2 still holds "outer".
    after_a_gate.open();
    assert_eq!(d1.await, Ok(RunState::Held));
    assert!(matches!(
        steady.call(&r1, "outer").await.settled.unwrap().outcome,
        CallOutcome::Failed { retry: true, .. }
    ));
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r3.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(d3.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "outer").await.is_empty());

    // 3) Fast-failing unawaited retried `step("slow")` (order(slow) < order(outer)) inside `onEnd`
    // with direct `await exec("outer:direct")` while "outer" is free: `open_top_level_host_calls > 0`
    // defers `next_retry` so "outer" closes without ever being wiped or re-settled.
    let steady = Steady::new();
    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast slow boom"));
            }
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let on_end_direct = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        let slowP: Promise<string> | undefined;
        await within("outer", { limit: 1 }, async () => {
            slowP = step("slow", { returns: s.string() }, async () =>
                (await exec("print", ["r1:slow"])).stdout,
            );
            await exec("print", ["outer:direct"]);
        });
        await slowP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &on_end_direct, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "slow").await.settled.is_some());
        direct_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(slow_order < outer_order);

    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert!(pool_places(&steady, "outer").await.is_empty());
}

#[tokio::test]
async fn resume_latest_awaiting_retried_inner_pool_reacquires_outer_first() {
    // 1) Body AB-BA peer: r1 pauses on v1 with order(outer) < order(inner) and retried
    // within("inner"), then resume_latest moves r1 to v2 which fixes within("outer") to
    // `return await innerP` (strict outer -> inner order). While r2 holds "outer" and will next
    // enter "inner", r1 must queue on "outer" before acquiring "inner" (no AB-BA deadlock).
    let steady = Steady::new();
    let slow_fail_gate = ExecGate::default();
    let wait_slow_fail = slow_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_slow_fail = wait_slow_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                wait_slow_fail.wait().await;
                return Err(stead_engine::HostError::new("slow boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                return await within("inner", { limit: 1 }, async () =>
                    await step("r2-work", { returns: s.string() }, async () =>
                        (await exec("print", ["r2:work"])).stdout,
                    ),
                );
            });
        }
        let innerP: Promise<string> | undefined;
        let a = "";
        await within("outer", { limit: 1 }, async () => {
            innerP = within("inner", { limit: 1 }, async () =>
                await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                ),
            );
            a = await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
        });
        return `${a}:${await innerP}`;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        slow_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let a_order = steady.call(&r1, "a").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    let inner_call = steady.call(&r1, "inner").await;
    let inner_order = inner_call.settled.unwrap().order;
    assert!(a_order < outer_order && outer_order < slow_order && slow_order < inner_order);
    assert!(inner_call.entered_order.is_some());

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        let a = "";
        const slow = await within("outer", { limit: 1 }, async () => {
            const innerP = within("inner", { limit: 1 }, async () =>
                await step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                ),
            );
            a = await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            return await innerP;
        });
        return `${a}:${slow}`;
        "#,
    )
    .await;
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());

    // r1 must wait on "outer" behind r2 WITHOUT acquiring "inner" first.
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r1.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );
    assert!(pool_places(&steady, "inner").await.is_empty());

    // r2 wakes, enters "inner" freely, finishes, and unblocks r1 -> both complete cleanly.
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r2).await.result, Some(json!("r2:work")));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:a:r1:slow")));
    assert_eq!(steady.printed(), ["r1:a", "r1:slow", "r2:work", "r1:slow"]);
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());

    // 2) onEnd limit: 1 mutual exclusion: when retried within("inner") executes a direct exec()
    // with no inner step and v2 fixes within("outer", { limit: 1 }) to await innerP, r1 must wait
    // for r2 to release "outer" before acquiring "inner" or running exec().
    let steady = Steady::new();
    let inner_fail_gate = ExecGate::default();
    let wait_inner_fail = inner_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_inner_fail = wait_inner_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:inner-exec" {
                wait_inner_fail.wait().await;
                return Err(stead_engine::HostError::new("inner exec boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let on_end_v1 = load(
        r#"import { workflow, step, sleep, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "r2") {
            await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                await exec("print", ["r2:done"]);
            });
            return;
        }
        let innerP: Promise<void> | undefined;
        await within("outer", { limit: 1 }, async () => {
            innerP = within("inner", { limit: 1 }, async () => {
                await exec("print", ["r1:inner-exec"]);
            });
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
        });
        await innerP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &on_end_v1, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        inner_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let inner_order = steady.call(&r1, "inner").await.settled.unwrap().order;
    assert!(outer_order < inner_order);

    let on_end_v2 = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        await within("outer", { limit: 1 }, async () => {
            const innerP = within("inner", { limit: 1 }, async () => {
                await exec("print", ["r1:inner-exec"]);
            });
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            await innerP;
        });
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    let r2 = start_run(&steady, &on_end_v1, "r2", json!("r2")).await;
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    steady.host.set_workflows(on_end_v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());

    // While r2 holds "outer", r1 must queue on "outer" and must NOT acquire "inner" or run exec.
    assert_eq!(steady.run(&r1).await.state, RunState::Waiting);
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r1.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );
    assert!(pool_places(&steady, "inner").await.is_empty());
    assert_eq!(steady.printed(), ["r1:inner-exec", "r1:a"]);

    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_eq!(d1.await, Ok(RunState::Completed));
    // Strict mutual exclusion: r2 finishes inside "outer" before r1 runs r1:inner-exec.
    assert_eq!(
        steady.printed(),
        ["r1:inner-exec", "r1:a", "r2:done", "r1:inner-exec"]
    );
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());
}

#[tokio::test]
async fn cancelling_reacquiring_pool_with_changed_outcome_replays_earlier_siblings_first() {
    // 1) Body resume_latest: when a queued reacquiring Pool ends with a changed outcome while a
    // lower-order settled sibling is still pending replay, the sibling must replay before the Pool
    // settles at next_order so replay order and metadata stay deterministic across crash/restart,
    // and retried calls inside the ending Pool wait until end_pool finishes.
    let mut steady = Steady::new();
    let a_gate = ExecGate::default();
    let sib_gate = ExecGate::default();
    let a2_gate = ExecGate::default();
    let wait_a = a_gate.clone();
    let wait_sib = sib_gate.clone();
    let wait_a2 = a2_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        let wait_sib = wait_sib.clone();
        let wait_a2 = wait_a2.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast slow boom"));
            }
            if arg == "r1:a" {
                wait_a.wait().await;
            } else if arg == "sib" {
                wait_sib.wait().await;
            } else if arg == "r1:a2" {
                wait_a2.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                return "r2-done";
            });
        }
        if (payload === "r3") {
            return await within("outer", { limit: 1 }, async () =>
                await step("r3-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r3:work"])).stdout,
                ),
            );
        }
        let seen = "";
        let slowP: Promise<string> | undefined;
        await Promise.all([
            (async () => {
                try {
                    await within("outer", { limit: 1 }, async () => {
                        slowP = step("slow", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:slow"])).stdout,
                        );
                        await step("a", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:a"])).stdout,
                        );
                        await step("a2", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:a2"])).stdout,
                        );
                    });
                } catch {
                    await title(`${Date.now()}:${seen}`);
                }
            })(),
            step("sibling", { returns: s.string() }, async () =>
                (await exec("print", ["sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return `${seen}:${await slowP}`;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "slow").await.settled.is_some());
        a_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "a").await.settled.is_some());
        sib_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "sibling").await.settled.is_some());
        a2_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    let a_order = steady.call(&r1, "a").await.settled.unwrap().order;
    let sibling_order = steady.call(&r1, "sibling").await.settled.unwrap().order;
    let a2_order = steady.call(&r1, "a2").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(
        slow_order < a_order
            && a_order < sibling_order
            && sibling_order < a2_order
            && a2_order < outer_order
    );
    assert!(metadata_updates(&steady, &r1).await.is_empty());

    // Drive 2: v2 removes a2 and throws synchronously after a while r2 holds "outer" (and r3
    // queues behind r2). Gate r1:slow so r1 crashes while slow is in-flight after catch commits
    // title("${t2}:sib").
    let v2 = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        let slowP: Promise<string> | undefined;
        await Promise.all([
            (async () => {
                try {
                    await within("outer", { limit: 1 }, async () => {
                        slowP = step("slow", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:slow"])).stdout,
                        );
                        await step("a", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:a"])).stdout,
                        );
                        throw new Error("v2 boom after a");
                    });
                } catch {
                    await title(`${Date.now()}:${seen}`);
                }
            })(),
            step("sibling", { returns: s.string() }, async () =>
                (await exec("print", ["sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return `${seen}:${await slowP}`;
        "#,
    )
    .await;

    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let r3 = start_run(&steady, &v1, "r3", json!("r3")).await;
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let t2 = steady.host.now();
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut());
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        let mut d3 = pin!(steady.engine.drive(&r3));
        assert_waits(d3.as_mut());
    }
    steady.restart();

    // Drive 2 must have replayed sibling before settling "outer", committed title("${t2}:sib"),
    // and released r1's unheld place on "outer" so only r2 (held) and r3 (waiting) remain.
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t2}:sib").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert!(steady.call(&r1, "outer").await.settled.unwrap().order > sibling_order);
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r3.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );

    // Drive 3: advance clock and restart -> replay must match Drive 2 identically, keep the exact
    // same title with 1 metadata update, and complete r1, r2, and r3 cleanly.
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("sib:r1:slow")));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t2}:sib").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert_eq!(steady.engine.drive(&r2).await, Ok(RunState::Completed));
    assert_eq!(steady.engine.drive(&r3).await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "outer").await.is_empty());

    // 2) Same-version onEnd: non-deterministic check causes within("outer") to throw synchronously
    // after step("a") on Drive 2 while lower-order settled sibling is pending in self.called.
    let mut steady = Steady::new();
    let a_gate = ExecGate::default();
    let sib_gate = ExecGate::default();
    let a2_gate = ExecGate::default();
    let wait_a = a_gate.clone();
    let wait_sib = sib_gate.clone();
    let wait_a2 = a2_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        let wait_sib = wait_sib.clone();
        let wait_a2 = wait_a2.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "check" {
                return Ok(common::printed("ok"));
            }
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast slow boom"));
            }
            if arg == "r1:a" {
                wait_a.wait().await;
            } else if arg == "sib" {
                wait_sib.wait().await;
            } else if arg == "r1:a2" {
                wait_a2.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let on_end = load(
        r#"import { workflow, step, sleep, within, title, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "r2") {
            await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
            });
            return;
        }
        const failAfterA = (await exec("print", ["check"])).stdout === "fail";
        let seen = "";
        let slowP: Promise<string> | undefined;
        await Promise.all([
            (async () => {
                try {
                    await within("outer", { limit: 1 }, async () => {
                        slowP = step("slow", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:slow"])).stdout,
                        );
                        await step("a", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:a"])).stdout,
                        );
                        if (failAfterA) {
                            throw new Error("onEnd boom after a");
                        }
                        await step("a2", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:a2"])).stdout,
                        );
                    });
                } catch {
                    await title(`${Date.now()}:${seen}`);
                }
            })(),
            step("sibling", { returns: s.string() }, async () =>
                (await exec("print", ["sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        await slowP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &on_end, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "slow").await.settled.is_some());
        a_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "a").await.settled.is_some());
        sib_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "sibling").await.settled.is_some());
        a2_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }

    let r2 = start_run(&steady, &on_end, "r2", json!("r2")).await;
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "check" {
            return Ok(common::printed("fail"));
        }
        if arg == "r1:slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let t2 = steady.host.now();
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut());
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
    }
    steady.restart();

    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t2}:sib").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    steady.host.advance(Duration::from_mins(5));
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "check" {
            return Ok(common::printed("fail"));
        }
        Ok(common::printed(&arg))
    });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t2}:sib").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert_eq!(steady.engine.drive(&r2).await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "outer").await.is_empty());

    // 3) While "outer" is in PoolState::Ending waiting for earlier-ordered sibling to replay,
    // retried `step("slow")` inside "outer" stays deferred by should_defer_retry and does not
    // spuriously execute when "outer"'s uncaught error ends the Run.
    let steady = Steady::new();
    let a_gate = ExecGate::default();
    let sib_gate = ExecGate::default();
    let a2_gate = ExecGate::default();
    let wait_a = a_gate.clone();
    let wait_sib = sib_gate.clone();
    let wait_a2 = a2_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        let wait_sib = wait_sib.clone();
        let wait_a2 = wait_a2.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast slow boom"));
            }
            if arg == "r1:a" {
                wait_a.wait().await;
            } else if arg == "sib" {
                wait_sib.wait().await;
            } else if arg == "r1:a2" {
                wait_a2.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let uncaught_v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
                return "r2-done";
            });
        }
        let slowP: Promise<string> | undefined;
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                slowP = step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                );
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:a"])).stdout,
                );
                await step("a2", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:a2"])).stdout,
                );
            }),
            step("sibling", { returns: s.string() }, async () =>
                (await exec("print", ["sib"])).stdout,
            ),
        ]);
        return await slowP;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &uncaught_v1, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        a_gate.open();
        assert_waits(d1.as_mut());
        sib_gate.open();
        assert_waits(d1.as_mut());
        a2_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }

    let uncaught_v2 = load_with(
        "resumeAfter: []",
        r#"
        let slowP: Promise<string> | undefined;
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                slowP = step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                );
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:a"])).stdout,
                );
                throw new Error("uncaught v2 boom");
            }),
            step("sibling", { returns: s.string() }, async () =>
                (await exec("print", ["sib"])).stdout,
            ),
        ]);
        return await slowP;
        "#,
    )
    .await;
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    let r2 = start_run(&steady, &uncaught_v1, "r2", json!("r2")).await;
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    let printed_before = steady.printed();
    steady.host.set_workflows(uncaught_v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    // "slow" must NOT have executed on Drive 2 while "outer" was Ending!
    assert_eq!(steady.printed(), printed_before);
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert!(pool_places(&steady, "outer").await.is_empty());
}

#[tokio::test]
async fn reacquiring_held_pool_preserves_settled_order_ahead_of_higher_order_sibling() {
    // 1) Plain same-version resume(&r1) while "outer" is free (uncontended, no crash):
    // `slow` (order 1) reacquires "outer" into `Held { reacquiring: true }` without wiping
    // `outer.settled` (order 3); when `a` (order 2) ends "outer", `finish_replaying_pool`
    // releases "outer" and returns it to `Replaying { ended: true }` so `PoolEnd("outer")` runs
    // at order 3 ahead of `late_sib` (order 5), deduplicating `title()` and keeping the branch.
    let steady = Steady::new();
    let a_gate = ExecGate::default();
    let late_gate = ExecGate::default();
    let wait_a = a_gate.clone();
    let wait_late = late_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        let wait_late = wait_late.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast slow boom"));
            }
            if arg == "r1:a" {
                wait_a.wait().await;
            } else if arg == "r1:late_sib" {
                wait_late.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        let slowP: Promise<string> | undefined;
        await Promise.all([
            (async () => {
                await within("outer", { limit: 1 }, async () => {
                    slowP = step("slow", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:slow"])).stdout,
                    );
                    await step("a", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:a"])).stdout,
                    );
                });
                await title(`${Date.now()}:${seen}`);
                if (seen === "") {
                    await step("before_late", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:before_late"])).stdout,
                    );
                } else {
                    await step("wrong_branch", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:wrong_branch"])).stdout,
                    );
                }
            })(),
            step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return await slowP;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "slow").await.settled.is_some());
        a_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "before_late").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    let a_order = steady.call(&r1, "a").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let before_late_order = steady.call(&r1, "before_late").await.settled.unwrap().order;
    let late_sib_order = steady.call(&r1, "late_sib").await.settled.unwrap().order;
    assert!(
        slow_order < a_order
            && a_order < outer_order
            && outer_order < before_late_order
            && before_late_order < late_sib_order
    );
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:slow")));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    let calls = steady
        .host
        .transact({
            let r1 = r1.clone();
            move |tx| tx.calls(&r1)
        })
        .await
        .unwrap();
    assert!(!calls.iter().any(|c| c.name == "wrong_branch"));
    assert_eq!(
        steady
            .printed()
            .iter()
            .filter(|arg| arg.as_str() == "r1:before_late")
            .count(),
        1
    );
    assert!(pool_places(&steady, "outer").await.is_empty());

    // 2) Same-version resume with an unawaited retried `within("inner")` whose
    // `order(inner) < order(outer)`: reacquiring "outer" via `PoolLiveStart("inner")` also keeps
    // `outer.settled` intact and closes "outer" ahead of `late_sib`.
    let steady = Steady::new();
    let a_gate = ExecGate::default();
    let late_gate = ExecGate::default();
    let wait_a = a_gate.clone();
    let wait_late = late_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        let wait_late = wait_late.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast inner boom"));
            }
            if arg == "r1:a" {
                wait_a.wait().await;
            } else if arg == "r1:late_sib" {
                wait_late.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let nested_folder = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        let innerP: Promise<string> | undefined;
        await Promise.all([
            (async () => {
                await within("outer", { limit: 1 }, async () => {
                    innerP = within("inner", { limit: 1 }, async () =>
                        await step("slow", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:slow"])).stdout,
                        ),
                    );
                    await step("a", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:a"])).stdout,
                    );
                });
                await title(`${Date.now()}:${seen}`);
                if (seen === "") {
                    await step("before_late", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:before_late"])).stdout,
                    );
                } else {
                    await step("wrong_branch", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:wrong_branch"])).stdout,
                    );
                }
            })(),
            step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return await innerP;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &nested_folder, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "inner").await.settled.is_some());
        a_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "before_late").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let inner_order = steady.call(&r1, "inner").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let late_sib_order = steady.call(&r1, "late_sib").await.settled.unwrap().order;
    assert!(inner_order < outer_order && outer_order < late_sib_order);

    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("r1:slow")));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert!(!steady.printed().iter().any(|arg| arg == "r1:wrong_branch"));
    assert!(pool_places(&steady, "outer").await.is_empty());
    assert!(pool_places(&steady, "inner").await.is_empty());

    // 3) `poll_waiting_pools` path: when a peer releases "outer" while r1 is
    // `Waiting { reacquiring: true }`, `poll_waiting_pools` promotes "outer" to
    // `Held { reacquiring: true }` without wiping `outer.settled`, so "outer" still closes at its
    // original settled order ahead of a higher-order sibling started after the gate opens.
    let steady = Steady::new();
    let a_gate = ExecGate::default();
    let a2_gate = ExecGate::default();
    let late_gate = ExecGate::default();
    let wait_a = a_gate.clone();
    let wait_a2 = a2_gate.clone();
    let wait_late = late_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_a = wait_a.clone();
        let wait_a2 = wait_a2.clone();
        let wait_late = wait_late.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("fast slow boom"));
            }
            if arg == "r1:a" {
                wait_a.wait().await;
            } else if arg == "r1:a2" {
                wait_a2.wait().await;
            } else if arg == "r1:late_sib" {
                wait_late.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let on_end_poll = load(
        r#"import { workflow, step, sleep, within, title, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "r2") {
            await within("outer", { limit: 1 }, async () => {
                await sleep("r2-hold", "5 minutes");
            });
            return;
        }
        let seen = "";
        let slowP: Promise<string> | undefined;
        let lateP: Promise<void> | undefined;
        await within("outer", { limit: 1 }, async () => {
            slowP = step("slow", { returns: s.string() }, async () =>
                (await exec("print", ["r1:slow"])).stdout,
            );
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            await exec("print", ["r1:gate"]);
            lateP = step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            });
            await step("a2", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a2"])).stdout,
            );
        });
        await title(`${Date.now()}:${seen}`);
        if (seen === "") {
            await step("before_late", { returns: s.string() }, async () =>
                (await exec("print", ["r1:before_late"])).stdout,
            );
        } else {
            await step("wrong_branch", { returns: s.string() }, async () =>
                (await exec("print", ["r1:wrong_branch"])).stdout,
            );
        }
        await lateP;
        await slowP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &on_end_poll, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "slow").await.settled.is_some());
        a_gate.open();
        assert_waits(d1.as_mut());
        a2_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "before_late").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let a2_order = steady.call(&r1, "a2").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let before_late_order = steady.call(&r1, "before_late").await.settled.unwrap().order;
    let late_sib_order = steady.call(&r1, "late_sib").await.settled.unwrap().order;
    assert!(
        a2_order < outer_order
            && outer_order < before_late_order
            && before_late_order < late_sib_order
    );

    // Drive 2: r2 holds "outer"; gate r1:gate and r1:slow so r1 waits on "outer" -> r2 finishes
    // and wakes r1 -> poll_waiting_pools acquires "outer" into Held { reacquiring: true } and
    // starts r1:slow -> open r1:gate so a2 replays and "outer" finishes at outer_order ahead of
    // late_sib before r1:slow finishes.
    let direct_gate = ExecGate::default();
    let slow_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    let wait_slow = slow_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        let wait_slow = wait_slow.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:gate" {
                wait_direct.wait().await;
            } else if arg == "r1:slow" {
                wait_slow.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let r2 = start_run(&steady, &on_end_poll, "r2", json!("r2")).await;
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d2.as_mut());

    steady.engine.resume(&r1).await.unwrap();
    let mut d1 = pin!(steady.engine.drive(&r1));
    assert_waits(d1.as_mut());
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r1.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );

    // Advance 5m -> r2 finishes and releases "outer" -> poll_waiting_pools promotes r1 to Held.
    steady.host.advance(Duration::from_mins(5));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert_waits(d1.as_mut());
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![PoolPlace {
            pool: "outer".to_owned(),
            run: r1.clone(),
            call: "outer".to_owned(),
            held: true,
        }]
    );
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );

    // Open direct gate: a2 replays, "outer" finishes at outer_order ahead of late_sib, then slow finishes.
    direct_gate.open();
    assert_waits(d1.as_mut());
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert!(pool_places(&steady, "outer").await.is_empty());
    slow_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert!(!steady.printed().iter().any(|arg| arg == "r1:wrong_branch"));
    assert!(pool_places(&steady, "outer").await.is_empty());
}

#[tokio::test]
async fn crash_while_holding_reacquired_settled_pool_reenters_and_releases_cleanly() {
    // 1) Crash while holding a reacquired settled Pool with a queued peer r2: on restart,
    // `PoolReplayStart` restores `PoolState::Held { reacquiring: true }` without releasing "outer"
    // early, keeps FIFO ahead of r2 while step("b") runs, then re-settles "outer" and unblocks r2.
    let mut steady = Steady::new();
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () =>
                await step("r2-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r2:work"])).stdout,
                ),
            );
        }
        await within("outer", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
        });
        throw new Error("boom after");
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        await within("outer", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            await step("b", { returns: s.string() }, async () =>
                (await exec("print", ["r1:b"])).stdout,
            );
        });
        return "v2";
        "#,
    )
    .await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:b" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut());
    }
    steady.restart();

    // After crash: r1 still holds "outer" ahead of r2 AND outer.settled stayed intact.
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r1.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );

    // On Drive 3, gate r1:b and verify r1 keeps holding "outer" ahead of r2 while b runs.
    let b_gate = ExecGate::default();
    let wait_b = b_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_b = wait_b.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:b" {
                wait_b.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let mut d1 = pin!(steady.engine.drive(&r1));
    let mut d2 = pin!(steady.engine.drive(&r2));
    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![
            PoolPlace {
                pool: "outer".to_owned(),
                run: r1.clone(),
                call: "outer".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "outer".to_owned(),
                run: r2.clone(),
                call: "outer".to_owned(),
                held: false,
            },
        ]
    );

    // Finish r1:b -> "outer" re-settles after b, releases its place, and unblocks r2.
    b_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(d2.await, Ok(RunState::Completed));
    let b_order = steady.call(&r1, "b").await.settled.unwrap().order;
    assert!(steady.call(&r1, "outer").await.settled.unwrap().order > b_order);
    assert_eq!(steady.run(&r1).await.result, Some(json!("v2")));
    assert_eq!(steady.run(&r2).await.result, Some(json!("r2:work")));
    assert!(pool_places(&steady, "outer").await.is_empty());

    // 2) Crash while holding a reacquired settled Pool, then upgrade to v3 which removes step("b")
    // while keeping `within("outer")`: on Drive 3, `PoolReplayStart` restores
    // `Held { reacquiring: true }`, `finish_replaying_pool` releases the held place (unblocking
    // r2) and closes "outer" at its original settled order ahead of `late_sib`.
    let mut steady = Steady::new();
    let late_gate = ExecGate::default();
    let wait_late = late_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_late = wait_late.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:late_sib" {
                wait_late.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () =>
                await step("r2-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r2:work"])).stdout,
                ),
            );
        }
        let seen = "";
        await Promise.all([
            (async () => {
                await within("outer", { limit: 1 }, async () => {
                    await step("a", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:a"])).stdout,
                    );
                });
                await title(`${Date.now()}:${seen}`);
            })(),
            step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        throw new Error("boom after");
        "#,
    )
    .await;

    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let late_sib_order = steady.call(&r1, "late_sib").await.settled.unwrap().order;
    assert!(outer_order < late_sib_order);
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        await Promise.all([
            (async () => {
                await within("outer", { limit: 1 }, async () => {
                    await step("a", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:a"])).stdout,
                    );
                    await step("b", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:b"])).stdout,
                    );
                });
                await title(`${Date.now()}:${seen}`);
            })(),
            step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return "v2";
        "#,
    )
    .await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:b" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut());
    }
    steady.restart();

    let v3 = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        await Promise.all([
            (async () => {
                await within("outer", { limit: 1 }, async () => {
                    await step("a", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:a"])).stdout,
                    );
                });
                await title(`${Date.now()}:${seen}`);
            })(),
            step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        return "v3";
        "#,
    )
    .await;
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.host.set_workflows(v3);
    steady.engine.upgrade(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.engine.drive(&r2).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("v3")));
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);
    assert_eq!(steady.run(&r2).await.result, Some(json!("r2:work")));
    assert!(pool_places(&steady, "outer").await.is_empty());

    // 3) Crash while holding a reacquired settled Pool, then upgrade to v3 which drops
    // `within("outer")` completely: `release_dropped_held_pools` still releases "outer" for r2.
    let mut steady = Steady::new();
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "r2") {
            return await within("outer", { limit: 1 }, async () =>
                await step("r2-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r2:work"])).stdout,
                ),
            );
        }
        await within("outer", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
        });
        throw new Error("boom");
        "#,
    )
    .await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        await within("outer", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            await step("b", { returns: s.string() }, async () =>
                (await exec("print", ["r1:b"])).stdout,
            );
        });
        return "v2";
        "#,
    )
    .await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:b" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        let mut d2 = pin!(steady.engine.drive(&r2));
        assert_waits(d2.as_mut());
    }
    steady.restart();

    let v3_dropped = load_with(
        "resumeAfter: []",
        r#"
        await step("a", { returns: s.string() }, async () =>
            (await exec("print", ["r1:a"])).stdout,
        );
        return "v3-dropped";
        "#,
    )
    .await;
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.host.set_workflows(v3_dropped);
    steady.engine.upgrade(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.engine.drive(&r2).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("v3-dropped")));
    assert_eq!(steady.run(&r2).await.result, Some(json!("r2:work")));
    assert!(pool_places(&steady, "outer").await.is_empty());
}

#[tokio::test]
async fn reacquiring_pool_resettles_on_changed_error_or_higher_order_inner_settlement() {
    // 1) Changed error/calls on a reacquiring Pool (both `Waiting { reacquiring: true }` when a
    // peer holds "outer" and `Held { reacquiring: true }` when "outer" is free):
    // v1 records `outer: Failed { error: "e1", calls: ["x"], retry: false }`; v2 throws a
    // different unattributed `Error("e2")` (`calls: []`). `finish_replaying_pool` must reject
    // `matches_recorded` and re-settle `outer` with `e2` / `calls: []` so `Drive::culprits` treats
    // `e2` as unattributed and marks `step("caught")` for retry.
    for contended in [true, false] {
        let steady = Steady::new();
        let x_gate = ExecGate::default();
        let wait_x = x_gate.clone();
        steady.host.script_exec(move |request| {
            let wait_x = wait_x.clone();
            async move {
                let arg = request.args.join(" ");
                if arg == "r1:caught" {
                    return Err(stead_engine::HostError::new("caught boom"));
                }
                if arg == "r1:slow" {
                    return Ok(common::printed("slow-late"));
                }
                if arg == "r1:x" {
                    wait_x.wait().await;
                    return Err(stead_engine::HostError::new("e1"));
                }
                Ok(common::printed(&arg))
            }
        });
        let v1 = load_with(
            "resumeAfter: []",
            r#"
            if (payload === "r2") {
                return await within("outer", { limit: 1 }, async () => {
                    await sleep("r2-hold", "5 minutes");
                    return "r2-done";
                });
            }
            try {
                await step("caught", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:caught"])).stdout,
                );
            } catch {}
            let release!: () => void;
            const gate = new Promise<void>((resolve) => {
                release = resolve;
            });
            try {
                await within("outer", { limit: 1 }, async () => {
                    void step("slow", { returns: s.string() }, async () => {
                        const out = (await exec("print", ["r1:slow"])).stdout;
                        if (out === "slow-late") {
                            gate.then(() => {
                                throw new Error("late from slow");
                            });
                        }
                        return out;
                    });
                    await step("x", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:x"])).stdout,
                    );
                });
            } catch {}
            release();
            await null;
            return "v1";
            "#,
        )
        .await;

        let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
        {
            let mut d1 = pin!(steady.engine.drive(&r1));
            assert_waits(d1.as_mut());
            assert!(steady.call(&r1, "slow").await.settled.is_some());
            x_gate.open();
            assert_eq!(d1.await, Ok(RunState::Held));
        }
        let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
        let x_order = steady.call(&r1, "x").await.settled.unwrap().order;
        let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
        assert!(slow_order < x_order && x_order < outer_order);
        assert!(matches!(
            steady.call(&r1, "caught").await.settled.unwrap().outcome,
            CallOutcome::Failed { retry: false, .. }
        ));
        assert!(matches!(
            steady.call(&r1, "outer").await.settled.unwrap().outcome,
            CallOutcome::Failed {
                ref calls,
                retry: false,
                ..
            } if calls == &vec!["x".to_owned()]
        ));

        // Drive 2: v2 catches x and throws an unattributed Error("e2") out of `within("outer")`
        // while `last_delivered_order == x_order < outer_order` (slow stays in-flight when
        // uncontended), isolating the exact `error`/`calls` match check in `finish_replaying_pool`.
        let v2 = load_with(
            "resumeAfter: []",
            r#"
            try {
                await step("caught", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:caught"])).stdout,
                );
            } catch {}
            await within("outer", { limit: 1 }, async () => {
                void step("slow", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:slow"])).stdout,
                );
                try {
                    await step("x", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:x"])).stdout,
                    );
                } catch {}
                throw new Error("e2");
            });
            return "v2";
            "#,
        )
        .await;

        let slow_gate = ExecGate::default();
        let wait_slow = slow_gate.clone();
        steady.host.script_exec(move |request| {
            let wait_slow = wait_slow.clone();
            async move {
                let arg = request.args.join(" ");
                if arg == "r1:slow" {
                    wait_slow.wait().await;
                }
                Ok(common::printed(&arg))
            }
        });
        let r2 = if contended {
            Some(start_run(&steady, &v1, "r2", json!("r2")).await)
        } else {
            None
        };
        let mut d2 = r2.as_ref().map(|id| Box::pin(steady.engine.drive(id)));
        if let Some(d2) = d2.as_mut() {
            assert_waits(d2.as_mut());
        }

        steady.host.set_workflows(v2);
        steady.engine.resume_latest(&r1).await.unwrap();
        if contended {
            assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
        } else {
            let mut d1 = pin!(steady.engine.drive(&r1));
            assert_waits(d1.as_mut());
            // "outer" already threw "e2" and closed the body while r1:slow is in-flight.
            slow_gate.open();
            assert_eq!(d1.await, Ok(RunState::Held));
        }

        // outer must be re-settled with error "e2" and empty calls, NOT stale ("e1", ["x"]).
        assert!(matches!(
            steady.call(&r1, "outer").await.settled.unwrap().outcome,
            CallOutcome::Failed {
                ref error,
                ref calls,
                retry: true,
            } if error.message == "e2" && calls.is_empty()
        ));
        // Because e2 is unattributed, Drive::culprits must mark caught for retry!
        assert!(matches!(
            steady.call(&r1, "caught").await.settled.unwrap().outcome,
            CallOutcome::Failed { retry: true, .. }
        ));

        // Drive 3: v3 succeeds and verifies `caught` actually retries.
        let v3 = load_with(
            "resumeAfter: []",
            r#"
            const c = await step("caught", { returns: s.string() }, async () =>
                (await exec("print", ["r1:caught"])).stdout,
            );
            return c;
            "#,
        )
        .await;
        if let Some(d2) = d2 {
            steady.host.advance(Duration::from_mins(5));
            assert_eq!(d2.await, Ok(RunState::Completed));
        }
        steady
            .host
            .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
        steady.host.set_workflows(v3);
        steady.engine.resume_latest(&r1).await.unwrap();
        assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
        assert_eq!(steady.run(&r1).await.result, Some(json!("r1:caught")));
        assert_eq!(
            steady
                .printed()
                .iter()
                .filter(|arg| arg.as_str() == "r1:caught")
                .count(),
            2
        );
        assert!(pool_places(&steady, "outer").await.is_empty());
    }

    // 2) Higher-order inner settlement on a reacquiring Pool (`last_delivered_order >= settled.order`)
    // even when a lower-order settled step (`a`) replays afterwards: `note_seen_order` keeps the
    // max delivered order, so `outer` re-settles at `next_order` instead of reusing its stale
    // earlier `settled.order`, keeping Drive 3 replay deterministic across crash/restart.
    let mut steady = Steady::new();
    let late_gate = ExecGate::default();
    let wait_late = late_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_late = wait_late.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("slow boom"));
            }
            if arg == "r1:late_sib" {
                wait_late.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        let seen = "";
        let slowOk = false;
        await Promise.all([
            (async () => {
                await within("outer", { limit: 1 }, async () => {
                    try {
                        await step("slow", { returns: s.string() }, async () =>
                            (await exec("print", ["r1:slow"])).stdout,
                        );
                        slowOk = true;
                    } catch {}
                    await step("a", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:a"])).stdout,
                    );
                });
                await title(`${Date.now()}:${seen}`);
                if (slowOk) {
                    await step("after", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:after"])).stdout,
                    );
                }
            })(),
            step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            }),
        ]);
        if (!slowOk) {
            throw new Error("slow did not succeed");
        }
        return `${seen}:${slowOk}`;
        "#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let a_order = steady.call(&r1, "a").await.settled.unwrap().order;
    let outer_order_d1 = steady.call(&r1, "outer").await.settled.unwrap().order;
    let late_sib_order = steady.call(&r1, "late_sib").await.settled.unwrap().order;
    assert!(a_order < outer_order_d1 && outer_order_d1 < late_sib_order);
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 1);

    // Drive 2: advance clock, let `slow` succeed (at order > late_sib_order) while `late_sib`
    // replays ahead of it, then `a` replays at `a_order < outer_order_d1`, then `outer` ends and
    // must re-settle AFTER `slow`, committing `title("${t1}:r1:late_sib")` before crashing in `after`.
    steady.host.advance(Duration::from_mins(5));
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:after" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    steady.engine.resume(&r1).await.unwrap();
    steady.crash_while_waiting(&r1);

    let slow_order_d2 = steady.call(&r1, "slow").await.settled.unwrap().order;
    let outer_order_d2 = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(slow_order_d2 > late_sib_order);
    assert!(outer_order_d2 > slow_order_d2);
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:r1:late_sib").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 2);

    // Drive 3: advance clock and finish `after` -> replay matches Drive 2 identically with no
    // duplicate metadata update!
    steady.host.advance(Duration::from_mins(5));
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(
        steady.run(&r1).await.result,
        Some(json!("r1:late_sib:true"))
    );
    assert_eq!(
        steady.run(&r1).await.title.as_deref(),
        Some(format!("{t1}:r1:late_sib").as_str())
    );
    assert_eq!(metadata_updates(&steady, &r1).await.len(), 2);
    assert!(pool_places(&steady, "outer").await.is_empty());
}

/// A host that holds `stop_agents` open behind an [`ExecGate`] so tests can poll waiters while a
/// cancelled Run's agents are still stopping.
struct GatedStopHost {
    inner: MemoryHost,
    stop_started: Cell<bool>,
    stop_gate: ExecGate,
}

impl WorkflowHost for GatedStopHost {
    type JournalError = MemoryJournalError;
    type Tx<'t> = MemoryTx;

    async fn transact<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut MemoryTx) -> Result<T, MemoryJournalError> + Send + 'static,
    ) -> Result<T, MemoryJournalError> {
        self.inner.transact(work).await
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
        self.stop_started.set(true);
        self.stop_gate.wait().await;
        self.inner.stop_agents(run).await
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput, HostError> {
        self.inner.exec(request).await
    }
}

impl GatedStopHost {
    fn new(stop_gate: ExecGate) -> Rc<Self> {
        Rc::new(Self {
            inner: MemoryHost::new(),
            stop_started: Cell::new(false),
            stop_gate,
        })
    }

    fn record_execs(
        &self,
        exec_gate: ExecGate,
        immediate: Option<&'static str>,
    ) -> Arc<Mutex<Vec<String>>> {
        let started_execs: Arc<Mutex<Vec<String>>> = Arc::default();
        let recorded = Arc::clone(&started_execs);
        self.inner.script_exec(move |request| {
            let exec_gate = exec_gate.clone();
            let recorded = Arc::clone(&recorded);
            let label = request.args.join(" ");
            async move {
                recorded.lock().unwrap().push(label.clone());
                if immediate != Some(label.as_str()) {
                    exec_gate.wait().await;
                }
                Ok(common::printed(&label))
            }
        });
        started_execs
    }
}

async fn pool_places_on(host: &MemoryHost, pool: &'static str) -> Vec<PoolPlace> {
    host.transact(move |tx| tx.pool_places(pool)).await.unwrap()
}

async fn start_workflow_run(
    engine: &Engine<GatedStopHost>,
    id: &str,
    workflow: &str,
    payload: serde_json::Value,
) -> RunId {
    engine
        .start(NewRun {
            id: RunId::new(id),
            workflow: workflow.to_owned(),
            key: None,
            payload,
            subject: None,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn cancelling_pool_holder_keeps_place_until_stop_agents_finishes() {
    let stop_gate = ExecGate::default();
    let exec_gate = ExecGate::default();
    let host = GatedStopHost::new(stop_gate.clone());
    let started_execs = host.record_execs(exec_gate.clone(), None);
    let folder = load_with(
        "",
        r#"
        return await within("p0", { limit: 1 }, async () => {
            return await step("work", { returns: s.string() }, async () =>
                (await exec("print", [payload])).stdout,
            );
        });
        "#,
    )
    .await;
    host.inner.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));
    let r0 = start_workflow_run(&engine, "r0", "example", json!("r0")).await;
    let r1 = start_workflow_run(&engine, "r1", "example", json!("r1")).await;

    let mut d0 = pin!(engine.drive(&r0));
    let mut d1 = pin!(engine.drive(&r1));
    assert_waits(d0.as_mut());
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0"]);
    host.inner.take_woken();

    // Cancel holder r0 while its exec is still in flight and r1 is queued on p0.
    assert_eq!(
        engine.cancel(&r0, "cancel holder").await,
        Ok(RunState::Running)
    );
    assert_eq!(host.inner.take_woken(), std::slice::from_ref(&r0));

    assert_eq!(
        pool_places_on(&host.inner, "p0").await,
        [
            PoolPlace {
                pool: "p0".to_owned(),
                run: r0.clone(),
                call: "p0".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "p0".to_owned(),
                run: r1.clone(),
                call: "p0".to_owned(),
                held: false,
            },
        ]
    );

    // Polling waiter r1 before holder r0 must NOT let r1 acquire p0 or start its exec.
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0"]);

    // Polling r0 drops its body Drive and blocks inside stop_agents; p0 must stay held until it returns.
    assert_waits(d0.as_mut());
    assert!(host.stop_started.get());
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0"]);

    // Once stop_agents succeeds, r0 releases p0, wakes r1, and finishes cleanly.
    stop_gate.open();
    assert_eq!(d0.await, Ok(RunState::Cancelled));
    assert_eq!(host.inner.take_woken(), std::slice::from_ref(&r1));

    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0", "r1"]);
    exec_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert!(pool_places_on(&host.inner, "p0").await.is_empty());
}

#[tokio::test]
async fn cancelling_pool_holder_with_broken_source_keeps_place_until_stop_agents_finishes() {
    let stop_gate = ExecGate::default();
    let exec_gate = ExecGate::default();
    let host = GatedStopHost::new(stop_gate.clone());
    let started_execs = host.record_execs(exec_gate.clone(), None);
    let folder = load_with(
        "",
        r#"
        return await within("p0", { limit: 1 }, async () => {
            return await step("work", { returns: s.string() }, async () =>
                (await exec("print", [payload])).stdout,
            );
        });
        "#,
    )
    .await;
    host.inner.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));
    let r0 = start_workflow_run(&engine, "r0", "example", json!("r0")).await;
    let r1 = start_workflow_run(&engine, "r1", "example", json!("r1")).await;

    let mut d0 = pin!(engine.drive(&r0));
    let mut d1 = pin!(engine.drive(&r1));
    assert_waits(d0.as_mut());
    assert_waits(d1.as_mut());
    host.inner.take_woken();

    // Corrupt r0's pinned version so `JsRun::open` fails during cancellation reload.
    let r0_id = r0.clone();
    host.inner
        .transact(move |tx| {
            let version = tx.run(&r0_id)?.unwrap().version;
            let mut source = tx.version(&version)?.unwrap();
            for text in source.sources.values_mut() {
                "throw new Error('refused');".clone_into(text);
            }
            tx.put_version(&source)
        })
        .await
        .unwrap();

    assert_eq!(
        engine.cancel(&r0, "cancel broken").await,
        Ok(RunState::Running)
    );
    assert_eq!(host.inner.take_woken(), std::slice::from_ref(&r0));
    assert_waits(d0.as_mut());
    assert!(host.stop_started.get());
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0"]);

    stop_gate.open();
    assert_eq!(d0.await, Ok(RunState::Paused));
    assert_eq!(host.inner.take_woken(), std::slice::from_ref(&r1));
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0", "r1"]);

    exec_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert!(pool_places_on(&host.inner, "p0").await.is_empty());
}

#[tokio::test]
async fn cancelling_pool_holder_with_on_end_clears_unentered_pools_and_wakes_waiter_once() {
    let stop_gate = ExecGate::default();
    let exec_gate = ExecGate::default();
    let host = GatedStopHost::new(stop_gate.clone());
    let started_execs = host.record_execs(exec_gate.clone(), Some("cleanup"));
    let folder = load_with(
        r#"async onEnd(payload: any) {
            if (payload === "r0") {
                await within("p1", { limit: 1 }, async () => {
                    await step("cleanup", { returns: s.string() }, async () =>
                        (await exec("print", ["cleanup"])).stdout,
                    );
                });
            }
        },"#,
        r#"
        return await within("p0", { limit: 1 }, async () => {
            return await step("work", { returns: s.string() }, async () =>
                (await exec("print", [payload])).stdout,
            );
        });
        "#,
    )
    .await;
    host.inner.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));
    let r0 = start_workflow_run(&engine, "r0", "example", json!("r0")).await;
    let r1 = start_workflow_run(&engine, "r1", "example", json!("r1")).await;

    let mut d0 = pin!(engine.drive(&r0));
    let mut d1 = pin!(engine.drive(&r1));
    assert_waits(d0.as_mut());
    assert_waits(d1.as_mut());
    host.inner.take_woken();

    // Cancel r0 while r1 waits on p0; neither body exec nor stop_agents has released p0 yet.
    assert_eq!(
        engine.cancel(&r0, "cancel holder").await,
        Ok(RunState::Running)
    );
    assert_eq!(host.inner.take_woken(), std::slice::from_ref(&r0));
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0"]);

    assert_waits(d0.as_mut());
    assert!(host.stop_started.get());
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0"]);

    // Once stop_agents finishes, r0 releases p0, clears `unentered_held_pools` so onEnd does not
    // wake r1 a second time via `release_dropped_held_pools`, and runs onEnd's own Pool cleanly.
    stop_gate.open();
    assert_eq!(d0.await, Ok(RunState::Cancelled));
    assert_eq!(host.inner.take_woken(), std::slice::from_ref(&r1));
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["r0", "cleanup", "r1"]);

    exec_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert!(pool_places_on(&host.inner, "p0").await.is_empty());
    assert!(pool_places_on(&host.inner, "p1").await.is_empty());
}

#[tokio::test]
async fn step_cancel_of_pool_holder_keeps_held_pool_and_releases_unheld_pool() {
    let exec_gate = ExecGate::default();
    let blocker_gate = ExecGate::default();
    let stop_gate = ExecGate::default();
    let host = GatedStopHost::new(stop_gate.clone());
    let started_execs: Arc<Mutex<Vec<String>>> = Arc::default();
    {
        let exec_gate = exec_gate.clone();
        let blocker_gate = blocker_gate.clone();
        let started_execs = Arc::clone(&started_execs);
        host.inner.script_exec(move |request| {
            let exec_gate = exec_gate.clone();
            let blocker_gate = blocker_gate.clone();
            let started_execs = Arc::clone(&started_execs);
            let label = request.args.join(" ");
            async move {
                started_execs.lock().unwrap().push(label.clone());
                if label == "blocker" {
                    blocker_gate.wait().await;
                } else {
                    exec_gate.wait().await;
                }
                Ok(common::printed(&label))
            }
        });
    }
    let folder = load(
        r#"import { workflow, step, within, exec, cancel, s } from "stead";
const holder = workflow("holder", {}, async (payload: any) => {
    if (payload === "r0") {
        // Hold p0 while simultaneously queuing (unheld) on p1.
        return await within("p0", { limit: 1 }, async () => {
            const p1 = within("p1", { limit: 1 }, async () => {
                return await step("p1-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r0-p1"])).stdout,
                );
            });
            const p0 = step("p0-work", { returns: s.string() }, async () =>
                (await exec("print", ["r0-p0"])).stdout,
            );
            return `${await p0}:${await p1}`;
        });
    }
    if (payload === "blocker" || payload === "r2") {
        return await within("p1", { limit: 1 }, async () => {
            return await step("work", { returns: s.string() }, async () =>
                (await exec("print", [payload])).stdout,
            );
        });
    }
    return await within("p0", { limit: 1 }, async () => {
        return await step("work", { returns: s.string() }, async () =>
            (await exec("print", [payload])).stdout,
        );
    });
});
const canceller = workflow("canceller", {}, async (target: any) => {
    await step("cancel", {}, () => cancel(target, "superseded"));
});
export default [holder, canceller];"#,
    )
    .await;
    host.inner.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));

    let blocker = start_workflow_run(&engine, "blocker", "holder", json!("blocker")).await;
    let r0 = start_workflow_run(&engine, "r0", "holder", json!("r0")).await;
    let r1 = start_workflow_run(&engine, "r1", "holder", json!("r1")).await;
    let r2 = start_workflow_run(&engine, "r2", "holder", json!("r2")).await;
    let canceller = start_workflow_run(&engine, "canceller", "canceller", json!("r0")).await;

    let mut d_blocker = pin!(engine.drive(&blocker));
    let mut d0 = pin!(engine.drive(&r0));
    let mut d1 = pin!(engine.drive(&r1));
    let mut d2 = pin!(engine.drive(&r2));
    assert_waits(d_blocker.as_mut());
    assert_waits(d0.as_mut());
    assert_waits(d1.as_mut());
    assert_waits(d2.as_mut());
    host.inner.take_woken();

    // StepWrite::Cancel cancels r0: unheld queued p1 entry is removed (unblocking r2 behind it),
    // while held p0 entry stays reserved until r0 stops agents.
    assert_eq!(engine.drive(&canceller).await, Ok(RunState::Completed));
    assert_eq!(host.inner.take_woken(), [r0.clone(), r2.clone()]);
    assert_eq!(
        pool_places_on(&host.inner, "p0").await,
        [
            PoolPlace {
                pool: "p0".to_owned(),
                run: r0.clone(),
                call: "p0".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "p0".to_owned(),
                run: r1.clone(),
                call: "p0".to_owned(),
                held: false,
            },
        ]
    );
    assert_eq!(
        pool_places_on(&host.inner, "p1").await,
        [
            PoolPlace {
                pool: "p1".to_owned(),
                run: blocker.clone(),
                call: "p1".to_owned(),
                held: true,
            },
            PoolPlace {
                pool: "p1".to_owned(),
                run: r2.clone(),
                call: "p1".to_owned(),
                held: false,
            },
        ]
    );

    // Polling r1 before r0 does not let r1 acquire p0; releasing blocker immediately lets r2 acquire p1.
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["blocker", "r0-p0"]);
    blocker_gate.open();
    assert_eq!(d_blocker.await, Ok(RunState::Completed));
    assert_waits(d2.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["blocker", "r0-p0", "r2"]);

    // While r0 is blocked inside stop_agents, r1 still cannot acquire p0.
    assert_waits(d0.as_mut());
    assert!(host.stop_started.get());
    assert_waits(d1.as_mut());
    assert_eq!(*started_execs.lock().unwrap(), ["blocker", "r0-p0", "r2"]);

    stop_gate.open();
    assert_eq!(d0.await, Ok(RunState::Cancelled));
    assert_waits(d1.as_mut());
    exec_gate.open();
    assert_eq!(d1.await, Ok(RunState::Completed));
    assert_eq!(d2.await, Ok(RunState::Completed));
    assert!(pool_places_on(&host.inner, "p0").await.is_empty());
    assert!(pool_places_on(&host.inner, "p1").await.is_empty());
}

#[tokio::test]
async fn resume_latest_replaying_pool_commits_changed_error_and_calls() {
    // R8-1 Trigger 1A: v2 catches `x` inside `outer` and throws unattributed `Error("e2")`
    // without reacquiring `outer`. `outer` must commit `e2` with `calls: []` instead of keeping
    // stale `e1` / `calls: ["x"]`, so `culprits` treats the throw as unclear and retries `caught`.
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if matches!(arg.as_str(), "caught" | "x" | "boom") {
            return Err(stead_engine::HostError::new(match arg.as_str() {
                "x" => "e1",
                other => other,
            }));
        }
        Ok(common::printed(&arg))
    });
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        try {
            await step("caught", { returns: s.string() }, async () =>
                (await exec("print", ["caught"])).stdout,
            );
        } catch {}
        try {
            await within("outer", { limit: 1 }, async () => {
                await step("x", { returns: s.string() }, async () =>
                    (await exec("print", ["x"])).stdout,
                );
            });
        } catch {}
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["boom"])).stdout,
        );
        "#,
    )
    .await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));

    assert!(matches!(
        steady.call(&r1, "caught").await.settled.unwrap().outcome,
        CallOutcome::Failed { retry: false, .. }
    ));
    let v1_outer = steady.call(&r1, "outer").await.settled.unwrap();
    assert!(matches!(
        &v1_outer.outcome,
        CallOutcome::Failed { error, calls, retry: false }
            if error.message.contains("e1") && calls == &["x"]
    ));

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        try {
            await step("caught", { returns: s.string() }, async () =>
                (await exec("print", ["caught"])).stdout,
            );
        } catch {}
        await within("outer", { limit: 1 }, async () => {
            try {
                await step("x", { returns: s.string() }, async () =>
                    (await exec("print", ["x"])).stdout,
                );
            } catch {}
            throw new Error("e2");
        });
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));

    let v2_outer = steady.call(&r1, "outer").await.settled.unwrap();
    assert!(
        v2_outer.order > v1_outer.order,
        "expected outer to re-settle at a newer order: v1={}, v2={}",
        v1_outer.order,
        v2_outer.order
    );
    assert!(
        matches!(
            &v2_outer.outcome,
            CallOutcome::Failed { error, calls, retry: true }
                if error.message.contains("e2") && calls.is_empty()
        ),
        "unexpected outer outcome: {:?}",
        v2_outer.outcome
    );
    assert!(
        matches!(
            steady.call(&r1, "caught").await.settled.unwrap().outcome,
            CallOutcome::Failed { retry: true, .. }
        ),
        "expected caught to be marked retry: true when outer threw unattributed e2"
    );
    assert!(
        matches!(
            steady.call(&r1, "x").await.settled.unwrap().outcome,
            CallOutcome::Failed { retry: true, .. }
        ),
        "expected x to be marked retry: true when outer threw unattributed e2"
    );
}

#[tokio::test]
async fn resume_latest_replaying_pool_commits_flipped_and_out_of_order_outcomes() {
    // R8-1 Trigger 1B: Failed -> Done, Done -> Failed, and Done -> Done with
    // `last_delivered_order >= settled.order` on `resume_latest` without reacquiring `outer`, plus
    // ensuring no Pool place is released (no spurious wake of a queued peer) when matching or
    // re-settling.

    // 1) Failed -> Done without reacquiring.
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if matches!(arg.as_str(), "x" | "boom") {
            return Err(stead_engine::HostError::new(if arg == "x" {
                "e1"
            } else {
                "boom"
            }));
        }
        Ok(common::printed(&arg))
    });
    let v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder" || payload === "r2") {
            return await within("outer", { limit: 1 }, async () =>
                await step("work", { returns: s.string() }, async () =>
                    (await exec("print", [payload])).stdout,
                ),
            );
        }
        try {
            await within("outer", { limit: 1 }, async () => {
                await step("x", { returns: s.string() }, async () =>
                    (await exec("print", ["x"])).stdout,
                );
            });
        } catch {}
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["boom"])).stdout,
        );
        "#,
    )
    .await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    let v1_outer = steady.call(&r1, "outer").await.settled.unwrap();
    assert!(matches!(
        v1_outer.outcome,
        CallOutcome::Failed { retry: false, .. }
    ));

    // Hold "outer" with `holder` and queue `r2` behind it so any spurious `release_pool_place`
    // would wake `r2`.
    let hold_gate = ExecGate::default();
    let wait_hold = hold_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_hold = wait_hold.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "holder" {
                wait_hold.wait().await;
            }
            if matches!(arg.as_str(), "x" | "boom") {
                return Err(stead_engine::HostError::new(if arg == "x" {
                    "e1"
                } else {
                    "boom"
                }));
            }
            Ok(common::printed(&arg))
        }
    });
    let holder = start_run(&steady, &v1, "holder", json!("holder")).await;
    let r2 = start_run(&steady, &v1, "r2", json!("r2")).await;
    let mut d_holder = pin!(steady.engine.drive(&holder));
    let mut d_r2 = pin!(steady.engine.drive(&r2));
    assert_waits(d_holder.as_mut());
    assert_waits(d_r2.as_mut());
    steady.host.take_woken();

    let v2 = load_with(
        "resumeAfter: []",
        r#"
        await within("outer", { limit: 1 }, async () => {
            try {
                await step("x", { returns: s.string() }, async () =>
                    (await exec("print", ["x"])).stdout,
                );
            } catch {}
        });
        throw new Error("after");
        "#,
    )
    .await;
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert!(!steady.host.take_woken().contains(&r2));

    let v2_outer = steady.call(&r1, "outer").await.settled.unwrap();
    assert!(v2_outer.order > v1_outer.order);
    assert_eq!(v2_outer.outcome, CallOutcome::Done { value: None });

    hold_gate.open();
    assert_eq!(d_holder.await, Ok(RunState::Completed));
    assert_eq!(d_r2.await, Ok(RunState::Completed));

    // 2) Done -> Failed without reacquiring.
    let steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "boom" {
            return Err(stead_engine::HostError::new("boom"));
        }
        Ok(common::printed(&arg))
    });
    let done_v1 = load_with(
        "resumeAfter: []",
        r#"
        await within("outer", { limit: 1 }, async () => {
            await step("x", { returns: s.string() }, async () =>
                (await exec("print", ["x"])).stdout,
            );
        });
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["boom"])).stdout,
        );
        "#,
    )
    .await;
    let r1 = start_run(&steady, &done_v1, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    let v1_outer = steady.call(&r1, "outer").await.settled.unwrap();
    assert_eq!(v1_outer.outcome, CallOutcome::Done { value: None });

    let fail_v2 = load_with(
        "resumeAfter: []",
        r#"
        await within("outer", { limit: 1 }, async () => {
            await step("x", { returns: s.string() }, async () =>
                (await exec("print", ["x"])).stdout,
            );
            throw new Error("inner fail");
        });
        "#,
    )
    .await;
    steady.host.set_workflows(fail_v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));

    let v2_outer = steady.call(&r1, "outer").await.settled.unwrap();
    assert!(v2_outer.order > v1_outer.order);
    assert!(
        matches!(
            &v2_outer.outcome,
            CallOutcome::Failed { error, calls, retry: true }
                if error.message.contains("inner fail") && calls.is_empty()
        ),
        "unexpected outer outcome: {:?}",
        v2_outer.outcome
    );

    // 3) Unchanged outcome (`Done -> Done`) with `last_delivered_order >= settled.order` without
    // reacquiring must re-settle at a newer order (and not wake queued peers).
    let steady = Steady::new();
    let late_gate = ExecGate::default();
    let wait_late = late_gate.clone();
    let hold_gate = ExecGate::default();
    let wait_hold = hold_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_late = wait_late.clone();
        let wait_hold = wait_hold.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "late_sib" {
                wait_late.wait().await;
            } else if arg == "holder" {
                wait_hold.wait().await;
            } else if arg == "boom" {
                return Err(stead_engine::HostError::new("boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let order_v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder" || payload === "r2") {
            return await within("outer", { limit: 1 }, async () =>
                await step("work", { returns: s.string() }, async () =>
                    (await exec("print", [payload])).stdout,
                ),
            );
        }
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["a"])).stdout,
                );
            }),
            step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["late_sib"])).stdout,
            ),
        ]);
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["boom"])).stdout,
        );
        "#,
    )
    .await;
    let r1 = start_run(&steady, &order_v1, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let v1_outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let late_sib_order = steady.call(&r1, "late_sib").await.settled.unwrap().order;
    assert!(v1_outer_order < late_sib_order);

    let holder = start_run(&steady, &order_v1, "holder", json!("holder")).await;
    let r2 = start_run(&steady, &order_v1, "r2", json!("r2")).await;
    let mut d_holder = pin!(steady.engine.drive(&holder));
    let mut d_r2 = pin!(steady.engine.drive(&r2));
    assert_waits(d_holder.as_mut());
    assert_waits(d_r2.as_mut());
    steady.host.take_woken();

    let order_v2 = load_with(
        "resumeAfter: []",
        r#"
        let resolveLate!: () => void;
        const lateDone = new Promise<void>((r) => { resolveLate = r; });
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                await step("a", { returns: s.string() }, async () =>
                    (await exec("print", ["a"])).stdout,
                );
                await lateDone;
            }),
            step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["late_sib"])).stdout,
            ).then(() => resolveLate()),
        ]);
        throw new Error("after");
        "#,
    )
    .await;
    steady.host.set_workflows(order_v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert!(!steady.host.take_woken().contains(&r2));
    let v2_outer = steady.call(&r1, "outer").await.settled.unwrap();
    assert!(
        v2_outer.order > late_sib_order,
        "expected outer to re-settle after late_sib ({late_sib_order}), got {}",
        v2_outer.order
    );
    assert_eq!(v2_outer.outcome, CallOutcome::Done { value: None });

    hold_gate.open();
    assert_eq!(d_holder.await, Ok(RunState::Completed));
    assert_eq!(d_r2.await, Ok(RunState::Completed));

    // 4) Matching outcome (`Done -> Done`) with `last_delivered_order < settled.order` without
    // reacquiring keeps the original `settled.order` and does not wake queued peers.
    let steady = Steady::new();
    let hold_gate = ExecGate::default();
    let wait_hold = hold_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_hold = wait_hold.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "holder" {
                wait_hold.wait().await;
            } else if arg == "boom" {
                return Err(stead_engine::HostError::new("boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let match_v1 = load_with(
        "resumeAfter: []",
        r#"
        if (payload === "holder" || payload === "r2") {
            return await within("outer", { limit: 1 }, async () =>
                await step("work", { returns: s.string() }, async () =>
                    (await exec("print", [payload])).stdout,
                ),
            );
        }
        await within("outer", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["a"])).stdout,
            );
        });
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["boom"])).stdout,
        );
        "#,
    )
    .await;
    let r1 = start_run(&steady, &match_v1, "r1", json!("r1")).await;
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    let v1_outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;

    let holder = start_run(&steady, &match_v1, "holder", json!("holder")).await;
    let r2 = start_run(&steady, &match_v1, "r2", json!("r2")).await;
    let mut d_holder = pin!(steady.engine.drive(&holder));
    let mut d_r2 = pin!(steady.engine.drive(&r2));
    assert_waits(d_holder.as_mut());
    assert_waits(d_r2.as_mut());
    steady.host.take_woken();

    let match_v2 = load_with(
        "resumeAfter: []",
        r#"
        await within("outer", { limit: 1 }, async () => {
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["a"])).stdout,
            );
        });
        return "matched";
        "#,
    )
    .await;
    steady.host.set_workflows(match_v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert!(!steady.host.take_woken().contains(&r2));
    let v2_outer = steady.call(&r1, "outer").await.settled.unwrap();
    assert_eq!(v2_outer.order, v1_outer_order);
    assert_eq!(v2_outer.outcome, CallOutcome::Done { value: None });

    hold_gate.open();
    assert_eq!(d_holder.await, Ok(RunState::Completed));
    assert_eq!(d_r2.await, Ok(RunState::Completed));
}

#[tokio::test]
async fn crash_replay_pool_end_marks_concurrent_failed_siblings_for_retry() {
    // R8-1 Trigger 2: after crash recovery, `Recorded::PoolEnd("p1")` must add failed `p1` to
    // `failed_beside_others` when sibling `s2` is still open, and `has_other_open_calls` must count
    // open Pools in `PoolState::Replaying` when sibling `s1` fails beside `p2`.

    // 1) Failed Pool `p1` ends via `Recorded::PoolEnd` while sibling step `s2` is open.
    let mut steady = Steady::new();
    let s2_gate = ExecGate::default();
    let wait_s2 = s2_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_s2 = wait_s2.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "s0" {
                return Err(stead_engine::HostError::new("s0 boom"));
            }
            if arg == "s2" {
                wait_s2.wait().await;
                return Err(stead_engine::HostError::new("s2 boom"));
            }
            if arg == "crash_here" {
                std::future::pending::<()>().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load_with(
        "resumeAfter: []",
        r#"
        let s0Err: unknown;
        try {
            await step("s0", { returns: s.string() }, async () =>
                (await exec("print", ["s0"])).stdout,
            );
        } catch (err) {
            s0Err = err;
        }
        let p1Err: unknown;
        let s2Err: unknown;
        await Promise.all([
            within("p1", { limit: 1 }, async () => {
                if (s0Err) throw new Error("wrap", { cause: s0Err });
            }).catch((err) => {
                p1Err = err;
            }),
            step("s2", { returns: s.string() }, async () =>
                (await exec("print", ["s2"])).stdout,
            ).catch((err) => {
                s2Err = err;
            }),
        ]);
        await step("crash_here", { returns: s.string() }, async () =>
            (await exec("print", ["crash_here"])).stdout,
        );
        if (p1Err) throw p1Err;
        if (s2Err) throw s2Err;
        return "ok";
        "#,
    )
    .await;
    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "p1").await.settled.is_some());
        s2_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "s2").await.settled.is_some());
    }
    steady.restart();
    assert!(
        steady.call(&r1, "p1").await.settled.unwrap().order
            < steady.call(&r1, "s2").await.settled.unwrap().order
    );

    // Drive 2 after restart: `crash_here` succeeds, `throw p1Err` holds the Run; `s2` must be
    // marked `retry: true` just as without a crash.
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "s0" {
            return Err(stead_engine::HostError::new("s0 boom"));
        }
        if arg == "s2" {
            return Err(stead_engine::HostError::new("s2 boom"));
        }
        Ok(common::printed(&arg))
    });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert!(
        matches!(
            steady.call(&r1, "s2").await.settled.unwrap().outcome,
            CallOutcome::Failed { retry: true, .. }
        ),
        "expected s2 to be marked retry: true when p1 failed beside it on replay"
    );

    // Drive 3 (`resume`): `s0`, `p1`, and `s2` all retry and succeed.
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("ok")));

    // 2) Symmetric: sibling step `s1` replays failure via `settle` while `p2` is open solely in
    // `PoolState::Replaying` (no other call pending or running).
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "s1" {
            return Err(stead_engine::HostError::new("s1 boom"));
        }
        if arg == "p2b" {
            return Err(stead_engine::HostError::new("p2b boom"));
        }
        if arg == "crash_here" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let symmetric = load_with(
        "resumeAfter: []",
        r#"
        let releaseP2!: () => void;
        const p2Gate = new Promise<void>((r) => { releaseP2 = r; });
        let s1Err: unknown;
        let p2Err: unknown;
        await Promise.all([
            within("p2", { limit: 1 }, async () => {
                await p2Gate;
                await step("p2b", { returns: s.string() }, async () =>
                    (await exec("print", ["p2b"])).stdout,
                );
            }).catch((err) => {
                p2Err = err;
            }),
            step("s1", { returns: s.string() }, async () =>
                (await exec("print", ["s1"])).stdout,
            ).catch((err) => {
                s1Err = err;
            }).finally(() => {
                releaseP2();
            }),
        ]);
        await step("crash_here", { returns: s.string() }, async () =>
            (await exec("print", ["crash_here"])).stdout,
        );
        if (s1Err) throw s1Err;
        if (p2Err) throw p2Err;
        return "ok";
        "#,
    )
    .await;
    let r1 = start_run(&steady, &symmetric, "r1", json!("r1")).await;
    steady.crash_while_waiting(&r1);
    assert!(
        steady.call(&r1, "s1").await.settled.unwrap().order
            < steady.call(&r1, "p2b").await.settled.unwrap().order
    );

    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "s1" {
            return Err(stead_engine::HostError::new("s1 boom"));
        }
        if arg == "p2b" {
            return Err(stead_engine::HostError::new("p2b boom"));
        }
        Ok(common::printed(&arg))
    });
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Held));
    assert!(
        matches!(
            steady.call(&r1, "p2b").await.settled.unwrap().outcome,
            CallOutcome::Failed { retry: true, .. }
        ),
        "expected p2b to be marked retry: true when s1 failed beside Replaying p2"
    );
    assert!(
        matches!(
            steady.call(&r1, "p2").await.settled.unwrap().outcome,
            CallOutcome::Failed { retry: true, .. }
        ),
        "expected p2 to be marked retry: true when s1 failed beside Replaying p2"
    );

    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    steady.engine.resume(&r1).await.unwrap();
    assert_eq!(steady.engine.drive(&r1).await, Ok(RunState::Completed));
    assert_eq!(steady.run(&r1).await.result, Some(json!("ok")));
}

#[tokio::test]
async fn on_end_held_reacquiring_pool_defers_higher_order_retry_in_next_runnable_call() {
    // R8-2 Trigger A: in `onEnd`, `slow` (order < outer) promotes `outer` to
    // `Held { reacquiring: true }`, `late` (order > outer) is deferred by `should_defer_retry`,
    // and then `await exec("r1:gate")` sets `open_top_level_host_calls = 1`. `next_runnable_call`
    // must keep deferring `late` until `r1:gate` finishes so `outer` closes at its recorded order
    // ahead of `late_sib`.
    let steady = Steady::new();
    let late_gate = ExecGate::default();
    let wait_late = late_gate.clone();
    let late_sib_gate = ExecGate::default();
    let wait_late_sib = late_sib_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_late = wait_late.clone();
        let wait_late_sib = wait_late_sib.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("slow boom"));
            }
            if arg == "r1:late" {
                wait_late.wait().await;
                return Err(stead_engine::HostError::new("late boom"));
            }
            if arg == "r1:late_sib" {
                wait_late_sib.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load(
        r#"import { workflow, step, within, title, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        let seen = "";
        let slowP: Promise<string> | undefined;
        let lateP: Promise<string> | undefined;
        let lateSibP: Promise<void> | undefined;
        await within("outer", { limit: 1 }, async () => {
            slowP = step("slow", { returns: s.string() }, async () =>
                (await exec("print", ["r1:slow"])).stdout,
            );
            lateP = step("late", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late"])).stdout,
            );
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            await exec("print", ["r1:gate"]);
            lateSibP = step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            });
            await step("a2", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a2"])).stdout,
            );
        });
        await title(`${Date.now()}:${seen}`);
        if (seen === "") {
            await step("before_late", { returns: s.string() }, async () =>
                (await exec("print", ["r1:before_late"])).stdout,
            );
        } else {
            await step("wrong_branch", { returns: s.string() }, async () =>
                (await exec("print", ["r1:wrong_branch"])).stdout,
            );
        }
        await lateSibP;
        await Promise.all([slowP, lateP]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "before_late").await.settled.is_some());
        late_sib_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "late_sib").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let before_late_order = steady.call(&r1, "before_late").await.settled.unwrap().order;
    let late_sib_order = steady.call(&r1, "late_sib").await.settled.unwrap().order;
    let late_order = steady.call(&r1, "late").await.settled.unwrap().order;
    assert!(slow_order < outer_order);
    assert!(outer_order < before_late_order);
    assert!(before_late_order < late_sib_order);
    assert!(late_sib_order < late_order);
    let updates_before = metadata_updates(&steady, &r1).await;
    assert_eq!(updates_before.len(), 1);
    assert_eq!(
        updates_before[0].change,
        MetadataChange::Title(format!("{t1}:"))
    );

    // Drive 2: `r1:gate` is slower than `r1:late`; `r1:late` must wait until `r1:gate` ends.
    let gate = ExecGate::default();
    let wait_gate = gate.clone();
    let slow_done_gate = ExecGate::default();
    let wait_slow_done = slow_done_gate.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_gate = wait_gate.clone();
        let wait_slow_done = wait_slow_done.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "r1:gate" {
                wait_gate.wait().await;
            } else if arg == "r1:slow" {
                wait_slow_done.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(
            !started.lock().unwrap().contains(&"r1:late".to_owned()),
            "expected r1:late to wait while r1:gate is in flight in Held {{ reacquiring: true }}"
        );
        gate.open();
        assert_waits(d2.as_mut());
        slow_done_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }

    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    let updates_after = metadata_updates(&steady, &r1).await;
    assert_eq!(updates_after.len(), 1);
    assert_eq!(
        updates_after[0].change,
        MetadataChange::Title(format!("{t1}:"))
    );
    assert!(!steady.printed().contains(&"r1:wrong_branch".to_owned()));
}

#[tokio::test]
async fn on_end_held_reacquiring_pool_defers_retry_after_crash_in_should_defer_retry() {
    // R8-2 Trigger B: after Drive 2 crashes while holding `outer` (`unentered_held_pools`) with
    // `slow` still marked `retry: true`, Drive 3 restores `PoolState::Held { reacquiring: true }`
    // directly. An unawaited retried `slow` (`order < outer`) queued while `r1:gate` is in flight
    // must stay deferred until `r1:gate` ends, in both `should_defer_retry` and
    // `next_runnable_call`.
    let mut steady = Steady::new();
    let late_sib_gate = ExecGate::default();
    let wait_late_sib = late_sib_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_late_sib = wait_late_sib.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:mode" {
                return Ok(common::printed("1"));
            }
            if arg == "r1:slow" {
                return Err(stead_engine::HostError::new("slow boom"));
            }
            if arg == "r1:late_sib" {
                wait_late_sib.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load(
        r#"import { workflow, step, within, title, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        const mode = (await exec("print", ["r1:mode"])).stdout;
        let seen = "";
        let slowP: Promise<string> | undefined;
        let lateSibP: Promise<void> | undefined;
        await within("outer", { limit: 1 }, async () => {
            if (mode === "2") {
                await step("hold_pool", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:hold_pool"])).stdout,
                );
                return;
            }
            const gateP = exec("print", ["r1:gate"]);
            slowP = step("slow", { returns: s.string() }, async () =>
                (await exec("print", ["r1:slow"])).stdout,
            );
            await step("a", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a"])).stdout,
            );
            await gateP;
            await step("mid", { returns: s.string() }, async () =>
                (await exec("print", ["r1:mid"])).stdout,
            );
            await exec("print", ["r1:hold"]);
            lateSibP = step("late_sib", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late_sib"])).stdout,
            ).then((v) => {
                seen = v;
            });
            await step("a2", { returns: s.string() }, async () =>
                (await exec("print", ["r1:a2"])).stdout,
            );
        });
        await title(`${Date.now()}:${seen}`);
        if (seen === "") {
            await step("before_late", { returns: s.string() }, async () =>
                (await exec("print", ["r1:before_late"])).stdout,
            );
        } else {
            await step("wrong_branch", { returns: s.string() }, async () =>
                (await exec("print", ["r1:wrong_branch"])).stdout,
            );
        }
        await lateSibP;
        await slowP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "before_late").await.settled.is_some());
        late_sib_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let slow_order = steady.call(&r1, "slow").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let before_late_order = steady.call(&r1, "before_late").await.settled.unwrap().order;
    let late_sib_order = steady.call(&r1, "late_sib").await.settled.unwrap().order;
    assert!(slow_order < outer_order);
    assert!(outer_order < before_late_order);
    assert!(before_late_order < late_sib_order);

    // Drive 2: `hold_pool` reacquires `outer` and hangs, so Drive 2 crashes while holding `outer`
    // and keeping `slow` marked `retry: true`.
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:mode" {
            return Ok(common::printed("2"));
        }
        if arg == "r1:hold_pool" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    steady.engine.resume(&r1).await.unwrap();
    steady.crash_while_waiting(&r1);
    assert_eq!(
        pool_places(&steady, "outer").await,
        vec![PoolPlace {
            pool: "outer".to_owned(),
            run: r1.clone(),
            call: "outer".to_owned(),
            held: true,
        }]
    );
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    assert!(matches!(
        steady.call(&r1, "slow").await.settled.unwrap().outcome,
        CallOutcome::Failed { retry: true, .. }
    ));

    // Drive 3: `PoolReplayStart` restores `Held { reacquiring: true }`. While `r1:gate` is in
    // flight, `r1:slow` must stay deferred; once `r1:gate` opens, `r1:hold` finishes and `outer`
    // closes at `outer_order` ahead of `late_sib`.
    let gate = ExecGate::default();
    let wait_gate = gate.clone();
    let gate_opened = Arc::new(Mutex::new(false));
    let gate_opened_ref = Arc::clone(&gate_opened);
    let hold_done = ExecGate::default();
    let wait_hold_done = hold_done.clone();
    let signal_hold_done = hold_done.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_gate = wait_gate.clone();
        let gate_opened_ref = Arc::clone(&gate_opened_ref);
        let wait_hold_done = wait_hold_done.clone();
        let signal_hold_done = signal_hold_done.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "r1:mode" {
                return Ok(common::printed("3"));
            }
            if arg == "r1:gate" {
                wait_gate.wait().await;
            } else if arg == "r1:hold" {
                signal_hold_done.open();
            } else if arg == "r1:slow" && *gate_opened_ref.lock().unwrap() {
                wait_hold_done.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    {
        let mut d3 = pin!(steady.engine.drive(&r1));
        assert_waits(d3.as_mut());
        assert!(
            !started.lock().unwrap().contains(&"r1:slow".to_owned()),
            "expected r1:slow to wait while r1:gate is in flight in Held {{ reacquiring: true }}"
        );
        *gate_opened.lock().unwrap() = true;
        gate.open();
        assert_eq!(d3.await, Ok(RunState::Completed));
    }

    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
    let updates_after = metadata_updates(&steady, &r1).await;
    assert_eq!(updates_after.len(), 1);
    assert_eq!(
        updates_after[0].change,
        MetadataChange::Title(format!("{t1}:"))
    );
    assert!(!steady.printed().contains(&"r1:wrong_branch".to_owned()));
}

#[tokio::test]
async fn on_end_unchanged_replay_keeps_open_pool_order_across_higher_order_events() {
    // R1: while an `onEnd` top-level host call is open inside a replaying Pool (`outer`), none of
    // the five `next_recorded` candidate variants (`Call`, `PoolReplayStart`, `PoolLiveStart`,
    // `PoolAcquiredStart`, `PoolEnd`) may advance `last_delivered_order >= outer.settled.order`
    // and force an unchanged Pool to re-settle and commit.

    // 1) `Candidate::Call`: enclosed higher-order settled `step("late")` alongside `outer:direct`.
    let steady = Steady::new();
    let late_gate = ExecGate::default();
    let wait_late = late_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_late = wait_late.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:late" {
                wait_late.wait().await;
            } else if arg == "r1:boom" {
                return Err(stead_engine::HostError::new("boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let call_folder = load(
        r#"import { workflow, step, within, title, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        let seen = "";
        let lateP: Promise<void> | undefined;
        await within("outer", { limit: 1 }, async () => {
            lateP = step("late", { returns: s.string() }, async () =>
                (await exec("print", ["r1:late"])).stdout,
            ).then((v) => {
                seen = v;
            });
            await exec("print", ["outer:direct"]);
        });
        await title(`${Date.now()}:${seen}`);
        await lateP;
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["r1:boom"])).stdout,
        );
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &call_folder, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(outer_order < steady.call(&r1, "late").await.settled.unwrap().order);

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(!started.lock().unwrap().contains(&"r1:late".to_owned()));
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order,
        "Candidate::Call advanced last_delivered_order past outer.settled.order"
    );
    let updates = metadata_updates(&steady, &r1).await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].change, MetadataChange::Title(format!("{t1}:")));

    // 2) `Candidate::PoolReplayStart`: enclosed higher-order settled `within("inner")`.
    let steady = Steady::new();
    let inner_hold = ExecGate::default();
    let wait_inner_hold = inner_hold.clone();
    steady.host.script_exec(move |request| {
        let wait_inner_hold = wait_inner_hold.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "holder" {
                wait_inner_hold.wait().await;
            } else if arg == "r1:boom" {
                return Err(stead_engine::HostError::new("boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let pool_replay_folder = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "holder") {
            await within("inner", { limit: 1 }, async () =>
                await step("hold-inner", { returns: s.string() }, async () =>
                    (await exec("print", ["holder"])).stdout,
                ),
            );
            return;
        }
        let innerP: Promise<string> | undefined;
        await within("outer", { limit: 1 }, async () => {
            innerP = within("inner", { limit: 1 }, async () =>
                await step("inner-s", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:inner"])).stdout,
                ),
            );
            await exec("print", ["outer:direct"]);
        });
        await innerP;
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["r1:boom"])).stdout,
        );
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let holder = start_run(&steady, &pool_replay_folder, "holder", json!("holder")).await;
    let r1 = start_run(&steady, &pool_replay_folder, "r1", json!("r1")).await;
    let mut d_holder = pin!(steady.engine.drive(&holder));
    assert_waits(d_holder.as_mut());
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        inner_hold.open();
        assert_eq!(d_holder.await, Ok(RunState::Completed));
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(outer_order < steady.call(&r1, "inner").await.entered_order.unwrap());

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order,
        "Candidate::PoolReplayStart advanced last_delivered_order past outer.settled.order"
    );

    // 3) `Candidate::PoolLiveStart`: non-enclosed sibling unsettled held Pool `p2`.
    let mut steady = Steady::new();
    let p2_hold = ExecGate::default();
    let wait_p2_hold = p2_hold.clone();
    steady.host.script_exec(move |request| {
        let wait_p2_hold = wait_p2_hold.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "holder" {
                wait_p2_hold.wait().await;
            } else if arg == "p2:direct" {
                std::future::pending::<()>().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let pool_live_folder = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "holder") {
            await within("p2", { limit: 1 }, async () =>
                await step("hold-p2", { returns: s.string() }, async () =>
                    (await exec("print", ["holder"])).stdout,
                ),
            );
            return;
        }
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                await exec("print", ["outer:direct"]);
            }),
            within("p2", { limit: 1 }, async () => {
                await exec("print", ["p2:direct"]);
                await step("p2-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:p2"])).stdout,
                );
            }),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let holder = start_run(&steady, &pool_live_folder, "holder", json!("holder")).await;
    let r1 = start_run(&steady, &pool_live_folder, "r1", json!("r1")).await;
    {
        let mut d_holder = pin!(steady.engine.drive(&holder));
        assert_waits(d_holder.as_mut());
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        p2_hold.open();
        assert_eq!(d_holder.await, Ok(RunState::Completed));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "p2").await.entered_order.is_some());
    }
    steady.restart();
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(outer_order < steady.call(&r1, "p2").await.entered_order.unwrap());

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order,
        "Candidate::PoolLiveStart (sibling) advanced last_delivered_order past outer.settled.order"
    );

    // 4) `Candidate::PoolAcquiredStart`: waiting sibling Pool `p2` queues before `outer:direct`
    // starts, then acquires in `poll_waiting_pools` while `outer:direct` is still in flight.
    let steady = Steady::new();
    let p2_fail_gate = ExecGate::default();
    let wait_p2_fail = p2_fail_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_p2_fail = wait_p2_fail.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:p2" {
                wait_p2_fail.wait().await;
                return Err(stead_engine::HostError::new("p2 boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let pool_acq_folder = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "holder2") {
            await within("p2", { limit: 1 }, async () =>
                await step("hold-p2", { returns: s.string() }, async () =>
                    (await exec("print", ["holder2"])).stdout,
                ),
            );
            return;
        }
        await Promise.all([
            within("p2", { limit: 1 }, async () => {
                await step("p2-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:p2"])).stdout,
                );
            }),
            within("outer", { limit: 1 }, async () => {
                await exec("print", ["outer:direct"]);
            }),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &pool_acq_folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        p2_fail_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let p2_entered = steady.call(&r1, "p2").await.entered_order.unwrap();
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let p2_settled = steady.call(&r1, "p2").await.settled.unwrap().order;
    assert!(p2_entered < outer_order);
    assert!(outer_order < p2_settled);

    let holder2_gate = ExecGate::default();
    let wait_holder2 = holder2_gate.clone();
    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_holder2 = wait_holder2.clone();
        let wait_direct = wait_direct.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "holder2" {
                wait_holder2.wait().await;
            } else if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let holder2 = start_run(&steady, &pool_acq_folder, "holder2", json!("holder2")).await;
    let mut d_holder2 = pin!(steady.engine.drive(&holder2));
    assert_waits(d_holder2.as_mut());
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        // Release holder2 while outer:direct is still gated so p2 acquires in poll_waiting_pools.
        holder2_gate.open();
        assert_eq!(d_holder2.await, Ok(RunState::Completed));
        assert_waits(d2.as_mut());
        assert_eq!(
            pool_places(&steady, "p2").await,
            vec![PoolPlace {
                pool: "p2".to_owned(),
                run: r1.clone(),
                call: "p2".to_owned(),
                held: true,
            }]
        );
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order,
        "Candidate::PoolAcquiredStart advanced last_delivered_order past outer.settled.order"
    );

    // 5) `Candidate::PoolEnd`: higher-order settled sibling Pool `outer2` finishes first while
    // `outer1:direct` is still in flight.
    let steady = Steady::new();
    let outer2_gate = ExecGate::default();
    let wait_outer2 = outer2_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_outer2 = wait_outer2.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer2:direct" {
                wait_outer2.wait().await;
            } else if arg == "r1:boom" {
                return Err(stead_engine::HostError::new("boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let pool_end_folder = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        await Promise.all([
            within("outer1", { limit: 1 }, async () => {
                await exec("print", ["outer1:direct"]);
            }),
            within("outer2", { limit: 1 }, async () => {
                await exec("print", ["outer2:direct"]);
            }),
        ]);
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["r1:boom"])).stdout,
        );
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &pool_end_folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer1").await.settled.is_some());
        outer2_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer1_order = steady.call(&r1, "outer1").await.settled.unwrap().order;
    let outer2_order = steady.call(&r1, "outer2").await.settled.unwrap().order;
    assert!(outer1_order < outer2_order);

    let outer1_gate = ExecGate::default();
    let wait_outer1 = outer1_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_outer1 = wait_outer1.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer1:direct" {
                wait_outer1.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        outer1_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer1").await.settled.unwrap().order,
        outer1_order,
        "Candidate::PoolEnd advanced last_delivered_order past outer1.settled.order"
    );
    assert_eq!(
        steady.call(&r1, "outer2").await.settled.unwrap().order,
        outer2_order
    );
}

#[tokio::test]
async fn on_end_deferred_ended_replaying_pool_keeps_enclosed_retry_deferred() {
    // R2-1 (1): `outer2` finishes first and transitions to `PoolState::Replaying { ended: true }`
    // with `Candidate::PoolEnd("outer2")` deferred behind `outer1` (`outer1.settled.order <
    // outer2.settled.order`) while `outer1:direct` is in flight. `next_runnable_call` must not
    // launch enclosed retried `step("late")` before `outer1:direct` finishes and `FinishPool`
    // closes `outer2`.
    let steady = Steady::new();
    let outer2_gate = ExecGate::default();
    let wait_outer2 = outer2_gate.clone();
    let late_gate = ExecGate::default();
    let wait_late = late_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_outer2 = wait_outer2.clone();
        let wait_late = wait_late.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer2:direct" {
                wait_outer2.wait().await;
            } else if arg == "r1:late" {
                wait_late.wait().await;
                return Err(stead_engine::HostError::new("late boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let folder = load(
        r#"import { workflow, step, within, title, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        let seen = "";
        let lateP: Promise<void> | undefined;
        await Promise.all([
            within("outer1", { limit: 1 }, async () => {
                await exec("print", ["outer1:direct"]);
            }),
            (async () => {
                await within("outer2", { limit: 1 }, async () => {
                    lateP = step("late", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:late"])).stdout,
                    ).then((v) => {
                        seen = v;
                    });
                    await exec("print", ["outer2:direct"]);
                });
                await title(`${Date.now()}:${seen}`);
                if (seen === "") {
                    await step("before_late", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:before_late"])).stdout,
                    );
                } else {
                    await step("wrong_branch", { returns: s.string() }, async () =>
                        (await exec("print", ["r1:wrong_branch"])).stdout,
                    );
                }
            })(),
        ]);
        await lateP;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;

    let r1 = start_run(&steady, &folder, "r1", json!("r1")).await;
    let t1 = steady.host.now();
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer1").await.settled.is_some());
        outer2_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "before_late").await.settled.is_some());
        late_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer1_order = steady.call(&r1, "outer1").await.settled.unwrap().order;
    let outer2_order = steady.call(&r1, "outer2").await.settled.unwrap().order;
    let before_late_order = steady.call(&r1, "before_late").await.settled.unwrap().order;
    let late_order = steady.call(&r1, "late").await.settled.unwrap().order;
    assert!(outer1_order < outer2_order);
    assert!(outer2_order < before_late_order);
    assert!(before_late_order < late_order);

    // Drive 2: `outer1:direct` is gated while `outer2:direct` and `r1:late` are fast.
    let outer1_gate = ExecGate::default();
    let wait_outer1 = outer1_gate.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_outer1 = wait_outer1.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "outer1:direct" {
                wait_outer1.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(
            started
                .lock()
                .unwrap()
                .contains(&"outer2:direct".to_owned()),
            "expected outer2:direct to finish into Replaying {{ ended: true }}"
        );
        assert!(
            !started.lock().unwrap().contains(&"r1:late".to_owned()),
            "expected r1:late to wait while outer1:direct holds the barrier open"
        );
        outer1_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }

    assert_eq!(
        steady.call(&r1, "outer1").await.settled.unwrap().order,
        outer1_order
    );
    assert_eq!(
        steady.call(&r1, "outer2").await.settled.unwrap().order,
        outer2_order
    );
    let updates = metadata_updates(&steady, &r1).await;
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].change, MetadataChange::Title(format!("{t1}:")));
    assert!(!steady.printed().contains(&"r1:wrong_branch".to_owned()));
}

#[tokio::test]
async fn on_end_open_settled_pool_defers_non_enclosed_live_launches() {
    // R2-1 (2, 3, 4): while an `onEnd` top-level host call is in flight inside an open settled
    // Pool (`outer`), neither `next_runnable_call` nor `next_retry` may start non-enclosed calls
    // that could advance `last_delivered_order >= outer.settled.order` before `outer:direct` ends:
    // (a) unsettled Pool with `entered_order: None`, (b) elapsed `sleep`, (c) non-enclosed retried
    // `Step` queued after an earlier replayed `Step`, and (d) non-enclosed unsettled `Step`.

    // (a) Non-enclosed unsettled Pool with `entered_order: None` (queued behind `holder` when
    // Drive 1 crashed, now free on Drive 2).
    let mut steady = Steady::new();
    let holder_gate = ExecGate::default();
    let wait_holder = holder_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_holder = wait_holder.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "holder" {
                wait_holder.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let pool_folder = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd(payload: any) {
        if (payload === "holder") {
            await within("p2", { limit: 1 }, async () =>
                await step("hold-p2", { returns: s.string() }, async () =>
                    (await exec("print", ["holder"])).stdout,
                ),
            );
            return;
        }
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                await exec("print", ["outer:direct"]);
            }),
            within("p2", { limit: 1 }, async () => {
                await step("p2-work", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:p2"])).stdout,
                );
            }),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let holder = start_run(&steady, &pool_folder, "holder", json!("holder")).await;
    let r1 = start_run(&steady, &pool_folder, "r1", json!("r1")).await;
    {
        let mut d_holder = pin!(steady.engine.drive(&holder));
        assert_waits(d_holder.as_mut());
        {
            let mut d1 = pin!(steady.engine.drive(&r1));
            assert_waits(d1.as_mut());
            assert!(steady.call(&r1, "outer").await.settled.is_some());
            assert!(steady.call(&r1, "p2").await.entered_order.is_none());
        }
        // Crash r1 while p2 is still queued (`entered_order: None`), then finish holder so p2 is
        // free before Drive 2.
        holder_gate.open();
        assert_eq!(d_holder.await, Ok(RunState::Completed));
    }
    steady.restart();
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(steady.call(&r1, "p2").await.entered_order.is_none());
    assert_eq!(
        pool_places(&steady, "p2").await,
        vec![PoolPlace {
            pool: "p2".to_owned(),
            run: r1.clone(),
            call: "p2".to_owned(),
            held: false,
        }]
    );

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(
            steady.call(&r1, "p2").await.entered_order.is_none(),
            "non-enclosed unsettled Pool p2 entered while outer:direct was in flight"
        );
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );

    // (b) Non-enclosed elapsed `sleep` (`due_at <= now` after restart + clock advance).
    let mut steady = Steady::new();
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    let sleep_folder = load(
        r#"import { workflow, sleep, within, exec } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                await exec("print", ["outer:direct"]);
            }),
            sleep("nap", "1 minute"),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &sleep_folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        assert!(steady.call(&r1, "nap").await.settled.is_none());
    }
    steady.restart();
    steady.host.advance(Duration::from_mins(2));
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(
            steady.call(&r1, "nap").await.settled.is_none(),
            "elapsed sleep settled while outer:direct was in flight"
        );
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );

    // (c) Non-enclosed retried `Step` queued after an earlier replayed `Step` (`next_retry`).
    let steady = Steady::new();
    let outer_d1_gate = ExecGate::default();
    let wait_outer_d1 = outer_d1_gate.clone();
    let late_d1_gate = ExecGate::default();
    let wait_late_d1 = late_d1_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_outer_d1 = wait_outer_d1.clone();
        let wait_late_d1 = wait_late_d1.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer:direct" {
                wait_outer_d1.wait().await;
            } else if arg == "r1:late" {
                wait_late_d1.wait().await;
                return Err(stead_engine::HostError::new("late boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let retry_folder = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                await exec("print", ["outer:direct"]);
            }),
            step("s0", { returns: s.string() }, async () =>
                (await exec("print", ["r1:s0"])).stdout,
            ).then(() =>
                step("late", { returns: s.string() }, async () =>
                    (await exec("print", ["r1:late"])).stdout,
                ),
            ),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &retry_folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "s0").await.settled.is_some());
        outer_d1_gate.open();
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        late_d1_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let s0_order = steady.call(&r1, "s0").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    let late_order = steady.call(&r1, "late").await.settled.unwrap().order;
    assert!(s0_order < outer_order);
    assert!(outer_order < late_order);

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(
            !started.lock().unwrap().contains(&"r1:late".to_owned()),
            "non-enclosed retried step started in next_retry while outer:direct was in flight"
        );
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );

    // (d) Non-enclosed unsettled `Step` in `next_runnable_call`.
    let mut steady = Steady::new();
    steady.host.script_exec(|request| async move {
        let arg = request.args.join(" ");
        if arg == "r1:slow" {
            std::future::pending::<()>().await;
        }
        Ok(common::printed(&arg))
    });
    let step_folder = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        await Promise.all([
            within("outer", { limit: 1 }, async () => {
                await exec("print", ["outer:direct"]);
            }),
            step("slow", { returns: s.string() }, async () =>
                (await exec("print", ["r1:slow"])).stdout,
            ),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &step_folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        assert!(steady.call(&r1, "slow").await.settled.is_none());
    }
    steady.restart();
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(
            !started.lock().unwrap().contains(&"r1:slow".to_owned()),
            "non-enclosed unsettled step started while outer:direct was in flight"
        );
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
}

#[tokio::test]
async fn on_end_open_settled_pool_defers_concurrent_step_and_pool_settlements() {
    // Audit of the remaining `note_seen_order` settlement paths while a top-level `onEnd` host
    // call is open inside a settled Pool (`outer` / `outer1`):
    // (a) `next_ended_step`: an already-started retried Step finishes into `self.ending`,
    // (b) `take_ending_pool`: a concurrent changed Pool enters `PoolState::Ending`, and
    // (c) `Waited::Sleep`: a sleep started before `outer` entered elapses during `outer:direct`.

    // (a) `next_ended_step`: retried Step `s1` starts before `outer` enters and finishes into
    // `self.ending` while `outer:direct` is in flight.
    let steady = Steady::new();
    let s1_attempt_count = Arc::new(Mutex::new(0u32));
    let s1_attempt_ref = Arc::clone(&s1_attempt_count);
    let direct_d1_gate = ExecGate::default();
    let wait_direct_d1 = direct_d1_gate.clone();
    steady.host.script_exec(move |request| {
        let s1_attempt_ref = Arc::clone(&s1_attempt_ref);
        let wait_direct_d1 = wait_direct_d1.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "r1:s1" {
                let mut n = s1_attempt_ref.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    return Err(stead_engine::HostError::new("s1 boom"));
                }
            } else if arg == "outer:direct" {
                wait_direct_d1.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    let ended_step_folder = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        const s1P = step("s1", { returns: s.string() }, async () =>
            (await exec("print", ["r1:s1"])).stdout,
        );
        await step("s2", { returns: s.string() }, async () =>
            (await exec("print", ["r1:s2"])).stdout,
        );
        await within("outer", { limit: 1 }, async () => {
            await exec("print", ["outer:direct"]);
        });
        await s1P;
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &ended_step_folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "s1").await.settled.is_some());
        direct_d1_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let s1_order = steady.call(&r1, "s1").await.settled.unwrap().order;
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;
    assert!(s1_order < outer_order);

    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_direct = wait_direct.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.engine.resume(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(
            started.lock().unwrap().contains(&"r1:s1".to_owned()),
            "expected s1 to run and reach self.ending while outer:direct is gated"
        );
        assert!(
            steady.call(&r1, "s1").await.settled.is_none(),
            "ended Step s1 settled via next_ended_step while outer:direct was in flight"
        );
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );

    // (b) `take_ending_pool`: on `resume_latest`, changed `outer2` finishes first into
    // `PoolState::Ending` while unchanged `outer1:direct` is still in flight.
    let steady = Steady::new();
    let outer2_gate = ExecGate::default();
    let wait_outer2 = outer2_gate.clone();
    steady.host.script_exec(move |request| {
        let wait_outer2 = wait_outer2.clone();
        async move {
            let arg = request.args.join(" ");
            if arg == "outer2:direct" {
                wait_outer2.wait().await;
            } else if arg == "r1:boom" {
                return Err(stead_engine::HostError::new("boom"));
            }
            Ok(common::printed(&arg))
        }
    });
    let v1 = load(
        r#"import { workflow, step, within, exec, s } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        await Promise.all([
            within("outer1", { limit: 1 }, async () => {
                await exec("print", ["outer1:direct"]);
            }),
            within("outer2", { limit: 1 }, async () => {
                await exec("print", ["outer2:direct"]);
            }),
        ]);
        await step("boom", { returns: s.string() }, async () =>
            (await exec("print", ["r1:boom"])).stdout,
        );
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &v1, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer1").await.settled.is_some());
        outer2_gate.open();
        assert_eq!(d1.await, Ok(RunState::Held));
    }
    let outer1_order = steady.call(&r1, "outer1").await.settled.unwrap().order;
    let outer2_order = steady.call(&r1, "outer2").await.settled.unwrap().order;
    assert!(outer1_order < outer2_order);

    let v2 = load(
        r#"import { workflow, within, exec } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        await Promise.all([
            within("outer1", { limit: 1 }, async () => {
                await exec("print", ["outer1:direct"]);
            }),
            within("outer2", { limit: 1 }, async () => {
                await exec("print", ["outer2:direct"]);
                throw new Error("v2 outer2 changed");
            }).catch(() => {}),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let outer1_gate = ExecGate::default();
    let wait_outer1 = outer1_gate.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_outer1 = wait_outer1.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "outer1:direct" {
                wait_outer1.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    steady.host.set_workflows(v2);
    steady.engine.resume_latest(&r1).await.unwrap();
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        assert_waits(d2.as_mut());
        assert!(
            started
                .lock()
                .unwrap()
                .contains(&"outer2:direct".to_owned()),
            "expected outer2:direct to finish into PoolState::Ending while outer1:direct is gated"
        );
        assert_eq!(
            steady.call(&r1, "outer2").await.settled.unwrap().order,
            outer2_order,
            "changed outer2 settled via take_ending_pool while outer1:direct was in flight"
        );
        outer1_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer1").await.settled.unwrap().order,
        outer1_order
    );
    let v2_outer2 = steady.call(&r1, "outer2").await.settled.unwrap();
    assert!(v2_outer2.order > outer2_order);
    assert!(matches!(
        v2_outer2.outcome,
        CallOutcome::Failed { ref error, retry: false, .. }
            if error.message.contains("v2 outer2 changed")
    ));

    // (c) `Waited::Sleep`: a sleep started before `outer` entered elapses while `outer:direct` is
    // in flight.
    let mut steady = Steady::new();
    steady
        .host
        .script_exec(|request| async move { Ok(common::printed(&request.args.join(" "))) });
    let live_sleep_folder = load(
        r#"import { workflow, sleep, within, exec } from "stead";
export default workflow("example", {
    resumeAfter: [],
    async onEnd() {
        await Promise.all([
            sleep("nap", "1 minute"),
            (async () => {
                await exec("print", ["prep"]);
                await within("outer", { limit: 1 }, async () => {
                    await exec("print", ["outer:direct"]);
                });
            })(),
        ]);
    },
}, async (payload: any) => payload);
"#,
    )
    .await;
    let r1 = start_run(&steady, &live_sleep_folder, "r1", json!("r1")).await;
    {
        let mut d1 = pin!(steady.engine.drive(&r1));
        assert_waits(d1.as_mut());
        assert!(steady.call(&r1, "outer").await.settled.is_some());
        assert!(steady.call(&r1, "nap").await.settled.is_none());
    }
    steady.restart();
    let outer_order = steady.call(&r1, "outer").await.settled.unwrap().order;

    let prep_gate = ExecGate::default();
    let wait_prep = prep_gate.clone();
    let direct_gate = ExecGate::default();
    let wait_direct = direct_gate.clone();
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let started_ref = Arc::clone(&started);
    steady.host.script_exec(move |request| {
        let wait_prep = wait_prep.clone();
        let wait_direct = wait_direct.clone();
        let started_ref = Arc::clone(&started_ref);
        async move {
            let arg = request.args.join(" ");
            started_ref.lock().unwrap().push(arg.clone());
            if arg == "prep" {
                wait_prep.wait().await;
            } else if arg == "outer:direct" {
                wait_direct.wait().await;
            }
            Ok(common::printed(&arg))
        }
    });
    {
        let mut d2 = pin!(steady.engine.drive(&r1));
        // While `prep` is in flight (no open settled Pool yet), `nap` starts sleeping.
        assert_waits(d2.as_mut());
        assert!(started.lock().unwrap().contains(&"prep".to_owned()));
        assert!(steady.call(&r1, "nap").await.due_at.is_some());
        // Open `prep` so `outer` enters and blocks on `outer:direct`.
        prep_gate.open();
        assert_waits(d2.as_mut());
        assert!(started.lock().unwrap().contains(&"outer:direct".to_owned()));
        // Advance clock so `Waited::Sleep { name: "nap" }` fires while `outer:direct` is gated.
        steady.host.advance(Duration::from_mins(2));
        assert_waits(d2.as_mut());
        assert!(
            steady.call(&r1, "nap").await.settled.is_none(),
            "in-flight sleep settled while outer:direct was in flight"
        );
        direct_gate.open();
        assert_eq!(d2.await, Ok(RunState::Completed));
    }
    assert_eq!(
        steady.call(&r1, "outer").await.settled.unwrap().order,
        outer_order
    );
}
