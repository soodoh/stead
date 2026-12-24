//! `cargo xtask record-harness opencode <scenario>`: runs a real opencode and commits the rows it
//! wrote to its `opencode.db`, scrubbed, as
//! `crates/stead-harness/fixtures/opencode/<version>/<scenario>.jsonl`.
//!
//! - `session`: a Subagent, a tool call and, in 2.x, a fork, all of which succeed.
//! - `rejected`: the user rejects a permission request without feedback, then sends another prompt.
//! - `rejected-subagent`: the user rejects a permission request of a foreground Subagent.
//! - `killed`: opencode is killed while a `task` call runs, and the session is then resumed.
//! - `background`: a Subagent started in the background reports after the Turn has ended.
//!
//! All but `session` are recorded from 1.x only. `opencode run` without `--auto` rejects every
//! permission request by itself, so a rejection needs only a setting that makes opencode ask.
//! Background Subagents are behind `OPENCODE_EXPERIMENTAL_BACKGROUND_SUBAGENTS`, and
//! `opencode run` exits as soon as its session is idle, which would take the Subagent with it, so
//! that scenario runs `opencode serve` and attaches to it.
//!
//! opencode 1.x and 2.x keep their sessions in different tables, and each is recorded from its
//! own binary. The fixture has one record per line:
//!
//! - `{"schema":…}`: the statement that creates one table, as opencode wrote it;
//! - `{"<table>":{…}}`: one row of that table. A column that holds a JSON object is embedded
//!   as JSON, so the scrubber reaches into it.
//!
//! opencode runs in a throwaway home with a model that needs no account, so nothing set up on
//! this machine reaches the model or the database. The model chooses its own actions, so a
//! recording whose database lacks the ending of its scenario fails and has to be made again.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::record;
use crate::scrub::{self, Literal};

/// A free model of opencode's own provider.
const MODEL: &str = "opencode/big-pickle";

/// How long opencode has to get as far as a scenario waits for.
const DEADLINE: Duration = Duration::from_secs(5 * 60);

/// A Subagent and a tool call, so the session has a child session. It rules out a shell,
/// whose listings would name this machine's user.
const PROMPT: &str = "Start a general subagent that reads notes.txt and reports the sum of its \
                      numbers. Then answer with that sum in one short sentence. Neither you nor \
                      the subagent may run a shell command.";

/// A prompt that needs no tool.
const SHORT_PROMPT: &str = "Reply with the single word: ok";

/// Makes opencode ask before it reads a file, which `opencode run` rejects.
const ASK_TO_READ: &str = r#"{"permission":{"read":"ask"}}"#;

const REJECTED_PROMPT: &str = "Read notes.txt with the read tool and report the sum of its \
                               numbers. Use no other tool.";

const REJECTED_SUBAGENT_PROMPT: &str = "Start a general subagent that reads notes.txt with the read tool and reports the sum of its \
     numbers. Do not read the file yourself. If the subagent fails, say so in one short sentence \
     and stop. Neither you nor the subagent may run a shell command.";

/// Long enough that the Subagent is still writing when opencode is killed.
const KILLED_PROMPT: &str = "Start a general subagent that writes a story of 2000 words about a \
                             lighthouse and returns it. Do not write it yourself. Neither you nor \
                             the subagent may run a shell command.";

const RESUMED_PROMPT: &str = "Do not use any tool. Reply with the single word: ok";

/// The story keeps the Subagent working until the Turn that started it has ended.
const BACKGROUND_PROMPT: &str = "Call the task tool with background set to true to start a general subagent that first writes \
     a story of 800 words about a lighthouse, then reads notes.txt and reports the sum of its \
     numbers. Do not read the file yourself. Once it has started, reply with the single word: \
     started. When its result arrives, report the sum in one short sentence. Neither you nor the \
     subagent may run a shell command.";

struct Scenario {
    name: &'static str,
    /// Whether it is also recorded from 2.x.
    records_2x: bool,
    /// The throwaway home's `opencode.json`.
    config: Option<&'static str>,
    drive: fn(&Opencode) -> Result<(), String>,
    /// What its database has to hold.
    endings: &'static [Ending],
}

