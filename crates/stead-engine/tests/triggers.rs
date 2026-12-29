use std::collections::BTreeSet;
use std::error::Error as _;
use std::fs;
use std::rc::Rc;
use std::time::Duration;

use serde_json::json;
use stead_engine::{
    DAILY_LATE_GRACE, Engine, JournalStore, MemoryHost, MemoryJournalError, NewRun, ParsedTrigger,
    RunError, RunId, RunState, TimeZone, TimerTarget, TriggerError, TriggerMode, TriggerPlan,
    TriggerSpec, Weekday, WorkflowHost, format_due_time, load_folder, next_due_after, plan_trigger,
};
use tempfile::tempdir;

fn utc(rfc3339: &str) -> i64 {
    rfc3339.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn tz(name: &str) -> TimeZone {
    TimeZone::get(name).unwrap()
}

fn parse_every(interval: &str) -> ParsedTrigger {
    ParsedTrigger::parse(&TriggerSpec::Every {
        interval: interval.to_owned(),
    })
    .unwrap()
}

fn parse_daily(time: &str, weekdays: Option<&[&str]>) -> ParsedTrigger {
    ParsedTrigger::parse(&TriggerSpec::Daily {
        time: time.to_owned(),
        weekdays: weekdays.map(|days| days.iter().map(|day| (*day).to_owned()).collect()),
    })
    .unwrap()
}

#[test]
fn parsed_trigger_validates_specs_and_deduplicates_weekdays() {
    assert_eq!(DAILY_LATE_GRACE, Duration::from_mins(10));
    assert_eq!(
        parse_every("5m"),
        ParsedTrigger::Every {
            interval: Duration::from_mins(5),
        }
    );
    assert_eq!(
        parse_daily("09:05", Some(&["fri", "mon", "mon"])),
        ParsedTrigger::Daily {
            hour: 9,
            minute: 5,
            weekdays: Some(BTreeSet::from([Weekday::Mon, Weekday::Fri])),
        }
    );
    assert_eq!(
        ParsedTrigger::parse(&TriggerSpec::Every {
            interval: "0s".to_owned(),
        }),
        Err(TriggerError::InvalidInterval("0s".to_owned()))
    );
    assert_eq!(
        ParsedTrigger::parse(&TriggerSpec::Daily {
            time: "24:00".to_owned(),
            weekdays: None,
        }),
        Err(TriggerError::InvalidTime("24:00".to_owned()))
    );
    assert_eq!(
        ParsedTrigger::parse(&TriggerSpec::Daily {
            time: "09:00".to_owned(),
            weekdays: Some(vec![]),
        }),
        Err(TriggerError::EmptyWeekdays)
    );
    assert_eq!(
        ParsedTrigger::parse(&TriggerSpec::Daily {
            time: "09:00".to_owned(),
            weekdays: Some(vec!["monday".to_owned()]),
        }),
        Err(TriggerError::InvalidWeekday("monday".to_owned()))
    );

    assert_eq!(
        parse_every("1 minute").canonical_key().unwrap(),
        "every:60000"
    );
    assert_eq!(parse_every("60s").canonical_key().unwrap(), "every:60000");
    assert_eq!(
        parse_daily("09:00", None).canonical_key().unwrap(),
        "daily:09:00"
    );
    assert_eq!(
        parse_daily("09:00", Some(&["fri", "mon", "mon"]))
            .canonical_key()
            .unwrap(),
        "daily:09:00:mon,fri"
    );
    assert_eq!(
        parse_daily(
            "09:00",
            Some(&["sun", "sat", "fri", "thu", "wed", "tue", "mon"])
        )
        .canonical_key()
        .unwrap(),
        "daily:09:00"
    );

    let err = RunError::<MemoryJournalError>::InvalidTrigger {
        workflow: "wf".to_owned(),
        index: 0,
        error: TriggerError::EmptyWeekdays,
    };
    assert_eq!(
        err.source().map(ToString::to_string),
        Some(TriggerError::EmptyWeekdays.to_string())
    );
}

#[test]
fn every_trigger_arms_keeps_fires_and_coalesces_missed_slots() {
    let every_5m = parse_every("5m");
    let zone = TimeZone::UTC;

    // Initial arming schedules one full interval after `now`.
    let t0 = utc("2026-01-01T00:00:00Z");
    assert_eq!(
        next_due_after(&every_5m, t0, &zone).unwrap(),
        utc("2026-01-01T00:05:00Z")
    );
    assert_eq!(
        plan_trigger("tick", 0, &every_5m, None, t0, &zone, TriggerMode::Enabled).unwrap(),
        TriggerPlan::Arm {
            due_at: utc("2026-01-01T00:05:00Z"),
        }
    );

    // Before due time: keep timer unchanged.
    assert_eq!(
        plan_trigger(
            "tick",
            0,
            &every_5m,
            Some(utc("2026-01-01T00:05:00Z")),
            utc("2026-01-01T00:04:59.999Z"),
            &zone,
            TriggerMode::Enabled,
        )
        .unwrap(),
        TriggerPlan::Keep {
            due_at: utc("2026-01-01T00:05:00Z"),
        }
    );

    // On time: fire with `<workflow>/<due time>` key and `{ scheduledAt }` payload.
    let TriggerPlan::Fire(fire) = plan_trigger(
        "tick",
        0,
        &every_5m,
        Some(utc("2026-01-01T00:05:00Z")),
        utc("2026-01-01T00:05:00Z"),
        &zone,
        TriggerMode::Enabled,
    )
    .unwrap() else {
        panic!("expected Fire");
    };
    assert_eq!(fire.workflow, "tick");
    assert_eq!(fire.trigger, "every:300000");
    assert_eq!(fire.index, 0);
    assert_eq!(fire.expected_armed_at, utc("2026-01-01T00:05:00Z"));
    assert_eq!(fire.scheduled_at, utc("2026-01-01T00:05:00Z"));
    assert_eq!(fire.key, "tick/2026-01-01T00:05:00Z");
    assert_eq!(
        fire.payload,
        json!({ "scheduledAt": "2026-01-01T00:05:00Z" })
    );
    assert_eq!(fire.next_due_at, utc("2026-01-01T00:10:00Z"));

    // After downtime missing 00:10, 00:15 and 00:20: fires once and jumps past `now` preserving phase.
    let TriggerPlan::Fire(late) = plan_trigger(
        "tick",
        0,
        &every_5m,
        Some(utc("2026-01-01T00:10:00Z")),
        utc("2026-01-01T00:22:30Z"),
        &zone,
        TriggerMode::Enabled,
    )
    .unwrap() else {
        panic!("expected Fire");
    };
    assert_eq!(late.scheduled_at, utc("2026-01-01T00:10:00Z"));
    assert_eq!(late.key, "tick/2026-01-01T00:10:00Z");
    assert_eq!(late.next_due_at, utc("2026-01-01T00:25:00Z"));

    // Sub-second interval formats fractional milliseconds cleanly.
    assert_eq!(
        format_due_time(utc("2026-01-01T00:00:00.250Z")).unwrap(),
        "2026-01-01T00:00:00.25Z"
    );
}

#[test]
fn daily_trigger_respects_local_time_and_weekday_filters() {
    let zone = tz("America/New_York");
    let weekdays = parse_daily("09:00", Some(&["mon", "fri"]));

    // 2026-01-02 is Friday. 08:59 EST (13:59Z) -> same day 09:00 EST (14:00Z).
    assert_eq!(
        next_due_after(&weekdays, utc("2026-01-02T13:59:00Z"), &zone).unwrap(),
        utc("2026-01-02T14:00:00Z")
    );
    // At exact slot 09:00 EST -> next matching weekday is Monday 2026-01-05 09:00 EST (14:00Z).
    assert_eq!(
        next_due_after(&weekdays, utc("2026-01-02T14:00:00Z"), &zone).unwrap(),
        utc("2026-01-05T14:00:00Z")
    );
    // On Saturday 2026-01-03 17:00Z -> Monday 2026-01-05 14:00Z.
    assert_eq!(
        next_due_after(&weekdays, utc("2026-01-03T17:00:00Z"), &zone).unwrap(),
        utc("2026-01-05T14:00:00Z")
    );
    // On Monday 2026-01-05 14:00Z -> Friday 2026-01-09 14:00Z.
    assert_eq!(
        next_due_after(&weekdays, utc("2026-01-05T14:00:00Z"), &zone).unwrap(),
        utc("2026-01-09T14:00:00Z")
    );

    // Single weekday wraps 7 full days ahead.
    let sunday = parse_daily("09:00", Some(&["sun"]));
    assert_eq!(
        next_due_after(&sunday, utc("2026-01-04T14:00:00Z"), &zone).unwrap(),
        utc("2026-01-11T14:00:00Z")
    );
}

#[test]
fn daily_ten_minute_rule_keeps_slot_within_grace_and_uses_now_after() {
    let daily = parse_daily("09:00", None);
    let zone = TimeZone::UTC;
    let due = utc("2026-01-01T09:00:00Z");
    let tomorrow = utc("2026-01-02T09:00:00Z");

    let cases = [
        ("2026-01-01T09:00:00Z", "2026-01-01T09:00:00Z", tomorrow),
        ("2026-01-01T09:09:59Z", "2026-01-01T09:00:00Z", tomorrow),
        ("2026-01-01T09:10:00Z", "2026-01-01T09:00:00Z", tomorrow),
        (
            "2026-01-01T09:10:00.001Z",
            "2026-01-01T09:10:00.001Z",
            tomorrow,
        ),
        ("2026-01-01T09:10:01Z", "2026-01-01T09:10:01Z", tomorrow),
        ("2026-01-01T12:00:00Z", "2026-01-01T12:00:00Z", tomorrow),
        (
            "2026-01-03T12:00:00Z",
            "2026-01-03T12:00:00Z",
            utc("2026-01-04T09:00:00Z"),
        ),
        (
            "2026-01-03T08:55:00Z",
            "2026-01-03T08:55:00Z",
            utc("2026-01-03T09:00:00Z"),
        ),
    ];

    for (now_str, expected_scheduled, expected_next) in cases {
        let TriggerPlan::Fire(fire) = plan_trigger(
            "sweep",
            0,
            &daily,
            Some(due),
            utc(now_str),
            &zone,
            TriggerMode::Enabled,
        )
        .unwrap() else {
            panic!("expected Fire at {now_str}");
        };
        assert_eq!(
            fire.scheduled_at,
            utc(expected_scheduled),
            "scheduled_at at {now_str}"
        );
        assert_eq!(
            fire.key,
            format!("sweep/{expected_scheduled}"),
            "key at {now_str}"
        );
        assert_eq!(
            fire.payload,
            json!({ "scheduledAt": expected_scheduled }),
            "payload at {now_str}"
        );
        assert_eq!(fire.next_due_at, expected_next, "next_due_at at {now_str}");
    }
}

#[test]
fn daily_trigger_handles_dst_gaps_at_next_valid_minute() {
    let ny = tz("America/New_York");
    let before_gap = utc("2024-03-10T05:00:00Z"); // 00:00 EST
    for (time, expected) in [
        ("01:59", "2024-03-10T06:59:00Z"), // 01:59 EST
        ("02:00", "2024-03-10T07:00:00Z"), // skipped -> 03:00 EDT
        ("02:30", "2024-03-10T07:00:00Z"), // skipped -> 03:00 EDT
        ("02:59", "2024-03-10T07:00:00Z"), // skipped -> 03:00 EDT
        ("03:00", "2024-03-10T07:00:00Z"), // 03:00 EDT
        ("03:30", "2024-03-10T07:30:00Z"), // 03:30 EDT
    ] {
        let trigger = parse_daily(time, None);
        assert_eq!(
            next_due_after(&trigger, before_gap, &ny).unwrap(),
            utc(expected),
            "America/New_York {time}"
        );
    }

    // Firing the shifted 02:30 slot at 03:00 EDT advances to the next day's 02:30 EDT (06:30Z).
    let ny_0230 = parse_daily("02:30", None);
    let TriggerPlan::Fire(fire) = plan_trigger(
        "gap",
        0,
        &ny_0230,
        Some(utc("2024-03-10T07:00:00Z")),
        utc("2024-03-10T07:00:00Z"),
        &ny,
        TriggerMode::Enabled,
    )
    .unwrap() else {
        panic!("expected Fire");
    };
    assert_eq!(fire.scheduled_at, utc("2024-03-10T07:00:00Z"));
    assert_eq!(fire.next_due_at, utc("2024-03-11T06:30:00Z"));

    // Europe/London jumps 00:59:59 GMT -> 02:00:00 BST at 01:00Z.
    assert_eq!(
        next_due_after(
            &parse_daily("01:30", None),
            utc("2024-03-31T00:00:00Z"),
            &tz("Europe/London")
        )
        .unwrap(),
        utc("2024-03-31T01:00:00Z")
    );

    // Australia/Lord_Howe has a 30-minute DST jump: 01:59:59+10:30 -> 02:30:00+11:00.
    assert_eq!(
        next_due_after(
            &parse_daily("02:15", None),
            utc("2024-10-05T14:00:00Z"),
            &tz("Australia/Lord_Howe")
        )
        .unwrap(),
        utc("2024-10-05T15:30:00Z")
    );

    // America/Sao_Paulo jumped across midnight: 2018-11-03T23:59:59-03 -> 2018-11-04T01:00:00-02.
    assert_eq!(
        next_due_after(
            &parse_daily("00:30", None),
            utc("2018-11-04T01:00:00Z"),
            &tz("America/Sao_Paulo")
        )
        .unwrap(),
        utc("2018-11-04T03:00:00Z")
    );

    // Pacific/Apia skipped the entire Friday 2011-12-30 (2011-12-29T23:59:59-10 -> 2011-12-31T00:00:00+14).
    let apia = tz("Pacific/Apia");
    let apia_fri = parse_daily("09:00", Some(&["fri"]));
    let first = next_due_after(&apia_fri, utc("2011-12-30T09:00:00Z"), &apia).unwrap();
    assert_eq!(first, utc("2011-12-30T10:00:00Z"));
    assert_eq!(
        next_due_after(&apia_fri, first, &apia).unwrap(),
        utc("2012-01-05T19:00:00Z")
    );
}

#[test]
fn daily_trigger_fires_once_across_dst_folds() {
    let ny = tz("America/New_York");
    let ny_0130 = parse_daily("01:30", None);

    // Before fall-back (00:00 EDT = 04:00Z): picks first 01:30 EDT (05:30Z).
    let first = next_due_after(&ny_0130, utc("2024-11-03T04:00:00Z"), &ny).unwrap();
    assert_eq!(first, utc("2024-11-03T05:30:00Z"));

    // After firing first 01:30 EDT: jumps straight to next day 01:30 EST (skipping 06:30Z).
    let TriggerPlan::Fire(fire) = plan_trigger(
        "fold",
        0,
        &ny_0130,
        Some(first),
        first,
        &ny,
        TriggerMode::Enabled,
    )
    .unwrap() else {
        panic!("expected Fire");
    };
    assert_eq!(fire.scheduled_at, utc("2024-11-03T05:30:00Z"));
    assert_eq!(fire.next_due_at, utc("2024-11-04T06:30:00Z"));

    // During the repeated hour (01:15 EST = 06:15Z): re-enabling does not schedule the second 01:30 EST.
    assert_eq!(
        next_due_after(&ny_0130, utc("2024-11-03T06:15:00Z"), &ny).unwrap(),
        utc("2024-11-04T06:30:00Z")
    );

    // Downtime across the fold (due 05:30Z, wakes 06:15Z -> 45m late): fires once in current slot.
    let TriggerPlan::Fire(late_fold) = plan_trigger(
        "fold",
        0,
        &ny_0130,
        Some(first),
        utc("2024-11-03T06:15:00Z"),
        &ny,
        TriggerMode::Enabled,
    )
    .unwrap() else {
        panic!("expected Fire");
    };
    assert_eq!(late_fold.scheduled_at, utc("2024-11-03T06:15:00Z"));
    assert_eq!(late_fold.next_due_at, utc("2024-11-04T06:30:00Z"));

    // Europe/London 2024-10-27: 01:30 BST (00:30Z), then 2024-10-28 01:30 GMT (01:30Z).
    let london = tz("Europe/London");
    let london_0130 = parse_daily("01:30", None);
    let london_first = next_due_after(&london_0130, utc("2024-10-27T00:00:00Z"), &london).unwrap();
    assert_eq!(london_first, utc("2024-10-27T00:30:00Z"));
    assert_eq!(
        next_due_after(&london_0130, london_first, &london).unwrap(),
        utc("2024-10-28T01:30:00Z")
    );

    // Australia/Lord_Howe 2024-04-07 30-min fold: 01:45+11:00 (14:45Z), then 2024-04-08 01:45+10:30 (15:15Z).
    let lh = tz("Australia/Lord_Howe");
    let lh_0145 = parse_daily("01:45", None);
    let lh_first = next_due_after(&lh_0145, utc("2024-04-06T14:00:00Z"), &lh).unwrap();
    assert_eq!(lh_first, utc("2024-04-06T14:45:00Z"));
    assert_eq!(
        next_due_after(&lh_0145, lh_first, &lh).unwrap(),
        utc("2024-04-07T15:15:00Z")
    );
}

#[test]
fn disabled_and_reenabled_modes_skip_missed_triggers() {
    let zone = TimeZone::UTC;
    let every_5m = parse_every("5m");
    let daily = parse_daily("09:00", None);
    let past_due = utc("2026-01-01T09:00:00Z");

    for armed in [None, Some(past_due), Some(utc("2026-01-01T12:00:00Z"))] {
        assert_eq!(
            plan_trigger(
                "wf",
                0,
                &every_5m,
                armed,
                utc("2026-01-01T09:22:00Z"),
                &zone,
                TriggerMode::Disabled,
            )
            .unwrap(),
            TriggerPlan::Disarm
        );
    }

    assert_eq!(
        plan_trigger(
            "wf",
            0,
            &every_5m,
            Some(past_due),
            utc("2026-01-01T09:22:00Z"),
            &zone,
            TriggerMode::ReEnabled,
        )
        .unwrap(),
        TriggerPlan::Arm {
            due_at: utc("2026-01-01T09:27:00Z"),
        }
    );
    assert_eq!(
        plan_trigger(
            "wf",
            1,
            &daily,
            Some(past_due),
            utc("2026-01-01T09:05:00Z"),
            &zone,
            TriggerMode::ReEnabled,
        )
        .unwrap(),
        TriggerPlan::Arm {
            due_at: utc("2026-01-02T09:00:00Z"),
        }
    );
    assert_eq!(
        plan_trigger(
            "wf",
            1,
            &daily,
            Some(past_due),
            past_due,
            &zone,
            TriggerMode::ReEnabled,
        )
        .unwrap(),
        TriggerPlan::Arm {
            due_at: utc("2026-01-02T09:00:00Z"),
        }
    );
    // Clock moving backwards leaves a future timer intact instead of firing early.
    assert_eq!(
        plan_trigger(
            "wf",
            1,
            &daily,
            Some(past_due),
            utc("2026-01-01T08:50:00Z"),
            &zone,
            TriggerMode::Enabled,
        )
        .unwrap(),
        TriggerPlan::Keep { due_at: past_due }
    );
}

fn advance_to(host: &MemoryHost, rfc3339: &str) {
    let target = utc(rfc3339);
    let delta = target - host.now();
    assert!(
        delta >= 0,
        "cannot rewind MemoryHost from {} to {target}",
        host.now()
    );
    host.advance(Duration::from_millis(delta as u64));
}

async fn load_source(source: &str) -> stead_engine::LoadedFolder {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("workflow.ts"), source).unwrap();
    load_folder(dir.path()).await.unwrap()
}

