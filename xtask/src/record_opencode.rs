//! `cargo xtask record-harness [--bin <path>] opencode <scenario>`: runs a real opencode and commits
//! the rows it wrote to its `opencode.db`, scrubbed, as
//! `crates/stead-harness/fixtures/opencode/<version>/<scenario>.jsonl`.
//!
//! - `session`: a Subagent, a tool call and, in 2.x, a fork, all of which succeed.
//! - `rejected`: the user rejects a permission request without feedback, then sends another prompt.
//! - `rejected-subagent`: the user rejects a permission request of a foreground Subagent.
//! - `killed`: opencode is killed while a `task` call runs, and the session is then resumed.
//! - `background`: a Subagent started in the background reports after the Turn has ended.
//! - `retry-stopped`: a step is stopped while it waits to retry a request, and another prompt
//!   follows.
//! - `overflow`: a step overflows the context, and its run goes on after the compaction.
//! - `command-disposed`: a command that runs as a subtask is interrupted by disposing of the
//!   instance, and a prompt follows.
//! - `command-aborted`: the same, interrupted by `POST /session/{id}/abort`.
//! - `import`: 2.x's import of sessions that 1.x made: a command that completed, the four
//!   endings above, a step that had only called `bash` when it was stopped in a retry wait, and
//!   a compaction stopped in one.
//!
//! `session` is recorded from either version, `import` from both at once, and the others from 1.x
//! only. The `opencode` on `PATH` is recorded, unless `--bin <path>` names another executable.
//! For `import` that is 2.x, and `OPENCODE_RECORD_1X` names the 1.x executable that makes the
//! sessions:
//!
//! ```text
//! npm install --prefix /tmp/opencode-1 opencode-ai@<version>
//! npm install --prefix /tmp/opencode-2 @opencode/cli@<version>
//! OPENCODE_RECORD_1X=/tmp/opencode-1/node_modules/.bin/opencode \
//!     cargo xtask record-harness --bin /tmp/opencode-2/node_modules/.bin/opencode opencode import
//! ```
//!
//! `opencode run` without `--auto` rejects every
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
//! `import` holds both versions' tables and the row of `kv` that says the import is complete.
//!
//! opencode runs in a throwaway home with a model that needs no account, so nothing set up on
//! this machine reaches the model or the database. For the first five scenarios that is a free
//! model, which chooses its own actions, so a recording whose database lacks the ending of its
//! scenario fails and has to be made again. A scripted model on localhost (`scripted_model.rs`)
//! answers the others, which are driven through `opencode serve` with `curl`.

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
use crate::scripted_model::{Reply, ScriptedModel};
use crate::scrub::{self, Literal};

/// A free model of opencode's own provider.
const MODEL: &str = "opencode/big-pickle";

/// The opencode that is recorded.
const ON_PATH: &str = "opencode";

/// Names the 1.x executable for the `import` scenario.
const EXECUTABLE_1X: &str = "OPENCODE_RECORD_1X";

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

/// Which opencode a scenario is recorded from.
#[derive(Clone, Copy, PartialEq)]
enum Origin {
    Either,
    V1,
    /// 1.x, whose sessions 2.x then imports.
    Import,
}

struct Scenario {
    name: &'static str,
    from: Origin,
    /// The throwaway home's `opencode.json`.
    config: Option<&'static str>,
    drive: fn(&Opencode) -> Result<(), String>,
    /// What its database has to hold.
    endings: &'static [Ending],
}

/// What a call fails with when the user rejects its permission request without feedback.
const REJECTED: &str = "The user rejected permission to use this specific tool call.";

