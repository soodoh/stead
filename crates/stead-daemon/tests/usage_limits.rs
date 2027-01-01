//! Seam 1 tests for usage-limit pauses, Resume now, durable Resume at reset across restarts,
//! future reset updates, fixed 2/5/15-minute retries, exhaustion, silent retry logs, notification
//! facts, other errors, and all four cancellation paths (Stop, new message, Resume now, profile
//! switch).

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::claude::{FakeClaude, Follower, on_profile};
use common::diagnostics::WaitForNoProcess;
use common::{Home, outcome, wait_for};
use serde_json::Value;
use stead_client::Client;
use stead_daemon::notifications::NotificationFact;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, TurnResultSpec, TurnSpec};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{THREAD_RECORD_KIND, ThreadState, UsageLimitResume};
use stead_protocol::thread_log::{ItemKind, MessageSender, SteadReasonKind, TurnOutcome};

const MINUTE: Duration = Duration::from_secs(60);

struct FactRecorder {
    facts: Arc<Mutex<Vec<NotificationFact>>>,
}

impl FactRecorder {
    fn new() -> Self {
        Self {
            facts: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn options(&self, home: &Home) -> Options {
        let sink = Arc::clone(&self.facts);
        Options {
            requests: Arc::new(SteadyRequests),
            on_notification_fact: Arc::new(move |fact| {
                // A Turn that works finishes like any other, which these tests aren't about.
                if !matches!(fact, NotificationFact::TurnFinished { .. }) {
                    sink.lock().unwrap().push(fact);
                }
            }),
            ..home.options()
        }
    }

    fn snapshot(&self) -> Vec<NotificationFact> {
        self.facts.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.facts.lock().unwrap().clear();
    }
}

fn unix_secs(ts: Timestamp) -> i64 {
    ts.unix_millis() / 1000
}

fn thread_index_record(
    client: &Client,
    index_sub: SubscriptionId,
    thread_id: &str,
) -> Option<Value> {
    client
        .environment_index(index_sub)
        .and_then(|(_, records)| records.get(THREAD_RECORD_KIND, thread_id).cloned())
}

fn wait_for_index(
    client: &Client,
    index_sub: SubscriptionId,
    thread_id: &str,
    what: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = std::time::Instant::now() + common::PATIENCE;
    let mut last = None;
    loop {
        while client.events().try_recv().is_ok() {}
        if let Some(record) = thread_index_record(client, index_sub, thread_id) {
            if predicate(&record) {
                return record;
            }
            last = Some(record);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{what} never came (last = {last:#?})"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn usage_limit_turn(limit: Option<&str>, resets_at_secs: Option<i64>) -> TurnSpec {
    TurnSpec::new()
        .with_action(Action::usage_limit(limit, resets_at_secs))
        .with_result(TurnResultSpec::failed("usage limit reached"))
}

fn ok_turn(reply: &str) -> TurnSpec {
    TurnSpec::new().with_action(Action::text([reply]))
}

#[test]
fn usage_limit_pauses_thread_and_resume_now_is_never_retried() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let reset_at_secs = unix_secs(home.now()) + 3600;
    let scenario = Scenario::claude()
        .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_at_secs)))
        // Resume now hits the usage limit again — must NOT schedule retries.
        .with_turn(usage_limit_turn(Some("five_hour"), None))
        // Third turn would only run if Steady erroneously retried.
        .with_turn(ok_turn("should not run"));
    let claude = FakeClaude::install(&home, &scenario);

    let _steady = home.start(facts.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let index_sub = thread.client.subscribe_environment_index();

    thread.send("Start work");
    let items = thread.wait_for_turns(1);
    assert_eq!(common::claude::outcomes(&items), [TurnOutcome::Failed]);

    let record = wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "waiting_for_reset",
        |r| r["state"] == "waiting_for_reset",
    );
    assert_eq!(
        record["resets_at"],
        Timestamp::from_unix_millis(reset_at_secs * 1000)
            .unwrap()
            .to_string()
    );
    assert!(record.get("usage_limit_resume").is_none());

    // Resume now sends a normal non-retried Turn.
    let req = thread.client.request(RequestBody::ThreadResumeNow {
        thread_id: thread.thread_id.clone(),
    });
    assert_eq!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadResumed)
    );
    let items = thread.wait_for_turns(2);
    assert_eq!(
        common::claude::outcomes(&items),
        [TurnOutcome::Failed, TurnOutcome::Failed]
    );

    let record = wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "waiting_for_reset after resume_now",
        |r| r["state"] == "waiting_for_reset" && r.get("resets_at").is_none(),
    );
    assert!(record.get("usage_limit_resume").is_none());

    // Trying to schedule Resume at reset when no reset time was reported fails with NoResetTime.
    let req = thread.client.request(RequestBody::ThreadResumeAtReset {
        thread_id: thread.thread_id.clone(),
    });
    match outcome(&thread.client, req) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::NoResetTime),
        other => panic!("expected NoResetTime, got {other:?}"),
    }

    // Advancing the clock past all retry intervals triggers NO automatic retries.
    home.advance_clock(Duration::from_secs(60 * 60));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(common::claude::outcomes(&thread.items()).len(), 2);
    assert_eq!(
        claude
            .received()
            .iter()
            .filter(|m| m.contains("Continue from where you left off"))
            .count(),
        1
    );
    // Zero `resumed_at_reset` facts were emitted.
    assert!(
        facts
            .snapshot()
            .iter()
            .all(|f| !matches!(f, NotificationFact::ResumedAtReset { .. }))
    );
}

