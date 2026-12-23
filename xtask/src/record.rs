//! `cargo xtask record-harness <harness> <scenario>`: runs a real Harness and commits what it
//! recorded, scrubbed, under `crates/stead-harness/fixtures/<harness>/<version>/`.
//!
//! - `claude` is driven through its adapter, and the transcript of the wire is kept. The
//!   adapter writes everything that goes to the Harness, so a replay of the transcript must
//!   write the same bytes. The format is described in
//!   `crates/stead-harness/tests/claude_replay.rs`.
//! - `gemini` has no adapter of its own, only a session reader, so the session files it leaves
//!   are kept (see [`gemini`]).
//! - `opencode` is recorded from its database, in `record_opencode.rs`.
//!
//! Recording Claude or Gemini CLI spends real tokens, on a cheap model, with the user's own
//! login or API key.

mod gemini;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use serde_json::json;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, CommandId};
use stead_harness::event::{EventKind, NativeSessionId, TurnOutcome};
use stead_harness::launch::HeadlessLaunchRequest;
use uuid::Uuid;

use crate::record_opencode;
use crate::scrub::{self, Literal};

struct Scenario {
    name: &'static str,
    /// Files put in the working directory, as name and contents.
    files: &'static [(&'static str, &'static str)],
    /// The Turns of each process. The first starts a session and the others resume it.
    processes: &'static [&'static [Turn]],
}

struct Turn {
    prompt: &'static str,
    /// Whether to interrupt as soon as the reply starts.
    interrupt: bool,
    /// A second prompt, sent mid-Turn once a tool call starts.
    steer: Option<&'static str>,
}

const fn turn(prompt: &'static str) -> Turn {
    Turn {
        prompt,
        interrupt: false,
        steer: None,
    }
}

const SCENARIOS: &[Scenario] = &[
    // Visible reasoning, a tool call and streamed text.
    Scenario {
        name: "streaming",
        files: &[("notes.txt", "12\n7\n30\n")],
        processes: &[&[turn(
            "Read notes.txt. It lists three numbers. Think carefully: which way of adding, \
             subtracting and multiplying them, using each operation at most once, gets closest \
             to 100? Then answer in two sentences.",
        )]],
    },
    // An interrupted Turn, and one more to show the session still works.
    Scenario {
        name: "interrupt",
        files: &[],
        processes: &[&[
            Turn {
                interrupt: true,
                ..turn("Count from 1 to 400 in words, one number per line, without using tools.")
            },
            turn("Reply with the single word: ok"),
        ]],
    },
    // A second process that resumes the session and knows what the first was told.
    Scenario {
        name: "resume",
        files: &[],
        processes: &[
            &[turn(
                "Remember this word for later: heron. Reply with the single word: ok",
            )],
            &[turn(
                "Which word did I ask you to remember? Reply with that word only.",
            )],
        ],
    },
    // A message sent while the agent works.
    Scenario {
        name: "steer",
        files: &[("notes.txt", "12\n7\n30\n")],
        processes: &[&[Turn {
            steer: Some("Also end your reply with the word: heron"),
            ..turn("Read notes.txt, then reply with the sum of its numbers.")
        }]],
    },
    // A slash command that Claude Code answers itself, and then a prompt for the model.
    Scenario {
        name: "slash_command",
        files: &[],
        processes: &[&[turn("/context"), turn("Reply with the single word: ok")]],
    },
];

/// Keeps the recording cheap, and keeps what is set up on this machine off the wire.
const CLAUDE_ARGS: &[&str] = &[
    "--model",
    "haiku",
    // Without it a small model rarely shows any reasoning.
    "--effort",
    "high",
    "--safe-mode",
    "--strict-mcp-config",
    // The model's own window. Otherwise one saved in user settings shows up in `/context`.
    "--autocompact",
    "1m",
    // Safe mode still loads plugin directories that user settings name.
    "--settings",
    r#"{"env":{"CLAUDE_CODE_PLUGIN_DIRS":""}}"#,
    "--tools",
    "Read",
    "--system-prompt",
    "You are a concise assistant. Work only in the current directory.",
];

/// How long Claude may stay silent before the recording is abandoned.
const SILENCE_LIMIT: Duration = Duration::from_secs(180);