async fn trigger_due(host: &MemoryHost, workflow: &str, trigger: &str) -> Option<i64> {
    let target = TimerTarget::Trigger {
        workflow: workflow.to_owned(),
        trigger: trigger.to_owned(),
    };
    host.transact(move |tx| {
        Ok(tx
            .due_timers(i64::MAX)?
            .into_iter()
            .find(|timer| timer.target == target)
            .map(|timer| timer.due_at))
    })
    .await
    .unwrap()
}

async fn trigger_count(host: &MemoryHost) -> usize {
    host.transact(|tx| {
        Ok(tx
            .due_timers(i64::MAX)?
            .into_iter()
            .filter(|timer| matches!(timer.target, TimerTarget::Trigger { .. }))
            .count())
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn engine_fires_every_and_daily_triggers_through_controlled_clock() {
    let folder = load_source(
        r#"
import { workflow, every, daily, s } from "stead";
export default workflow(
    "scheduled",
    {
        payload: s.object({ scheduledAt: s.string() }),
        triggers: [
            every("5m"),
            daily("09:00", { weekdays: ["mon", "fri"] }),
        ],
    },
    async ({ scheduledAt }) => scheduledAt,
);
"#,
    )
    .await;

    let host = Rc::new(MemoryHost::new());
    host.set_time_zone(tz("America/New_York"));
    host.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));

    // MemoryHost starts at 2026-01-01T00:00:00Z (Wed 2025-12-31 19:00 EST).
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(
        trigger_due(&host, "scheduled", "every:300000").await,
        Some(utc("2026-01-01T00:05:00Z"))
    );
    assert_eq!(
        trigger_due(&host, "scheduled", "daily:09:00:mon,fri").await,
        Some(utc("2026-01-02T14:00:00Z"))
    );

    host.advance(Duration::from_secs(299));
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());

    host.advance(Duration::from_secs(1));
    let started = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(started.len(), 1);
    let run_id = &started[0];
    assert_eq!(host.take_woken(), vec![run_id.clone()]);

    let state = engine.drive(run_id).await.unwrap();
    assert_eq!(state, RunState::Completed);
    let run = host
        .transact({
            let id = run_id.clone();
            move |tx| tx.run(&id)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.key.as_deref(), Some("scheduled/2026-01-01T00:05:00Z"));
    assert_eq!(
        run.payload,
        json!({ "scheduledAt": "2026-01-01T00:05:00Z" })
    );
    assert_eq!(run.result, Some(json!("2026-01-01T00:05:00Z")));

    // Jump to 1s before Friday 09:00 EST: only `every` fires once (no burst), daily waits.
    advance_to(&host, "2026-01-02T13:59:59Z");
    let missed = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(missed.len(), 1);
    assert_eq!(
        trigger_due(&host, "scheduled", "daily:09:00:mon,fri").await,
        Some(utc("2026-01-02T14:00:00Z"))
    );

    // Reach Friday 09:00 EST: daily fires once and schedules Monday 09:00 EST.
    host.advance(Duration::from_secs(1));
    let daily_fired = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(daily_fired.len(), 1);
    let daily_run = host
        .transact({
            let id = daily_fired[0].clone();
            move |tx| tx.run(&id)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        daily_run.key.as_deref(),
        Some("scheduled/2026-01-02T14:00:00Z")
    );
    assert_eq!(
        daily_run.payload,
        json!({ "scheduledAt": "2026-01-02T14:00:00Z" })
    );
    assert_eq!(
        trigger_due(&host, "scheduled", "daily:09:00:mon,fri").await,
        Some(utc("2026-01-05T14:00:00Z"))
    );
}

#[tokio::test]
async fn engine_trigger_key_deduplicates_existing_run_and_recovers_after_restart() {
    let folder = load_source(
        r#"
import { workflow, every, s } from "stead";
export default workflow(
    "tick",
    {
        payload: s.object({ scheduledAt: s.string() }),
        triggers: [every("5m")],
    },
    async ({ scheduledAt }) => scheduledAt,
);
"#,
    )
    .await;

    let host = Rc::new(MemoryHost::new());
    host.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));
    engine.sync_triggers(true).await.unwrap();

    // Simulate an existing Run holding the upcoming slot's key.
    let existing = engine
        .start(NewRun {
            id: RunId::new("existing-slot"),
            workflow: "tick".to_owned(),
            key: Some("tick/2026-01-01T00:05:00Z".to_owned()),
            payload: json!({ "scheduledAt": "2026-01-01T00:05:00Z" }),
            subject: None,
        })
        .await
        .unwrap();
    assert_eq!(existing, RunId::new("existing-slot"));
    let _ = host.take_woken();

    // Restart engine on the same journal, advance to 00:05:00Z, and fire.
    drop(engine);
    let engine = Engine::new(Rc::clone(&host));
    host.advance(Duration::from_mins(5));
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());
    assert!(host.take_woken().is_empty());
    assert_eq!(
        trigger_due(&host, "tick", "every:300000").await,
        Some(utc("2026-01-01T00:10:00Z"))
    );

    // Next slot fires normally.
    host.advance(Duration::from_mins(5));
    let started = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(started.len(), 1);
    assert_eq!(host.take_woken(), started);
}