#[test]
fn resume_at_reset_survives_restart_fires_at_reset_and_emits_resumed_at_reset_once() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let reset_at_secs = unix_secs(home.now()) + 30 * 60;
    let reset_ts = Timestamp::from_unix_millis(reset_at_secs * 1000).unwrap();

    let mut scenario = Scenario::claude()
        .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_at_secs)))
        .with_turn(ok_turn("Back to work!"));
    scenario.state_file = Some(home.claude().parent().unwrap().join("fake-state.json"));
    FakeClaude::install(&home, &scenario);

    let steady = home.start(facts.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let index_sub = thread.client.subscribe_environment_index();

    thread.send("Do task");
    thread.wait_for_turns(1);
    wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "waiting_for_reset",
        |r| r["state"] == "waiting_for_reset",
    );

    let req = thread.client.request(RequestBody::ThreadResumeAtReset {
        thread_id: thread.thread_id.clone(),
    });
    assert_eq!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadResumeScheduled {
            resume_at: reset_ts,
        })
    );
    let record = wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "scheduled resume",
        |r| r.get("usage_limit_resume").is_some(),
    );
    assert_eq!(
        serde_json::from_value::<UsageLimitResume>(record["usage_limit_resume"].clone()).unwrap(),
        UsageLimitResume::Scheduled {
            resume_at: reset_ts,
            retry: 0,
        }
    );

    // Full Steady restart while the timer is still in the future.
    let thread_id = thread.stop_with(steady);
    let _steady = home.start(facts.options(&home));
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id.clone());
    let index_sub = thread.client.subscribe_environment_index();

    // Timer persists across restart and does not fire early.
    let record = wait_for_index(
        &thread.client,
        index_sub,
        thread_id.as_str(),
        "scheduled after restart",
        |r| r["state"] == "waiting_for_reset" && r.get("usage_limit_resume").is_some(),
    );
    assert_eq!(
        serde_json::from_value::<UsageLimitResume>(record["usage_limit_resume"].clone()).unwrap(),
        UsageLimitResume::Scheduled {
            resume_at: reset_ts,
            retry: 0,
        }
    );

    // Advance clock to reset time: durable timer fires and completes the resumed Turn!
    facts.clear();
    home.advance_clock(Duration::from_secs(30 * 60));
    let items = thread.wait_for_turns(2);
    assert_eq!(
        common::claude::outcomes(&items),
        [TurnOutcome::Failed, TurnOutcome::Completed]
    );
    assert!(items.iter().any(
        |i| matches!(&i.kind, ItemKind::AssistantMessage { text } if text == "Back to work!")
    ));
    assert!(items.iter().any(|i| matches!(
        &i.kind,
        ItemKind::UserMessage {
            sender: Some(MessageSender::Stead { reasons }),
            ..
        } if reasons.iter().any(|r| r.kind == SteadReasonKind::UsageLimitReset)
    )));
    wait_for_index(
        &thread.client,
        index_sub,
        thread_id.as_str(),
        "idle after resumed turn",
        |r| r["state"] == "idle" && r.get("usage_limit_resume").is_none(),
    );

    let resumed_facts: Vec<_> = facts
        .snapshot()
        .into_iter()
        .filter(|f| matches!(f, NotificationFact::ResumedAtReset { .. }))
        .collect();
    assert_eq!(resumed_facts.len(), 1);
    assert!(matches!(
        &resumed_facts[0],
        NotificationFact::ResumedAtReset { thread_id: id, .. } if *id == thread_id
    ));
}

#[test]
fn scheduled_resume_waits_for_new_future_reset_time_silently() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let first_reset_secs = unix_secs(home.now()) + 10 * 60;
    let second_reset_secs = unix_secs(home.now()) + 40 * 60;
    let second_reset_ts = Timestamp::from_unix_millis(second_reset_secs * 1000).unwrap();

    let scenario = Scenario::claude()
        .with_turn(usage_limit_turn(Some("five_hour"), Some(first_reset_secs)))
        // First scheduled resume hits limit again, with a NEW future reset time!
        .with_turn(usage_limit_turn(Some("five_hour"), Some(second_reset_secs)))
        // Second scheduled resume works.
        .with_turn(ok_turn("Worked at second reset"));
    FakeClaude::install(&home, &scenario);

    let _steady = home.start(facts.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let index_sub = thread.client.subscribe_environment_index();

    thread.send("Start");
    let before_items = thread.wait_for_turns(1);
    let req = thread.client.request(RequestBody::ThreadResumeAtReset {
        thread_id: thread.thread_id.clone(),
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
    ));

    facts.clear();
    // Advance to first reset -> hits usage limit with a new future reset time.
    home.advance_clock(10 * MINUTE);
    let record = wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "rescheduled to new future reset",
        |r| {
            r["state"] == "waiting_for_reset"
                && r["resets_at"] == second_reset_ts.to_string()
                && r.get("usage_limit_resume")
                    .and_then(|v| serde_json::from_value::<UsageLimitResume>(v.clone()).ok())
                    == Some(UsageLimitResume::Scheduled {
                        resume_at: second_reset_ts,
                        retry: 0,
                    })
        },
    );
    assert_eq!(record["state"], "waiting_for_reset");
    // Nothing visible was added to the conversation, and no facts were emitted!
    assert_eq!(thread.items().len(), before_items.len());
    assert!(facts.snapshot().is_empty());

    // Advance 15 minutes (would have fired 2m/5m/15m retries if it had used fixed backoff):
    // must still wait for second_reset_ts (+30m from first_reset)!
    home.advance_clock(15 * MINUTE);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(thread.items().len(), before_items.len());
    assert!(facts.snapshot().is_empty());

    // Advance remaining 15 minutes to second_reset_ts -> succeeds!
    home.advance_clock(15 * MINUTE);
    let items = thread.wait_for_turns(2);
    assert_eq!(
        common::claude::outcomes(&items),
        [TurnOutcome::Failed, TurnOutcome::Completed]
    );
    assert!(items.iter().any(
        |i| matches!(&i.kind, ItemKind::AssistantMessage { text } if text == "Worked at second reset")
    ));
    let snapshot = facts.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert!(matches!(
        snapshot[0],
        NotificationFact::ResumedAtReset { .. }
    ));
}