/// Something a scenario is meant to capture.
struct Ending {
    /// Counts the rows that show it. `{sessions}` stands for the layout's table of sessions.
    query: &'static str,
    /// What to say when there are none.
    missing: &'static str,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "session",
        records_2x: true,
        config: None,
        drive: session,
        // The model decides whether to start a Subagent, so check that it did.
        endings: &[Ending {
            query: "SELECT count(*) FROM {sessions} WHERE parent_id IS NOT NULL",
            missing: "opencode started no Subagent",
        }],
    },
    Scenario {
        name: "rejected",
        records_2x: false,
        config: Some(ASK_TO_READ),
        drive: rejected,
        endings: &[Ending {
            query: "SELECT count(*) FROM part \
                    JOIN session ON session.id = part.session_id AND session.parent_id IS NULL \
                    JOIN message asked ON asked.session_id = session.id \
                    WHERE json_extract(part.data, '$.state.error') = \
                    'The user rejected permission to use this specific tool call.' \
                    AND json_extract(asked.data, '$.role') = 'user' \
                    AND asked.time_created > part.time_created",
            missing: "no call of the main session was rejected and followed by a prompt",
        }],
    },
    Scenario {
        name: "rejected-subagent",
        records_2x: false,
        config: Some(ASK_TO_READ),
        drive: rejected_subagent,
        endings: &[
            Ending {
                query: "SELECT count(*) FROM part \
                        JOIN session ON session.id = part.session_id \
                        AND session.parent_id IS NOT NULL \
                        WHERE json_extract(part.data, '$.state.error') = \
                        'The user rejected permission to use this specific tool call.'",
                missing: "no call of a Subagent was rejected",
            },
            Ending {
                query: "SELECT NOT EXISTS (SELECT 1 FROM part \
                        JOIN session ON session.id = part.session_id \
                        AND session.parent_id IS NULL \
                        WHERE json_extract(part.data, '$.state.error') = \
                        'The user rejected permission to use this specific tool call.')",
                missing: "a call of the main session was rejected too",
            },
        ],
    },
    Scenario {
        name: "killed",
        records_2x: false,
        config: None,
        drive: killed,
        endings: &[Ending {
            query: "SELECT count(*) FROM part \
                    JOIN session ON session.id = part.session_id AND session.parent_id IS NULL \
                    JOIN message answer ON answer.session_id = session.id \
                    WHERE json_extract(part.data, '$.tool') = 'task' \
                    AND json_extract(part.data, '$.state.status') = 'running' \
                    AND json_extract(answer.data, '$.finish') = 'stop' \
                    AND answer.time_created > part.time_created",
            missing: "no task call was left running by the kill and followed by an answer",
        }],
    },
    Scenario {
        name: "background",
        records_2x: false,
        config: None,
        drive: background,
        endings: &[
            Ending {
                query: "SELECT count(*) FROM part \
                        WHERE json_extract(data, '$.tool') = 'task' \
                        AND json_extract(data, '$.state.metadata.background')",
                missing: "no Subagent ran in the background",
            },
            Ending {
                query: BACKGROUND_REPORTED,
                missing: "no background Subagent reported after the Turn had ended and got an answer",
            },
        ],
    },
];

/// The report of a background Subagent that came after the session had answered, and the answer
/// to it.
const BACKGROUND_REPORTED: &str = "SELECT count(*) FROM part report \
     JOIN session ON session.id = report.session_id AND session.parent_id IS NULL \
     JOIN message woken ON woken.id = report.message_id \
     JOIN message before ON before.session_id = session.id \
     JOIN message answer ON answer.session_id = session.id \
     WHERE json_extract(report.data, '$.synthetic') \
     AND json_extract(report.data, '$.text') LIKE '<task id=%state=\"completed\"%' \
     AND json_extract(before.data, '$.finish') = 'stop' \
     AND json_extract(before.data, '$.time.completed') <= woken.time_created \
     AND json_extract(answer.data, '$.finish') = 'stop' \
     AND json_extract(answer.data, '$.time.completed') IS NOT NULL \
     AND answer.time_created > woken.time_created";