pub fn run(root: &Path, harness: &str, scenario: &str) -> Result<(), String> {
    match harness {
        "claude" => run_claude(root, scenario),
        "gemini" => gemini::run(root, scenario),
        "opencode" => record_opencode::run(root, scenario),
        _ => Err(format!(
            "unknown harness {harness:?}; known: claude, gemini, opencode"
        )),
    }
}

/// A new directory for one recording, resolved because Harnesses report resolved paths, which
/// differ where the temporary directory is a link.
fn scratch_dir() -> Result<PathBuf, String> {
    let scratch = std::env::temp_dir().join(format!("stead-record-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&scratch)
        .and_then(|()| scratch.canonicalize())
        .map_err(|err| format!("{}: {err}", scratch.display()))
}

/// This machine's environment. A variable that isn't UTF-8 can't appear in a recording, which
/// is JSON.
fn environment() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
}

fn run_claude(root: &Path, scenario: &str) -> Result<(), String> {
    let known = || SCENARIOS.iter().map(|known| known.name);
    let scenario = SCENARIOS
        .iter()
        .find(|known| known.name == scenario)
        .ok_or_else(|| {
            let known: Vec<&str> = known().collect();
            format!("unknown scenario {scenario:?}; known: {}", known.join(", "))
        })?;
    let version = harness_version("claude")?;

    let scratch = scratch_dir()?;
    let work = scratch.join("work");
    let io = |err: std::io::Error| format!("{}: {err}", work.display());
    std::fs::create_dir_all(&work).map_err(io)?;
    for (name, contents) in scenario.files {
        std::fs::write(work.join(name), contents).map_err(io)?;
    }
    let recorded = record(scenario, &work);
    forget_sessions(&work);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    // The default one is under the home directory, which is replaced anyway.
    let config = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    let literals = literals(
        &work,
        std::env::home_dir().as_deref(),
        config.as_deref(),
        environment(),
    );
    let transcript = scrub::transcript(&recorded?, &literals)?;

    let dir = root
        .join("crates/stead-harness/fixtures/claude")
        .join(&version);
    let path = dir.join(format!("{}.jsonl", scenario.name));
    let io = |err: std::io::Error| format!("{}: {err}", path.display());
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(&path, transcript).map_err(io)?;
    println!("Wrote {}", path.display());
    pin_events(
        root,
        "claude_replay",
        "recorded_events_and_wire_bytes_match",
        &format!("{version}/{}", scenario.name),
    )
}

/// The version `<binary> --version` reports, such as `2.1.348`.
fn harness_version(binary: &str) -> Result<String, String> {
    let output = Process::new(binary)
        .arg("--version")
        .output()
        .map_err(|err| format!("{binary} --version: {err}"))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    printed
        .split_whitespace()
        .next()
        .filter(|version| version.starts_with(|first: char| first.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("{binary} --version printed {printed:?}"))
}

/// Runs the scenario's processes and returns the unscrubbed transcript.
fn record(scenario: &Scenario, work: &Path) -> Result<String, String> {
    let session_id = NativeSessionId::new(Uuid::new_v4().to_string());
    let mut transcript = String::new();
    let mut commands = 0;
    for (number, turns) in scenario.processes.iter().enumerate() {
        let mut process = Recording::start(work, &session_id, number > 0, &mut transcript)?;
        for turn in *turns {
            process.turn(turn, &mut commands)?;
        }
        process.finish()?;
    }
    Ok(transcript)
}

/// One running Claude process and the adapter that drives it.
struct Recording<'a> {
    adapter: ClaudeAdapter,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<std::io::Result<String>>,
    transcript: &'a mut String,
}

impl<'a> Recording<'a> {
    fn start(
        work: &Path,
        session_id: &NativeSessionId,
        resume: bool,
        transcript: &'a mut String,
    ) -> Result<Self, String> {
        let adapter = ClaudeAdapter::new(session_id.clone());
        let mut request = if resume {
            HeadlessLaunchRequest::resume(work, session_id.clone())
        } else {
            HeadlessLaunchRequest::new_session(work)
        };
        request.profile.extra_args = CLAUDE_ARGS.iter().map(ToString::to_string).collect();
        let spec = adapter
            .headless_launch_spec(&request)
            .map_err(|err| err.to_string())?;

        let mut command = Process::new(&spec.binary);
        command
            .args(&spec.args)
            .envs(&spec.env)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // A Claude session this runs inside of must not leak into the recorded one.
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(is_from_a_parent_session) {
                command.env_remove(name);
            }
        }
        let mut child = command
            .spawn()
            .map_err(|err| format!("{}: {err}", spec.binary.display()))?;
        let stdin = child.stdin.take();
        let output = child.stdout.take().expect("stdout is piped");
        let (sender, stdout) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });

        let launch = json!({"session_id": session_id, "resume": resume});
        push(transcript, "launch", &launch.to_string());
        let mut recording = Self {
            adapter,
            child,
            stdin,
            stdout,
            transcript,
        };
        recording.drain()?;
        Ok(recording)
    }

    fn send(&mut self, command: Command) -> Result<(), String> {
        let recorded = serde_json::to_string(&command).map_err(|err| err.to_string())?;
        push(self.transcript, "command", &recorded);
        self.adapter.handle_command(command);
        self.drain()?;
        Ok(())
    }

    /// Writes what the adapter wants written, and returns its events.
    fn drain(&mut self) -> Result<Vec<EventKind>, String> {
        let mut events = Vec::new();
        for output in self.adapter.drain_outputs() {
            match output {
                AdapterOutput::Event { event } => events.push(event.kind),
                AdapterOutput::WriteBytes(write) => {
                    let stdin = self.stdin.as_mut().expect("open until the process ends");
                    stdin
                        .write_all(&write.bytes)
                        .and_then(|()| stdin.flush())
                        .map_err(|err| format!("writing to claude: {err}"))?;
                    let line = String::from_utf8_lossy(&write.bytes);
                    push(self.transcript, "stdin", line.trim_end());
                }
                other => return Err(format!("unexpected adapter output {other:?}")),
            }
        }
        Ok(events)
    }

    /// Feeds the next stdout line to the adapter, or returns `None` at the end of output.
    fn read(&mut self) -> Result<Option<Vec<EventKind>>, String> {
        let line = match self.stdout.recv_timeout(SILENCE_LIMIT) {
            Ok(line) => line.map_err(|err| format!("reading from claude: {err}"))?,
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!("claude was silent for {SILENCE_LIMIT:?}"));
            }
        };
        push(self.transcript, "stdout", &line);
        self.adapter
            .feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        self.drain().map(Some)
    }

    /// Sends one prompt and reads until its Turn finishes as the scenario expects.
    fn turn(&mut self, turn: &Turn, commands: &mut u32) -> Result<(), String> {
        let mut next_id = || {
            *commands += 1;
            CommandId::new(format!("cmd-{commands}"))
        };
        self.send(Command::prompt_text(next_id(), turn.prompt))?;
        let mut interrupted = false;
        let mut steer = turn.steer;
        loop {
            let events = self.read()?.ok_or("claude's output ended during a Turn")?;
            for event in events {
                match event {
                    EventKind::AssistantTextDelta { .. } if turn.interrupt && !interrupted => {
                        interrupted = true;
                        self.send(Command::interrupt(next_id()))?;
                    }
                    EventKind::ToolCallStarted { .. } => {
                        if let Some(prompt) = steer.take() {
                            self.send(Command::prompt_text(next_id(), prompt))?;
                        }
                    }
                    EventKind::TurnFinished { outcome } => {
                        let expected = if turn.interrupt {
                            TurnOutcome::Interrupted
                        } else {
                            TurnOutcome::Completed
                        };
                        if steer.is_some() {
                            return Err("the Turn ended without a tool call to steer at".to_owned());
                        }
                        // An error from the API could name the account, so it isn't kept.
                        return if outcome == expected {
                            Ok(())
                        } else {
                            Err(format!("the Turn ended {outcome:?}, not {expected:?}"))
                        };
                    }
                    _ => {}
                }
            }
        }
    }

    /// Closes stdin, records what Claude still writes, and waits for it to exit.
    fn finish(mut self) -> Result<(), String> {
        self.stdin = None;
        while self.read()?.is_some() {}
        push(self.transcript, "eof", "true");
        self.adapter.finish_output(OutputStream::Stdout);
        self.drain()?;
        let status = self.child.wait().map_err(|err| err.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("claude exited with {status}"))
        }
    }
}