#[test]
fn fixed_retry_schedule_2_5_15_minutes_survives_restart_stays_silent_and_exhausts_into_refused() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let t0_secs = unix_secs(home.now());
    let reset_secs = t0_secs + 10 * 60;

    let mut scenario = Scenario::claude()
        // Initial Turn hits limit.
        .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
        // Attempt 0 (at reset): refused with past/same reset time -> schedules retry 1 (+2m).
        .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
        // Retry 1 (+2m): refused with no reset time -> schedules retry 2 (+5m).
        .with_turn(usage_limit_turn(Some("five_hour"), None))
        // Retry 2 (+5m): refused -> schedules retry 3 (+15m).
        .with_turn(usage_limit_turn(Some("five_hour"), None))
        // Retry 3 (+15m): refused -> retries exhausted -> Refused + one thread_failed!
        .with_turn(usage_limit_turn(Some("five_hour"), None));
    scenario.state_file = Some(home.claude().parent().unwrap().join("retry-state.json"));
    FakeClaude::install(&home, &scenario);

    let steady = home.start(facts.options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let index_sub = thread.client.subscribe_environment_index();

    thread.send("Start");
    let before_items = thread.wait_for_turns(1);
    let req = thread.client.request(RequestBody::ThreadResumeAtReset {
        thread_id: thread.thread_id.clone(),
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
    ));

    facts.clear();

    // 1. Fire initial scheduled resume at +10m -> schedules retry 1 at +2m.
    home.advance_clock(10 * MINUTE);
    let expect_retry1 =
        Timestamp::from_unix_millis(home.now().unix_millis() + 2 * 60 * 1000).unwrap();
    wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "retry 1 (+2m)",
        |r| {
            r.get("usage_limit_resume")
                .and_then(|v| serde_json::from_value::<UsageLimitResume>(v.clone()).ok())
                == Some(UsageLimitResume::Scheduled {
                    resume_at: expect_retry1,
                    retry: 1,
                })
        },
    );
    assert_eq!(thread.items().len(), before_items.len());
    assert!(facts.snapshot().is_empty());

    // 2. Fire retry 1 at +2m -> schedules retry 2 at +5m.
    home.advance_clock(2 * MINUTE);
    let expect_retry2 =
        Timestamp::from_unix_millis(home.now().unix_millis() + 5 * 60 * 1000).unwrap();
    wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "retry 2 (+5m)",
        |r| {
            r.get("usage_limit_resume")
                .and_then(|v| serde_json::from_value::<UsageLimitResume>(v.clone()).ok())
                == Some(UsageLimitResume::Scheduled {
                    resume_at: expect_retry2,
                    retry: 2,
                })
        },
    );
    assert_eq!(thread.items().len(), before_items.len());
    assert!(facts.snapshot().is_empty());

    // 3. Restart Steady in the middle of the retry schedule!
    let thread_id = thread.stop_with(steady);
    let _steady = home.start(facts.options(&home));
    let (client, _) = home.connect();
    let thread = Follower::follow(client, thread_id.clone());
    let index_sub = thread.client.subscribe_environment_index();

    // Retry 2 is still scheduled after restart.
    wait_for_index(
        &thread.client,
        index_sub,
        thread_id.as_str(),
        "retry 2 persisted across restart",
        |r| {
            r["state"] == "waiting_for_reset"
                && r.get("usage_limit_resume")
                    .and_then(|v| serde_json::from_value::<UsageLimitResume>(v.clone()).ok())
                    == Some(UsageLimitResume::Scheduled {
                        resume_at: expect_retry2,
                        retry: 2,
                    })
        },
    );

    // 4. Fire retry 2 at +5m -> schedules retry 3 at +15m.
    home.advance_clock(5 * MINUTE);
    let expect_retry3 =
        Timestamp::from_unix_millis(home.now().unix_millis() + 15 * 60 * 1000).unwrap();
    wait_for_index(
        &thread.client,
        index_sub,
        thread_id.as_str(),
        "retry 3 (+15m)",
        |r| {
            r.get("usage_limit_resume")
                .and_then(|v| serde_json::from_value::<UsageLimitResume>(v.clone()).ok())
                == Some(UsageLimitResume::Scheduled {
                    resume_at: expect_retry3,
                    retry: 3,
                })
        },
    );
    assert_eq!(thread.items().len(), before_items.len());
    assert!(facts.snapshot().is_empty());

    // 5. Fire retry 3 at +15m -> retries exhausted!
    home.advance_clock(15 * MINUTE);
    let record = wait_for_index(
        &thread.client,
        index_sub,
        thread_id.as_str(),
        "resume refused after exhausting retries",
        |r| {
            r["state"] == "waiting_for_reset"
                && r.get("usage_limit_resume")
                    .and_then(|v| serde_json::from_value::<UsageLimitResume>(v.clone()).ok())
                    == Some(UsageLimitResume::Refused)
        },
    );
    assert_eq!(record["state"], "waiting_for_reset");
    // Nothing visible added to the Thread log across all 4 refused attempts!
    assert_eq!(thread.items().len(), before_items.len());
    // Exactly ONE `thread_failed` fact emitted, and ZERO `resumed_at_reset`.
    let snapshot = facts.snapshot();
    assert_eq!(
        snapshot.len(),
        1,
        "expected exactly one thread_failed: {snapshot:?}"
    );
    assert!(matches!(
        &snapshot[0],
        NotificationFact::ThreadFailed { thread_id: id, .. } if *id == thread_id
    ));

    // Once refused, `thread_resume_at_reset` is refused (only Resume now or profile switch remain).
    let req = thread.client.request(RequestBody::ThreadResumeAtReset {
        thread_id: thread_id.clone(),
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Error(err) if err.code == ErrorCode::NotWaitingForReset
    ));
}

#[test]
fn retry_succeeding_emits_resumed_at_reset_once_and_non_limit_error_fails_without_retry() {
    // Part A: Retry 1 (+2m) succeeds -> emits `resumed_at_reset` once.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(usage_limit_turn(Some("five_hour"), None))
            .with_turn(ok_turn("Succeeded on retry 1"));
        FakeClaude::install(&home, &scenario);

        let _steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        let index_sub = thread.client.subscribe_environment_index();

        thread.send("Start");
        let before_items = thread.wait_for_turns(1);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));
        facts.clear();

        home.advance_clock(5 * MINUTE);
        let expect_retry1 =
            Timestamp::from_unix_millis(home.now().unix_millis() + 2 * 60 * 1000).unwrap();
        wait_for_index(
            &thread.client,
            index_sub,
            thread.thread_id.as_str(),
            "retry 1 scheduled",
            |r| {
                r.get("usage_limit_resume")
                    .and_then(|v| serde_json::from_value::<UsageLimitResume>(v.clone()).ok())
                    == Some(UsageLimitResume::Scheduled {
                        resume_at: expect_retry1,
                        retry: 1,
                    })
            },
        );
        assert_eq!(thread.items().len(), before_items.len());
        assert!(facts.snapshot().is_empty());

        home.advance_clock(2 * MINUTE);
        let items = thread.wait_for_turns(2);
        assert_eq!(
            common::claude::outcomes(&items),
            [TurnOutcome::Failed, TurnOutcome::Completed]
        );
        assert!(items.iter().any(
            |i| matches!(&i.kind, ItemKind::AssistantMessage { text } if text == "Succeeded on retry 1")
        ));
        assert_eq!(facts.snapshot().len(), 1);
        assert!(matches!(
            facts.snapshot()[0],
            NotificationFact::ResumedAtReset { .. }
        ));
    }

    // Part B: Scheduled resume hits a non-usage-limit error -> fails as usual, no retry, no resumed_at_reset.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(
                TurnSpec::new()
                    .with_result(TurnResultSpec::failed("API Error: 500 internal error")),
            )
            .with_turn(ok_turn("must not retry"));
        FakeClaude::install(&home, &scenario);

        let _steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        let index_sub = thread.client.subscribe_environment_index();

        thread.send("Start");
        thread.wait_for_turns(1);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));
        facts.clear();

        home.advance_clock(5 * MINUTE);
        let items = thread.wait_for_turns(2);
        assert_eq!(
            common::claude::outcomes(&items),
            [TurnOutcome::Failed, TurnOutcome::Failed]
        );
        wait_for_index(
            &thread.client,
            index_sub,
            thread.thread_id.as_str(),
            "idle after non-limit error",
            |r| r["state"] == "idle" && r.get("usage_limit_resume").is_none(),
        );
        // One ThreadFailed, zero ResumedAtReset.
        let snapshot = facts.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert!(matches!(snapshot[0], NotificationFact::ThreadFailed { .. }));

        // Advancing clock triggers no retries.
        home.advance_clock(30 * MINUTE);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(common::claude::outcomes(&thread.items()).len(), 2);
    }
}