#[tokio::test]
async fn engine_downtime_fires_once_and_applies_daily_ten_minute_rule() {
    let folder = load_source(
        r#"
import { workflow, every, daily, s } from "stead";
export default workflow(
    "sweep",
    {
        payload: s.object({ scheduledAt: s.string() }),
        triggers: [every("5m"), daily("09:00")],
    },
    async ({ scheduledAt }) => scheduledAt,
);
"#,
    )
    .await;

    let host = Rc::new(MemoryHost::new());
    host.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));

    advance_to(&host, "2026-01-01T08:00:00Z");
    engine.sync_triggers(true).await.unwrap();

    // Simulated downtime ending 9 minutes past 09:00: daily keeps 09:00:00Z, every fires once.
    drop(engine);
    let engine = Engine::new(Rc::clone(&host));
    advance_to(&host, "2026-01-01T09:09:00Z");
    let first = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(first.len(), 2);
    let mut keys = Vec::new();
    for id in &first {
        let run = host
            .transact({
                let id = id.clone();
                move |tx| tx.run(&id)
            })
            .await
            .unwrap()
            .unwrap();
        keys.push(run.key.unwrap());
    }
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "sweep/2026-01-01T08:05:00Z".to_owned(),
            "sweep/2026-01-01T09:00:00Z".to_owned(),
        ]
    );

    // Next day, waking 20 minutes late: daily runs in the current slot (09:20:00Z).
    drop(engine);
    let engine = Engine::new(Rc::clone(&host));
    advance_to(&host, "2026-01-02T09:20:00Z");
    let second = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(second.len(), 2);
    let mut keys = Vec::new();
    for id in &second {
        let run = host
            .transact({
                let id = id.clone();
                move |tx| tx.run(&id)
            })
            .await
            .unwrap()
            .unwrap();
        keys.push(run.key.unwrap());
    }
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "sweep/2026-01-01T09:10:00Z".to_owned(),
            "sweep/2026-01-02T09:20:00Z".to_owned(),
        ]
    );
    assert_eq!(
        trigger_due(&host, "sweep", "daily:09:00").await,
        Some(utc("2026-01-03T09:00:00Z"))
    );
}