/// Something a scenario is meant to capture.
struct Ending {
    /// Counts the rows that show it. `{sessions}` stands for the layout's table of sessions,
    /// `{rejected}` for [`REJECTED`] and `{cut_off}` for [`CUT_OFF`].
    query: &'static str,
    /// What to say when there are none.
    missing: &'static str,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "session",
        from: Origin::Either,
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
        from: Origin::V1,
        config: Some(ASK_TO_READ),
        drive: rejected,
        endings: &[Ending {
            query: "SELECT count(*) FROM part \
                    JOIN session ON session.id = part.session_id AND session.parent_id IS NULL \
                    JOIN message asked ON asked.session_id = session.id \
                    WHERE json_extract(part.data, '$.state.error') = '{rejected}' \
                    AND json_extract(asked.data, '$.role') = 'user' \
                    AND asked.time_created > part.time_created",
            missing: "no call of the main session was rejected and followed by a prompt",
        }],
    },
    Scenario {
        name: "rejected-subagent",
        from: Origin::V1,
        config: Some(ASK_TO_READ),
        drive: rejected_subagent,
        endings: &[
            Ending {
                query: "SELECT count(*) FROM part \
                        JOIN session ON session.id = part.session_id \
                        AND session.parent_id IS NOT NULL \
                        WHERE json_extract(part.data, '$.state.error') = '{rejected}'",
                missing: "no call of a Subagent was rejected",
            },
            Ending {
                query: "SELECT NOT EXISTS (SELECT 1 FROM part \
                        JOIN session ON session.id = part.session_id \
                        AND session.parent_id IS NULL \
                        WHERE json_extract(part.data, '$.state.error') = '{rejected}')",
                missing: "a call of the main session was rejected too",
            },
        ],
    },
    Scenario {
        name: "killed",
        from: Origin::V1,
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
        from: Origin::V1,
        config: None,
        drive: background,
        endings: &[
            Ending {
                query: "SELECT count(*) FROM part \
                        WHERE json_extract(data, '$.tool') = 'task' \
                        AND json_extract(data, '$.state.metadata.background')",
                missing: "no Subagent ran in the background",
            },
            BACKGROUND_REPORTED,
        ],
    },
    Scenario {
        name: "retry-stopped",
        from: Origin::V1,
        config: None,
        drive: |opencode| opencode.serve_scripted(&[stop_a_retry_wait]),
        endings: &[RETRY_STOPPED],
    },
    Scenario {
        name: "overflow",
        from: Origin::V1,
        config: None,
        drive: |opencode| opencode.serve_scripted(&[overflow_the_context]),
        endings: &[OVERFLOWED],
    },
    Scenario {
        name: "command-disposed",
        from: Origin::V1,
        config: None,
        drive: |opencode| opencode.serve_scripted(&[dispose_of_a_command]),
        endings: &[COMMAND_DISPOSED],
    },
    Scenario {
        name: "command-aborted",
        from: Origin::V1,
        config: None,
        drive: |opencode| opencode.serve_scripted(&[abort_a_command]),
        endings: &[COMMAND_ABORTED],
    },
    Scenario {
        name: "import",
        from: Origin::Import,
        config: None,
        drive: |opencode| {
            opencode.serve_scripted(&[
                complete_a_command,
                stop_a_retry_wait,
                overflow_the_context,
                dispose_of_a_command,
                abort_a_command,
                stop_a_retry_wait_after_a_shell_call,
                stop_a_compaction,
            ])
        },
        endings: &[
            Ending {
                query: "SELECT count(*) FROM part \
                        JOIN message step ON step.id = part.message_id \
                        JOIN part subtask \
                        ON subtask.message_id = json_extract(step.data, '$.parentID') \
                        WHERE json_extract(subtask.data, '$.type') = 'subtask' \
                        AND json_extract(part.data, '$.tool') = 'task' \
                        AND json_extract(part.data, '$.state.status') = 'completed'",
                missing: "no command's Subagent completed",
            },
            RETRY_STOPPED,
            OVERFLOWED,
            COMMAND_DISPOSED,
            COMMAND_ABORTED,
            Ending {
                query: "SELECT count(*) FROM message step \
                        JOIN part ON part.message_id = step.id \
                        WHERE {cut_off} AND json_extract(part.data, '$.tool') = 'bash' \
                        AND json_extract(part.data, '$.state.status') = 'completed'",
                missing: "no step was stopped in a retry wait after a call of bash",
            },
            Ending {
                query: "SELECT count(*) FROM message step \
                        WHERE {cut_off} AND json_extract(step.data, '$.summary')",
                missing: "no compaction was stopped in a retry wait",
            },
            IMPORTED,
            Ending {
                query: "SELECT NOT EXISTS (SELECT 1 FROM session \
                        WHERE id NOT IN (SELECT session_id FROM session_message) \
                        AND id IN (SELECT session_id FROM message))",
                missing: "2.x imported no message of a session",
            },
        ],
    },
];