/// Sets up a Thread that has hit a usage limit, scheduled Resume at reset, fired once (refused),
/// and now has retry 1 (+2m) pending so we can test each cancellation mechanism cleanly.
fn setup_pending_retry(
    home: &Home,
    facts: &FactRecorder,
    extra_turns: Vec<TurnSpec>,
) -> (
    stead_daemon::serve::RunningSteady,
    FakeClaude,
    Follower,
    SubscriptionId,
) {
    let reset_secs = unix_secs(home.now()) + 5 * 60;
    let mut scenario = Scenario::claude()
        .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
        .with_turn(usage_limit_turn(Some("five_hour"), None));
    for turn in extra_turns {
        scenario = scenario.with_turn(turn);
    }
    let claude = FakeClaude::install(home, &scenario);
    let steady = home.start(facts.options(home));
    let thread = Follower::of_a_new_thread(home);
    let index_sub = thread.client.subscribe_environment_index();

    thread.send("Start");
    thread.wait_for_turns(1);
    let req = thread.client.request(RequestBody::ThreadResumeAtReset {
        thread_id: thread.thread_id.clone(),
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
    ));

    home.advance_clock(5 * MINUTE);
    wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "retry 1 scheduled",
        |r| {
            matches!(
                r.get("usage_limit_resume")
                    .and_then(|v| serde_json::from_value::<UsageLimitResume>(v.clone()).ok()),
                Some(UsageLimitResume::Scheduled { retry: 1, .. })
            )
        },
    );
    facts.clear();
    (steady, claude, thread, index_sub)
}

#[test]
fn stop_cancels_remaining_retries() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let (_steady, claude, thread, index_sub) =
        setup_pending_retry(&home, &facts, vec![ok_turn("should not run")]);

    let req = thread.client.request(RequestBody::ThreadStop {
        thread_id: thread.thread_id.clone(),
    });
    assert_eq!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadStopRequested)
    );
    let record = wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "schedule cleared after stop",
        |r| r["state"] == "waiting_for_reset" && r.get("usage_limit_resume").is_none(),
    );
    assert_eq!(record["state"], "waiting_for_reset");

    let count_before = claude.received().len();
    home.advance_clock(30 * MINUTE);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(claude.received().len(), count_before);
    assert!(facts.snapshot().is_empty());
}

#[test]
fn new_message_cancels_remaining_retries() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let (_steady, claude, thread, index_sub) =
        setup_pending_retry(&home, &facts, vec![ok_turn("User replied")]);

    thread.send("Try something else");
    let items = thread.wait_for_turns(2);
    assert_eq!(
        common::claude::outcomes(&items),
        [TurnOutcome::Failed, TurnOutcome::Completed]
    );
    wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "idle after new message",
        |r| r["state"] == "idle" && r.get("usage_limit_resume").is_none(),
    );

    let count_before = claude.received().len();
    home.advance_clock(30 * MINUTE);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(claude.received().len(), count_before);
    assert!(facts.snapshot().is_empty());
}

#[test]
fn resume_now_cancels_remaining_retries() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let (_steady, claude, thread, index_sub) = setup_pending_retry(
        &home,
        &facts,
        vec![
            usage_limit_turn(Some("five_hour"), None),
            ok_turn("must not retry after resume_now"),
        ],
    );

    let req = thread.client.request(RequestBody::ThreadResumeNow {
        thread_id: thread.thread_id.clone(),
    });
    assert_eq!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadResumed)
    );
    thread.wait_for_turns(2);
    wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "waiting_for_reset with no schedule",
        |r| r["state"] == "waiting_for_reset" && r.get("usage_limit_resume").is_none(),
    );

    let count_before = claude.received().len();
    home.advance_clock(30 * MINUTE);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(claude.received().len(), count_before);
    assert!(
        facts
            .snapshot()
            .iter()
            .all(|f| !matches!(f, NotificationFact::ResumedAtReset { .. }))
    );
}

#[test]
fn profile_switch_cancels_remaining_retries_and_leaves_waiting_for_reset() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let alt_home = home.claude().parent().unwrap().join("alt-claude");
    home.configure(&format!(
        r#"
        [profiles.alt]
        harness = "claude"
        home = "{}"
        "#,
        alt_home.display()
    ));
    let (_steady, claude, thread, index_sub) =
        setup_pending_retry(&home, &facts, vec![ok_turn("should not auto-fire")]);

    let updated = thread.set(on_profile("alt"));
    assert_eq!(updated.profile, "alt");
    assert_eq!(updated.state, ThreadState::Idle);
    wait_for_index(
        &thread.client,
        index_sub,
        thread.thread_id.as_str(),
        "idle after profile switch",
        |r| {
            r["profile"] == "alt"
                && r["state"] == "idle"
                && r.get("resets_at").is_none()
                && r.get("usage_limit_resume").is_none()
        },
    );

    let count_before = claude.received().len();
    home.advance_clock(30 * MINUTE);
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(claude.received().len(), count_before);
    assert!(facts.snapshot().is_empty());
}

#[test]
fn cancelling_in_flight_scheduled_resume_probe_with_new_message_and_profile_switch_never_wedges() {
    // Part A: New message arrives while a scheduled-resume probe is in flight inside the Harness.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()))
            .with_turn(ok_turn("New message answered cleanly"));
        let claude = FakeClaude::install(&home, &scenario);

        let _steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        let index_sub = thread.client.subscribe_environment_index();

        thread.send("Start");
        thread.wait_for_turns(1);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));
        facts.clear();

        // Fire the scheduled probe and wait until the Harness has actually received it.
        home.advance_clock(5 * MINUTE);
        wait_for("in-flight probe received by Harness", || {
            claude.was_sent("The usage limit has reset").then_some(())
        });

        // Send a new message while the probe is in flight: cancels probe via Interrupt, queues
        // new message, then dispatches it cleanly once the interrupted probe winds down.
        thread.send("Override while probe is running");
        let items = thread.wait_for_turns(2);
        assert_eq!(
            common::claude::outcomes(&items),
            [TurnOutcome::Failed, TurnOutcome::Completed]
        );
        assert!(items.iter().any(
            |i| matches!(&i.kind, ItemKind::AssistantMessage { text } if text == "New message answered cleanly")
        ));
        // The cancelled probe never leaked a Stead resume message into the Thread log.
        assert!(items.iter().all(|i| !matches!(
            &i.kind,
            ItemKind::UserMessage {
                sender: Some(MessageSender::Stead { .. }),
                ..
            }
        )));
        wait_for_index(
            &thread.client,
            index_sub,
            thread.thread_id.as_str(),
            "idle after in-flight cancel by new message",
            |r| r["state"] == "idle" && r.get("usage_limit_resume").is_none(),
        );
        assert!(facts.snapshot().is_empty());
    }

    // Part B: Profile switch while a scheduled-resume probe is in flight cancels and replaces cleanly.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let alt_home = home.claude().parent().unwrap().join("alt-inflight");
        home.configure(&format!(
            r#"
            [profiles.alt]
            harness = "claude"
            home = "{}"
            "#,
            alt_home.display()
        ));
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()))
            .with_turn(ok_turn("Answered on alt profile"));
        let claude = FakeClaude::install(&home, &scenario);

        let _steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        let index_sub = thread.client.subscribe_environment_index();

        thread.send("Start");
        thread.wait_for_turns(1);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));
        facts.clear();

        home.advance_clock(5 * MINUTE);
        wait_for("in-flight probe received before profile switch", || {
            claude.was_sent("The usage limit has reset").then_some(())
        });

        let updated = thread.set(on_profile("alt"));
        assert_eq!(updated.profile, "alt");
        assert_eq!(updated.state, ThreadState::Idle);
        wait_for_index(
            &thread.client,
            index_sub,
            thread.thread_id.as_str(),
            "switched to alt cleanly",
            |r| {
                r["profile"] == "alt"
                    && r["state"] == "idle"
                    && r.get("usage_limit_resume").is_none()
            },
        );
        // Wait for the old process to finish unwinding and be replaced cleanly, then send on `alt`.
        home.wait_for_no_process();
        claude.script(&Scenario::claude().with_turn(ok_turn("Answered on alt profile")));
        thread.send("Now on alt");
        let items = thread.wait_for_turns(2);
        assert!(items.iter().any(
            |i| matches!(&i.kind, ItemKind::AssistantMessage { text } if text == "Answered on alt profile")
        ));
        assert!(facts.snapshot().is_empty());
    }
}

