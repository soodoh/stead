//! Seam 1 tests for per-Turn usage persistence in `turn_usage` (never in the Thread log).

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::Home;
use common::claude::{FakeClaude, Follower, on_profile};
use stead_daemon::database::turn_usage;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, TurnSpec, TurnUsageSpec};
use stead_protocol::thread_log::ItemKind;

fn steady_options(home: &Home) -> Options {
    common::disable_auto_titles(home);
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

#[test]
fn persists_one_turn_usage_row_per_turn_with_billing_account_and_never_in_thread_log() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(
            TurnSpec::new()
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("claude-sonnet-4-6[1m]".to_owned()),
                    input_tokens: 120,
                    cache_read_tokens: 3_400,
                    cache_write_tokens: 500,
                    output_tokens: 85,
                    cost_usd: Some(0.0125),
                    ..TurnUsageSpec::default()
                }))
                .with_action(Action::text(["Done."])),
        )
        // Zero-token Turn with non-zero cost (like Claude `/compact` or `aborted_streaming`):
        // must still be persisted.
        .with_turn(
            TurnSpec::new()
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("claude-sonnet-4-6[1m]".to_owned()),
                    input_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    output_tokens: 0,
                    cost_usd: Some(0.002),
                    ..TurnUsageSpec::default()
                }))
                .with_action(Action::text(["Compacted."])),
        );
    FakeClaude::install(&home, &scenario);

    let steady = home.start(steady_options(&home));
    let thread = Follower::of_a_new_thread(&home);

    thread.send("First turn");
    let items = thread.wait_for_turns(1);
    home.advance_clock(Duration::from_secs(30));
    thread.send("Second turn");
    let items2 = thread.wait_for_turns(2);

    // Usage is never written into the Thread log.
    for item in &items2 {
        let json = serde_json::to_value(item).unwrap();
        assert_ne!(json["type"], "turn_usage");
    }
    assert!(
        items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::AssistantMessage { text } if text == "Done."))
    );

    let rows = steady
        .database()
        .read(|conn| turn_usage::by_thread(conn, &thread.thread_id))
        .unwrap();
    assert_eq!(rows.len(), 2);

    let first = &rows[0];
    assert_eq!(first.thread_id, thread.thread_id);
    assert!(!first.turn_id.is_empty());
    assert_eq!(first.harness, "claude");
    assert_eq!(first.profile, "claude");
    let expected_home = home.claude().parent().unwrap().join("user/.claude");
    assert_eq!(
        first.billing_account,
        format!("claude:{}", expected_home.display())
    );
    assert_eq!(first.model, "claude-sonnet-4-6[1m]");
    assert_eq!(first.speed, "");
    assert_eq!(first.input_tokens, 120);
    assert_eq!(first.cache_read_tokens, 3_400);
    assert_eq!(first.cache_write_tokens, 500);
    assert_eq!(first.output_tokens, 85);
    assert_eq!(first.cost_nanos, Some(12_500_000));
    assert_eq!(first.cost_currency.as_deref(), Some("USD"));

    let second = &rows[1];
    assert_ne!(second.turn_id, first.turn_id);
    assert!(second.ended_at > first.ended_at);
    assert_eq!(second.input_tokens, 0);
    assert_eq!(second.cache_read_tokens, 0);
    assert_eq!(second.cache_write_tokens, 0);
    assert_eq!(second.output_tokens, 0);
    assert_eq!(second.cost_nanos, Some(2_000_000));
    assert_eq!(second.cost_currency.as_deref(), Some("USD"));
}

#[test]
fn turn_usage_uses_configured_usage_account_and_survives_restart() {
    let home = Home::new();
    let work_home = home.claude().parent().unwrap().join("work-claude");
    home.configure(&format!(
        r#"
        [titles]
        auto = false
        refine = "off"

        [profiles.work]
        harness = "claude"
        home = "{}"
        usage.account = "acme-corp"
        "#,
        work_home.display()
    ));
    let scenario = Scenario::claude().with_turn(
        TurnSpec::new()
            .with_action(Action::TurnUsage(TurnUsageSpec {
                model: Some("claude-opus-4-6".to_owned()),
                input_tokens: 10,
                cache_read_tokens: 20,
                cache_write_tokens: 30,
                output_tokens: 40,
                cost_usd: Some(0.05),
                ..TurnUsageSpec::default()
            }))
            .with_action(Action::text(["Work done."])),
    );
    FakeClaude::install(&home, &scenario);

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let thread = Follower::of_a_new_thread_with(client, Some(on_profile("work")));
    thread.send("Work");
    thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);

    let steady = home.start(steady_options(&home));
    let rows = steady
        .database()
        .read(|conn| turn_usage::by_thread(conn, &thread_id))
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].profile, "work");
    assert_eq!(rows[0].harness, "claude");
    assert_eq!(rows[0].billing_account, "acme-corp");
    assert_eq!(rows[0].model, "claude-opus-4-6");
    assert_eq!(rows[0].input_tokens, 10);
    assert_eq!(rows[0].cache_read_tokens, 20);
    assert_eq!(rows[0].cache_write_tokens, 30);
    assert_eq!(rows[0].output_tokens, 40);
    assert_eq!(rows[0].cost_nanos, Some(50_000_000));
    assert_eq!(rows[0].cost_currency.as_deref(), Some("USD"));
}

#[test]
fn turn_usage_persists_non_empty_speed_and_empty_model() {
    let home = Home::new();
    let steady = home.start(steady_options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let now = home.now();

    let fast_row = turn_usage::TurnUsageRow {
        thread_id: thread.thread_id.clone(),
        turn_id: "turn-fast".to_owned(),
        ended_at: now,
        harness: "claude".to_owned(),
        profile: "claude".to_owned(),
        billing_account: "acme".to_owned(),
        model: "claude-opus-4-6".to_owned(),
        speed: "fast".to_owned(),
        input_tokens: 100,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        output_tokens: 50,
        cost_nanos: None,
        cost_currency: None,
    };
    let empty_model_row = turn_usage::TurnUsageRow {
        thread_id: thread.thread_id.clone(),
        turn_id: "turn-acp".to_owned(),
        ended_at: stead_protocol::Timestamp::from_unix_millis(now.unix_millis() + 1000).unwrap(),
        harness: "acp".to_owned(),
        profile: "custom-acp".to_owned(),
        billing_account: "acp:/home/dev".to_owned(),
        model: String::new(),
        speed: String::new(),
        input_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        output_tokens: 0,
        cost_nanos: Some(5_000_000),
        cost_currency: Some("USD".to_owned()),
    };

    steady
        .database()
        .write({
            let fast = fast_row.clone();
            let empty = empty_model_row.clone();
            move |tx| {
                turn_usage::record(tx, &fast)?;
                turn_usage::record(tx, &empty)
            }
        })
        .unwrap();

    let rows = steady
        .database()
        .read(|conn| turn_usage::by_thread(conn, &thread.thread_id))
        .unwrap();
    assert_eq!(rows, vec![fast_row, empty_model_row]);
}
