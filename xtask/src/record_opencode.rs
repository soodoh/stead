//! `cargo xtask record-harness opencode session`: runs a real opencode and commits the rows it
//! wrote to its `opencode.db`, scrubbed, as
//! `crates/stead-harness/fixtures/opencode/<version>/session.jsonl`.
//!
//! opencode 1.x and 2.x keep their sessions in different tables, and each is recorded from its
//! own binary. The fixture has one record per line:
//!
//! - `{"schema":…}`: the statement that creates one table, as opencode wrote it;
//! - `{"<table>":{…}}`: one row of that table. A column that holds a JSON object is embedded
//!   as JSON, so the scrubber reaches into it.
//!
//! opencode runs in a throwaway home with a model that needs no account, so nothing set up on
//! this machine reaches the model or the database.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::record;
use crate::scrub::{self, Literal};

/// A free model of opencode's own provider.
const MODEL: &str = "opencode/big-pickle";

/// A Subagent and a tool call, so the session has a child session. It rules out a shell,
/// whose listings would name this machine's user.
const PROMPT: &str = "Start a general subagent that reads notes.txt and reports the sum of its \
                      numbers. Then answer with that sum in one short sentence. Neither you nor \
                      the subagent may run a shell command.";

/// The prompt of a fork of that session, so that 2.x records a fork point. 1.x records none.
const FORK_PROMPT: &str = "Reply with the single word: ok";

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
    if scenario != "session" {
        return Err(format!("unknown scenario {scenario:?}; known: session"));
    }
    let version = version()?;
    let layout = if version.starts_with("1.") { &V1 } else { &V2 };

    let scratch = std::env::temp_dir().join(format!("stead-record-{}", Uuid::new_v4().simple()));
    let recorded = record_in(layout, &scratch);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    let (rows, literals) = recorded?;
    let transcript = scrub::transcript(&rows, &literals)?;

    let dir = root
        .join("crates/stead-harness/fixtures/opencode")
        .join(&version);
    let path = dir.join(format!("{scenario}.jsonl"));
    let io = |err: std::io::Error| format!("{}: {err}", path.display());
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(&path, transcript).map_err(io)?;
    println!("Wrote {}", path.display());
    record::pin_events(
        root,
        "opencode",
        "recorded_events_match",
        &format!("{version}/{scenario}"),
    )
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

/// Runs the session, and its fork where one is recorded, under `scratch`, and returns the unscrubbed rows and what
/// to scrub from them.
fn record_in(layout: &Layout, scratch: &Path) -> Result<(String, Vec<Literal>), String> {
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

    let first = opencode(layout, &work, &home, &[], PROMPT)?;
    if layout.records_forks {
        opencode(
            layout,
            &work,
            &home,
            &["--session", &first, "--fork"],
            FORK_PROMPT,
        )?;
    }

    let database = home.join(".local/share/opencode/opencode.db");
    let rows = export(layout, &database)?;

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

/// Sends one prompt with `opencode run` and returns the id of the session it ran in.
fn opencode(
    layout: &Layout,
    work: &Path,
    home: &Path,
    args: &[&str],
    prompt: &str,
) -> Result<String, String> {
    let output = Process::new("opencode")
        .args(["run", "--auto", "--format", "json"])
        .args(layout.run_args)
        .args(["--model", MODEL])
        .args(args)
        .arg(prompt)
        .current_dir(work)
        .env_clear()
        .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
        .env("HOME", home)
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

/// The fixture records of the database at `path`.
fn export(layout: &Layout, path: &PathBuf) -> Result<String, String> {
    let failed = |err: rusqlite::Error| format!("{}: {err}", path.display());
    let database =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(failed)?;
    let count = |sql: &str| {
        database
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .map_err(failed)
    };
    // The model decides whether to start a Subagent, so check that it did.
    let (sessions, _) = layout.tables[0];
    if count(&format!(
        "SELECT count(*) FROM {sessions} WHERE parent_id IS NOT NULL"
    ))? == 0
    {
        return Err("opencode started no Subagent; record again".to_owned());
    }
    if layout.records_forks
        && count("SELECT count(*) FROM session_v2 WHERE fork_session_id IS NOT NULL")? == 0
    {
        return Err("opencode recorded no fork".to_owned());
    }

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