#[test]
fn in_flight_probe_refuses_interrupt_allows_fresh_session_and_double_stop_is_idempotent() {
    // Part A: While an in-flight probe is running, `thread_interrupt` is refused with
    // `ThreadNotWorking` (never leaking hidden probe entries), a second `thread_stop` returns
    // `ThreadNotWorking` without a duplicate Interrupt, and `thread_fresh_session` succeeds.
    let home = Home::new();
    let facts = FactRecorder::new();
    let reset_secs = unix_secs(home.now()) + 5 * 60;
    let scenario = Scenario::claude()
        .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
        .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()))
        .with_turn(ok_turn("Fresh turn"));
    let claude = FakeClaude::install(&home, &scenario);

    let _steady = home.start(facts.options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("Start");
    let before_items = thread.wait_for_turns(1);
    let req = thread.client.request(RequestBody::ThreadResumeAtReset {
        thread_id: thread.thread_id.clone(),
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
    ));
    facts.clear();

    home.advance_clock(5 * MINUTE);
    wait_for("in-flight probe received", || {
        claude.was_sent("The usage limit has reset").then_some(())
    });

    // `thread_interrupt` must refuse the invisible probe rather than leaking it to the log.
    let req = thread.client.request(RequestBody::ThreadInterrupt {
        thread_id: thread.thread_id.clone(),
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Error(err) if err.code == ErrorCode::ThreadNotWorking
    ));
    assert_eq!(thread.items().len(), before_items.len());

    // First `thread_stop` cancels the probe; a second `thread_stop` immediately after must NOT
    // send a duplicate Interrupt and must return `ThreadNotWorking`.
    let stop1 = thread.client.request(RequestBody::ThreadStop {
        thread_id: thread.thread_id.clone(),
    });
    assert_eq!(
        outcome(&thread.client, stop1),
        Outcome::Result(ResponseBody::ThreadStopRequested)
    );
    let stop2 = thread.client.request(RequestBody::ThreadStop {
        thread_id: thread.thread_id.clone(),
    });
    assert!(matches!(
        outcome(&thread.client, stop2),
        Outcome::Error(err) if err.code == ErrorCode::ThreadNotWorking
    ));
    assert_eq!(thread.items().len(), before_items.len());

    // `thread_fresh_session` succeeds even while the cancelled probe unwinds.
    let fresh = thread.client.request(RequestBody::ThreadFreshSession {
        thread_id: thread.thread_id.clone(),
        on_background_work: None,
    });
    assert_eq!(
        outcome(&thread.client, fresh),
        Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
    );
    assert!(facts.snapshot().is_empty());
}

#[test]
fn profile_switch_and_fresh_session_do_not_unhold_held_queue() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let alt_home = home.claude().parent().unwrap().join("alt-held");
    home.configure(&format!(
        r#"
        [profiles.alt]
        harness = "claude"
        home = "{}"
        "#,
        alt_home.display()
    ));
    let reset_secs = unix_secs(home.now()) + 5 * 60;
    let scenario = Scenario::claude()
        .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
        .with_turn(ok_turn("should never auto-send held queue"));
    let claude = FakeClaude::install(&home, &scenario);

    let steady = home.start(facts.options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("Start");
    thread.wait_for_turns(1);

    // Put a held message in the Thread's queue (as happens when a queued message hits a usage
    // limit or after Stop).
    let tid = thread.thread_id.clone();
    steady
        .database()
        .write(move |tx| {
            let queue = stead_protocol::thread::ThreadQueue {
                held: true,
                messages: vec![stead_protocol::thread::QueuedMessage {
                    id: stead_protocol::thread_log::ItemId::new("held-msg-1"),
                    text: "stale queued message".to_owned(),
                    attachments: Vec::new(),
                }],
            };
            stead_daemon::database::thread_queue::set(tx, &tid, &queue)
        })
        .unwrap();

    // Switch profile -> held queue must stay held and NOT auto-send into the new profile!
    let updated = thread.set(on_profile("alt"));
    assert_eq!(updated.profile, "alt");
    std::thread::sleep(Duration::from_millis(150));
    let queue_after = steady
        .database()
        .read(|conn| stead_daemon::database::thread_queue::get(conn, &thread.thread_id))
        .unwrap();
    assert!(
        queue_after.held,
        "profile switch must not unhold a held queue"
    );
    assert_eq!(queue_after.messages.len(), 1);
    assert!(!claude.was_sent("stale queued message"));
}