/// What 1.x keeps of a `step` that ended and doesn't say why.
const CUT_OFF: &str = "json_extract(step.data, '$.role') = 'assistant' \
     AND json_extract(step.data, '$.time.completed') IS NOT NULL \
     AND json_extract(step.data, '$.finish') IS NULL \
     AND json_extract(step.data, '$.error') IS NULL";

/// The session holds no compaction, which would mean that the step had overflowed the context.
const RETRY_STOPPED: Ending = Ending {
    query: "SELECT count(*) FROM message step \
     JOIN message asked ON asked.session_id = step.session_id \
     WHERE {cut_off} \
     AND json_extract(asked.data, '$.role') = 'user' \
     AND asked.time_created > step.time_created \
     AND NOT EXISTS (SELECT 1 FROM part WHERE part.session_id = step.session_id \
     AND json_extract(part.data, '$.type') IN ('compaction', 'tool'))",
    missing: "no step was stopped in a retry wait and followed by a prompt",
};

const OVERFLOWED: Ending = Ending {
    query: "SELECT count(*) FROM part \
     JOIN message step ON step.session_id = part.session_id \
     JOIN message summary ON json_extract(summary.data, '$.parentID') = part.message_id \
     JOIN message answer ON answer.session_id = part.session_id \
     WHERE json_extract(part.data, '$.overflow') \
     AND {cut_off} AND step.time_created < part.time_created \
     AND json_extract(summary.data, '$.finish') = 'stop' \
     AND json_extract(summary.data, '$.error') IS NULL \
     AND json_extract(answer.data, '$.finish') = 'stop' \
     AND answer.time_created > summary.time_created",
    missing: "no run overflowed the context and went on after the compaction",
};

/// The step that ran the command says nothing of the interruption, which only its call records.
const COMMAND_DISPOSED: Ending = Ending {
    query: "SELECT count(*) FROM part \
     JOIN message step ON step.id = part.message_id \
     WHERE json_extract(part.data, '$.tool') = 'task' \
     AND json_extract(part.data, '$.state.error') = 'Cancelled' \
     AND json_extract(step.data, '$.finish') = 'tool-calls' \
     AND json_extract(step.data, '$.error') IS NULL",
    missing: "no command was interrupted by disposing of the instance",
};

const COMMAND_ABORTED: Ending = Ending {
    query: "SELECT count(*) FROM part \
     JOIN message step ON step.session_id = part.session_id \
     WHERE json_extract(part.data, '$.tool') = 'task' \
     AND json_extract(part.data, '$.state.error') = 'Tool execution failed: Task cancelled' \
     AND json_extract(step.data, '$.error.name') = 'MessageAbortedError' \
     AND step.time_created > part.time_created",
    missing: "no command was aborted together with the step after it",
};

/// 2.x has brought over every session of 1.x's.
const IMPORTED: Ending = Ending {
    query: "SELECT count(*) FROM kv WHERE key = 'migration.v1-v2' \
     AND json_extract(value, '$.phase') = 'completed'",
    missing: "2.x did not complete its import",
};

/// The report of a background Subagent that came after the session had answered, and the answer
/// to it.
const BACKGROUND_REPORTED: Ending = Ending {
    query: "SELECT count(*) FROM part report \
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
     AND answer.time_created > woken.time_created",
    missing: "no background Subagent reported after the Turn had ended and got an answer",
};

/// A Subagent of a `task` call that is still running has begun to answer.
const SUBAGENT_AT_WORK: Ending = Ending {
    query: "SELECT count(*) FROM message \
     JOIN session ON session.id = message.session_id AND session.parent_id IS NOT NULL \
     JOIN part ON part.session_id = session.parent_id \
     WHERE json_extract(message.data, '$.role') = 'assistant' \
     AND json_extract(part.data, '$.tool') = 'task' \
     AND json_extract(part.data, '$.state.status') = 'running'",
    missing: "no task call's Subagent got to work",
};

/// How one major version of opencode is driven and stored.
struct Layout {
    /// The arguments of `opencode run` that only this version takes.
    run_args: &'static [&'static str],
    /// The tables the session reader reads, each with which of its rows and in what order.
    tables: &'static [(&'static str, &'static str)],
    /// Whether it records which session a fork came from.
    records_forks: bool,
}

