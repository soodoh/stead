//! Records Gemini CLI and keeps the chat files it wrote.
//!
//! It runs in a Gemini home of its own, so that nothing set up on this machine is recorded.
//!
//! - `session` runs headless with a real model. It signs in with `GEMINI_API_KEY`, and
//!   `GEMINI_MODEL` picks the model, where the default isn't available.
//! - The other scenarios need no key. A [`ScriptedModel`] answers them, and they run in Gemini
//!   CLI's interactive UI, in a [`Pty`], because only that has `/rewind` and `/resume`.
//!
//! By default it runs the `gemini` on `PATH`; pass `--bin <path>` to use another executable.
//! This records one with the Gemini CLI that the fixtures are from, without installing it:
//!
//! ```sh
//! npx --yes --ignore-scripts --package @google/gemini-cli@0.74.1 -- \
//!     cargo xtask record-harness gemini compression-rewind
//! ```
//!
//! The fixture is `gemini/<version>/<scenario>/`, which holds what a `.gemini` directory
//! would: `tmp/<project>/.project_root` and the files under `tmp/<project>/chats/`.

use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use super::pty::Pty;
use crate::scripted_model::{Reply, ScriptedModel};
use crate::scrub::{self, Literal};

struct Scenario {
    name: &'static str,
    /// Files put in the working directory, as name and contents.
    files: &'static [(&'static str, &'static str)],
    run: Run,
}

enum Run {
    /// Headless, with a real model and one prompt per process. The first starts a session and
    /// the others resume it.
    Headless(&'static [&'static str]),
    /// In the interactive UI, with a scripted model. These are the steps of each process, which
    /// starts a session of its own.
    Interactive(&'static [&'static [Step]]),
}