#[test]
fn blocked_due_timer_does_not_busy_loop_and_fires_once_unblocked() {
    let home = Home::new();
    let facts = FactRecorder::new();
    let reset_secs = unix_secs(home.now()) + 5 * 60;
    let scenario = Scenario::claude()
        .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
        .with_turn(ok_turn("Resumed after approval cleared"));
    FakeClaude::install(&home, &scenario);

    let steady = home.start(facts.options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("Start");
    thread.wait_for_turns(1);
    let req = thread.client.request(RequestBody::ThreadResumeAtReset {
        thread_id: thread.thread_id.clone(),
    });
    assert!(matches!(
        outcome(&thread.client, req),
        Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
    ));

    // Simulate a blocking background Subagent approval request opening while WaitingForReset.
    let now = home.now();
    let tid = thread.thread_id.clone();
    steady
        .database()
        .write(move |tx| {
            let req_id = stead_harness::request::RequestId::new("bg-approval");
            let item_id = stead_protocol::thread_log::ItemId::new("bg-approval-item");
            let allow_opt = stead_harness::request::ApprovalOption {
                id: stead_harness::request::OptionId::new("allow"),
                label: "Allow".to_owned(),
                kind: stead_harness::request::ApprovalOptionKind::AllowOnce,
            };
            stead_daemon::database::open_requests::record_open(
                tx,
                &tid,
                &stead_daemon::mapper::OpenedRequest::Approval {
                    request_id: req_id.clone(),
                    item_id: item_id.clone(),
                    options: vec![allow_opt.clone()],
                },
                now,
            )?;
            stead_daemon::database::harness_sessions::update_mapping(tx, &tid, |mapping| {
                let mut ev =
                    stead_harness::Event::new(stead_harness::EventKind::ApprovalRequested {
                        request_id: req_id,
                        call_id: None,
                        title: "Approve bg".to_owned(),
                        reason: None,
                        input: serde_json::json!({}),
                        options: vec![allow_opt],
                    });
                ev.scope = Some(stead_harness::SubagentScope::new("bg"));
                let mut ids = 0u128;
                let mapped = stead_daemon::mapper::map_event(std::mem::take(mapping), &ev, || {
                    ids += 1;
                    stead_protocol::Ulid::from_u128(ids)
                });
                *mapping = mapped.state;
            })
        })
        .unwrap();

    // Advance past `resets_at` while the blocking approval is open: `fire_due` must return `None`
    // (sleeping instead of busy-looping on `due <= now`).
    home.advance_clock(6 * MINUTE);
    let profiles = stead_daemon::profile::ProfileSource {
        settings: stead_daemon::settings::watch::Watcher::start(
            Arc::new(stead_daemon::settings::files::SettingsFiles::new(
                home.paths().settings(),
                home.paths().secrets(),
                stead_daemon::settings::registry(),
            )),
            |_| {},
        )
        .unwrap()
        .settings()
        .clone(),
        files: Arc::new(stead_daemon::settings::files::SettingsFiles::new(
            home.paths().settings(),
            home.paths().secrets(),
            stead_daemon::settings::registry(),
        )),
        variables: home.variables(),
    };
    let next =
        stead_daemon::usage_limits::fire_due(steady.database(), &profiles, home.now()).unwrap();
    assert_eq!(
        next, None,
        "blocked due timer must not return a past wake time that busy-loops the monitor"
    );

    // Answering the approval wakes `usage_limits::Monitor`, which immediately fires the due timer!
    let answer = thread.client.request(RequestBody::ApprovalAnswer {
        thread_id: thread.thread_id.clone(),
        request_id: stead_protocol::thread_log::HarnessRequestId::new("bg-approval"),
        option_id: stead_protocol::thread_log::ApprovalOptionId::new("allow"),
        message: None,
    });
    assert_eq!(
        outcome(&thread.client, answer),
        Outcome::Result(ResponseBody::ApprovalAnswered)
    );
    let items = thread.wait_for_turns(2);
    assert!(items.iter().any(
        |i| matches!(&i.kind, ItemKind::AssistantMessage { text } if text == "Resumed after approval cleared")
    ));
}

#[test]
fn refused_send_leaves_usage_limit_schedule_untouched_and_rewind_succeeds_during_in_flight_probe() {
    // Part A: `thread_send` refused by a pending blocking question does not cancel or clear the
    // Thread's `usage_limit_resumes` schedule.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario =
            Scenario::claude().with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)));
        FakeClaude::install(&home, &scenario);

        let steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start");
        thread.wait_for_turns(1);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));

        // Open a blocking question on the Thread's mapping so `thread_send` is refused.
        let tid = thread.thread_id.clone();
        steady
            .database()
            .write(move |tx| {
                stead_daemon::database::harness_sessions::update_mapping(tx, &tid, |mapping| {
                    let mut ev =
                        stead_harness::Event::new(stead_harness::EventKind::QuestionAsked {
                            request_id: stead_harness::request::RequestId::new("bg-q"),
                            call_id: None,
                            questions: vec![stead_harness::request::Question {
                                id: stead_harness::request::QuestionId::new("q1"),
                                header: Some("Confirm".to_owned()),
                                text: "Proceed?".to_owned(),
                                options: vec![],
                                multi_select: false,
                                free_text: true,
                                required: false,
                                default: None,
                                min_selected: None,
                                max_selected: None,
                            }],
                            blocking: true,
                        });
                    ev.scope = Some(stead_harness::SubagentScope::new("bg"));
                    let mut ids = 0u128;
                    let mapped =
                        stead_daemon::mapper::map_event(std::mem::take(mapping), &ev, || {
                            ids += 1;
                            stead_protocol::Ulid::from_u128(100 + ids)
                        });
                    *mapping = mapped.state;
                })
            })
            .unwrap();

        let send_req = thread.client.request(RequestBody::ThreadSend {
            thread_id: thread.thread_id.clone(),
            text: "Refused message".to_owned(),
            follow_up: Some(stead_protocol::request::FollowUp::Steer),
            attachments: Vec::new(),
        });
        assert!(matches!(
            outcome(&thread.client, send_req),
            Outcome::Error(err) if err.code == ErrorCode::QuestionPending
        ));

        let schedule = steady
            .database()
            .read(|conn| stead_daemon::database::usage_limit_resumes::get(conn, &thread.thread_id))
            .unwrap();
        assert!(
            matches!(schedule, Some(UsageLimitResume::Scheduled { retry: 0, .. })),
            "refused send must not clear usage_limit_resumes: {schedule:?}"
        );
    }

    // Part B: `thread_rewind` while an in-flight probe is running cancels the probe cleanly
    // instead of failing with `ThreadWorking` or racing native `RewindTo`.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(ok_turn("First answer"))
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()))
            .with_turn(ok_turn("After rewind"));
        let claude = FakeClaude::install(&home, &scenario);

        let _steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("First");
        let after_first = thread.wait_for_turns(1);
        let rewind_target = after_first
            .iter()
            .find(|i| matches!(i.kind, ItemKind::AssistantMessage { .. }))
            .unwrap()
            .id
            .clone();

        thread.send("Second");
        thread.wait_for_turns(2);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));
        facts.clear();

        home.advance_clock(5 * MINUTE);
        wait_for("in-flight probe received before rewind", || {
            claude.was_sent("The usage limit has reset").then_some(())
        });

        let rewind = thread.try_rewind(rewind_target);
        assert!(
            matches!(rewind, Outcome::Result(ResponseBody::ThreadRewound { .. })),
            "rewind during in-flight probe must succeed, got {rewind:?}"
        );
        assert!(facts.snapshot().is_empty());
    }
}