const V1: Layout = Layout {
    run_args: &[],
    tables: &[
        ("session", "ORDER BY time_created, id"),
        ("message", "ORDER BY session_id, time_created, id"),
        ("part", "ORDER BY session_id, message_id, id"),
    ],
    records_forks: false,
};

const V2: Layout = Layout {
    // Keeps the run off a background service that would outlive the recording.
    run_args: &["--standalone"],
    tables: &[
        ("session_v2", "ORDER BY time_created, id"),
        ("session_message", "ORDER BY session_id, seq"),
        ("session_part", "ORDER BY session_id, message_id, ordinal"),
    ],
    records_forks: true,
};

/// A 1.x database that 2.x has imported. It keeps 1.x's tables.
const IMPORT: Layout = Layout {
    run_args: &[],
    tables: &[
        V1.tables[0],
        V1.tables[1],
        V1.tables[2],
        V2.tables[0],
        V2.tables[1],
        V2.tables[2],
        ("kv", "WHERE key = 'migration.v1-v2'"),
    ],
    records_forks: false,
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
    "value",
];

pub fn run(root: &Path, scenario: &str, bin: Option<&Path>) -> Result<(), String> {
    let scenario = find(scenario)?;
    let binary = bin.unwrap_or_else(|| Path::new(ON_PATH));
    let version = version(binary)?;
    let is_1x = version.starts_with("1.");
    let (layout, driven, importer) = match scenario.from {
        Origin::Import => (&IMPORT, executable_1x(&version)?, Some(binary)),
        Origin::V1 if !is_1x => {
            return Err(format!(
                "{} is recorded from opencode 1.x only, and this is {version}",
                scenario.name
            ));
        }
        Origin::V1 | Origin::Either => (if is_1x { &V1 } else { &V2 }, binary.to_owned(), None),
    };

    let scratch = std::env::temp_dir().join(format!("stead-record-{}", Uuid::new_v4().simple()));
    let recorded = record_in(scenario, layout, driven, importer, &scratch);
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

/// The opencode that makes the sessions which the 2.x binary (`--bin` or `PATH`), of `version`,
/// imports.
fn executable_1x(version: &str) -> Result<PathBuf, String> {
    if version.starts_with("1.") {
        return Err(format!(
            "the opencode binary (on PATH or --bin) has to be the 2.x that imports, and this is {version}"
        ));
    }
    let executable = std::env::var_os(EXECUTABLE_1X)
        .map(PathBuf::from)
        .ok_or_else(|| format!("{EXECUTABLE_1X} has to name an opencode 1.x executable"))?;
    let found = self::version(&executable)?;
    if !found.starts_with("1.") {
        return Err(format!(
            "{EXECUTABLE_1X} has to name an opencode 1.x executable, and this is {found}"
        ));
    }
    Ok(executable)
}

/// The version `opencode --version` reports, such as `2.6.7`.
fn version(executable: &Path) -> Result<String, String> {
    let output = Process::new(executable)
        .arg("--version")
        .output()
        .map_err(|err| format!("{} --version: {err}", executable.display()))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    printed
        .split_whitespace()
        .last()
        .map(|version| version.trim_start_matches('v'))
        .filter(|version| version.starts_with(|first: char| first.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("{} --version printed {printed:?}", executable.display()))
}

/// Runs the scenario under `scratch` with the executable `driven`, and returns the unscrubbed rows
/// and what to scrub from them.
fn record_in(
    scenario: &Scenario,
    layout: &'static Layout,
    driven: PathBuf,
    importer: Option<&Path>,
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

    let mut opencode = Opencode {
        executable: driven,
        layout,
        work,
        home,
    };
    (scenario.drive)(&opencode)?;
    if let Some(importer) = importer {
        opencode.executable = importer.to_owned();
        opencode.import()?;
    }
    let rows = export(scenario, layout, &opencode.database())?;
    let Opencode { work, home, .. } = opencode;

    let mut literals = record::literals(
        &work,
        std::env::home_dir().as_deref(),
        None,
        record::environment(),
    );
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
    let at_work = opencode.wait_for(&SUBAGENT_AT_WORK, &mut running);
    // SIGKILL, so that opencode gets no chance to say how the call ended.
    stop(&mut running);
    at_work?;
    let session = opencode.main_session()?;
    opencode.run(&["--auto", "--session", &session], RESUMED_PROMPT)?;
    Ok(())
}

fn background(opencode: &Opencode) -> Result<(), String> {
    let mut server = opencode.serve(&[("OPENCODE_EXPERIMENTAL_BACKGROUND_SUBAGENTS", "true")])?;
    let work = opencode
        .work
        .to_str()
        .ok_or("the work directory isn't UTF-8")?;
    let attach = [
        "--auto",
        "--attach",
        &server.url,
        "--dir",
        work,
        "--password",
        &server.password,
    ];
    opencode.run(&attach, BACKGROUND_PROMPT)?;
    // The Subagent's report is still to be answered.
    opencode.wait_for(&BACKGROUND_REPORTED, &mut server.process)
}

/// Makes one session with a server that the scripted model answers.
type MakeSession = fn(&mut Scripted<'_>) -> Result<(), String>;

fn overloaded() -> Reply {
    Reply::refusal(503, None, "The scripted model is overloaded.")
}

fn too_long() -> Reply {
    let message = "The scripted model's context is too small for this.";
    Reply::refusal(400, Some("context_length_exceeded"), message)
}

fn stop_a_retry_wait(server: &mut Scripted<'_>) -> Result<(), String> {
    let session = server.start_session("Stopped in a retry wait")?;
    server.model.add([overloaded()]);
    server.start_prompt(&session, "Name a colour.")?;
    server.stop_in_retry_wait(&session)?;
    server.model.add([Reply::text("Oak.")]);
    server.prompt(&session, "Name a tree.")
}

/// The first Turn gives the compaction something to summarize, without which 1.x wouldn't send the
/// prompt again.
fn overflow_the_context(server: &mut Scripted<'_>) -> Result<(), String> {
    let session = server.start_session("Overflowed the context")?;
    server.model.add([Reply::text("Blue.")]);
    server.prompt(&session, "Name a colour.")?;
    server.model.add([
        too_long(),
        Reply::text("The user asked for a colour and got blue."),
        Reply::text("Oak."),
    ]);
    server.prompt(&session, "Name a tree.")
}

fn complete_a_command(server: &mut Scripted<'_>) -> Result<(), String> {
    let session = server.start_session("Completed a command")?;
    server.model.add([
        Reply::text("The notes hold three numbers."),
        Reply::text("I reviewed the notes, which hold three numbers."),
    ]);
    server.review(&session)?.finish()?;
    server.model.add([Reply::text("Oak.")]);
    server.prompt(&session, "Name a tree.")
}

fn dispose_of_a_command(server: &mut Scripted<'_>) -> Result<(), String> {
    let session = server.start_session("Disposed of during a command")?;
    server.model.add([Reply::silence()]);
    let command = server.review(&session)?;
    server.wait_until_called()?;
    server
        .request("POST", "/instance/dispose", &json!({}))?
        .finish()?;
    // opencode answers before it stops anything.
    server.wait_for(&COMMAND_DISPOSED)?;
    command.abandon();
    server.model.add([Reply::text("Oak.")]);
    server.prompt(&session, "Name a tree.")
}

fn abort_a_command(server: &mut Scripted<'_>) -> Result<(), String> {
    let session = server.start_session("Aborted during a command")?;
    server.model.add([Reply::silence()]);
    let command = server.review(&session)?;
    server.wait_until_called()?;
    server.abort(&session)?;
    command.abandon();
    server.model.add([Reply::text("Oak.")]);
    server.prompt(&session, "Name a tree.")
}

/// The stream breaks off after the call, so the step has called `bash` when it waits.
fn stop_a_retry_wait_after_a_shell_call(server: &mut Scripted<'_>) -> Result<(), String> {
    let session = server.start_session("Stopped in a retry wait after a shell call")?;
    let call = json!({"command": "cat notes.txt", "description": "Reads the notes"});
    server.model.add([
        Reply::tool_call("bash", call).broken_off("The scripted model is overloaded."),
        overloaded(),
    ]);
    server.start_prompt(&session, "Read the notes.")?;
    server.stop_in_retry_wait(&session)?;
    server.model.add([Reply::text("Oak.")]);
    server.prompt(&session, "Name a tree.")
}

/// In the next prompt's run, 1.x does the compaction again and then sends the prompt that had
/// overflowed the context once more, after the next prompt.
fn stop_a_compaction(server: &mut Scripted<'_>) -> Result<(), String> {
    let session = server.start_session("Stopped in a compaction's retry wait")?;
    server.model.add([Reply::text("Blue.")]);
    server.prompt(&session, "Name a colour.")?;
    server.model.add([too_long(), overloaded()]);
    server.start_prompt(&session, "Name a tree.")?;
    server.stop_in_retry_wait(&session)?;
    server.model.add([
        Reply::text("The user asked for a colour and a tree, and got blue."),
        Reply::text("Oak."),
    ]);
    server.prompt(&session, "Name a metal.")
}

/// An `opencode serve`, killed when dropped.
struct Server {
    process: Child,
    url: String,
    /// Keeps other users of this machine off a server that approves every call.
    password: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        stop(&mut self.process);
    }
}

/// A server that a scripted model answers. Its sessions have titles from the start, so that
/// opencode doesn't ask the model for one.
struct Scripted<'a> {
    opencode: &'a Opencode,
    model: ScriptedModel,
    server: Server,
}

/// A request that the server may still be working on.
struct Request {
    curl: Child,
    what: String,
}

impl Request {
    /// Waits for the answer.
    fn finish(self) -> Result<Value, String> {
        let output = self
            .curl
            .wait_with_output()
            .map_err(|err| format!("curl: {err}"))?;
        let body = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            return Err(format!("{}: {} {body}", self.what, output.status));
        }
        if body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&body).map_err(|err| format!("{}: {err}: {body}", self.what))
    }

    /// Stops waiting for an answer that an interruption took away.
    fn abandon(mut self) {
        stop(&mut self.curl);
    }
}