/// What the user does, and what comes of it.
enum Step {
    /// A prompt, and the reply that it gets.
    Prompt(&'static str, &'static str),
    /// A prompt whose request fails.
    Refused(&'static str),
    /// `/compress`, which keeps the latest messages.
    Compress,
    /// `/resume save` of the only checkpoint.
    SaveCheckpoint,
    /// `/resume resume` of a checkpoint that was saved after a compression.
    LoadCheckpoint,
    /// `/rewind` to the latest prompt, which is this one. It is taken back too.
    RewindTo(&'static str),
}

// No prompt has a question mark, which opens the UI's list of shortcuts when typed this fast.
const HERON: Step = Step::Prompt(
    "Name a bird that stands still in shallow water.",
    "A heron.",
);
const SWIFT_PROMPT: &str = "Name a bird that sleeps on the wing.";
const SWIFT: Step = Step::Prompt(SWIFT_PROMPT, "A swift.");
const CUCKOO: Step = Step::Prompt(
    "Name a bird that lays its eggs in other nests.",
    "A cuckoo.",
);
const TERN: Step = Step::Prompt(
    "Name a bird that flies from pole to pole.",
    "An arctic tern.",
);
const WREN: Step = Step::Prompt("Name a small bird that sings loudly.", "A wren.");

/// The tests of the recordings in `gemini_reader.rs` expect the conversations that these hold.
const SCENARIOS: &[Scenario] = &[
    // A tool call, a Subagent with a tool call of its own, a reply, and a resumed Turn.
    Scenario {
        name: "session",
        files: &[("notes.txt", "12\n7\n30\n")],
        run: Run::Headless(&[
            "First read notes.txt with read_file. Then delegate to the generalist agent \
             (invoke_agent) once: ask it to read notes.txt and return the sum of the numbers. \
             Reply with the sum in one short sentence.",
            "Which file did you read? Reply with its name only.",
        ]),
    },
    // A rewind to a prompt from before a compression, which that kept a copy of.
    Scenario {
        name: "compression-rewind",
        files: &[],
        run: Run::Interactive(&[&[
            HERON,
            SWIFT,
            Step::Compress,
            Step::RewindTo(SWIFT_PROMPT),
            CUCKOO,
        ]]),
    },
    // A checkpoint of a compressed session, loaded in a fresh session.
    Scenario {
        name: "checkpoint-fresh-session",
        files: &[],
        run: Run::Interactive(&[
            &[HERON, SWIFT, Step::Compress, Step::SaveCheckpoint],
            &[Step::LoadCheckpoint, CUCKOO],
        ]),
    },
    // The same checkpoint, loaded in the session that saved it, after more Turns.
    Scenario {
        name: "checkpoint-same-session",
        files: &[],
        run: Run::Interactive(&[&[
            HERON,
            SWIFT,
            Step::Compress,
            Step::SaveCheckpoint,
            CUCKOO,
            TERN,
            Step::LoadCheckpoint,
            WREN,
        ]]),
    },
    // A request that fails after an answered one, and its prompt again.
    Scenario {
        name: "failed-request",
        files: &[],
        run: Run::Interactive(&[&[HERON, Step::Refused(SWIFT_PROMPT), SWIFT]]),
    },
];

const MODEL_VARIABLE: &str = "GEMINI_MODEL";

/// The recording's Gemini home, in its scratch directory. A directory called `home` would
/// make the scrubber take `.gemini` for a user's name.
const HOME: &str = "gemini-home";

pub fn run(root: &Path, scenario: &str, bin: Option<&Path>) -> Result<(), String> {
    let scenario = SCENARIOS
        .iter()
        .find(|known| known.name == scenario)
        .ok_or_else(|| {
            let known: Vec<&str> = SCENARIOS.iter().map(|known| known.name).collect();
            format!("unknown scenario {scenario:?}; known: {}", known.join(", "))
        })?;
    if matches!(scenario.run, Run::Headless(_)) && std::env::var_os("GEMINI_API_KEY").is_none() {
        return Err("set GEMINI_API_KEY: the recording uses a Gemini home of its own".to_owned());
    }
    let binary = bin.unwrap_or_else(|| Path::new("gemini"));
    let version = super::harness_version(binary)?;

    let scratch = super::scratch_dir()?;
    let recorded = record(scenario, &scratch, binary);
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
        "recorded_sessions_read_as_pinned",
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
    // A session file's name ends with the start of its session id, which gets a placeholder. That
    // is a number, because the rest of the name only tells the minute that the session started.
    let mut started: Vec<(String, &str)> = files
        .iter()
        .filter(|(path, _)| path.contains("/chats/session-"))
        .filter_map(|(path, contents)| {
            let (_, short) = path.strip_suffix(".jsonl")?.rsplit_once('-')?;
            let header: Value = serde_json::from_str(contents.lines().next()?).ok()?;
            Some((header["startTime"].as_str()?.to_owned(), short))
        })
        .collect();
    started.sort();
    for (number, (_, short)) in started.iter().enumerate() {
        literals.push(Literal {
            private: format!("-{short}.jsonl"),
            placeholder: format!("-{number:08}.jsonl"),
            is_path: false,
        });
    }
    literals
}

/// Runs the scenario and returns the unscrubbed files, by their path under `.gemini`.
fn record(
    scenario: &Scenario,
    scratch: &Path,
    binary: &Path,
) -> Result<Vec<(String, String)>, String> {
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
        r#"{"security":{"auth":{"selectedType":"gemini-api-key"}},"general":{"enableAutoUpdate":false,"enableAutoUpdateNotification":false},"privacy":{"usageStatisticsEnabled":false}}"#,
    )
    .map_err(io)?;

    match scenario.run {
        Run::Headless(prompts) => run_headless(prompts, &work, &home, binary)?,
        Run::Interactive(processes) => run_interactive(processes, &work, &home, binary)?,
    }

    let mut files = Vec::new();
    collect(&gemini.join("tmp"), &gemini, &mut files)?;
    Ok(files)
}

fn run_headless(prompts: &[&str], work: &Path, home: &Path, binary: &Path) -> Result<(), String> {
    for (number, prompt) in prompts.iter().enumerate() {
        let mut command = Process::new(binary);
        set_up(&mut command, work, home);
        command
            .args(["--approval-mode", "yolo", "--prompt", prompt])
            .stdin(Stdio::null());
        if std::env::var_os(MODEL_VARIABLE).is_none() {
            command.args(["--model", "flash-lite"]);
        }
        if number > 0 {
            command.args(["--resume", "latest"]);
        }
        let status = command
            .status()
            .map_err(|err| format!("{}: {err}", binary.display()))?;
        if !status.success() {
            return Err(format!("{} exited with {status}", binary.display()));
        }
    }
    Ok(())
}

/// Has a Gemini CLI run in `work` and keep everything in `home`.
fn set_up(command: &mut Process, work: &Path, home: &Path) {
    command
        .env("GEMINI_CLI_HOME", home)
        .env("GEMINI_CLI_TRUST_WORKSPACE", "true")
        .current_dir(work);
}

fn run_interactive(
    processes: &[&[Step]],
    work: &Path,
    home: &Path,
    binary: &Path,
) -> Result<(), String> {
    let model = ScriptedModel::start(Vec::new()).map_err(|err| format!("scripted model: {err}"))?;
    for (number, steps) in processes.iter().enumerate() {
        if number > 0 {
            // A start titles the session before it, on its own time.
            model.add([Reply::text("Birds of the shallows and the sky")]);
        }
        let mut ui = Ui::start(&model, work, home, binary)?;
        ui.pty
            .wait_until("a title being asked for", |_| model.is_spent())?;
        for step in *steps {
            ui.take(step)?;
        }
        ui.quit()?;
    }
    model.finish()
}

/// The input box, while it is empty.
const EMPTY_INPUT: &str = "Type your message";

/// What shows for as long as Gemini CLI works on something.
const WORKING: &str = "esc to cancel";

const UP: &str = "\x1b[A";
const ENTER: &str = "\r";
const CLEAR_INPUT: &str = "\x15";

/// How long to leave between keys. Gemini CLI takes an Enter within 30 ms of another key for part
/// of a paste.
const TYPING_PAUSE: Duration = Duration::from_millis(200);

/// A Gemini CLI in a pseudo-terminal, and the model that answers it.
struct Ui<'a> {
    pty: Pty,
    model: &'a ScriptedModel,
}

