//! The model options of a Thread, through `stead-client` against a real Steady, with
//! `stead-fake-harness` as Harnesses that offer some: what is on offer, what a Thread can be set
//! to, and how its Harness gets it.
//!
//! The fake Harnesses `fake` and `fake-launch` declare the switches `fast` (a speed) and `deep`,
//! and the choices `tier` (a speed, `standard` or `quick`) and `style` (`plain` or `true`). `fake`
//! takes a change while it runs, and `fake-launch` only at launch. `fake-unknown` is as `fake`, but
//! declares nothing.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use common::claude::{FakeClaude, Follower, read_complete_stdin_log, says, shape};
use common::{Home, outcome, wait_for};
use serde_json::{Value, json};
use stead_client::{Client, RequestId};
use stead_daemon::database::{Database, MIGRATIONS, WriteTx};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_daemon::threads::{self, NewThread, NewThreadDefaults};
use stead_fake_harness::{Action, ModelOptionSpec, Scenario, TurnSpec};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::server::Principal;
use stead_protocol::settings::SettingsEdit;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{ModelOptionValue, THREAD_RECORD_KIND, Thread, ThreadOptions};
use stead_protocol::thread_log::ThreadId;

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// Installs the fake Harnesses, with a profile for each: `fake`, `launch` and `unknown`. `twin` is
/// another of `fake`'s, and `paid` one that bills another account. `threads` goes under
/// `[threads]`.
fn install(home: &Home, scenario: &Scenario, threads: &str) -> FakeClaude {
    let binary = home.claude().with_file_name("fake-harness");
    let harness = FakeClaude::install_at(&binary, scenario);
    let binary = binary.display();
    let profile = |slug: &str, harness: &str, more: &str| {
        format!("[profiles.{slug}]\nharness = \"{harness}\"\nbinary_path = \"{binary}\"\n{more}\n")
    };
    let text = [
        format!("[threads]\n{threads}\n"),
        profile("fake", "fake", ""),
        profile("twin", "fake", ""),
        profile("paid", "fake", "usage = { account = \"other\" }"),
        profile("launch", "fake-launch", ""),
        profile("unknown", "fake-unknown", ""),
        profile("claude", "claude", ""),
        profile("agent", "acp", ""),
    ];
    let config = home.paths().config;
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("steady.toml"), text.concat()).unwrap();
    harness
}

/// What the fake Harnesses declare, as a model that has all of it offers it.
fn all_options() -> Vec<ModelOptionSpec> {
    vec![
        ModelOptionSpec::switch("fast").in_category("speed"),
        ModelOptionSpec::choice("tier", &["standard", "quick"]).in_category("speed"),
        ModelOptionSpec::switch("deep"),
        ModelOptionSpec::choice("style", &["plain", "true"]),
    ]
}

/// A Harness whose models offer all options, and that says these texts.
fn offers_all(texts: &[&str]) -> Scenario {
    let scenario = Scenario::claude().with_model_options("", all_options());
    let turns = texts.iter().map(|text| says(text));
    turns.fold(scenario, Scenario::with_turn)
}

/// A Turn that says it is working, until it is interrupted.
fn works() -> TurnSpec {
    says("Working").with_action(Action::wait_for_interrupt())
}

fn on() -> Option<ModelOptionValue> {
    Some(ModelOptionValue::Switch(true))
}

fn text(text: &str) -> Option<ModelOptionValue> {
    Some(ModelOptionValue::Choice(text.to_owned()))
}

/// A request for these model options.
fn set<const N: usize>(options: [(&str, Option<ModelOptionValue>); N]) -> ThreadOptions {
    let options = options.into_iter();
    ThreadOptions {
        model_options: options.map(|(id, value)| (id.to_owned(), value)).collect(),
        ..ThreadOptions::default()
    }
}

/// The same, with a switch to this profile.
fn on_profile<const N: usize>(
    slug: &str,
    options: [(&str, Option<ModelOptionValue>); N],
) -> ThreadOptions {
    ThreadOptions {
        profile: Some(slug.to_owned()),
        ..set(options)
    }
}

fn new_thread(home: &Home, options: ThreadOptions) -> Follower {
    Follower::of_a_new_thread_with(home.connect().0, Some(options))
}

/// What `thread` chose, as JSON.
fn chosen(thread: &Thread) -> Value {
    json!(thread.model_options)
}

fn request_new(client: &Client, options: ThreadOptions) -> RequestId {
    client.request(RequestBody::ThreadCreate {
        cwd: "/".to_owned(),
        title: None,
        options: Some(Box::new(options)),
        workspace: None,
    })
}

/// Why it was refused, which is for an option that the Harness doesn't have.
fn refusal(outcome: Outcome) -> String {
    match outcome {
        Outcome::Error(error) => {
            assert_eq!(error.code, ErrorCode::UnsupportedOption, "{error:?}");
            error.message
        }
        Outcome::Result(result) => panic!("it wasn't refused: {result:?}"),
    }
}

/// The Thread's Environment index record.
struct Record {
    client: Client,
    subscription: SubscriptionId,
    key: ThreadId,
}

impl Record {
    fn of(home: &Home, thread: &Follower) -> Self {
        let client = home.connect().0;
        let subscription = client.subscribe_environment_index();
        let key = thread.thread_id.clone();
        Self {
            client,
            subscription,
            key,
        }
    }

    fn get(&self) -> Option<Value> {
        let (_, records) = self.client.environment_index(self.subscription)?;
        records.get(THREAD_RECORD_KIND, self.key.as_str()).cloned()
    }

    /// Each option on offer, as `<id>=<value in force>`, or as `<id>` without one.
    fn offered(&self) -> Option<Vec<String>> {
        let record = self.get()?;
        let options = record["offered_model_options"].as_array().cloned();
        let options = options.unwrap_or_default().into_iter();
        let brief = options.map(|option| {
            let id = option["id"].as_str().unwrap().to_owned();
            match option.get("value") {
                Some(value) => format!("{id}={value}"),
                None => id,
            }
        });
        Some(brief.collect())
    }