#[tokio::test]
async fn engine_handles_dst_gap_and_repeat_with_host_time_zone() {
    let folder = load_source(
        r#"
import { workflow, daily, s } from "stead";
export default workflow(
    "dst",
    {
        payload: s.object({ scheduledAt: s.string() }),
        triggers: [daily("02:30"), daily("01:30")],
    },
    async ({ scheduledAt }) => scheduledAt,
);
"#,
    )
    .await;

    let host = Rc::new(MemoryHost::new());
    host.set_time_zone(tz("America/New_York"));
    host.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));

    // US spring forward in 2026 is Sunday 2026-03-08 (01:59:59 EST -> 03:00:00 EDT at 07:00Z).
    advance_to(&host, "2026-03-08T05:00:00Z");
    engine.rearm_triggers().await.unwrap();
    assert_eq!(
        trigger_due(&host, "dst", "daily:02:30").await,
        Some(utc("2026-03-08T07:00:00Z"))
    );
    assert_eq!(
        trigger_due(&host, "dst", "daily:01:30").await,
        Some(utc("2026-03-08T06:30:00Z"))
    );
    // 01:30 EST fires at 06:30Z.
    advance_to(&host, "2026-03-08T06:30:00Z");
    let before_gap_fired = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(before_gap_fired.len(), 1);
    let before_gap_run = host
        .transact({
            let id = before_gap_fired[0].clone();
            move |tx| tx.run(&id)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        before_gap_run.key.as_deref(),
        Some("dst/2026-03-08T06:30:00Z")
    );

    // Nonexistent 02:30 fires at the next valid minute: 03:00 EDT (07:00Z).
    advance_to(&host, "2026-03-08T07:00:00Z");
    let gap_fired = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(gap_fired.len(), 1);
    let gap_run = host
        .transact({
            let id = gap_fired[0].clone();
            move |tx| tx.run(&id)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gap_run.key.as_deref(), Some("dst/2026-03-08T07:00:00Z"));
    assert_eq!(
        gap_run.payload,
        json!({ "scheduledAt": "2026-03-08T07:00:00Z" })
    );
    assert_eq!(
        trigger_due(&host, "dst", "daily:02:30").await,
        Some(utc("2026-03-09T06:30:00Z"))
    );

    // US fall back in 2026 is Sunday 2026-11-01 (01:59:59 EDT -> 01:00:00 EST at 06:00Z).
    advance_to(&host, "2026-11-01T04:00:00Z");
    engine.rearm_triggers().await.unwrap();
    assert_eq!(
        trigger_due(&host, "dst", "daily:01:30").await,
        Some(utc("2026-11-01T05:30:00Z"))
    );
    advance_to(&host, "2026-11-01T05:30:00Z");
    let fold_fired = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(fold_fired.len(), 1);
    assert_eq!(
        trigger_due(&host, "dst", "daily:01:30").await,
        Some(utc("2026-11-02T06:30:00Z"))
    );
    // Second 01:30 EST at 06:30Z must not fire.
    advance_to(&host, "2026-11-01T06:30:00Z");
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());
}