/// A Subagent of a `task` call that is still running has begun to answer.
const SUBAGENT_AT_WORK: &str = "SELECT count(*) FROM message \
     JOIN session ON session.id = message.session_id AND session.parent_id IS NOT NULL \
     JOIN part ON part.session_id = session.parent_id \
     WHERE json_extract(message.data, '$.role') = 'assistant' \
     AND json_extract(part.data, '$.tool') = 'task' \
     AND json_extract(part.data, '$.state.status') = 'running'";

/// How one major version of opencode is driven and stored.
struct Layout {
    /// The arguments of `opencode run` that only this version takes.
    run_args: &'static [&'static str],
    /// The tables the session reader reads, each with the order of its rows.
    tables: &'static [(&'static str, &'static str)],
    /// Whether it records which session a fork came from.
    records_forks: bool,
}

const V1: Layout = Layout {
    run_args: &[],
    tables: &[
        ("session", "time_created, id"),
        ("message", "session_id, time_created, id"),
        ("part", "session_id, message_id, id"),
    ],
    records_forks: false,
};

const V2: Layout = Layout {
    // Keeps the run off a background service that would outlive the recording.
    run_args: &["--standalone"],
    tables: &[
        ("session_v2", "time_created, id"),
        ("session_message", "session_id, seq"),
        ("session_part", "session_id, message_id, ordinal"),
    ],
    records_forks: true,
};

/// The columns that hold JSON.
const JSON_COLUMNS: &[&str] = &[
    "data",
    "fork_boundary",
    "metadata",
    "model",
    "permission",
    "revert",
    "summary_diffs",
];

pub fn run(root: &Path, scenario: &str) -> Result<(), String> {
    let scenario = find(scenario)?;
    let version = version()?;
    let is_1x = version.starts_with("1.");
    let layout = if is_1x { &V1 } else { &V2 };
    if !is_1x && !scenario.records_2x {
        return Err(format!(
            "{} is recorded from opencode 1.x only, and this is {version}",
            scenario.name
        ));
    }

    let scratch = std::env::temp_dir().join(format!("stead-record-{}", Uuid::new_v4().simple()));
    let recorded = record_in(scenario, layout, &scratch);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    let (rows, literals) = recorded?;
    let transcript = scrub::transcript(&rows, &literals)?;

    let dir = root
        .join("crates/stead-harness/fixtures/opencode")
        .join(&version);
    let path = dir.join(format!("{}.jsonl", scenario.name));
    let io = |err: std::io::Error| format!("{}: {err}", path.display());
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(&path, transcript).map_err(io)?;
    println!("Wrote {}", path.display());
    record::pin_events(
        root,
        "opencode",
        "recorded_events_match",
        &format!("{version}/{}", scenario.name),
    )
}

fn find(name: &str) -> Result<&'static Scenario, String> {
    SCENARIOS
        .iter()
        .find(|scenario| scenario.name == name)
        .ok_or_else(|| {
            let known: Vec<&str> = SCENARIOS.iter().map(|scenario| scenario.name).collect();
            format!("unknown scenario {name:?}; known: {}", known.join(", "))
        })
}