    /// Waits until these are on offer.
    #[track_caller]
    fn wait_for(&self, offered: &[&str]) {
        let mut last = None;
        let deadline = std::time::Instant::now() + common::PATIENCE;
        while std::time::Instant::now() < deadline {
            last = self.offered();
            if last.as_ref().is_some_and(|last| last == offered) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("{offered:?} was never on offer, but {last:?}");
    }
}

const DECLARED: [&str; 4] = ["fast", "tier", "deep", "style"];
const ALL_AT_FIRST: [&str; 4] = [
    "fast=false",
    r#"tier="standard""#,
    "deep=false",
    r#"style="plain""#,
];

/// What the Harness was sent, without what its adapter asks by itself.
fn received(harness: &FakeClaude) -> Vec<String> {
    let mut received = harness.received();
    received.retain(|what| !matches!(what.as_str(), "get_settings" | "list_models"));
    received
}

/// The `--model-option`s of a launch.
fn launched_with(args: &str) -> Vec<String> {
    let args: Vec<&str> = args.split(' ').collect();
    let pairs = args.windows(2).filter(|pair| pair[0] == "--model-option");
    pairs.map(|pair| pair[1].to_owned()).collect()
}

#[test]
fn the_index_record_has_what_was_chosen_and_what_is_on_offer() {
    let home = Home::new();
    let mut offered = all_options();
    offered[0].held_back = Some("Rate limited.".to_owned());
    offered[0].name = "Fast mode".to_owned();
    offered[0].description = "Costs more.".to_owned();
    let scenario = Scenario::claude()
        .with_model_options("", offered)
        .with_model_options("small", vec![ModelOptionSpec::switch("deep")])
        .with_turn(says("One"));
    install(&home, &scenario, "");
    let steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", [("deep", on())]));
    let record = Record::of(&home, &thread);
    // No session has said yet what its model has.
    record.wait_for(&DECLARED);
    assert_eq!(
        record.get().unwrap()["model_options"],
        json!({"deep": true})
    );

    thread.send("Go");
    thread.wait_for_turns(1);
    record.wait_for(&[
        "fast=false",
        r#"tier="standard""#,
        "deep=true",
        r#"style="plain""#,
    ]);
    let shown = record.get().unwrap()["offered_model_options"].clone();
    assert_eq!(
        shown[0],
        json!({
            "id": "fast", "name": "Fast mode", "description": "Costs more.",
            "category": "speed", "value": false, "held_back": "Rate limited.",
        })
    );
    assert_eq!(
        shown[3]["choices"],
        json!([{"value": "plain", "name": "plain"}, {"value": "true", "name": "true"}])
    );

    // Another model has others, and says so once it is in force.
    thread.set(ThreadOptions {
        model: Some("small".to_owned()),
        ..ThreadOptions::default()
    });
    record.wait_for(&["deep=true"]);
    // The report is about the other profile until this one's process has said something.
    thread.set(on_profile("twin", []));
    record.wait_for(&DECLARED);
    // It outlives the process that made it, and Steady.
    thread.set(on_profile("fake", []));
    record.wait_for(&["deep=true"]);
    drop(record);
    let thread_id = thread.stop_with(steady);
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    Record::of(&home, &thread).wait_for(&["deep=true"]);
}

#[test]
fn a_renamed_profile_keeps_what_its_threads_are_offered() {
    let home = Home::new();
    let harness = install(&home, &offers_all(&["One"]), "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("twin", []));
    thread.send("Go");
    thread.wait_for_turns(1);
    let record = Record::of(&home, &thread);
    record.wait_for(&ALL_AT_FIRST);
    let request = thread.client.request(RequestBody::SettingsText);
    let Outcome::Result(ResponseBody::SettingsText { revision, .. }) =
        outcome(&thread.client, request)
    else {
        panic!("there is no text");
    };
    let request = thread.client.request(RequestBody::SettingsEdit {
        base: revision,
        edits: vec![SettingsEdit::RenameProfile {
            from: "twin".to_owned(),
            to: "job".to_owned(),
        }],
    });
    let edited = outcome(&thread.client, request);
    assert!(matches!(edited, Outcome::Result(_)), "{edited:?}");
    assert_eq!(thread.thread().profile, "job");
    record.wait_for(&ALL_AT_FIRST);
    thread.set(set([("deep", on())]));
    record.wait_for(&[
        "fast=false",
        r#"tier="standard""#,
        "deep=true",
        r#"style="plain""#,
    ]);
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn a_request_keeps_the_options_it_does_not_name_and_null_clears_one() {
    let home = Home::new();
    install(&home, &offers_all(&[]), "");
    let _steady = home.start(options(&home));
    let thread = new_thread(
        &home,
        on_profile("fake", [("fast", on()), ("style", text("true"))]),
    );
    assert_eq!(
        chosen(&thread.thread()),
        json!({"fast": true, "style": "true"})
    );
    let changed = thread.set(set([("deep", on())]));
    assert_eq!(
        chosen(&changed),
        json!({"deep": true, "fast": true, "style": "true"})
    );
    // Nothing is wrong with clearing one that isn't set, or that nobody has.
    let changed = thread.set(set([("fast", None), ("tier", None), ("gone", None)]));
    assert_eq!(chosen(&changed), json!({"deep": true, "style": "true"}));
    // A change of something else leaves them alone.
    let changed = thread.set(ThreadOptions {
        effort: Some("high".to_owned()),
        ..ThreadOptions::default()
    });
    assert_eq!(chosen(&changed), json!({"deep": true, "style": "true"}));
    assert_eq!(thread.thread(), changed);
}

#[test]
fn an_option_or_value_that_is_not_on_offer_is_refused_with_the_valid_ones() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options(
            "",
            vec![ModelOptionSpec::choice("style", &["plain", "new"])],
        )
        .with_turn(says("One"));
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let client = home.connect().0;
    let refused_new = |options| refusal(outcome(&client, request_new(&client, options)));

    let refused = refused_new(on_profile("fake", [("turbo", on())]));
    for valid in ["`fast` (true or false)", r#"`style` ("plain", "true")"#] {
        assert!(refused.contains(valid), "{refused}");
    }
    let refused = refused_new(on_profile("fake", [("style", text("fancy"))]));
    assert!(refused.contains(r#""plain", "true""#), "{refused}");
    // Claude offers `ultracode` and `fast`.
    let refused = refused_new(on_profile("claude", [("turbo", on())]));
    assert!(refused.contains("`ultracode` (true or false)"), "{refused}");
    assert!(refused.contains("`fast` (true or false)"), "{refused}");
    // The effort has a field of its own, also where nobody knows the options.
    refused_new(on_profile("unknown", [("effort", text("high"))]));
    refused_new(on_profile("unknown", [("", on())]));

    // What the session said counts instead of what the adapter declares.
    let thread = new_thread(&home, on_profile("fake", []));
    thread.send("Go");
    thread.wait_for_turns(1);
    Record::of(&home, &thread).wait_for(&[r#"style="plain""#]);
    let refused = refusal(thread.try_set(set([("fast", on())])));
    assert!(refused.contains(r#"`style` ("plain", "new")"#), "{refused}");
    assert!(!refused.contains("true or false"), "{refused}");
    refusal(thread.try_set(set([("style", text("true"))])));
    assert_eq!(chosen(&thread.thread()), json!({}));
    thread.set(set([("style", text("new"))]));

    // It says nothing about another model.
    let other = |options| ThreadOptions {
        model: Some("small".to_owned()),
        ..options
    };
    refusal(thread.try_set(other(set([("style", text("new"))]))));
    assert_eq!(thread.thread().model, None);
    let changed = thread.set(other(set([("fast", on())])));
    assert_eq!(chosen(&changed), json!({"fast": true, "style": "new"}));
}

#[test]
fn a_value_takes_the_form_that_its_option_has() {
    let home = Home::new();
    let harness = install(&home, &offers_all(&["One"]), "");
    let _steady = home.start(options(&home));
    // The text sets the switch, and is the value of the choice.
    let words = [("deep", text("true")), ("style", text("true"))];
    let thread = new_thread(&home, on_profile("fake", words.clone()));
    let known = json!({"deep": true, "style": "true"});
    assert_eq!(chosen(&thread.thread()), known);
    let changed = thread.set(set([("deep", text("false"))]));
    assert_eq!(chosen(&changed), json!({"deep": false, "style": "true"}));
    // A boolean never is one of a choice's values.
    let refused = refusal(thread.try_set(set([("style", on())])));
    assert!(refused.contains(r#""plain", "true""#), "{refused}");

    // While nobody knows the options, a value stays as it is.
    let thread = new_thread(&home, on_profile("unknown", words));
    let changed = thread.set(set([("other", text("x"))]));
    assert_eq!(
        chosen(&changed),
        json!({"deep": "true", "other": "x", "style": "true"})
    );
    Record::of(&home, &thread).wait_for(&[]);
    thread.set(set([("other", None)]));
    thread.send("Go");
    thread.wait_for_turns(1);
    Record::of(&home, &thread).wait_for(&[
        "fast=false",
        r#"tier="standard""#,
        "deep=true",
        r#"style="true""#,
    ]);
    // The session has said that one of them is a switch, and it was set as one.
    assert_eq!(chosen(&thread.thread()), known);
    assert_eq!(
        received(&harness),
        [
            "initialize",
            "set_model_option deep=true",
            r#"set_model_option style="true""#,
            "Go",
        ]
    );
}

#[test]
fn a_harness_that_can_change_an_option_does_so_at_once() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", all_options())
        .with_turn(works())
        .with_turn(says("Two"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let chosen_first = [("fast", on()), ("tier", text("quick")), ("deep", on())];
    let thread = new_thread(&home, on_profile("fake", chosen_first));
    thread.send("Go");
    thread.wait_for_text("Working");
    // One that is set already needs no change.
    thread.set(set([("style", text("true")), ("deep", on())]));
    // A speed that is cleared goes back to standard.
    let changed = thread.set(set([("fast", None), ("tier", None)]));
    assert_eq!(chosen(&changed), json!({"deep": true, "style": "true"}));
    let record = Record::of(&home, &thread);
    record.wait_for(&[
        "fast=false",
        r#"tier="standard""#,
        "deep=true",
        r#"style="true""#,
    ]);
    thread.interrupt();
    thread.wait_for_turns(1);
    thread.send("Again");
    thread.wait_for_turns(2);
    assert_eq!(
        received(&harness),
        [
            // The ones that were chosen before come ahead of the first message.
            "initialize",
            "set_model_option deep=true",
            "set_model_option fast=true",
            r#"set_model_option tier="quick""#,
            "Go",
            r#"set_model_option style="true""#,
            "set_model_option fast=false",
            r#"set_model_option tier="standard""#,
            "interrupt",
            "Again",
        ]
    );
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn any_other_cleared_option_replaces_the_process_at_the_end_of_the_turn() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", all_options())
        .with_turn(works());
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", [("deep", on()), ("fast", on())]));
    thread.send("Go");
    thread.wait_for_text("Working");
    harness.script(&offers_all(&["Two"]));
    thread.set(set([("deep", None)]));
    thread.send("Queued");
    assert_eq!(harness.launches().len(), 1);
    thread.interrupt();
    thread.wait_for_text("Two");
    let received = received(&harness);
    assert_eq!(harness.launches().len(), 2);
    let second = received.iter().rposition(|it| it == "initialize").unwrap();
    assert_eq!(
        received[second..],
        ["initialize", "set_model_option fast=true", "Queued"]
    );
}

#[test]
fn a_harness_that_takes_options_only_at_launch_gets_them_with_the_next_process() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", all_options())
        .with_turn(works());
    let harness = install(&home, &scenario, "");
    let steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("launch", [("fast", on())]));
    thread.send("Go");
    thread.wait_for_text("Working");
    Record::of(&home, &thread).wait_for(&[
        "fast=true",
        r#"tier="standard""#,
        "deep=false",
        r#"style="plain""#,
    ]);
    harness.script(&offers_all(&["Two"]));
    thread.set(set([("style", text("true"))]));
    thread.send("Queued");
    thread.interrupt();
    thread.wait_for_text("Two");
    thread.wait_for_turns(2);

    // A speed that is cleared takes a new process too, at standard speed.
    harness.script(&offers_all(&["Three", "Four"]));
    thread.set(set([("fast", None)]));
    thread.send("Slower");
    thread.wait_for_turns(3);
    Record::of(&home, &thread).wait_for(&[
        "fast=false",
        r#"tier="standard""#,
        "deep=false",
        r#"style="true""#,
    ]);

    // The same options need no other process, also for the next Steady.
    let thread_id = thread.stop_with(steady);
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.set(set([("style", text("true"))]));
    thread.send("More");
    thread.wait_for_turns(4);
    let launches = harness.launches();
    let launched: Vec<_> = launches
        .iter()
        .map(|(_, args)| launched_with(args))
        .collect();
    assert_eq!(
        launched,
        [
            // It is told to run at standard speed too, since it could start at another by itself.
            vec!["fast=true", r#"tier="standard""#],
            vec!["fast=true", r#"style="true""#, r#"tier="standard""#],
            vec!["fast=false", r#"style="true""#, r#"tier="standard""#],
        ]
    );
    let sent = received(&harness);
    assert!(
        !sent.iter().any(|it| it.starts_with("set_model_option")),
        "{sent:?}"
    );
}

#[test]
fn a_fresh_session_keeps_the_options() {
    let home = Home::new();
    let harness = install(&home, &offers_all(&["One"]), "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", [("fast", on()), ("deep", on())]));
    thread.send("Go");
    thread.wait_for_turns(1);
    let record = Record::of(&home, &thread);
    let in_force = [
        "fast=true",
        r#"tier="standard""#,
        "deep=true",
        r#"style="plain""#,
    ];
    record.wait_for(&in_force);
    let started = Outcome::Result(ResponseBody::ThreadFreshSessionStarted);
    assert_eq!(thread.try_fresh_session(), started);
    assert_eq!(
        chosen(&thread.thread()),
        json!({"deep": true, "fast": true})
    );
    thread.send("Again");
    thread.wait_for_turns(2);
    record.wait_for(&in_force);
    let sent = received(&harness);
    let second = sent.iter().rposition(|it| it == "initialize").unwrap();
    assert_eq!(
        sent[second..],
        [
            "initialize",
            "set_model_option deep=true",
            "set_model_option fast=true",
            "Again"
        ]
    );
}

#[test]
fn a_switch_keeps_the_options_that_the_new_profile_can_have_and_pay_for() {
    let home = Home::new();
    install(&home, &offers_all(&["One"]), "");
    let _steady = home.start(options(&home));
    let all = || {
        [
            ("fast", on()),
            ("tier", text("quick")),
            ("deep", on()),
            ("style", text("true")),
        ]
    };
    let notices = |thread: &Follower| -> Vec<String> {
        let items = shape(&thread.items()).into_iter();
        items.filter(|item| item.starts_with("notice")).collect()
    };
    let after_switch = |thread: &Follower, count: usize| {
        thread.wait_until("the switch", |items| {
            let switches = shape(items);
            switches
                .iter()
                .filter(|it| it.starts_with("profile"))
                .count()
                == count
        });
    };

    let thread = new_thread(&home, on_profile("fake", all()));
    let everything = chosen(&thread.thread());
    let changed = thread.set(on_profile("twin", []));
    assert_eq!(chosen(&changed), everything);
    after_switch(&thread, 1);
    assert_eq!(notices(&thread), [""; 0]);

    // Nobody agreed to pay for a speed from another account.
    let changed = thread.set(on_profile("paid", []));
    assert_eq!(chosen(&changed), json!({"deep": true, "style": "true"}));
    let items = thread.wait_until("the notice", |items| items.len() >= 3);
    let last = shape(&items).pop().unwrap();
    assert!(
        last.starts_with("notice") && last.contains("`fast`, `tier`"),
        "{last}"
    );
    // They don't come back with the first account.
    let changed = thread.set(on_profile("fake", []));
    assert_eq!(chosen(&changed), json!({"deep": true, "style": "true"}));
    after_switch(&thread, 3);
    assert_eq!(notices(&thread).len(), 1);

    // Unless the request says so.
    let thread = new_thread(&home, on_profile("fake", all()));
    let changed = thread.set(on_profile("paid", [("tier", text("quick"))]));
    assert_eq!(chosen(&changed), everything);
    after_switch(&thread, 1);
    assert_eq!(notices(&thread), [""; 0]);
    // Another Harness has options of its own.
    let changed = thread.set(on_profile("launch", []));
    assert_eq!(chosen(&changed), json!({}));
    let changed = thread.set(on_profile("fake", [("deep", on())]));
    assert_eq!(chosen(&changed), json!({"deep": true}));
    after_switch(&thread, 3);
    assert_eq!(notices(&thread), [""; 0]);
}

#[test]
fn a_change_during_a_pending_switch_waits_for_the_next_process() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", all_options())
        .with_turn(works());
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", [("fast", on())]));
    thread.send("Go");
    thread.wait_for_text("Working");
    // The running Turn goes on as the profile that it started with.
    thread.set(on_profile("paid", [("deep", on())]));
    assert_eq!(received(&harness).len(), 3);
    // Back on that one, its process gets what has changed since. The speed is gone.
    let changed = thread.set(on_profile("fake", []));
    assert_eq!(chosen(&changed), json!({"deep": true}));
    Record::of(&home, &thread).wait_for(&[
        "fast=false",
        r#"tier="standard""#,
        "deep=true",
        r#"style="plain""#,
    ]);
    assert_eq!(
        received(&harness),
        [
            "initialize",
            "set_model_option fast=true",
            "Go",
            "set_model_option deep=true",
            "set_model_option fast=false",
        ]
    );
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn an_option_that_nobody_knows_yet_may_be_a_speed_when_another_account_pays() {
    let home = Home::new();
    let binary = home.claude().with_file_name("fake-harness");
    install(&home, &offers_all(&["One"]), "");
    let config = home.paths().config.join("steady.toml");
    let text = fs::read_to_string(&config).unwrap();
    let paid = format!(
        "[profiles.other]\nharness = \"fake-unknown\"\nbinary_path = \"{}\"\n\
         usage = {{ account = \"other\" }}\n",
        binary.display()
    );
    fs::write(&config, text + &paid).unwrap();
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("unknown", [("deep", on())]));
    assert_eq!(chosen(&thread.set(on_profile("other", []))), json!({}));
    // A session has said that this one isn't.
    let thread = new_thread(
        &home,
        on_profile("unknown", [("deep", on()), ("fast", on())]),
    );
    thread.send("Go");
    thread.wait_for_turns(1);
    Record::of(&home, &thread).wait_for(&[
        "fast=true",
        r#"tier="standard""#,
        "deep=true",
        r#"style="plain""#,
    ]);
    let changed = thread.set(on_profile("other", []));
    assert_eq!(chosen(&changed), json!({"deep": true}));
}

#[test]
fn a_new_thread_gets_the_options_of_the_settings() {
    let home = Home::new();
    let default = r#"default_model = { profile = "fake", options = { effort = "high", fast = true, deep = "true", style = "plain" } }"#;
    let harness = install(&home, &offers_all(&["One"]), default);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let created = thread.thread();
    assert_eq!(
        chosen(&created),
        json!({"deep": true, "fast": true, "style": "plain"})
    );
    assert_eq!(created.effort.as_deref(), Some("high"));
    assert_eq!(shape(&thread.items()), [""; 0]);
    thread.send("Go");
    thread.wait_for_turns(1);
    assert_eq!(
        received(&harness)[1..],
        [
            "set_model_option deep=true",
            "set_model_option fast=true",
            r#"set_model_option style="plain""#,
            "Go",
        ]
    );
    // What the request names wins, key by key.
    let named = set([("fast", None), ("style", text("true"))]);
    let thread = new_thread(&home, named);
    assert_eq!(
        chosen(&thread.thread()),
        json!({"deep": true, "style": "true"})
    );
    // They are one profile's.
    let thread = new_thread(&home, on_profile("twin", []));
    assert_eq!(chosen(&thread.thread()), json!({}));
}

#[test]
fn a_default_that_the_harness_cannot_have_is_left_out_with_a_notice() {
    let home = Home::new();
    let default = r#"default_model = { profile = "fake", options = { effort = true, turbo = true, style = true, deep = true } }"#;
    install(&home, &offers_all(&["One"]), default);
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    let created = thread.thread();
    assert_eq!(chosen(&created), json!({"deep": true}));
    assert_eq!(created.effort, None);
    let items = thread.wait_until("the notices", |items| items.len() == 3);
    for (item, (key, reason)) in shape(&items).iter().zip([
        ("effort", "text"),
        ("style", r#""plain", "true""#),
        ("turbo", "`fast` (true or false)"),
    ]) {
        let key = format!("notice: `threads.default_model.options.{key}` is ignored, because ");
        assert!(item.starts_with(&key) && item.contains(reason), "{item}");
    }
    // One that the request names isn't taken from the settings.
    let named = ThreadOptions {
        effort: Some("low".to_owned()),
        ..set([("style", None)])
    };
    let thread = new_thread(&home, named);
    let items = thread.wait_until("the notice", |items| !items.is_empty());
    assert!(items.len() == 1 && shape(&items)[0].contains("turbo"));
}

/// Answers as a released Steady does, but starts each Thread as one that nobody watches.
struct Unwatched;

impl Requests for Unwatched {
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        match body {
            RequestBody::ThreadCreate { cwd, options, .. } => {
                let new = NewThread {
                    cwd,
                    options: options.map(|it| *it).unwrap_or_default(),
                    defaults: NewThreadDefaults::WithoutSpeed,
                    ..NewThread::default()
                };
                threads::create(tx, new, repo, profiles, now)
            }
            body => SteadyRequests.apply(tx, principal, body, profiles, repo, now),
        }
    }

    fn answer(
        &self,
        connection: &rusqlite::Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

#[test]
fn a_thread_that_nobody_watches_gets_no_speed_from_the_settings() {
    let started_with = |default: &str, options: ThreadOptions| {
        let home = Home::new();
        install(&home, &offers_all(&[]), default);
        let _steady = home.start(Options {
            requests: Arc::new(Unwatched),
            ..home.options()
        });
        let thread = new_thread(&home, options);
        let notices = shape(&thread.items());
        assert_eq!(notices, [""; 0]);
        let thread = thread.thread();
        (chosen(&thread), thread.effort)
    };
    let default = r#"default_model = { profile = "fake", options = { effort = "high", fast = true, tier = "bogus", deep = true } }"#;
    let high = Some("high".to_owned());
    assert_eq!(
        started_with(default, set([])),
        (json!({"deep": true}), high.clone())
    );
    // It can name one itself.
    assert_eq!(
        started_with(default, set([("tier", text("quick"))])),
        (json!({"deep": true, "tier": "quick"}), high.clone())
    );
    // Nobody can say that these don't change the speed.
    let default = default.replace(r#""fake""#, r#""unknown""#);
    assert_eq!(started_with(&default, set([])), (json!({}), high));
}

/// A report that the Harness makes by itself.
fn reports(options: &[ModelOptionSpec]) -> Action {
    Action::RawJson {
        value: json!({"type": "stead_model_options", "options": options}),
    }
}

/// `text`, once these reports are made, and then a wait for an interrupt.
fn reports_and_works(reported: &[Vec<ModelOptionSpec>], text: &str) -> TurnSpec {
    let turn = TurnSpec::new();
    let turn = reported
        .iter()
        .fold(turn, |turn, options| turn.with_action(reports(options)));
    turn.with_action(Action::text([text]))
        .with_action(Action::wait_for_interrupt())
}

fn fast() -> ModelOptionSpec {
    ModelOptionSpec::switch("fast").in_category("speed")
}

fn deep() -> ModelOptionSpec {
    ModelOptionSpec::switch("deep")
}

fn tier() -> ModelOptionSpec {
    ModelOptionSpec::choice("tier", &["standard", "quick", "turbo"]).in_category("speed")
}

/// What the Thread's notices say.
fn notices(thread: &Follower) -> Vec<String> {
    let items = shape(&thread.items()).into_iter();
    items
        .filter_map(|item| Some(item.strip_prefix("notice: ")?.to_owned()))
        // No version of an ACP agent is tested.
        .filter(|notice| !notice.starts_with("Stead wasn't tested"))
        .collect()
}

/// Checks that there is one notice for each of these, with all that it names.
#[track_caller]
fn check_notices(thread: &Follower, expected: &[&[&str]]) {
    let notices = notices(thread);
    let matches = |(notice, named): (&String, &&[&str])| named.iter().all(|it| notice.contains(it));
    assert!(
        notices.len() == expected.len() && notices.iter().zip(expected).all(matches),
        "{notices:#?} aren't {expected:?}"
    );
}

/// The reason why the option `id` is held back.
fn held_back(record: &Record, id: &str) -> Option<String> {
    let record = record.get()?;
    let options = record["offered_model_options"].as_array()?;
    let option = options.iter().find(|option| option["id"] == id)?;
    Some(option.get("held_back")?.as_str()?.to_owned())
}

fn on_model(model: &str) -> ThreadOptions {
    ThreadOptions {
        model: Some(model.to_owned()),
        ..ThreadOptions::default()
    }
}

#[test]
fn an_option_that_the_model_lacks_is_removed_and_a_speed_comes_back_at_standard() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", vec![fast(), deep()])
        .with_model_options("small", vec![deep()])
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let mut chosen_first = on_profile("fake", [("fast", on()), ("deep", on())]);
    chosen_first.model = Some("big".to_owned());
    let thread = new_thread(&home, chosen_first);
    thread.send("Go");
    thread.wait_for_turns(1);
    let record = Record::of(&home, &thread);
    record.wait_for(&["fast=true", "deep=true"]);

    thread.set(on_model("small"));
    record.wait_for(&["deep=true"]);
    assert_eq!(chosen(&thread.thread()), json!({"deep": true}));
    thread.wait_until("the notice", |_| notices(&thread).len() == 1);
    check_notices(&thread, &[&["`fast`", "`small`"]]);

    // The Harness has it on again with the model, and the message waits until it is off.
    thread.set(on_model("big"));
    thread.send("Back");
    thread.wait_for_turns(2);
    record.wait_for(&["fast=false", "deep=true"]);
    assert_eq!(chosen(&thread.thread()), json!({"deep": true}));
    check_notices(
        &thread,
        &[
            &["`fast`", "`small`"],
            &["Fake", "`fast`", "at on", "back to off"],
        ],
    );
    assert_eq!(
        received(&harness),
        [
            "initialize",
            "set_model_option deep=true",
            "set_model_option fast=true",
            "Go",
            r#"apply_flag_settings {"model":"small"}"#,
            r#"apply_flag_settings {"model":"big"}"#,
            "set_model_option fast=false",
            "Back",
        ]
    );
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn a_chosen_option_that_the_first_report_lacks_is_removed() {
    let home = Home::new();
    let offered = Scenario::claude().with_model_options("", vec![deep()]);
    let harness = install(&home, &offered.with_turn(says("One")), "");
    let _steady = home.start(options(&home));
    let thread = new_thread(
        &home,
        on_profile("launch", [("fast", on()), ("deep", on())]),
    );
    thread.send("Go");
    thread.wait_for_turns(1);
    assert_eq!(chosen(&thread.thread()), json!({"deep": true}));
    check_notices(&thread, &[&["`fast`", "doesn't offer"]]);
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn a_first_report_that_lacks_one_option_leaves_the_others_as_chosen() {
    let home = Home::new();
    let offered = vec![fast(), tier().at("turbo")];
    let scenario = Scenario::claude()
        .with_model_options("", offered)
        .with_turn(says("One"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let all = [("deep", on()), ("fast", on()), ("tier", text("quick"))];
    let thread = new_thread(&home, on_profile("fake", all));
    thread.send("Go");
    thread.wait_for_turns(1);
    Record::of(&home, &thread).wait_for(&["fast=true", r#"tier="quick""#]);
    assert_eq!(
        chosen(&thread.thread()),
        json!({"fast": true, "tier": "quick"})
    );
    // The adapter tells of the refusal, and Steady only of what the Thread lost.
    check_notices(
        &thread,
        &[&["`deep`", "doesn't offer"], &["The fake Harness refused"]],
    );
    assert_eq!(
        received(&harness),
        [
            "initialize",
            "set_model_option deep=true",
            "set_model_option fast=true",
            r#"set_model_option tier="quick""#,
            "Go",
        ]
    );
}

#[test]
fn an_option_that_goes_during_a_turn_is_removed() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", vec![fast(), deep()])
        .with_turn(reports_and_works(&[vec![deep()], vec![deep()]], "Working"))
        .with_turn(says("Two"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", [("fast", on())]));
    thread.send("Go");
    thread.wait_for_text("Working");
    assert_eq!(chosen(&thread.thread()), json!({}));
    check_notices(&thread, &[&["`fast`", "The current model"]]);
    thread.interrupt();
    thread.wait_for_turns(1);
    thread.send("More");
    thread.wait_for_turns(2);
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn a_speed_that_a_session_starts_with_is_set_back_before_the_first_message() {
    let home = Home::new();
    let offered = vec![fast().at(true), tier().at("turbo")];
    let scenario = Scenario::claude()
        .with_model_options("", offered)
        .with_turn(says("One"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", []));
    thread.send("Go");
    thread.wait_for_turns(1);
    check_notices(
        &thread,
        &[
            &["`fast`", "at on", "back to off"],
            &["`tier`", r#""turbo""#, r#"back to "standard""#],
        ],
    );
    assert_eq!(chosen(&thread.thread()), json!({}));
    assert_eq!(
        received(&harness),
        [
            "initialize",
            "set_model_option fast=false",
            r#"set_model_option tier="standard""#,
            "Go",
        ]
    );
}

#[test]
fn an_interrupt_stops_the_message_that_waits_for_the_speed() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", vec![fast().at(true).after_ms(1000)])
        .with_turn(works())
        .with_turn(says("Two"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", []));
    thread.send("Go");
    wait_for("the speed to be set back", || {
        harness.was_sent("set_model_option").then_some(())
    });
    thread.interrupt();
    thread.wait_for_turns(1);
    assert_eq!(
        received(&harness),
        [
            "initialize",
            "set_model_option fast=false",
            "Go",
            "interrupt"
        ]
    );
}

#[test]
fn a_message_waits_until_the_speed_that_was_cleared_is_off() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", vec![fast().after_ms(1000)])
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", [("fast", on())]));
    thread.send("Go");
    thread.wait_for_turns(1);
    thread.set(set([("fast", None)]));
    thread.send("Slower");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let is_sent = harness.was_sent("Slower");
    let record = Record::of(&home, &thread);
    record.wait_for(&["fast=false"]);
    assert!(!is_sent, "it was sent before the answer");
    thread.wait_for_turns(2);
    check_notices(&thread, &[]);
}

#[test]
fn a_speed_that_the_harness_changes_by_itself_is_set_back_to_the_chosen_one() {
    let home = Home::new();
    let changed = vec![fast().at(true), tier().at("turbo")];
    let scenario = Scenario::claude()
        .with_model_options("", vec![fast().after_ms(1000), tier()])
        .with_turn(reports_and_works(&[changed], "Working"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", [("tier", text("quick"))]));
    thread.send("Go");
    // A steer waits for the Harness's answer too.
    wait_for("the speeds to be set back", || {
        harness.was_sent("\"fast\"").then_some(())
    });
    thread.send("Steer");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let is_sent = harness.was_sent("Steer");
    assert!(!is_sent || notices(&thread).len() == 2);
    thread.wait_until("both to be set back", |_| notices(&thread).len() == 2);
    wait_for("the steer", || harness.was_sent("Steer").then_some(()));
    // Its log is whole once the Turn has ended. The steer may get a Turn of its own then.
    thread.interrupt();
    thread.wait_until("the end of the Turn", |items| {
        shape(items)
            .iter()
            .any(|item| item.starts_with("interrupted"))
    });
    check_notices(
        &thread,
        &[
            &["`fast`", "at on", "back to off"],
            &["`tier`", r#""turbo""#, r#"back to "quick""#],
        ],
    );
    assert_eq!(chosen(&thread.thread()), json!({"tier": "quick"}));
    assert_eq!(
        received(&harness)[3..],
        [
            "set_model_option fast=false",
            r#"set_model_option tier="quick""#,
            "Steer",
            "interrupt",
        ]
    );
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn a_harness_that_does_not_set_a_speed_back_still_gets_the_message() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", vec![fast().at(true).fixed(None), deep()])
        .with_turn(says("One"))
        .with_turn(says("Two"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let refused: &[&str] = &["`fast`", "still runs at on"];
    let thread = new_thread(&home, on_profile("fake", []));
    thread.send("Go");
    thread.wait_for_turns(1);
    check_notices(&thread, &[refused]);
    // It isn't asked again and again.
    thread.set(set([("deep", on())]));
    Record::of(&home, &thread).wait_for(&["fast=true", "deep=true"]);
    thread.send("More");
    thread.wait_for_turns(2);
    check_notices(&thread, &[refused]);
    assert_eq!(
        received(&harness),
        [
            "initialize",
            "set_model_option fast=false",
            "Go",
            "set_model_option deep=true",
            "More"
        ]
    );

    // One that takes options only at launch was asked then.
    let thread = new_thread(&home, on_profile("launch", []));
    thread.send("Go");
    thread.wait_for_turns(1);
    check_notices(&thread, &[refused]);
    assert_eq!(harness.launches().len(), 2);
}

#[test]
fn a_harness_that_takes_options_only_at_launch_is_launched_at_standard_speed() {
    let home = Home::new();
    let on_by_default = || vec![fast().at(true), deep()];
    let scenario = Scenario::claude()
        .with_model_options("", on_by_default())
        .with_turn(reports_and_works(&[on_by_default()], "Working"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("launch", []));
    thread.send("Go");
    thread.wait_for_text("Working");
    // It has changed the speed by itself, which only another process can set back.
    thread.wait_until("the notice", |_| notices(&thread).len() == 1);
    check_notices(&thread, &[&["`fast`", "to on", "back to off"]]);
    let next = Scenario::claude().with_model_options("", on_by_default());
    harness.script(&next.with_turn(says("Two")));
    // Not even a steer goes to the one that runs.
    thread.send("Next");
    thread.interrupt();
    thread.wait_for_turns(2);
    let record = Record::of(&home, &thread);
    record.wait_for(&["fast=false", "deep=false"]);
    assert_eq!(chosen(&thread.thread()), json!({}));
    assert_eq!(notices(&thread).len(), 1);
    let launches = harness.launches();
    let launched = launches.iter().map(|(_, args)| launched_with(args));
    assert_eq!(
        launched.collect::<Vec<_>>(),
        [
            // Nothing has said yet that the model has no `tier`.
            vec!["fast=false", r#"tier="standard""#],
            vec!["fast=false"],
        ]
    );
    assert_eq!(
        received(&harness),
        ["initialize", "Go", "interrupt", "initialize", "Next"]
    );
}

#[test]
fn an_option_that_the_harness_holds_back_is_kept_with_one_notice_for_each_reason() {
    let home = Home::new();
    let off = |reason: &str| vec![fast().fixed(Some(reason)), deep()];
    let limited = "Rate limited.";
    let reported = [
        off(limited),
        off(limited),
        off("Out of credits."),
        // It is in force, which clears the reason.
        vec![fast().at(true), deep()],
        off(limited),
    ];
    let scenario = Scenario::claude()
        .with_model_options("", off(limited))
        .with_turn(reports_and_works(&reported, "Working"));
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    for profile in ["fake", "launch"] {
        let thread = new_thread(&home, on_profile(profile, [("fast", on())]));
        thread.send("Go");
        thread.wait_for_text("Working");
        thread.wait_until("the notices", |_| notices(&thread).len() == 3);
        let limited: &[&str] = &["`fast`", "Rate limited."];
        check_notices(&thread, &[limited, &["`fast`", "Out of credits."], limited]);
        assert_eq!(chosen(&thread.thread()), json!({"fast": true}));
        let record = Record::of(&home, &thread);
        record.wait_for(&["fast=false", "deep=false"]);
        assert_eq!(held_back(&record, "fast").as_deref(), Some("Rate limited."));
    }
}

#[test]
fn a_reason_goes_once_the_chosen_value_is_in_force() {
    let home = Home::new();
    // The Harness still gives a reason with the value that was chosen.
    let mut in_force = deep().at(true);
    in_force.held_back = Some("Old news.".to_owned());
    let reported = [vec![deep().fixed(Some("Busy."))], vec![in_force.clone()]];
    let scenario = Scenario::claude()
        .with_model_options("", vec![in_force])
        .with_turn(reports_and_works(&reported, "Working"));
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    for profile in ["fake", "launch"] {
        let thread = new_thread(&home, on_profile(profile, [("deep", on())]));
        thread.send("Go");
        thread.wait_for_text("Working");
        check_notices(&thread, &[&["`deep`", "Busy."]]);
        let record = Record::of(&home, &thread);
        record.wait_for(&["deep=true"]);
        assert_eq!(held_back(&record, "deep"), None);
    }
}

#[test]
fn a_change_that_the_harness_did_not_make_is_held_back() {
    let home = Home::new();
    let offered = || vec![deep().fixed(None), ModelOptionSpec::switch("loud")];
    let mut louder = offered();
    louder[1].value = json!(true);
    let scenario = Scenario::claude()
        .with_model_options("", offered())
        .with_turn(reports_and_works(&[louder], "Working"));
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    for (profile, reason) in [
        ("fake", "Fake didn't apply it"),
        ("launch", "Fake at launch didn't apply it"),
    ] {
        let thread = new_thread(&home, on_profile(profile, [("deep", on())]));
        thread.send("Go");
        thread.wait_for_text("Working");
        check_notices(&thread, &[&["`deep`", reason]]);
        let record = Record::of(&home, &thread);
        record.wait_for(&["deep=false", "loud=true"]);
        assert_eq!(held_back(&record, "deep").as_deref(), Some(reason));
        // It is what the Harness changed by itself that the Thread takes over.
        assert_eq!(
            chosen(&thread.thread()),
            json!({"deep": true, "loud": true})
        );
    }
}

#[test]
fn what_the_harness_changes_by_itself_is_the_threads() {
    let home = Home::new();
    let style = || ModelOptionSpec::choice("style", &["plain", "true"]);
    // What nobody chose is only shown at first.
    let offered = || vec![fast(), deep(), style().at("true")];
    let reported = [
        vec![fast().at(true), deep().at(true), style().at("true")],
        vec![fast(), deep(), style().at("plain")],
    ];
    let scenario = Scenario::claude()
        .with_model_options("", offered())
        .with_turn(reports_and_works(&reported, "Working"))
        .with_turn(says("Two"));
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    for (count, profile) in [(1, "fake"), (2, "launch")] {
        let both = [("fast", on()), ("deep", on())];
        let thread = new_thread(&home, on_profile(profile, both));
        thread.send("Go");
        thread.wait_for_text("Working");
        assert_eq!(
            chosen(&thread.thread()),
            json!({"deep": false, "fast": false, "style": "plain"})
        );
        check_notices(&thread, &[&["`fast`", "to off"]]);
        // The same process goes on with it.
        thread.interrupt();
        thread.wait_for_turns(1);
        thread.send("More");
        thread.wait_for_turns(2);
        assert_eq!(harness.launches().len(), count);
    }
}

#[test]
fn what_nobody_chose_is_only_shown_when_it_answers_a_change() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_model_options("", vec![deep(), ModelOptionSpec::switch("loud")])
        .with_model_options(
            "small",
            vec![deep(), ModelOptionSpec::switch("loud").at(true)],
        )
        .with_turn(says("One"));
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", []));
    thread.send("Go");
    thread.wait_for_turns(1);
    thread.set(on_model("small"));
    Record::of(&home, &thread).wait_for(&["deep=false", "loud=true"]);
    assert_eq!(chosen(&thread.thread()), json!({}));
    check_notices(&thread, &[]);
}

#[test]
fn quick_changes_of_the_model_and_effort_keep_the_options_and_let_the_message_go() {
    let home = Home::new();
    let offered = || vec![fast().after_ms(500), tier()];
    let mut scenario = Scenario::claude()
        .with_model_options("", vec![fast().after_ms(500)])
        .with_model_options("small", offered())
        .with_model_options("tiny", offered())
        .with_turn(says("One"))
        .with_turn(says("Two"));
    scenario.initialize.models = vec![json!({"value": "small", "supportsEffort": true})];
    let harness = install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", []));
    thread.send("Go");
    thread.wait_for_turns(1);

    // The Harness is busy with the first one, so it reads the others before it answers any.
    thread.set(set([("fast", on())]));
    thread.set(ThreadOptions {
        effort: Some("high".to_owned()),
        ..on_model("small")
    });
    thread.set(ThreadOptions {
        model: Some("tiny".to_owned()),
        ..set([("tier", text("quick"))])
    });
    thread.send("More");
    thread.wait_for_turns(2);
    let changed = thread.thread();
    assert_eq!(chosen(&changed), json!({"fast": true, "tier": "quick"}));
    assert_eq!(changed.model.as_deref(), Some("tiny"));
    assert_eq!(changed.effort.as_deref(), Some("high"));
    check_notices(&thread, &[]);
    Record::of(&home, &thread).wait_for(&["fast=true", r#"tier="quick""#]);
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn a_change_is_settled_when_steady_restarts_before_its_report() {
    let home = Home::new();
    let late = 700;
    let offered = vec![
        fast().at(true).after_ms(late),
        deep().fixed(None).after_ms(late),
    ];
    let scenario = Scenario::claude()
        .with_model_options("", offered)
        .with_turn(says("One"));
    let harness = install(&home, &scenario, "");
    let steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", []));
    thread.send("Go");
    wait_for("the speed to be set back", || {
        harness.was_sent("set_model_option").then_some(())
    });
    let thread_id = thread.stop_with(steady);
    let steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.wait_for_turns(1);
    let set_back: &[&str] = &["`fast`", "back to off"];
    check_notices(&thread, &[set_back]);
    assert_eq!(
        received(&harness),
        ["initialize", "set_model_option fast=false", "Go"]
    );

    thread.set(set([("deep", on())]));
    wait_for("the option to be set", || {
        harness.was_sent("deep").then_some(())
    });
    let thread_id = thread.stop_with(steady);
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.wait_until("the notice", |_| notices(&thread).len() == 2);
    check_notices(&thread, &[set_back, &["`deep`", "Fake didn't apply it"]]);
    assert_eq!(chosen(&thread.thread()), json!({"deep": true}));
    assert_eq!(harness.launches().len(), 1);
}

#[test]
fn what_an_older_steady_kept_still_loads() {
    let home = Home::new();
    let harness = install(&home, &offers_all(&["One", "Two"]), "");
    let steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("fake", []));
    thread.send("Go");
    thread.wait_for_turns(1);
    let thread_id = thread.stop_with(steady);

    // As it was before: no options in what the process runs with, or anywhere else.
    let paths = home.paths();
    let open = || {
        let start = Timestamp::from_unix_millis(0).unwrap();
        let (path, note) = (paths.database(), paths.progress_note());
        Database::open(&path, &note, MIGRATIONS, start, |_| ())
    };
    let database = wait_for("the database", || open().ok());
    let runs_with = |id: ThreadId| {
        move |connection: &_| {
            let query = "SELECT runs_with FROM harness_sessions WHERE thread_id = ?1";
            rusqlite_text(connection, query, id.as_str())
        }
    };
    let kept = database.read(runs_with(thread_id.clone())).unwrap();
    let kept: BTreeMap<String, Value> = serde_json::from_str(&kept).unwrap();
    assert!(!kept.contains_key("model_options"), "{kept:?}");
    let id = thread_id.clone();
    database
        .write(move |tx| {
            let clear = "UPDATE harness_sessions SET model_options = NULL WHERE thread_id = ?1";
            tx.execute(clear, [id.as_str()])
        })
        .unwrap();
    drop(database);

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    Record::of(&home, &thread).wait_for(&DECLARED);
    thread.send("Again");
    thread.wait_for_turns(2);
    // The process went on.
    assert_eq!(harness.launches().len(), 1);
}

/// The text that `query` finds for `id`.
fn rusqlite_text(
    connection: &rusqlite::Connection,
    query: &str,
    id: &str,
) -> rusqlite::Result<String> {
    connection.query_row(query, [id], |row| row.get(0))
}

#[test]
fn claude_ultracode_survives_a_fresh_session() {
    let home = Home::new();
    let stdin_log = home.paths().state.join("claude-ultracode-stdin.jsonl");
    fs::create_dir_all(home.paths().state).unwrap();
    let script = format!(
        r#"
ultracode=false
model="claude-opus-5-5"
effort="high"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{stdin_log}"
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    case "$line" in
        *'"subtype":"initialize"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","commands":[],"models":[{{"value":"default","supportsEffort":true}}]}}}}}}\n' "$id"
            ;;
        *'"subtype":"apply_flag_settings"'*)
            case "$line" in *'"ultracode":true'*) ultracode=true ;; *'"ultracode":false'*) ultracode=false ;; esac
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$id"
            ;;
        *'"subtype":"get_settings"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"effective":{{}},"applied":{{"model":"%s","effort":"%s","ultracode":%s,"ultracodeRequested":%s,"ultracodeAvailable":true}}}}}}}}\n' "$id" "$model" "$effort" "$ultracode" "$ultracode"
            ;;
        *'"subtype":"get_usage"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"session":{{"total_cost_usd":0}}}}}}}}\n' "$id"
            ;;
        *'"type":"user"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-ultra","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-ultra","message":{{"role":"user","content":[{{"type":"text","text":"ok"}}]}}}}\n' "$uuid"
            printf '{{"type":"assistant","uuid":"a-%s","session_id":"s-ultra","message":{{"id":"m-%s","role":"assistant","model":"%s","content":[{{"type":"text","text":"ok"}}],"stop_reason":"end_turn"}}}}\n' "$uuid" "$uuid" "$model"
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-ultra","result":"ok"}}\n'
            ;;
    esac
done
"#,
        stdin_log = stdin_log.display(),
    );
    home.install(&script);
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("claude", [("ultracode", on())]));
    let record = Record::of(&home, &thread);
    thread.send("First");
    thread.wait_for_turns(1);
    record.wait_for(&["ultracode=true"]);
    assert_eq!(chosen(&thread.thread()), json!({"ultracode": true}));

    assert_eq!(
        thread.try_fresh_session(),
        Outcome::Result(ResponseBody::ThreadFreshSessionStarted)
    );
    assert_eq!(chosen(&thread.thread()), json!({"ultracode": true}));
    thread.send("Second");
    thread.wait_for_turns(2);
    record.wait_for(&["ultracode=true"]);
    assert_eq!(chosen(&thread.thread()), json!({"ultracode": true}));

    let lines: Vec<Value> = fs::read_to_string(&stdin_log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let second_init = lines
        .iter()
        .rposition(|line| line["request"]["subtype"] == "initialize")
        .unwrap();
    let after: Vec<String> = lines[second_init..]
        .iter()
        .map(|line| {
            line["request"]["subtype"]
                .as_str()
                .map_or_else(|| line["type"].as_str().unwrap().to_owned(), str::to_owned)
        })
        .collect();
    assert_eq!(
        after,
        [
            "initialize",
            "apply_flag_settings",
            "get_usage",
            "get_settings",
            "apply_flag_settings",
            "get_settings",
            "user",
        ]
    );
}

#[test]
fn claude_unchosen_fast_mode_is_set_back_before_first_prompt() {
    let home = Home::new();
    let stdin_log = home.paths().state.join("claude-fast-stdin.jsonl");
    fs::create_dir_all(home.paths().state).unwrap();
    let script = format!(
        r#"
fast_state="on"
model="claude-opus-5-5"
effort="high"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{stdin_log}"
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    case "$line" in
        *'"subtype":"initialize"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","commands":[],"fast_mode_state":"%s","models":[{{"value":"default","resolvedModel":"claude-opus-5-5","supportsEffort":true,"supportsFastMode":true}}]}}}}}}\n' "$id" "$fast_state"
            ;;
        *'"subtype":"apply_flag_settings"'*)
            case "$line" in *'"fastMode":false'*) fast_state="off" ;; *'"fastMode":true'*) fast_state="on" ;; esac
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s"}}}}\n' "$id"
            ;;
        *'"subtype":"get_settings"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"effective":{{"fastMode":true}},"applied":{{"model":"%s","effort":"%s","ultracode":false,"ultracodeRequested":false,"ultracodeAvailable":false}}}}}}}}\n' "$id" "$model" "$effort"
            ;;
        *'"subtype":"get_usage"'*)
            printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"session":{{"total_cost_usd":0}}}}}}}}\n' "$id"
            ;;
        *'"type":"user"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s-fast","claude_code_version":"2.1.348","fast_mode_state":"%s","user_message_uuids":["%s"]}}\n' "$fast_state" "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s-fast","message":{{"role":"user","content":[{{"type":"text","text":"ok"}}]}}}}\n' "$uuid"
            printf '{{"type":"assistant","uuid":"a-%s","session_id":"s-fast","message":{{"id":"m-%s","role":"assistant","model":"%s","usage":{{"speed":"standard"}},"content":[{{"type":"text","text":"ok"}}],"stop_reason":"end_turn"}}}}\n' "$uuid" "$uuid" "$model"
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"s-fast","fast_mode_state":"%s","usage":{{"input_tokens":1,"output_tokens":1,"speed":"standard"}},"total_cost_usd":0.001,"result":"ok"}}\n' "$fast_state"
            ;;
    esac
done
"#,
        stdin_log = stdin_log.display(),
    );
    home.install(&script);
    let _steady = home.start(options(&home));
    // Thread did not choose `fast`, yet Claude starts with `fast_mode_state: "on"`.
    let thread = new_thread(&home, on_profile("claude", []));
    let record = Record::of(&home, &thread);
    thread.send("First");
    thread.wait_for_turns(1);
    record.wait_for(&["fast=false"]);
    assert_eq!(chosen(&thread.thread()), json!({}));

    let lines: Vec<Value> = fs::read_to_string(&stdin_log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let sent: Vec<String> = lines
        .iter()
        .map(|line| {
            line["request"]["subtype"]
                .as_str()
                .map_or_else(|| line["type"].as_str().unwrap().to_owned(), str::to_owned)
        })
        .collect();
    // Steady must turn fast mode off and re-read `initialize` before sending the prompt.
    assert_eq!(
        sent,
        [
            "initialize",
            "apply_flag_settings",
            "get_usage",
            "get_settings",
            "apply_flag_settings",
            "initialize",
            "user",
        ]
    );
    assert_eq!(lines[4]["request"]["settings"], json!({"fastMode": false}));
}

/// What an ACP Harness was sent: its messages, and the config options it was told to set.
fn acp_received(home: &Home) -> Vec<String> {
    let log = home.claude().with_file_name("fake").join("stdin.jsonl");
    let entries = read_complete_stdin_log(&log).unwrap().into_iter();
    let what = entries.filter_map(|entry| {
        let params = &entry.raw["params"];
        match entry.raw["method"].as_str()? {
            "session/set_config_option" => Some(format!(
                "{}={}",
                params["configId"].as_str().unwrap(),
                params["value"]
            )),
            "session/prompt" => params["prompt"][0]["text"].as_str().map(str::to_owned),
            _ => None,
        }
    });
    what.collect()
}

/// `deep` in a category that an ACP agent's model options have.
fn acp_deep() -> ModelOptionSpec {
    deep().in_category("model_config")
}

/// An ACP agent whose model offers these options, and that answers with these texts.
fn acp_agent(options: Vec<ModelOptionSpec>, texts: &[&str]) -> Scenario {
    let scenario = Scenario::acp_v2().with_model_options("", options);
    let turns = texts.iter().map(|text| says(text));
    turns.fold(scenario, Scenario::with_turn)
}

#[test]
fn a_speed_that_an_acp_agent_remembers_is_set_to_standard_before_the_message() {
    let home = Home::new();
    let scenario = acp_agent(vec![fast().at(true), acp_deep()], &["One"]);
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("agent", []));
    thread.send("Go");
    thread.wait_for_turns(1);
    assert_eq!(acp_received(&home), ["fast=false", "Go"]);
    check_notices(&thread, &[&["`fast`", "at on", "back to off"]]);
    assert_eq!(chosen(&thread.thread()), json!({}));
    Record::of(&home, &thread).wait_for(&["fast=false", "deep=false"]);
}

#[test]
fn a_chosen_option_reaches_an_acp_agent_before_the_message() {
    let home = Home::new();
    let scenario = acp_agent(vec![fast(), acp_deep()], &["One"]);
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("agent", [("fast", on()), ("deep", on())]));
    thread.send("Go");
    thread.wait_for_turns(1);
    assert_eq!(acp_received(&home), ["deep=true", "fast=true", "Go"]);
    check_notices(&thread, &[]);
    Record::of(&home, &thread).wait_for(&["fast=true", "deep=true"]);
}

#[test]
fn a_change_that_an_acp_agent_refuses_goes_back_to_the_value_in_force() {
    let home = Home::new();
    let offered = vec![
        fast().refused("No credits."),
        acp_deep().at(true).refused("Not on this plan."),
    ];
    let scenario = acp_agent(offered, &["One", "Two"]);
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("agent", []));
    thread.send("Go");
    thread.wait_for_turns(1);

    thread.set(set([
        ("fast", on()),
        ("deep", Some(ModelOptionValue::Switch(false))),
    ]));
    thread.wait_until("the notices", |_| notices(&thread).len() == 2);
    check_notices(
        &thread,
        &[&["`deep`", "Not on this plan."], &["`fast`", "No credits."]],
    );
    wait_for("the values in force", || {
        (chosen(&thread.thread()) == json!({"fast": false, "deep": true})).then_some(())
    });
    thread.send("More");
    thread.wait_for_turns(2);
}

#[test]
fn a_faster_speed_that_stays_after_a_refusal_is_not_taken_over() {
    let home = Home::new();
    let offered = vec![fast().at(true).refused("It can't be turned off.")];
    let scenario = acp_agent(offered, &["One"]);
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    // The Thread asks for standard, and the agent stays at the faster speed.
    let off = Some(ModelOptionValue::Switch(false));
    let thread = new_thread(&home, on_profile("agent", [("fast", off)]));
    thread.send("Go");
    thread.wait_for_turns(1);
    assert_eq!(acp_received(&home), ["fast=false", "Go"]);
    check_notices(
        &thread,
        &[
            &["`fast`", "It can't be turned off."],
            &["`fast`", "still runs at on"],
        ],
    );
    assert_eq!(chosen(&thread.thread()), json!({"fast": false}));
}

#[test]
fn a_chosen_option_that_an_acp_agent_does_not_offer_is_removed() {
    let home = Home::new();
    let scenario = acp_agent(Vec::new(), &["One", "Two"]);
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));
    let thread = new_thread(&home, on_profile("agent", [("fast", on())]));
    thread.send("Go");
    thread.wait_for_turns(1);
    thread.send("More");
    thread.wait_for_turns(2);
    assert_eq!(acp_received(&home), ["Go", "More"]);
    check_notices(&thread, &[&["`fast`"]]);
    assert_eq!(chosen(&thread.thread()), json!({}));
}

#[test]
fn a_speed_that_the_first_model_with_one_brings_is_set_back_before_the_message() {
    let home = Home::new();
    // Only `big` has a speed, which the agent remembers as on.
    let scenario =
        acp_agent(Vec::new(), &["One", "Two"]).with_model_options("big", vec![fast().at(true)]);
    install(&home, &scenario, "");
    let _steady = home.start(options(&home));

    // The model is chosen at launch.
    let mut chosen_first = on_profile("agent", []);
    chosen_first.model = Some("big".to_owned());
    let thread = new_thread(&home, chosen_first);
    thread.send("Go");
    thread.wait_for_turns(1);
    assert_eq!(acp_received(&home), [r#"model="big""#, "fast=false", "Go"]);
    check_notices(&thread, &[&["`fast`", "at on", "back to off"]]);

    // It is chosen while the process runs.
    let sent = acp_received(&home).len();
    let thread = new_thread(&home, on_profile("agent", []));
    thread.send("First");
    thread.wait_for_turns(1);
    thread.set(on_model("big"));
    thread.send("Back");
    thread.wait_for_turns(2);
    assert_eq!(
        acp_received(&home)[sent..],
        ["First", r#"model="big""#, "fast=false", "Back"]
    );
    check_notices(&thread, &[&["`fast`", "at on", "back to off"]]);
}