impl Scripted<'_> {
    fn request(&self, method: &str, path: &str, body: &Value) -> Result<Request, String> {
        let curl = Process::new("curl")
            .args(["--silent", "--show-error", "--fail-with-body"])
            .args(["--noproxy", "*", "--request", method])
            .args(["--max-time", &DEADLINE.as_secs().to_string()])
            .args(["--user", &format!("opencode:{}", self.server.password)])
            .args(["--header", "Content-Type: application/json"])
            .args(["--data", &body.to_string()])
            .arg(format!("{}{path}", self.server.url))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|err| format!("curl: {err}"))?;
        Ok(Request {
            curl,
            what: format!("{method} {path}"),
        })
    }

    fn start_session(&self, title: &str) -> Result<String, String> {
        let session = self
            .request("POST", "/session", &json!({"title": title}))?
            .finish()?;
        session["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("opencode started no session: {session}"))
    }

    /// Sends a prompt and waits for the end of its run.
    fn prompt(&self, session: &str, text: &str) -> Result<(), String> {
        self.send(session, "message", text)
    }

    /// Sends a prompt, whose run goes on in the background.
    fn start_prompt(&self, session: &str, text: &str) -> Result<(), String> {
        self.send(session, "prompt_async", text)
    }

    fn send(&self, session: &str, endpoint: &str, text: &str) -> Result<(), String> {
        let prompt = json!({"parts": [{"type": "text", "text": text}]});
        self.request("POST", &format!("/session/{session}/{endpoint}"), &prompt)?
            .finish()?;
        Ok(())
    }

    /// Sends the `/review` command, which runs as a subtask.
    fn review(&self, session: &str) -> Result<Request, String> {
        let command = json!({"command": "review", "arguments": ""});
        self.request("POST", &format!("/session/{session}/command"), &command)
    }

    fn abort(&self, session: &str) -> Result<(), String> {
        self.request("POST", &format!("/session/{session}/abort"), &json!({}))?
            .finish()?;
        Ok(())
    }

    /// Aborts the session's run once it has made every call the script has replies for and waits
    /// to repeat the last one.
    fn stop_in_retry_wait(&self, session: &str) -> Result<(), String> {
        self.wait_until_called()?;
        poll("opencode did not wait to retry", || {
            let statuses = self
                .request("GET", "/session/status", &json!({}))?
                .finish()?;
            Ok(statuses[session]["type"] == "retry")
        })?;
        self.abort(session)
    }

    fn wait_for(&mut self, ending: &Ending) -> Result<(), String> {
        self.opencode.wait_for(ending, &mut self.server.process)
    }

    /// Waits until the model has got a call for every reply in its script.
    fn wait_until_called(&self) -> Result<(), String> {
        poll("opencode did not call the model", || {
            Ok(self.model.is_spent())
        })
    }
}