#[tokio::test]
async fn engine_disabled_skips_missed_triggers_and_reenable_schedules_future_slot() {
    let folder = load_source(
        r#"
import { workflow, every, daily, s } from "stead";
export default workflow(
    "gated",
    {
        payload: s.object({ scheduledAt: s.string() }),
        triggers: [every("5m"), daily("09:00")],
    },
    async ({ scheduledAt }) => scheduledAt,
);
"#,
    )
    .await;

    let host = Rc::new(MemoryHost::new());
    host.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(trigger_count(&host).await, 2);

    // Disable workflows across multiple due slots.
    assert!(engine.fire_due_triggers(false).await.unwrap().is_empty());
    assert_eq!(trigger_count(&host).await, 0);
    advance_to(&host, "2026-01-01T09:30:00Z");
    assert!(engine.fire_due_triggers(false).await.unwrap().is_empty());

    // Re-enable: nothing missed fires, and future slots are armed.
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());
    assert_eq!(
        trigger_due(&host, "gated", "every:300000").await,
        Some(utc("2026-01-01T09:35:00Z"))
    );
    assert_eq!(
        trigger_due(&host, "gated", "daily:09:00").await,
        Some(utc("2026-01-02T09:00:00Z"))
    );

    // Even if stale past-due timers exist, `rearm_triggers` jumps straight to future slots.
    advance_to(&host, "2026-01-03T10:00:00Z");
    engine.rearm_triggers().await.unwrap();
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());
    assert_eq!(
        trigger_due(&host, "gated", "every:300000").await,
        Some(utc("2026-01-03T10:05:00Z"))
    );
    assert_eq!(
        trigger_due(&host, "gated", "daily:09:00").await,
        Some(utc("2026-01-04T09:00:00Z"))
    );
}

