//! A real Steady's settings, through `stead-client`: the schema it serves, and what it makes of
//! `steady.toml` while that changes under it.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::process::Scratch;
use common::{Home, kind_of, next_event, outcome, wait_for};
use serde_json::{Value, json};
use stead_client::{Client, ClientEvent};
use stead_daemon::needs_you;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_daemon::settings;
use stead_protocol::environment_index::{IndexChange, IndexRecord, IndexRecords};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

/// Where the tests' Steady on `home` has its `steady.toml`.
fn steady_toml(config: PathBuf) -> PathBuf {
    fs::create_dir_all(&config).unwrap();
    config.join("steady.toml")
}

/// Replaces the file in one step, as most editors do.
fn write(path: &Path, text: &str) {
    let unfinished = path.with_extension("tmp");
    fs::write(&unfinished, text).unwrap();
    fs::rename(&unfinished, path).unwrap();
}

/// Subscribes to the Environment index, and returns what it starts with.
fn subscribe(client: &Client) -> IndexRecords {
    client.subscribe_environment_index();
    loop {
        if let ClientEvent::EnvironmentIndexSnapshot { records, .. } = next_event(client) {
            return records;
        }
    }
}

/// The next change to the Environment index, apart from those to Needs you, which the tests in
/// `needs_you.rs` follow.
fn next_change(client: &Client) -> IndexChange {
    loop {
        if let ClientEvent::EnvironmentIndexChange { change, .. } = next_event(client)
            && kind_of(&change) != needs_you::RECORD_KIND
        {
            return change;
        }
    }
}

/// The value of the settings-status record that the next change to the index makes.
#[track_caller]
fn next_status(client: &Client) -> Value {
    match next_change(client) {
        IndexChange::Upsert {
            record: IndexRecord { kind, key, value },
        } if (kind.as_str(), key.as_str()) == ("settings_status", "steady.toml") => value,
        other => panic!("not a settings status: {other:?}"),
    }
}

/// Asserts that the next change to the index clears the settings-status record.
#[track_caller]
fn assert_cleared(client: &Client) {
    let cleared = IndexChange::Delete {
        kind: "settings_status".to_owned(),
        key: "steady.toml".to_owned(),
    };
    assert_eq!(next_change(client), cleared);
}

#[test]
fn the_schema_is_served_to_clients_and_printed_by_steady() {
    let home = Home::new();
    let _steady = home.start(Options {
        requests: std::sync::Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    let request = client.request(RequestBody::SettingsSchema);
    let Outcome::Result(ResponseBody::SettingsSchema { schema }) = outcome(&client, request) else {
        panic!("there is no schema");
    };
    let branch_prefix = "/properties/worktree/properties/branch_prefix";
    assert_eq!(
        schema.pointer(branch_prefix).unwrap()["x-project"],
        "overridable"
    );
    assert_eq!(&schema, settings::registry().schema());

    let printed = Scratch::new().run(&["config", "schema"]);
    assert!(printed.status.success());
    let printed: Value = serde_json::from_slice(&printed.stdout).unwrap();
    assert_eq!(printed, schema);
}

#[test]
fn a_mistake_shows_in_the_environment_index_until_the_file_is_mended() {
    let home = Home::new();
    let file = steady_toml(home.paths().config);
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    assert_eq!(subscribe(&client), IndexRecords::new());

    write(&file, "[log]\nlevel = \"loud\"\n");
    let status = next_status(&client);
    assert_eq!(status["file"], json!(file));
    assert_eq!(status["line"], 2);
    let message = status["message"].as_str().unwrap();
    assert!(message.contains("unknown variant `loud`"), "{message}");

    write(&file, "log.level = \"debug\"\n\nworktree = 1\n");
    let status = next_status(&client);
    assert_eq!(status["line"], 3);
    assert_eq!(status["message"], "`worktree` has to be a table");

    write(&file, "log.level = \"debug\"\n");
    assert_cleared(&client);

    // Not text at all.
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    let status = next_status(&client);
    assert_eq!(status.get("line"), None);
    let message = status["message"].as_str().unwrap();
    assert!(message.starts_with("it can't be read: "), "{message}");

    // Without a file, there is nothing wrong.
    fs::remove_dir(&file).unwrap();
    assert_cleared(&client);
}

#[test]
fn steady_starts_with_a_broken_file_and_notices_one_that_was_mended_while_it_was_down() {
    let home = Home::new();
    let file = steady_toml(home.paths().config);
    write(&file, "log = 1");
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    let records = subscribe(&client);
    let status = records.get("settings_status", "steady.toml").unwrap();
    assert_eq!(status["message"], "`log` has to be a table");
    drop(client);
    drop(steady);

    write(&file, "log.level = \"info\"");
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    assert_eq!(subscribe(&client), IndexRecords::new());
}

/// How many connections Steady has logged, which it does only when it logs `debug` events.
fn logged_connections(steady: &Scratch) -> usize {
    let logged = |line: &&Value| line["fields"]["message"] == "connection admitted";
    steady.log_lines().iter().filter(logged).count()
}

/// Whether Steady logs `debug` events now.
fn logs_debug(steady: &Scratch) -> bool {
    let before = logged_connections(steady);
    // Steady logs the connection before it answers on it.
    drop(steady.connect());
    logged_connections(steady) > before
}

#[test]
fn log_level_applies_without_a_restart_and_a_broken_file_changes_nothing() {
    let mut steady = Scratch::new();
    let file = steady_toml(steady.home().join("config"));
    steady.serve();
    let client = steady.connect();
    subscribe(&client);
    assert!(!logs_debug(&steady));

    write(&file, "log.level = \"debug\"");
    wait_for("the new level", || logs_debug(&steady).then_some(()));

    // The good half of it doesn't take effect either.
    write(&file, "log.level = \"info\"\nkeep_awake = \"yes\"");
    assert_eq!(next_status(&client)["line"], 2);
    assert!(logs_debug(&steady));

    write(&file, "log.level = \"info\"\nkeep_awake = true");
    assert_cleared(&client);
    assert!(!logs_debug(&steady));
}

#[test]
fn a_level_in_the_file_applies_from_the_start_and_warnings_are_logged() {
    let mut steady = Scratch::new();
    let file = steady_toml(steady.home().join("config"));
    write(&file, "log.level = \"debug\"\nlog.colour = \"blue\"");
    steady.serve();
    assert!(logs_debug(&steady));
    let warned = |line: &Value| {
        line["level"] == "WARN" && line["fields"]["warning"] == "unknown setting `log.colour`"
    };
    assert!(steady.log_lines().iter().any(warned));
}