/// Waits until `is_so`, and says `otherwise` if it isn't in time.
fn poll(otherwise: &str, mut is_so: impl FnMut() -> Result<bool, String>) -> Result<(), String> {
    let deadline = Instant::now() + DEADLINE;
    while Instant::now() < deadline {
        if is_so()? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!("{otherwise} in time; record again"))
}

/// Kills a process and waits for it to be gone.
fn stop(process: &mut Child) {
    // It fails only for a process that has already exited.
    let _ = process.kill();
    let _ = process.wait();
}

/// The opencode of one recording, in its throwaway directories.
struct Opencode {
    executable: PathBuf,
    layout: &'static Layout,
    work: PathBuf,
    home: PathBuf,
}

impl Opencode {
    /// `opencode <subcommand>`, which sees nothing set up on this machine.
    fn command(&self, subcommand: &str) -> Process {
        let mut command = Process::new(&self.executable);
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

    fn serve(&self, environment: &[(&str, &str)]) -> Result<Server, String> {
        let password = Uuid::new_v4().to_string();
        let process = self
            .command("serve")
            .env("OPENCODE_SERVER_PASSWORD", &password)
            .envs(environment.iter().copied())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|err| format!("opencode serve: {err}"))?;
        let mut server = Server {
            process,
            url: String::new(),
            password,
        };
        let printed = server
            .process
            .stdout
            .take()
            .ok_or("opencode serve has no stdout")?;
        let mut lines = BufReader::new(printed).lines();
        server.url = lines
            .by_ref()
            .map_while(Result::ok)
            .find_map(|line| {
                let (_, url) = line.split_once("listening on ")?;
                Some(url.trim().to_owned())
            })
            .ok_or("opencode serve printed no address")?;
        // The server must not block on a full pipe, or die writing to a closed one.
        thread::spawn(move || lines.for_each(drop));
        Ok(server)
    }

