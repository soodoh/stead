//! Seam 1 tests for usage-limit pauses, Resume now, durable Resume at reset across restarts,
//! future reset updates, fixed 2/5/15-minute retries, exhaustion, silent retry logs, notification
//! facts, other errors, and all four cancellation paths (Stop, new message, Resume now, profile
//! switch).

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::claude::{FakeClaude, Follower, on_profile};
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
                sink.lock().unwrap().push(fact);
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