/// The version `opencode --version` reports, such as `2.6.7`.
fn version() -> Result<String, String> {
    let output = Process::new("opencode")
        .arg("--version")
        .output()
        .map_err(|err| format!("opencode --version: {err}"))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    printed
        .split_whitespace()
        .last()
        .map(|version| version.trim_start_matches('v'))
        .filter(|version| version.starts_with(|first: char| first.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("opencode --version printed {printed:?}"))
}

/// Runs the scenario under `scratch`, and returns the unscrubbed rows and what to scrub from
/// them.
fn record_in(
    scenario: &Scenario,
    layout: &'static Layout,
    scratch: &Path,
) -> Result<(String, Vec<Literal>), String> {
    let work = scratch.join("work");
    let home = scratch.join("home");
    let io = |err: std::io::Error| format!("{}: {err}", scratch.display());
    std::fs::create_dir_all(&work).map_err(io)?;
    std::fs::create_dir_all(&home).map_err(io)?;
    std::fs::write(work.join("notes.txt"), "12\n7\n30\n").map_err(io)?;
    // opencode records the resolved path, which differs where the temporary directory is a
    // link.
    let work = work.canonicalize().map_err(io)?;
    let home = home.canonicalize().map_err(io)?;
    if let Some(config) = scenario.config {
        let dir = home.join(".config/opencode");
        std::fs::create_dir_all(&dir).map_err(io)?;
        std::fs::write(dir.join("opencode.json"), config).map_err(io)?;
    }

    let opencode = Opencode { layout, work, home };
    (scenario.drive)(&opencode)?;
    let rows = export(scenario, layout, &opencode.database())?;
    let Opencode { work, home, .. } = opencode;

    let environment = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    let mut literals = record::literals(&work, std::env::home_dir().as_deref(), None, environment);
    // 1.x also keeps the working directory without its leading slash.
    if let Some(work) = work.to_str() {
        literals.push(Literal {
            private: work.trim_start_matches('/').to_owned(),
            placeholder: "work".to_owned(),
            is_path: true,
        });
    }
    if let Some(home) = home.to_str() {
        literals.push(Literal {
            private: home.to_owned(),
            placeholder: "/home/user".to_owned(),
            is_path: true,
        });
    }
    Ok((rows, literals))
}

fn session(opencode: &Opencode) -> Result<(), String> {
    let first = opencode.run(&["--auto"], PROMPT)?;
    // 1.x records no fork point.
    if opencode.layout.records_forks {
        opencode.run(&["--auto", "--session", &first, "--fork"], SHORT_PROMPT)?;
    }
    Ok(())
}

fn rejected(opencode: &Opencode) -> Result<(), String> {
    let first = opencode.run(&[], REJECTED_PROMPT)?;
    opencode.run(&["--session", &first], SHORT_PROMPT)?;
    Ok(())
}

fn rejected_subagent(opencode: &Opencode) -> Result<(), String> {
    opencode.run(&[], REJECTED_SUBAGENT_PROMPT)?;
    Ok(())
}

fn killed(opencode: &Opencode) -> Result<(), String> {
    let mut running = opencode
        .command("run")
        .args(["--auto", "--model", MODEL, KILLED_PROMPT])
        .stdout(Stdio::null())
        .spawn()
        .map_err(|err| format!("opencode run: {err}"))?;
    let at_work = opencode.wait_for(
        SUBAGENT_AT_WORK,
        &mut running,
        "no task call's Subagent got to work",
    );
    // SIGKILL, so that opencode gets no chance to say how the call ended.
    stop(running);
    at_work?;
    let session = opencode.main_session()?;
    opencode.run(&["--auto", "--session", &session], RESUMED_PROMPT)?;
    Ok(())
}

fn background(opencode: &Opencode) -> Result<(), String> {
    // Keeps other users of this machine off a server that approves every call.
    let password = Uuid::new_v4().to_string();
    let mut server = opencode
        .command("serve")
        .env("OPENCODE_SERVER_PASSWORD", &password)
        .env("OPENCODE_EXPERIMENTAL_BACKGROUND_SUBAGENTS", "true")
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| format!("opencode serve: {err}"))?;
    let reported = report_in_background(opencode, &mut server, &password);
    stop(server);
    reported
}