    /// Makes each of `sessions` in turn. Each gets its own server: 1.19.6 can spin for a minute
    /// once one has seen several interruptions.
    fn serve_scripted(&self, sessions: &[MakeSession]) -> Result<(), String> {
        sessions
            .iter()
            .try_for_each(|make| self.make_scripted(*make))
    }

    /// Makes one session with a server that only the scripted model answers.
    fn make_scripted(&self, make: MakeSession) -> Result<(), String> {
        let model =
            ScriptedModel::start(Vec::new()).map_err(|err| format!("scripted model: {err}"))?;
        // In the environment, so that a 2.x which then imports the sessions doesn't read it.
        let config = json!({
            "model": "scripted/scripted",
            "enabled_providers": ["scripted"],
            "provider": {"scripted": {
                "npm": "@ai-sdk/openai-compatible",
                "options": {"baseURL": model.url, "apiKey": "none"},
                "models": {"scripted": {"limit": {"context": 200_000, "output": 8_000}}},
            }},
            // In place of opencode's own, whose prompt is long.
            "command": {"review": {
                "description": "Reviews the notes",
                "template": "Review notes.txt.",
                "subtask": true,
            }},
        });
        let server = self.serve(&[
            ("OPENCODE_CONFIG_CONTENT", &config.to_string()),
            ("OPENCODE_DISABLE_AUTOUPDATE", "true"),
            ("OPENCODE_DISABLE_MODELS_FETCH", "true"),
        ])?;
        let mut scripted = Scripted {
            opencode: self,
            model,
            server,
        };
        make(&mut scripted)?;
        scripted.model.finish()
    }