impl<'a> Ui<'a> {
    fn start(
        model: &'a ScriptedModel,
        work: &Path,
        home: &Path,
        binary: &Path,
    ) -> Result<Self, String> {
        let mut command = Process::new(binary);
        // Only what it needs, so that no key, proxy or setting of this machine's is used.
        command.env_clear();
        set_up(&mut command, work, home);
        command
            .args(["--model", "gemini-2.5-flash"])
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .env("HOME", home)
            // A request that fails leaves a report there.
            .env("TMPDIR", home)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("GEMINI_API_KEY", "scripted")
            .env("GOOGLE_GEMINI_BASE_URL", model.gemini_url())
            // Else it runs in a child of its own, which would outlive a recording that fails.
            .env("GEMINI_CLI_NO_RELAUNCH", "true");
        let mut ui = Self {
            pty: Pty::start(command)?,
            model,
        };
        ui.wait_for(EMPTY_INPUT)?;
        Ok(ui)
    }

    fn take(&mut self, step: &Step) -> Result<(), String> {
        match *step {
            Step::Prompt(prompt, reply) => {
                self.model.add([Reply::text(reply)]);
                self.enter(prompt, reply)
            }
            Step::Refused(prompt) => {
                let status = Some("INVALID_ARGUMENT");
                self.model
                    .add([Reply::refusal(400, status, "The script refuses.")]);
                self.enter(prompt, "This request failed")
            }
            Step::Compress => {
                // It asks for a summary, and then for a better one.
                let summary =
                    || Reply::text("<state_snapshot>The user asks about birds.</state_snapshot>");
                self.model.add([summary(), summary()]);
                self.enter("/compress", "Chat history compressed")
            }
            Step::SaveCheckpoint => self.enter("/resume save birds", "checkpoint saved with tag"),
            // The answer to a summary only shows once it is loaded.
            Step::LoadCheckpoint => self.enter("/resume resume birds", "Got it. Thanks for the"),
            Step::RewindTo(prompt) => self.rewind_to(prompt),
        }
    }

    /// Sends `line` and waits until `answer` shows and nothing is going on.
    fn enter(&mut self, line: &str, answer: &str) -> Result<(), String> {
        self.send(line)?;
        self.pty.wait_until(answer, |screen| {
            screen.contains(answer) && screen.contains(EMPTY_INPUT) && !screen.contains(WORKING)
        })
    }

    /// Goes back to the last prompt in the list, which has to be `prompt`.
    fn rewind_to(&mut self, prompt: &str) -> Result<(), String> {
        self.send("/rewind")?;
        self.wait_for("● Stay at current position")?;
        self.press(UP)?;
        self.wait_for(&format!("● {prompt}"))?;
        self.press(ENTER)?;
        self.wait_for("● 1. Rewind conversation")?;
        self.press(ENTER)?;
        // The prompt is then in the input, to be edited.
        self.wait_for(&format!("> {prompt}"))?;
        self.press(CLEAR_INPUT)?;
        self.wait_for(EMPTY_INPUT)
    }

    fn quit(mut self) -> Result<(), String> {
        self.send("/quit")?;
        self.pty.wait_for_exit()
    }

    fn send(&mut self, line: &str) -> Result<(), String> {
        self.press(line)?;
        self.wait_for(&format!("> {line}"))?;
        self.press(ENTER)
    }

    fn press(&mut self, keys: &str) -> Result<(), String> {
        thread::sleep(TYPING_PAUSE);
        self.pty.press(keys)
    }

    fn wait_for(&mut self, text: &str) -> Result<(), String> {
        self.pty.wait_until(text, |screen| screen.contains(text))
    }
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::recording_literals;
    use crate::scrub::session_files;

    #[test]
    fn sessions_of_the_same_minute_keep_files_of_their_own_in_the_order_they_started() {
        let session = |short: &str, second: u8| {
            let id = format!("{short}-1111-4111-8111-111111111111");
            let start = format!("2026-12-27T10:00:0{second}.000Z");
            (
                format!("tmp/work/chats/session-2026-12-27T10-00-{short}.jsonl"),
                format!("{{\"sessionId\":\"{id}\",\"startTime\":\"{start}\"}}\n"),
            )
        };
        let files = [session("1a2b3c4d", 9), session("9f8e7d6c", 1)];

        let literals = recording_literals(Path::new("/tmp/scratch"), None, &files);
        let scrubbed = session_files(&files, &literals).unwrap();

        let names: Vec<&str> = scrubbed.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            names,
            [
                "tmp/work/chats/session-2026-12-27T10-00-00000000.jsonl",
                "tmp/work/chats/session-2026-12-27T10-00-00000001.jsonl",
            ]
        );
        assert!(scrubbed[0].1.contains("10:00:01"), "{scrubbed:?}");
        assert!(scrubbed[1].1.contains("10:00:09"), "{scrubbed:?}");
    }
}