/// Sends the prompt to `server` and waits for the Subagent's report to be answered.
fn report_in_background(
    opencode: &Opencode,
    server: &mut Child,
    password: &str,
) -> Result<(), String> {
    let printed = server.stdout.take().ok_or("opencode serve has no stdout")?;
    let mut lines = BufReader::new(printed).lines();
    let url = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|line| {
            let (_, url) = line.split_once("listening on ")?;
            Some(url.trim().to_owned())
        })
        .ok_or("opencode serve printed no address")?;
    // The server must not block on a full pipe, or die writing to a closed one.
    thread::spawn(move || lines.for_each(drop));
    let work = opencode
        .work
        .to_str()
        .ok_or("the work directory isn't UTF-8")?;
    let attach = [
        "--auto",
        "--attach",
        &url,
        "--dir",
        work,
        "--password",
        password,
    ];
    opencode.run(&attach, BACKGROUND_PROMPT)?;
    opencode.wait_for(
        BACKGROUND_REPORTED,
        server,
        "no background Subagent reported after the Turn had ended and got an answer",
    )
}

/// Kills a process and waits for it to be gone.
fn stop(mut process: Child) {
    // It fails only for a process that has already exited.
    let _ = process.kill();
    let _ = process.wait();
}

/// The opencode of one recording, in its throwaway directories.
struct Opencode {
    layout: &'static Layout,
    work: PathBuf,
    home: PathBuf,
}

impl Opencode {
    /// `opencode <subcommand>`, which sees nothing set up on this machine.
    fn command(&self, subcommand: &str) -> Process {
        let mut command = Process::new("opencode");
        command
            .arg(subcommand)
            .current_dir(&self.work)
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .env("HOME", &self.home)
            .stdin(Stdio::null());
        command
    }

    /// Sends one prompt with `opencode run` and returns the id of the session it ran in.
    fn run(&self, args: &[&str], prompt: &str) -> Result<String, String> {
        let output = self
            .command("run")
            .args(["--format", "json"])
            .args(self.layout.run_args)
            .args(["--model", MODEL])
            .args(args)
            .arg(prompt)
            .stderr(Stdio::inherit())
            .output()
            .map_err(|err| format!("opencode run: {err}"))?;
        if !output.status.success() {
            return Err(format!("opencode run exited with {}", output.status));
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|event| event["sessionID"].as_str().map(str::to_owned))
            .ok_or_else(|| "opencode run reported no session".to_owned())
    }

    fn database(&self) -> PathBuf {
        self.home.join(".local/share/opencode/opencode.db")
    }

    /// The session that no other one started (1.x).
    fn main_session(&self) -> Result<String, String> {
        let path = self.database();
        open(&path)?
            .query_row(
                "SELECT id FROM session WHERE parent_id IS NULL",
                [],
                |row| row.get(0),
            )
            .map_err(|err| format!("{}: {err}", path.display()))
    }

