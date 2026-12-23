//! Records one Gemini CLI session and keeps the chat files it wrote.
//!
//! The session runs headless in a Gemini home of its own, so that nothing set up on this
//! machine is recorded. It signs in with `GEMINI_API_KEY`. `GEMINI_MODEL` picks the model,
//! where the default isn't available.
//!
//! The fixture is `gemini/<version>/<scenario>/`, which holds what a `.gemini` directory
//! would: `tmp/<project>/.project_root` and the files under `tmp/<project>/chats/`.

use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use crate::scrub::{self, Literal};

struct Scenario {
    name: &'static str,
    /// Files put in the working directory, as name and contents.
    files: &'static [(&'static str, &'static str)],
    /// One prompt per process. The first starts a session and the others resume it.
    prompts: &'static [&'static str],
}

const SCENARIOS: &[Scenario] = &[
    // A tool call, a Subagent with a tool call of its own, a reply, and a resumed Turn.
    Scenario {
        name: "session",
        files: &[("notes.txt", "12\n7\n30\n")],
        prompts: &[
            "First read notes.txt with read_file. Then delegate to the generalist agent \
             (invoke_agent) once: ask it to read notes.txt and return the sum of the numbers. \
             Reply with the sum in one short sentence.",
            "Which file did you read? Reply with its name only.",
        ],
    },
];

const MODEL_VARIABLE: &str = "GEMINI_MODEL";

/// The recording's Gemini home, in its scratch directory. A directory called `home` would
/// make the scrubber take `.gemini` for a user's name.
const HOME: &str = "gemini-home";

pub fn run(root: &Path, scenario: &str) -> Result<(), String> {
    let scenario = SCENARIOS
        .iter()
        .find(|known| known.name == scenario)
        .ok_or_else(|| {
            let known: Vec<&str> = SCENARIOS.iter().map(|known| known.name).collect();
            format!("unknown scenario {scenario:?}; known: {}", known.join(", "))
        })?;
    if std::env::var_os("GEMINI_API_KEY").is_none() {
        return Err("set GEMINI_API_KEY: the recording uses a Gemini home of its own".to_owned());
    }
    let version = super::harness_version("gemini")?;

    let scratch = super::scratch_dir()?;
    let recorded = record(scenario, &scratch);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    let recorded = recorded?;

    let mut literals = super::literals(
        &scratch.join("work"),
        std::env::home_dir().as_deref(),
        None,
        super::environment(),
    );
    literals.extend(recording_literals(
        &scratch,
        std::env::var(MODEL_VARIABLE).ok().as_deref(),
        &recorded,
    ));
    // Scrubbing a second time renumbers in the order of the new paths, which is the order
    // that the committed files are checked in.
    let scrubbed = scrub::session_files(&scrub::session_files(&recorded, &literals)?, &literals)?;

    let dir = root
        .join("crates/stead-harness/fixtures/gemini")
        .join(&version)
        .join(scenario.name);
    // The old recording's files have other names, so they would stay otherwise.
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    }
    for (path, contents) in scrubbed {
        let path = dir.join(path);
        let io = |err: std::io::Error| format!("{}: {err}", path.display());
        std::fs::create_dir_all(path.parent().expect("inside the fixture")).map_err(io)?;
        std::fs::write(&path, contents).map_err(io)?;
        println!("Wrote {}", path.display());
    }
    super::pin_events(
        root,
        "gemini_reader",
        "recorded_session_reads_as_pinned",
        &format!("{version}/{}", scenario.name),
    )
}

/// What only a Gemini recording puts in its files.
fn recording_literals(
    scratch: &Path,
    model: Option<&str>,
    files: &[(String, String)],
) -> Vec<Literal> {
    let mut literals = Vec::new();
    if let Some(home) = scratch.join(HOME).to_str() {
        literals.push(Literal {
            private: home.to_owned(),
            placeholder: "/home/user".to_owned(),
            is_path: true,
        });
    }
    // A proxy's route to the model, such as `vendor/name/`, says how this machine is set up.
    if let Some((route, _)) = model.and_then(|model| model.rsplit_once('/')) {
        literals.push(Literal {
            private: format!("{route}/"),
            placeholder: String::new(),
            is_path: false,
        });
    }
    // A session file's name ends with the start of its session id, which gets a placeholder.
    for (path, _) in files {
        let short = path
            .strip_suffix(".jsonl")
            .filter(|_| path.contains("/chats/session-"))
            .and_then(|stem| stem.rsplit_once('-'));
        if let Some((_, short)) = short {
            literals.push(Literal {
                private: format!("-{short}.jsonl"),
                placeholder: "-00000000.jsonl".to_owned(),
                is_path: false,
            });
        }
    }
    literals
}

/// Runs the scenario and returns the unscrubbed files, by their path under `.gemini`.
fn record(scenario: &Scenario, scratch: &Path) -> Result<Vec<(String, String)>, String> {
    let work = scratch.join("work");
    let home = scratch.join(HOME);
    let gemini = home.join(".gemini");
    let io = |err: std::io::Error| format!("{}: {err}", scratch.display());
    std::fs::create_dir_all(&work).map_err(io)?;
    std::fs::create_dir_all(&gemini).map_err(io)?;
    for (name, contents) in scenario.files {
        std::fs::write(work.join(name), contents).map_err(io)?;
    }
    std::fs::write(
        gemini.join("settings.json"),
        r#"{"security":{"auth":{"selectedType":"gemini-api-key"}},"general":{"enableAutoUpdate":false},"privacy":{"usageStatisticsEnabled":false}}"#,
    )
    .map_err(io)?;

    for (number, prompt) in scenario.prompts.iter().enumerate() {
        let mut command = Process::new("gemini");
        command
            .args(["--approval-mode", "yolo", "--prompt", prompt])
            .env("GEMINI_CLI_HOME", &home)
            .env("GEMINI_CLI_TRUST_WORKSPACE", "true")
            .current_dir(&work)
            .stdin(Stdio::null());
        if std::env::var_os(MODEL_VARIABLE).is_none() {
            command.args(["--model", "flash-lite"]);
        }
        if number > 0 {
            command.args(["--resume", "latest"]);
        }
        let status = command.status().map_err(|err| format!("gemini: {err}"))?;
        if !status.success() {
            return Err(format!("gemini exited with {status}"));
        }
    }

    let mut files = Vec::new();
    collect(&gemini.join("tmp"), &gemini, &mut files)?;
    Ok(files)
}

/// The project markers and chat files under `dir`, by their path relative to `base`.
fn collect(dir: &Path, base: &Path, files: &mut Vec<(String, String)>) -> Result<(), String> {
    let io = |err: std::io::Error| format!("{}: {err}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(io)? {
        let path: PathBuf = entry.map_err(io)?.path();
        if path.is_dir() {
            collect(&path, base, files)?;
            continue;
        }
        let relative = path
            .strip_prefix(base)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(|| format!("{}: not a UTF-8 path", path.display()))?;
        let is_chat = relative.contains("/chats/") && relative.ends_with(".jsonl");
        if is_chat || relative.ends_with("/.project_root") {
            let contents = std::fs::read_to_string(&path).map_err(io)?;
            files.push((relative.to_owned(), contents));
        }
    }
    Ok(())
}