impl Drop for Recording<'_> {
    /// Ends a Claude process left running by an abandoned recording.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn push(transcript: &mut String, kind: &str, value: &str) {
    transcript.push_str(&format!("{{\"{kind}\":{value}}}\n"));
}

/// Whether an environment variable describes a Claude session, rather than the user's login
/// or configuration.
fn is_from_a_parent_session(name: &str) -> bool {
    const KEPT: &[&str] = &[
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ];
    name.starts_with("CLAUDE") && !KEPT.contains(&name)
}

/// The directory name Claude keeps a working directory's sessions under.
fn project_dir_name(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".claude")))
}

/// Deletes the sessions the recording left in Claude's storage.
fn forget_sessions(work: &Path) {
    if let (Some(config), Some(work)) = (claude_config_dir(), work.to_str()) {
        // The working directory's name is unique to this recording, and so is this one.
        let _ = std::fs::remove_dir_all(config.join("projects").join(project_dir_name(work)));
    }
}

/// What this machine would put on the wire: the working directory, the user's home and
/// configuration directories, and the secrets in `environment`.
pub fn literals(
    work: &Path,
    home: Option<&Path>,
    config: Option<&Path>,
    environment: impl IntoIterator<Item = (String, String)>,
) -> Vec<Literal> {
    let mut literals = Vec::new();
    let mut add = |private: String, placeholder: &str, is_path: bool| {
        literals.push(Literal {
            private,
            placeholder: placeholder.to_owned(),
            is_path,
        });
    };
    let paths = [
        (Some(work), "/work"),
        (home, "/home/user"),
        (config, "/home/user/.claude"),
    ];
    for (path, placeholder) in paths {
        let Some(path) = path.and_then(Path::to_str) else {
            continue;
        };
        add(path.to_owned(), placeholder, true);
        // The dashed name of a top-level directory such as `/root` is an everyday word.
        if path.matches('/').count() > 1 {
            let placeholder = project_dir_name(placeholder);
            add(project_dir_name(path), &placeholder, true);
        }
    }
    for (name, value) in environment {
        let secret = name
            .split('_')
            .any(|word| ["APIKEY", "KEY", "PASSWORD", "SECRET", "TOKEN"].contains(&word));
        if secret && value.len() >= 8 {
            add(value, "<secret>", false);
        } else if ["ANTHROPIC_BASE_URL", "GOOGLE_GEMINI_BASE_URL"].contains(&name.as_str())
            && !value.is_empty()
        {
            add(value, "https://api.example.com", false);
        }
    }
    literals
}