    /// Has this opencode, a 2.x, import the sessions that a 1.x made in the same home.
    fn import(&self) -> Result<(), String> {
        let mut server = self.serve(&[])?;
        self.wait_for(&IMPORTED, &mut server.process)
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

    /// Waits until the database holds `ending`, while `process` runs.
    fn wait_for(&self, ending: &Ending, process: &mut Child) -> Result<(), String> {
        let Ending { query, missing } = ending;
        poll(missing, || {
            // opencode may not have made the database or its tables yet.
            let found = open(&self.database()).ok().and_then(|database| {
                database
                    .query_row(query, [], |row| row.get::<_, i64>(0))
                    .ok()
            });
            if found.is_some_and(|rows| rows > 0) {
                return Ok(true);
            }
            match process.try_wait() {
                Ok(Some(status)) => Err(format!(
                    "{missing} before opencode exited with {status}; record again"
                )),
                _ => Ok(false),
            }
        })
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
        let query = ending
            .query
            .replace("{sessions}", sessions)
            .replace("{rejected}", REJECTED)
            .replace("{cut_off}", CUT_OFF);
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
    for (table, rows) in layout.tables {
        let mut statement = database
            .prepare(&format!("SELECT * FROM {table} {rows}"))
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

    use super::{IMPORT, Layout, Origin, SCENARIOS, Scenario, V1, check_endings, find};

    /// The version and layout of a scenario's committed recording, which is 1.x's unless 2.x
    /// imported it.
    fn committed(scenario: &Scenario) -> (&'static str, &'static Layout) {
        match scenario.from {
            Origin::Import => ("2.6.7", &IMPORT),
            Origin::V1 | Origin::Either => ("1.19.6", &V1),
        }
    }

    /// The database that `scenario`'s committed recording came from.
    fn recorded(scenario: &str) -> Connection {
        let (version, _) = committed(find(scenario).unwrap());
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../crates/stead-harness/fixtures/opencode")
            .join(version)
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
            let (_, layout) = committed(scenario);
            let own = check_endings(scenario, layout, &recorded(scenario.name));
            assert_eq!(own, Ok(()), "{}", scenario.name);
            if scenario.name == "session" {
                continue;
            }
            let other = check_endings(scenario, layout, &succeeded).unwrap_err();
            assert!(other.ends_with("; record again"), "{other}");
        }
    }

    #[test]
    fn a_1x_scenario_does_not_find_its_ending_in_the_recording_of_another() {
        let from_1x = || SCENARIOS.iter().filter(|known| known.from == Origin::V1);
        for scenario in from_1x() {
            for other in from_1x().filter(|other| other.name != scenario.name) {
                let found = check_endings(scenario, &V1, &recorded(other.name));
                assert!(found.is_err(), "{} in {}", scenario.name, other.name);
            }
        }
    }

    #[test]
    fn an_import_that_lacks_any_of_its_sessions_or_did_not_complete_is_refused() {
        let import = find("import").unwrap();
        let missing_without = |sql: &str| {
            let database = recorded("import");
            database.execute_batch(sql).unwrap();
            check_endings(import, &IMPORT, &database).unwrap_err()
        };
        for (title, missing) in [
            ("Completed a command", "no command's Subagent completed"),
            ("Stopped in a retry wait", "followed by a prompt"),
            ("Overflowed the context", "no run overflowed"),
            ("Disposed of during a command", "disposing of the instance"),
            ("Aborted during a command", "no command was aborted"),
            (
                "Stopped in a retry wait after a shell call",
                "after a call of bash",
            ),
            (
                "Stopped in a compaction''s retry wait",
                "no compaction was stopped",
            ),
        ] {
            let session = format!("(SELECT id FROM session WHERE title = '{title}')");
            let found = missing_without(&format!(
                "DELETE FROM part WHERE session_id = {session}; \
                 DELETE FROM message WHERE session_id = {session}"
            ));
            assert!(found.contains(missing), "{title}: {found}");
        }
        let unfinished = missing_without("UPDATE kv SET value = '{\"phase\":\"sessions\"}'");
        assert!(unfinished.contains("did not complete"), "{unfinished}");
        let empty = missing_without("DELETE FROM session_message");
        assert!(empty.contains("imported no message"), "{empty}");
    }

    #[test]
    fn an_unknown_scenario_is_answered_with_the_known_ones() {
        let Err(answer) = find("retry") else {
            panic!("found a scenario");
        };
        for scenario in SCENARIOS {
            assert!(answer.contains(scenario.name), "{answer}");
        }
    }
}