#[tokio::test]
async fn engine_stops_triggers_for_removed_workflows() {
    let folder = load_source(
        r#"
import { workflow, every, s } from "stead";
export default workflow(
    "ephemeral",
    {
        payload: s.object({ scheduledAt: s.string() }),
        triggers: [every("5m")],
    },
    async ({ scheduledAt }) => scheduledAt,
);
"#,
    )
    .await;

    let host = Rc::new(MemoryHost::new());
    let pinned_version = folder.workflow("ephemeral").unwrap().version.clone();
    host.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(trigger_count(&host).await, 1);

    // Fire one Run before the workflow definition disappears.
    host.advance(Duration::from_mins(5));
    let started = engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(started.len(), 1);
    let run_id = started[0].clone();

    host.set_workflows(stead_engine::LoadedFolder::default());
    host.advance(Duration::from_mins(10));
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());
    assert_eq!(trigger_count(&host).await, 0);

    // The previously started Run stays on its pinned version and can still finish.
    assert_eq!(engine.drive(&run_id).await.unwrap(), RunState::Completed);
    let run = host
        .transact(move |tx| tx.run(&run_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.version, pinned_version);
}

#[test]
fn daily_plan_rearms_when_time_zone_changes_and_keeps_valid_dst_slots() {
    let daily_0900 = parse_daily("09:00", None);
    let london = tz("Europe/London");
    let ny = tz("America/New_York");

    // Armed for 09:00 GMT (09:00Z), then zone changes to NY at 08:30Z (03:30 EST).
    assert_eq!(
        plan_trigger(
            "wf",
            0,
            &daily_0900,
            Some(utc("2026-01-01T09:00:00Z")),
            utc("2026-01-01T08:30:00Z"),
            &ny,
            TriggerMode::Enabled,
        )
        .unwrap(),
        TriggerPlan::Arm {
            due_at: utc("2026-01-01T14:00:00Z"),
        }
    );
    // Armed for 09:00 EST (14:00Z), then zone changes to London at 08:30Z.
    assert_eq!(
        plan_trigger(
            "wf",
            0,
            &daily_0900,
            Some(utc("2026-01-01T14:00:00Z")),
            utc("2026-01-01T08:30:00Z"),
            &london,
            TriggerMode::Enabled,
        )
        .unwrap(),
        TriggerPlan::Arm {
            due_at: utc("2026-01-01T09:00:00Z"),
        }
    );

    // Valid DST gap slot (02:30 -> 03:00 EDT = 07:00Z) is kept.
    assert_eq!(
        plan_trigger(
            "wf",
            0,
            &parse_daily("02:30", None),
            Some(utc("2026-03-08T07:00:00Z")),
            utc("2026-03-08T06:00:00Z"),
            &ny,
            TriggerMode::Enabled,
        )
        .unwrap(),
        TriggerPlan::Keep {
            due_at: utc("2026-03-08T07:00:00Z"),
        }
    );
    // Valid first fold slot (01:30 EDT = 05:30Z) is kept; stale second fold (06:30Z) is replaced.
    assert_eq!(
        plan_trigger(
            "wf",
            0,
            &parse_daily("01:30", None),
            Some(utc("2026-11-01T05:30:00Z")),
            utc("2026-11-01T04:00:00Z"),
            &ny,
            TriggerMode::Enabled,
        )
        .unwrap(),
        TriggerPlan::Keep {
            due_at: utc("2026-11-01T05:30:00Z"),
        }
    );
    assert_eq!(
        plan_trigger(
            "wf",
            0,
            &parse_daily("01:30", None),
            Some(utc("2026-11-01T06:30:00Z")),
            utc("2026-11-01T05:45:00Z"),
            &ny,
            TriggerMode::Enabled,
        )
        .unwrap(),
        TriggerPlan::Arm {
            due_at: utc("2026-11-02T06:30:00Z"),
        }
    );
    // Whole-day skip across midnight (Pacific/Apia Friday 2011-12-30 -> 2011-12-31T00:00+14) is kept.
    assert_eq!(
        plan_trigger(
            "wf",
            0,
            &parse_daily("09:00", Some(&["fri"])),
            Some(utc("2011-12-30T10:00:00Z")),
            utc("2011-12-30T09:00:00Z"),
            &tz("Pacific/Apia"),
            TriggerMode::Enabled,
        )
        .unwrap(),
        TriggerPlan::Keep {
            due_at: utc("2011-12-30T10:00:00Z"),
        }
    );
}