    /// Waits until `query` counts a row, while `process` runs. `missing` says what it didn't.
    fn wait_for(&self, query: &str, process: &mut Child, missing: &str) -> Result<(), String> {
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            // opencode may not have made the database or its tables yet.
            let found = open(&self.database()).ok().and_then(|database| {
                database
                    .query_row(query, [], |row| row.get::<_, i64>(0))
                    .ok()
            });
            if found.is_some_and(|rows| rows > 0) {
                return Ok(());
            }
            if let Ok(Some(status)) = process.try_wait() {
                return Err(format!(
                    "{missing} before opencode exited with {status}; record again"
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
        Err(format!("{missing} in time; record again"))
    }
}

fn open(path: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|err| format!("{}: {err}", path.display()))
}

/// Fails when the database lacks an ending that the scenario is meant to capture.
fn check_endings(
    scenario: &Scenario,
    layout: &Layout,
    database: &Connection,
) -> Result<(), String> {
    let (sessions, _) = layout.tables[0];
    let fork = Ending {
        query: "SELECT count(*) FROM {sessions} WHERE fork_session_id IS NOT NULL",
        missing: "opencode recorded no fork",
    };
    let fork = layout.records_forks.then_some(&fork);
    for ending in scenario.endings.iter().chain(fork) {
        let query = ending.query.replace("{sessions}", sessions);
        let rows: i64 = database
            .query_row(&query, [], |row| row.get(0))
            .map_err(|err| format!("{}: {err}", ending.missing))?;
        if rows == 0 {
            return Err(format!("{}; record again", ending.missing));
        }
    }
    Ok(())
}

/// The fixture records of the database at `path`.
fn export(scenario: &Scenario, layout: &Layout, path: &Path) -> Result<String, String> {
    let failed = |err: rusqlite::Error| format!("{}: {err}", path.display());
    let database = open(path)?;
    check_endings(scenario, layout, &database)?;

    let mut records = String::new();
    for (table, _) in layout.tables {
        let schema: String = database
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .map_err(failed)?;
        records.push_str(&format!("{}\n", json!({ "schema": schema })));
    }
    for (table, order) in layout.tables {
        let mut statement = database
            .prepare(&format!("SELECT * FROM {table} ORDER BY {order}"))
            .map_err(failed)?;
        let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let mut rows = statement.query([]).map_err(failed)?;
        while let Some(row) = rows.next().map_err(failed)? {
            let mut members = Vec::new();
            for (index, column) in columns.iter().enumerate() {
                let value = match row.get_ref(index).map_err(failed)? {
                    ValueRef::Null => "null".to_owned(),
                    ValueRef::Integer(number) => number.to_string(),
                    ValueRef::Real(number) => json!(number).to_string(),
                    ValueRef::Text(text) => {
                        let text = std::str::from_utf8(text)
                            .map_err(|err| format!("{table}.{column}: {err}"))?;
                        json_column(column, text)
                    }
                    ValueRef::Blob(_) => return Err(format!("{table}.{column} holds bytes")),
                };
                members.push(format!("{}:{value}", json!(column)));
            }
            records.push_str(&format!("{{\"{table}\":{{{}}}}}\n", members.join(",")));
        }
    }
    Ok(records)
}

/// A text value as the fixture writes it: the JSON itself for an object in a JSON column, byte
/// for byte, and a string otherwise.
fn json_column(column: &str, text: &str) -> String {
    let is_json = JSON_COLUMNS.contains(&column)
        && !text.contains('\n')
        && serde_json::from_str::<Value>(text).is_ok_and(|value| value.is_object());
    if is_json {
        text.to_owned()
    } else {
        json!(text).to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rusqlite::{Connection, params_from_iter};
    use serde_json::{Map, Value};

    use super::{SCENARIOS, V1, check_endings};

    /// The database that the committed 1.x recording of `scenario` came from.
    fn recorded(scenario: &str) -> Connection {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/stead-harness/fixtures/opencode/1.19.6")
            .join(format!("{scenario}.jsonl"));
        let database = Connection::open_in_memory().unwrap();
        database.pragma_update(None, "foreign_keys", false).unwrap();
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let record: Map<String, Value> = serde_json::from_str(line).unwrap();
            let (table, row) = record.into_iter().next().unwrap();
            if table == "schema" {
                database.execute_batch(row.as_str().unwrap()).unwrap();
                continue;
            }
            let row = row.as_object().unwrap();
            let columns: Vec<String> = row.keys().map(|column| format!("`{column}`")).collect();
            let insert = format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                columns.join(","),
                vec!["?"; row.len()].join(",")
            );
            let values = row.values().map(|value| match value {
                Value::Null => rusqlite::types::Value::Null,
                Value::Number(number) => number.as_i64().map_or_else(
                    || number.as_f64().unwrap().into(),
                    rusqlite::types::Value::from,
                ),
                Value::String(text) => text.clone().into(),
                json => json.to_string().into(),
            });
            database.execute(&insert, params_from_iter(values)).unwrap();
        }
        database
    }

    #[test]
    fn each_scenario_finds_its_ending_in_its_recording_and_not_in_one_that_succeeded() {
        let succeeded = recorded("session");
        for scenario in SCENARIOS {
            let own = check_endings(scenario, &V1, &recorded(scenario.name));
            assert_eq!(own, Ok(()), "{}", scenario.name);
            if scenario.name == "session" {
                continue;
            }
            let other = check_endings(scenario, &V1, &succeeded).unwrap_err();
            assert!(other.ends_with("; record again"), "{other}");
        }
    }
}