/// Writes the Harness events of the new recording beside it, through `name`, the test in
/// `tests/<test>.rs` that pins them.
pub fn pin_events(root: &Path, test: &str, name: &str, recording: &str) -> Result<(), String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let status = Process::new(cargo)
        .args(["test", "--locked", "-p", "stead-harness", "--test", test])
        .args(["--", "--exact", name])
        .env("UPDATE_HARNESS_EVENTS", recording)
        .current_dir(root)
        .status()
        .map_err(|err| format!("cargo test: {err}"))?;
    if !status.success() {
        return Err(format!("reading back {recording} failed"));
    }
    println!("Review the diff of the recording and its events before committing.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::literals;
    use crate::scrub::transcript;

    fn scrubbed(text: &str, environment: &[(&str, &str)]) -> String {
        let environment = environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        let literals = literals(
            Path::new("/tmp/rec-1/work"),
            Some(Path::new("/root")),
            Some(Path::new("/srv/acme/ann/claude")),
            environment,
        );
        let line = format!("{{\"stdout\":\"{text}\"}}\n");
        let scrubbed = transcript(&line, &literals).unwrap();
        scrubbed["{\"stdout\":\"".len()..scrubbed.len() - "\"}\n".len()].to_owned()
    }

    #[test]
    fn a_custom_config_directory_is_replaced() {
        assert_eq!(
            scrubbed(
                "/srv/acme/ann/claude/output-styles -srv-acme-ann-claude",
                &[]
            ),
            "/home/user/.claude/output-styles -home-user--claude"
        );
    }

    #[test]
    fn a_top_level_home_leaves_words_that_hold_its_name_alone() {
        assert_eq!(
            scrubbed("sudo-rootless /rootfs chroot-root /root/x", &[]),
            "sudo-rootless /rootfs chroot-root /home/user/x"
        );
    }

    #[test]
    fn only_variables_named_as_secrets_are_redacted() {
        let environment = [
            ("MONKEY", "assistant"),
            ("KEYBOARD_LAYOUT", "colemak-dh"),
            ("GITLAB_TOKEN", "opaque-value"),
        ];
        assert_eq!(
            scrubbed("assistant colemak-dh opaque-value", &environment),
            "assistant colemak-dh <secret>"
        );
    }
}