#[tokio::test]
async fn engine_reconciles_triggers_across_reloads_by_canonical_identity() {
    let wf = |triggers: &str, body: &str| {
        format!(
            r#"
import {{ workflow, every, daily, s }} from "stead";
export default workflow(
    "reload",
    {{
        payload: s.object({{ scheduledAt: s.string() }}),
        triggers: [{triggers}],
    }},
    async ({{ scheduledAt }}) => {body},
);
"#
        )
    };

    let host = Rc::new(MemoryHost::new());
    let engine = Engine::new(Rc::clone(&host));
    advance_to(&host, "2026-01-05T08:00:00Z"); // Monday

    // Case 1: removing an earlier trigger keeps daily("09:00") at 09:00Z and drops every("1 minute").
    host.set_workflows(
        load_source(&wf(r#"every("1 minute"), daily("09:00")"#, "scheduledAt")).await,
    );
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(
        trigger_due(&host, "reload", "every:60000").await,
        Some(utc("2026-01-05T08:01:00Z"))
    );
    assert_eq!(
        trigger_due(&host, "reload", "daily:09:00").await,
        Some(utc("2026-01-05T09:00:00Z"))
    );

    advance_to(&host, "2026-01-05T08:00:30Z");
    host.set_workflows(load_source(&wf(r#"daily("09:00")"#, "scheduledAt")).await);
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(trigger_count(&host).await, 1);
    assert_eq!(trigger_due(&host, "reload", "every:60000").await, None);
    assert_eq!(
        trigger_due(&host, "reload", "daily:09:00").await,
        Some(utc("2026-01-05T09:00:00Z"))
    );
    advance_to(&host, "2026-01-05T08:01:00Z");
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());

    // Case 2: reordering triggers preserves each trigger's exact armed due time.
    host.set_workflows(load_source(&wf(r#"every("5m"), daily("09:00")"#, "scheduledAt")).await);
    engine.sync_triggers(true).await.unwrap();
    let every_due = trigger_due(&host, "reload", "every:300000").await;
    let daily_due = trigger_due(&host, "reload", "daily:09:00").await;
    assert_eq!(every_due, Some(utc("2026-01-05T08:06:00Z")));
    assert_eq!(daily_due, Some(utc("2026-01-05T09:00:00Z")));

    advance_to(&host, "2026-01-05T08:02:00Z");
    host.set_workflows(load_source(&wf(r#"daily("09:00"), every("5m")"#, "scheduledAt")).await);
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(
        trigger_due(&host, "reload", "every:300000").await,
        every_due
    );
    assert_eq!(trigger_due(&host, "reload", "daily:09:00").await, daily_due);

    // Body-only and equivalent syntax reloads preserve timers without duplicates.
    host.set_workflows(
        load_source(&wf(
            r#"daily("09:00", { weekdays: ["sun", "sat", "fri", "thu", "wed", "tue", "mon"] }), every("300s"), every("5 minutes")"#,
            "`v2:${scheduledAt}`",
        ))
        .await,
    );
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(trigger_count(&host).await, 2);
    assert_eq!(
        trigger_due(&host, "reload", "every:300000").await,
        every_due
    );
    assert_eq!(trigger_due(&host, "reload", "daily:09:00").await, daily_due);

    // Case 3a: editing daily time in place (09:00 -> 08:30) replaces timer and fires at 08:30Z.
    host.set_workflows(load_source(&wf(r#"daily("08:30")"#, "scheduledAt")).await);
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(trigger_count(&host).await, 1);
    assert_eq!(
        trigger_due(&host, "reload", "daily:08:30").await,
        Some(utc("2026-01-05T08:30:00Z"))
    );

    // Case 3b: narrowing weekdays on Monday (08:30 -> 08:30 fri) replaces Monday timer with Friday.
    host.set_workflows(
        load_source(&wf(
            r#"daily("08:30", { weekdays: ["fri"] })"#,
            "scheduledAt",
        ))
        .await,
    );
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(trigger_due(&host, "reload", "daily:08:30").await, None);
    assert_eq!(
        trigger_due(&host, "reload", "daily:08:30:fri").await,
        Some(utc("2026-01-09T08:30:00Z"))
    );
    advance_to(&host, "2026-01-05T08:30:00Z");
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());

    // Case 3c: editing every interval (24h -> 1m) replaces the 24h timer with now + 1m.
    host.set_workflows(load_source(&wf(r#"every("24h")"#, "scheduledAt")).await);
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(
        trigger_due(&host, "reload", "every:86400000").await,
        Some(utc("2026-01-06T08:30:00Z"))
    );
    host.set_workflows(load_source(&wf(r#"every("1m")"#, "scheduledAt")).await);
    engine.fire_due_triggers(true).await.unwrap();
    assert_eq!(trigger_count(&host).await, 1);
    assert_eq!(trigger_due(&host, "reload", "every:86400000").await, None);
    assert_eq!(
        trigger_due(&host, "reload", "every:60000").await,
        Some(utc("2026-01-05T08:31:00Z"))
    );

    // Case 3d: switching every <-> daily replaces timer cleanly.
    host.set_workflows(load_source(&wf(r#"daily("09:00")"#, "scheduledAt")).await);
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(trigger_count(&host).await, 1);
    assert_eq!(trigger_due(&host, "reload", "every:60000").await, None);
    assert_eq!(
        trigger_due(&host, "reload", "daily:09:00").await,
        Some(utc("2026-01-05T09:00:00Z"))
    );
}

#[tokio::test]
async fn engine_rearms_daily_trigger_when_host_time_zone_changes() {
    let folder = load_source(
        r#"
import { workflow, daily, s } from "stead";
export default workflow(
    "tzshift",
    {
        payload: s.object({ scheduledAt: s.string() }),
        triggers: [daily("09:00")],
    },
    async ({ scheduledAt }) => scheduledAt,
);
"#,
    )
    .await;

    let host = Rc::new(MemoryHost::new());
    host.set_time_zone(tz("Europe/London"));
    host.set_workflows(folder);
    let engine = Engine::new(Rc::clone(&host));

    advance_to(&host, "2026-01-01T08:00:00Z");
    engine.sync_triggers(true).await.unwrap();
    assert_eq!(
        trigger_due(&host, "tzshift", "daily:09:00").await,
        Some(utc("2026-01-01T09:00:00Z"))
    );

    // Shift Europe/London -> America/New_York at 08:30Z (03:30 EST): re-arms to 09:00 EST (14:00Z).
    advance_to(&host, "2026-01-01T08:30:00Z");
    host.set_time_zone(tz("America/New_York"));
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());
    assert_eq!(
        trigger_due(&host, "tzshift", "daily:09:00").await,
        Some(utc("2026-01-01T14:00:00Z"))
    );

    // Shift back to Europe/London at 08:45Z: re-arms to 09:00 GMT (09:00Z) instead of skipping it.
    advance_to(&host, "2026-01-01T08:45:00Z");
    host.set_time_zone(tz("Europe/London"));
    assert!(engine.fire_due_triggers(true).await.unwrap().is_empty());
    assert_eq!(
        trigger_due(&host, "tzshift", "daily:09:00").await,
        Some(utc("2026-01-01T09:00:00Z"))
    );
}