#[test]
fn suppressed_probe_resume_now_stop_and_queue_send_now_preserve_user_intent() {
    // Part A (R2-2A): When a refused probe is still unwinding and a held user message `M1` is in
    // `thread_queue`, `thread_resume_now` unholds `M1` without appending a stray trailing
    // "Continue from where you left off." Turn after `M1`.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(
                TurnSpec::new()
                    .with_action(Action::usage_limit(Some("five_hour"), None))
                    .with_action(Action::wait_for_interrupt()),
            )
            .with_turn(ok_turn("Answered M1 only"));
        let claude = FakeClaude::install(&home, &scenario);

        let steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start");
        thread.wait_for_turns(1);

        // Add a held user message `M1` to `thread_queue` and schedule Resume at reset.
        let tid = thread.thread_id.clone();
        steady
            .database()
            .write(move |tx| {
                let queue = stead_protocol::thread::ThreadQueue {
                    held: true,
                    messages: vec![stead_protocol::thread::QueuedMessage {
                        id: stead_protocol::thread_log::ItemId::new("m1-held"),
                        text: "Follow-up M1".to_owned(),
                        attachments: Vec::new(),
                    }],
                };
                stead_daemon::database::thread_queue::set(tx, &tid, &queue)
            })
            .unwrap();
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));

        // Fire the probe and wait until `UsageLimit` has marked it refused (`suppressed`) while
        // its Turn is still waiting for Interrupt (unwinding).
        home.advance_clock(5 * MINUTE);
        wait_for("probe marked refused while still unwinding", || {
            let mapping = steady
                .database()
                .read(|c| stead_daemon::database::harness_sessions::mapping(c, &thread.thread_id))
                .ok()?;
            mapping.is_scheduled_resume_suppressed().then_some(())
        });

        // Call `thread_resume_now`: must release M1 without queueing a trailing Resume now Stead
        // message! Then unblock the probe Turn by sending Interrupt directly? Wait: `resume_now`
        // kept the refused probe suppressed; wait for M1 once the probe finishes (send Interrupt
        // via outbox so our synthetic wait_for_interrupt finishes cleanly).
        let req = thread.client.request(RequestBody::ThreadResumeNow {
            thread_id: thread.thread_id.clone(),
        });
        assert_eq!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumed)
        );
        // Verify no `UsageLimitReset` Stead message was queued behind M1!
        let waiting_stead = steady
            .database()
            .read(|c| stead_daemon::database::stead_messages::waiting(c, &thread.thread_id))
            .unwrap();
        assert!(
            waiting_stead.is_empty(),
            "resume_now with held user messages must not append a stray Resume now Stead message: {waiting_stead:?}"
        );
        // Unblock the held fake turn so M1 runs and completes.
        let tid = thread.thread_id.clone();
        steady
            .database()
            .write(move |tx| {
                stead_daemon::database::outbox::push(
                    tx,
                    &tid,
                    &stead_harness::Command::interrupt(stead_harness::CommandId::new(
                        "unblock-refused-probe",
                    )),
                )
            })
            .unwrap();

        let items = thread.wait_for_turns(2);
        assert!(items.iter().any(
            |i| matches!(&i.kind, ItemKind::AssistantMessage { text } if text == "Answered M1 only")
        ));
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            items.iter().all(|i| !matches!(
                &i.kind,
                ItemKind::UserMessage {
                    sender: Some(MessageSender::Stead { .. }),
                    ..
                }
            )),
            "must never log an unsolicited Resume now Stead message after M1: {items:?}"
        );
        assert_eq!(
            claude
                .received()
                .iter()
                .filter(|m| m.contains("Continue from where you left off."))
                .count(),
            1,
            "only the initial probe (never a trailing Resume now turn) should reach Claude: {:?}",
            claude.received()
        );
    }

    // Part B (R2-2B): Calling `thread_stop` right after `thread_send` or `thread_resume_now`
    // queued behind an unwinding cancelled probe succeeds, holds the queue, forgets pending
    // `UsageLimitReset` Stead messages, and prevents dispatch once the probe finishes.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()))
            .with_turn(ok_turn("Must never run after stop"));
        let claude = FakeClaude::install(&home, &scenario);

        let steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start");
        thread.wait_for_turns(1);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));

        home.advance_clock(5 * MINUTE);
        wait_for("in-flight probe received before send+stop", || {
            claude.was_sent("The usage limit has reset").then_some(())
        });

        // Queue a new message behind the unwinding cancelled probe (note: do this in the same
        // instant before the probe finishes by pausing? Actually even simpler: run send + stop
        // back-to-back, or set up suppressed probe + queued message atomically before unblocking).
        let tid = thread.thread_id.clone();
        let now = home.now();
        let profiles = steady
            .database()
            .read(|_| Ok(()))
            .map(|()| {
                stead_daemon::settings::watch::Watcher::start(
                    Arc::new(stead_daemon::settings::files::SettingsFiles::new(
                        home.paths().settings(),
                        home.paths().secrets(),
                        stead_daemon::settings::registry(),
                    )),
                    |_| {},
                )
                .unwrap()
            })
            .unwrap();
        let current_profiles = stead_daemon::profile::ProfileSource {
            settings: profiles.settings().clone(),
            files: Arc::new(stead_daemon::settings::files::SettingsFiles::new(
                home.paths().settings(),
                home.paths().secrets(),
                stead_daemon::settings::registry(),
            )),
            variables: home.variables(),
        }
        .current();

        // Execute `send` (cancels probe, queues user message) and immediately `stop` while the
        // cancelled probe is still unwinding (before its Interrupt settles).
        let (send_outcome, stop_outcome, second_stop_outcome) = steady
            .database()
            .write(move |tx| {
                let s1 = stead_daemon::threads::send(
                    tx,
                    &tid,
                    "Do not dispatch after stop".to_owned(),
                    &[],
                    None,
                    &current_profiles,
                    now,
                )?;
                let stop1 = stead_daemon::threads::stop(tx, &tid, &current_profiles, now)?;
                let stop2 = stead_daemon::threads::stop(tx, &tid, &current_profiles, now)?;
                Ok((s1, stop1, stop2))
            })
            .unwrap();
        assert!(
            matches!(
                send_outcome,
                Outcome::Result(ResponseBody::ThreadSent { queued: true, .. })
            ),
            "expected queued send behind unwinding probe, got {send_outcome:?}"
        );
        assert_eq!(
            stop_outcome,
            Outcome::Result(ResponseBody::ThreadStopRequested),
            "thread_stop must stop a message queued behind an unwinding cancelled probe"
        );
        assert!(
            matches!(&second_stop_outcome, Outcome::Error(err) if err.code == ErrorCode::ThreadNotWorking),
            "second thread_stop must be idempotent: {second_stop_outcome:?}"
        );
        // Wait for the probe to unwind and verify the stopped message was NEVER dispatched.
        wait_for("cancelled probe unwound", || {
            let mapping = steady
                .database()
                .read(|c| stead_daemon::database::harness_sessions::mapping(c, &thread.thread_id))
                .ok()?;
            (!mapping.has_scheduled_resume()).then_some(())
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !claude.was_sent("Do not dispatch after stop"),
            "stopped message must stay held after unwinding probe settles"
        );
        let q = steady
            .database()
            .read(|c| stead_daemon::database::thread_queue::get(c, &thread.thread_id))
            .unwrap();
        assert!(q.held);
        assert_eq!(q.messages.len(), 1);
    }

    // Part B2 (R2-2B): Calling `thread_stop` right after `thread_resume_now` queued a
    // `UsageLimitReset` Stead message behind an unwinding refused probe forgets that Stead
    // message, holds the queue, and never dispatches `"Continue from where you left off."`.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(
                TurnSpec::new()
                    .with_action(Action::usage_limit(Some("five_hour"), None))
                    .with_action(Action::wait_for_interrupt()),
            )
            .with_turn(ok_turn("Must never run Resume now after stop"));
        let claude = FakeClaude::install(&home, &scenario);

        let steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start");
        thread.wait_for_turns(1);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));

        home.advance_clock(5 * MINUTE);
        wait_for("probe marked refused before resume_now+stop", || {
            let mapping = steady
                .database()
                .read(|c| stead_daemon::database::harness_sessions::mapping(c, &thread.thread_id))
                .ok()?;
            mapping.is_scheduled_resume_suppressed().then_some(())
        });

        let resume_req = thread.client.request(RequestBody::ThreadResumeNow {
            thread_id: thread.thread_id.clone(),
        });
        assert_eq!(
            outcome(&thread.client, resume_req),
            Outcome::Result(ResponseBody::ThreadResumed)
        );
        // Immediately stop before the unwinding refused probe finishes.
        let stop_req = thread.client.request(RequestBody::ThreadStop {
            thread_id: thread.thread_id.clone(),
        });
        assert_eq!(
            outcome(&thread.client, stop_req),
            Outcome::Result(ResponseBody::ThreadStopRequested)
        );
        let waiting_stead = steady
            .database()
            .read(|c| stead_daemon::database::stead_messages::waiting(c, &thread.thread_id))
            .unwrap();
        assert!(
            waiting_stead.is_empty(),
            "thread_stop must forget pending UsageLimitReset Stead message: {waiting_stead:?}"
        );
        // Unblock the held refused probe and verify Resume now never fires.
        let tid = thread.thread_id.clone();
        steady
            .database()
            .write(move |tx| {
                stead_daemon::database::outbox::push(
                    tx,
                    &tid,
                    &stead_harness::Command::interrupt(stead_harness::CommandId::new(
                        "unblock-refused-probe-b2",
                    )),
                )
            })
            .unwrap();
        wait_for("refused probe unwound after stop", || {
            let mapping = steady
                .database()
                .read(|c| stead_daemon::database::harness_sessions::mapping(c, &thread.thread_id))
                .ok()?;
            (!mapping.has_scheduled_resume()).then_some(())
        });
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            claude
                .received()
                .iter()
                .filter(|m| m.contains("Continue from where you left off."))
                .count(),
            1,
            "stopped Resume now Stead message must never fire: {:?}",
            claude.received()
        );
    }

    // Part C (R2-3): `thread_queue_send_now` (and `thread_send` Steer) while an in-flight probe is
    // running and a background Subagent has an open blocking question must refuse `QuestionPending`
    // before cancelling the probe.
    {
        let home = Home::new();
        let facts = FactRecorder::new();
        let reset_secs = unix_secs(home.now()) + 5 * 60;
        let scenario = Scenario::claude()
            .with_turn(usage_limit_turn(Some("five_hour"), Some(reset_secs)))
            .with_turn(TurnSpec::new().with_action(Action::wait_for_interrupt()));
        let claude = FakeClaude::install(&home, &scenario);

        let steady = home.start(facts.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start");
        thread.wait_for_turns(1);
        let req = thread.client.request(RequestBody::ThreadResumeAtReset {
            thread_id: thread.thread_id.clone(),
        });
        assert!(matches!(
            outcome(&thread.client, req),
            Outcome::Result(ResponseBody::ThreadResumeScheduled { .. })
        ));

        home.advance_clock(5 * MINUTE);
        wait_for("in-flight probe received before question check", || {
            claude.was_sent("The usage limit has reset").then_some(())
        });

        let queued_id = stead_protocol::thread_log::ItemId::new("q-msg-1");
        let tid = thread.thread_id.clone();
        let qid = queued_id.clone();
        steady
            .database()
            .write(move |tx| {
                stead_daemon::database::thread_queue::set(
                    tx,
                    &tid,
                    &stead_protocol::thread::ThreadQueue {
                        held: true,
                        messages: vec![stead_protocol::thread::QueuedMessage {
                            id: qid,
                            text: "Send now blocked by bg question".to_owned(),
                            attachments: Vec::new(),
                        }],
                    },
                )?;
                stead_daemon::database::harness_sessions::update_mapping(tx, &tid, |mapping| {
                    let mut ev =
                        stead_harness::Event::new(stead_harness::EventKind::QuestionAsked {
                            request_id: stead_harness::request::RequestId::new("bg-q-probe"),
                            call_id: None,
                            questions: vec![stead_harness::request::Question {
                                id: stead_harness::request::QuestionId::new("q1"),
                                header: None,
                                text: "Confirm?".to_owned(),
                                options: vec![],
                                multi_select: false,
                                free_text: true,
                                required: false,
                                default: None,
                                min_selected: None,
                                max_selected: None,
                            }],
                            blocking: true,
                        });
                    ev.scope = Some(stead_harness::SubagentScope::new("bg"));
                    let mut ids = 0u128;
                    let mapped =
                        stead_daemon::mapper::map_event(std::mem::take(mapping), &ev, || {
                            ids += 1;
                            stead_protocol::Ulid::from_u128(500 + ids)
                        });
                    *mapping = mapped.state;
                })
            })
            .unwrap();

        let send_now = thread.client.request(RequestBody::ThreadQueueSendNow {
            thread_id: thread.thread_id.clone(),
            item_id: queued_id,
        });
        assert!(matches!(
            outcome(&thread.client, send_now),
            Outcome::Error(err) if err.code == ErrorCode::QuestionPending
        ));
        let send_steer = thread.client.request(RequestBody::ThreadSend {
            thread_id: thread.thread_id.clone(),
            text: "Steer blocked by bg question".to_owned(),
            follow_up: Some(stead_protocol::request::FollowUp::Steer),
            attachments: Vec::new(),
        });
        assert!(matches!(
            outcome(&thread.client, send_steer),
            Outcome::Error(err) if err.code == ErrorCode::QuestionPending
        ));
        // Neither refusal cancelled the in-flight probe or cleared `usage_limit_resumes`.
        let (mapping, schedule) = steady
            .database()
            .read(|c| {
                Ok((
                    stead_daemon::database::harness_sessions::mapping(c, &thread.thread_id)?,
                    stead_daemon::database::usage_limit_resumes::get(c, &thread.thread_id)?,
                ))
            })
            .unwrap();
        assert!(mapping.has_scheduled_resume());
        assert!(!mapping.is_scheduled_resume_cancelled());
        assert!(matches!(
            schedule,
            Some(UsageLimitResume::Scheduled { retry: 0, .. })
        ));
    }
}
