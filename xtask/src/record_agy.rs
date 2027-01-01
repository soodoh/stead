//! `cargo xtask record-harness [--bin <path>] agy <scenario>`: drives a copy of `agy acp`
//! through [`AgyAdapter`] against a scripted Gemini SSE server on localhost and commits the
//! scrubbed transcript under `crates/stead-harness/fixtures/agy/<version>/<scenario>.jsonl`.
//!
//! `agy` updates its binary in place, so the recorder always copies the executable into a scratch
//! directory and sets `AGY_CLI_DISABLE_AUTO_UPDATE=true` before even checking `--version`. It
//! also tracks descendant processes by scratch-directory marker so daemon commands spawned in
//! separate sessions are stopped cleanly.
//!
//! Scenarios:
//! - `streaming`: two Turns with reasoning, text, a `run_command` call (with permission approval)
//!   and varying `usageMetadata` across Turns.
//! - `approvals`: supervised `run_command` calls where the first is allowed once and the second
//!   is denied.
//! - `questions`: an `ask_question` form answered with selections and free text.
//! - `steer`: a second `session/prompt` sent while a command runs.
//! - `subagents`: starting, messaging, and killing a Subagent.
//! - `fork`: a second process that forks the first session at its latest Turn.
//! - `wake`: a daemon command (`IsDaemon: true`) finishes after the Turn and wakes `agy`.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::json;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::agy::AgyAdapter;
use stead_harness::capabilities::{TestedVersionRange, VersionCheck};
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{Event, EventKind, NativeSessionId, TurnOutcome};
use stead_harness::launch::HeadlessSession;
use stead_harness::request::{OptionId, QuestionAnswer, QuestionId, RequestId};

use crate::record;
use crate::scripted_model::{Reply, ScriptedModel};
use crate::scrub::{self, Literal};

const MODEL_URL: &str = "http://127.0.0.1:18156";
const HOME: &str = "user";

struct Scenario {
    name: &'static str,
    replies: fn() -> Vec<Reply>,
    processes: &'static [&'static [Step]],
}

enum Step {
    Prompt {
        text: &'static str,
        approvals: &'static [&'static str],
        answers: &'static [(&'static str, &'static [&'static str], Option<&'static str>)],
        /// When set, sends this steer prompt as soon as a tool call starts.
        steer_on_tool: Option<&'static str>,
        /// Wait for a promptless wake Turn to finish after the prompt Turn.
        wait_for_wake: bool,
    },
    Fork,
}

const fn prompt(text: &'static str) -> Step {
    Step::Prompt {
        text,
        approvals: &[],
        answers: &[],
        steer_on_tool: None,
        wait_for_wake: false,
    }
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "streaming",
        replies: streaming_replies,
        processes: &[&[
            Step::Prompt {
                text: "Run echo hi and reply",
                approvals: &["allow"],
                answers: &[],
                steer_on_tool: None,
                wait_for_wake: false,
            },
            prompt("Reply with ok"),
        ]],
    },
    Scenario {
        name: "approvals",
        replies: approvals_replies,
        processes: &[&[Step::Prompt {
            text: "Create one.txt and two.txt",
            approvals: &["allow", "deny"],
            answers: &[],
            steer_on_tool: None,
            wait_for_wake: false,
        }]],
    },
    Scenario {
        name: "questions",
        replies: questions_replies,
        processes: &[&[Step::Prompt {
            text: "Ask me two questions",
            approvals: &[],
            answers: &[("q1", &["1"], Some("custom")), ("q2", &["1", "2"], None)],
            steer_on_tool: None,
            wait_for_wake: false,
        }]],
    },
    Scenario {
        name: "steer",
        replies: steer_replies,
        processes: &[&[Step::Prompt {
            text: "Run a slow command",
            approvals: &["allow"],
            answers: &[],
            steer_on_tool: Some("Also say heron"),
            wait_for_wake: false,
        }]],
    },
    Scenario {
        name: "subagents",
        replies: subagents_replies,
        processes: &[&[prompt("Start and stop a subagent")]],
    },
    Scenario {
        name: "fork",
        replies: fork_replies,
        processes: &[&[prompt("Turn 1")], &[Step::Fork, prompt("After fork")]],
    },
    Scenario {
        name: "wake",
        replies: wake_replies,
        processes: &[&[Step::Prompt {
            text: "Start a daemon command",
            approvals: &["allow"],
            answers: &[],
            steer_on_tool: None,
            wait_for_wake: true,
        }]],
    },
];

fn streaming_replies() -> Vec<Reply> {
    vec![
        Reply::reasoning("Let me run echo hi.")
            .and_text("Running.")
            .and_tool_call(
                "run_command",
                json!({
                    "CommandLine": "echo hi",
                    "toolSummary": "Echo greeting",
                    "WaitMsBeforeAsync": 5000,
                }),
            ),
        Reply::text("First done."),
        Reply::text("ok"),
    ]
}

fn approvals_replies() -> Vec<Reply> {
    vec![
        Reply::tool_call(
            "run_command",
            json!({
                "CommandLine": "touch one.txt",
                "toolSummary": "Create one.txt",
                "WaitMsBeforeAsync": 5000,
            }),
        ),
        Reply::tool_call(
            "run_command",
            json!({
                "CommandLine": "touch two.txt",
                "toolSummary": "Create two.txt",
                "WaitMsBeforeAsync": 5000,
            }),
        ),
    ]
}

fn questions_replies() -> Vec<Reply> {
    vec![
        Reply::tool_call(
            "ask_question",
            json!({
                "questions": [
                    {"question": "Question 1?", "options": ["Yes", "No"], "is_multi_select": false},
                    {"question": "Question 2?", "options": ["Opt A", "Opt B"], "is_multi_select": true}
                ]
            }),
        ),
        Reply::text("Noted."),
    ]
}

fn steer_replies() -> Vec<Reply> {
    vec![
        Reply::tool_call(
            "run_command",
            json!({
                "CommandLine": "sleep 2; echo done",
                "toolSummary": "Slow command",
                "WaitMsBeforeAsync": 5000,
            }),
        ),
        Reply::text("done heron"),
    ]
}

fn subagents_replies() -> Vec<Reply> {
    vec![
        Reply::tool_call(
            "invoke_subagent",
            json!({"TypeName": "self", "Role": "First", "Prompt": "Wait briefly"}),
        ),
        Reply::text("waiting").to("Wait briefly"),
        Reply::tool_call(
            "manage_subagents",
            json!({"Action": "kill", "ConversationIds": ["{{id:Wait briefly}}"]}),
        )
        .delay(Duration::from_millis(500)),
        Reply::text("stopped"),
    ]
}

fn fork_replies() -> Vec<Reply> {
    vec![Reply::text("Reply 1"), Reply::text("Reply 2")]
}

fn wake_replies() -> Vec<Reply> {
    vec![
        Reply::tool_call(
            "run_command",
            json!({
                "CommandLine": "sleep 1; echo wake",
                "toolSummary": "Daemon wait",
                "IsDaemon": true,
                "WaitMsBeforeAsync": 500,
                "NotificationTimeoutSeconds": 5,
            }),
        ),
        Reply::text("Started daemon."),
        Reply::reasoning("Daemon ended.").and_text("Woke up."),
    ]
}

pub fn run(root: &Path, scenario: &str, bin: Option<&Path>) -> Result<(), String> {
    let scenario = SCENARIOS
        .iter()
        .find(|known| known.name == scenario)
        .ok_or_else(|| {
            let names: Vec<&str> = SCENARIOS.iter().map(|s| s.name).collect();
            format!("unknown scenario {scenario:?}; known: {}", names.join(", "))
        })?;
    let source = resolve_agy_bin(bin)?;
    let scratch = record::scratch_dir()?;
    let recorded = record_with_copy(scenario, &source, &scratch);
    kill_marked_processes(&scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    let (version, transcript) = recorded?;

    let dir = root
        .join("crates/stead-harness/fixtures/agy")
        .join(&version);
    let path = dir.join(format!("{}.jsonl", scenario.name));
    let io = |err: std::io::Error| format!("{}: {err}", path.display());
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(&path, transcript).map_err(io)?;
    println!("Wrote {}", path.display());
    record::pin_events(
        root,
        "agy_replay",
        "events_and_wire_bytes_match",
        &format!("{version}/{}", scenario.name),
    )
}

/// Resolves the real `agy` executable. When `agy` on `PATH` is a `mise` shim, queries
/// `mise which agy` so [`copy_agy_bin`] copies the actual binary instead of the shim host.
pub(crate) fn resolve_agy_bin(bin: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = bin {
        return Ok(path.to_path_buf());
    }
    let output = Process::new("sh")
        .args(["-c", "command -v agy"])
        .output()
        .map_err(|err| format!("looking up agy: {err}"))?;
    let found = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if found.is_empty() {
        return Err("agy was not found on PATH; pass --bin <path>".to_owned());
    }
    let path = PathBuf::from(&found);
    let is_mise_shim = std::fs::canonicalize(&path)
        .ok()
        .and_then(|target| target.file_name().map(|n| n == "mise"))
        .unwrap_or(false);
    if is_mise_shim {
        let which = Process::new("mise")
            .args(["which", "agy"])
            .output()
            .map_err(|err| format!("resolving mise shim for agy: {err}"))?;
        let real = String::from_utf8_lossy(&which.stdout).trim().to_owned();
        if which.status.success() && !real.is_empty() {
            return Ok(PathBuf::from(real));
        }
        return Err(format!(
            "agy on PATH ({found}) is a mise shim and `mise which agy` failed; pass --bin <path>"
        ));
    }
    Ok(path)
}

/// Copies `source` into `scratch/agy` with executable mode so auto-update never mutates the
/// caller's binary.
pub(crate) fn copy_agy_bin(source: &Path, scratch: &Path) -> Result<PathBuf, String> {
    let dest = scratch.join("agy");
    std::fs::copy(source, &dest)
        .map_err(|err| format!("copying {} to {}: {err}", source.display(), dest.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("{}: {err}", dest.display()))?;
    }
    Ok(dest)
}

/// Runs `<agy> --version` with `AGY_CLI_DISABLE_AUTO_UPDATE=true` in an isolated environment.
pub(crate) fn agy_version(copied: &Path, scratch: &Path) -> Result<String, String> {
    let home = scratch.join(HOME);
    let tmp = scratch.join("tmp");
    let _ = std::fs::create_dir_all(&home);
    let _ = std::fs::create_dir_all(&tmp);
    let mut cmd = Process::new(copied);
    cmd.arg("--version")
        .env_clear()
        .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    let output = cmd
        .output()
        .map_err(|err| format!("{} --version: {err}", copied.display()))?;
    let printed = String::from_utf8_lossy(&output.stdout);
    printed
        .split_whitespace()
        .next()
        .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| format!("{} --version printed {printed:?}", copied.display()))
}

fn check_version(version: &str, tested: &TestedVersionRange) -> Result<(), String> {
    if tested.check_str(version) == VersionCheck::Tested {
        return Ok(());
    }
    Err(format!(
        "agy {version} is not in AgyAdapter's tested versions ({tested}).\n\
         To move to a new version, update AgyAdapter's tested range and re-record every scenario."
    ))
}

fn record_with_copy(
    scenario: &Scenario,
    source: &Path,
    scratch: &Path,
) -> Result<(String, String), String> {
    let copied = copy_agy_bin(source, scratch)?;
    let version = agy_version(&copied, scratch)?;
    let work = scratch.join("work");
    let home = scratch.join(HOME);
    let tmp = scratch.join("tmp");
    let settings_dir = home.join(".gemini/antigravity-cli");
    for dir in [&work, &tmp, &settings_dir] {
        std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    }
    let tested = AgyAdapter::new(&work, HeadlessSession::New { session_id: None })
        .map_err(|err| err.to_string())?
        .tested_versions();
    check_version(&version, &tested)?;
    std::fs::write(
        settings_dir.join("settings.json"),
        br#"{"modelProvider":"gemini","auth":{"type":"gemini-api-key"}}"#,
    )
    .map_err(|err| err.to_string())?;

    let model = ScriptedModel::start_gemini((scenario.replies)()).map_err(|err| err.to_string())?;
    let mut transcript = String::new();
    let mut session_id: Option<NativeSessionId> = None;
    let mut cmd_seq = 0usize;

    for (proc_idx, steps) in scenario.processes.iter().enumerate() {
        let mut launch_json = json!({"cwd": &work});
        let (session, start_steps) = if proc_idx == 0 {
            (HeadlessSession::New { session_id: None }, *steps)
        } else {
            let parent = session_id
                .clone()
                .ok_or("first process did not report a session id")?;
            match steps.first() {
                Some(Step::Fork) => {
                    launch_json["fork_from"] = json!(parent);
                    (
                        HeadlessSession::Fork {
                            parent_session_id: parent,
                            at: None,
                            session_id: None,
                        },
                        &steps[1..],
                    )
                }
                _ => return Err("later agy process must start with Fork".to_owned()),
            }
        };
        let adapter = AgyAdapter::new(&work, session).map_err(|err| err.to_string())?;
        let mut proc = Process::new(&copied);
        proc.args(["acp", "--process-per-session"])
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .env("HOME", &home)
            .env("TMPDIR", &tmp)
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("GEMINI_API_KEY", "dummy")
            .env("GOOGLE_GEMINI_BASE_URL", model.gemini_url())
            .current_dir(&work)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        record::push(&mut transcript, "launch", &launch_json.to_string());
        let mut rec = Recording::start(adapter, proc, &mut transcript)?;
        session_id = Some(rec.wait_ready()?);
        for step in start_steps {
            match step {
                Step::Prompt {
                    text,
                    approvals,
                    answers,
                    steer_on_tool,
                    wait_for_wake,
                } => {
                    cmd_seq += 1;
                    let id = CommandId::new(format!("cmd-{cmd_seq}"));
                    rec.run_prompt(
                        id,
                        text,
                        approvals,
                        answers,
                        *steer_on_tool,
                        *wait_for_wake,
                        &mut cmd_seq,
                    )?;
                }
                Step::Fork => return Err("Fork must start a process".to_owned()),
            }
        }
        rec.finish()?;
    }

    let model_url = model.gemini_url().to_owned();
    model.finish()?;
    let scrubbed = scrub_transcript(&transcript, scratch, &model_url)?;
    Ok((version, scrubbed))
}

fn scrub_transcript(transcript: &str, scratch: &Path, model_url: &str) -> Result<String, String> {
    let work = scratch.join("work");
    let mut literals = record::literals(
        &work,
        Some(&scratch.join(HOME)),
        None,
        record::environment(),
    );
    literals.push(Literal {
        private: scratch.to_string_lossy().into_owned(),
        placeholder: "/scratch".to_owned(),
        is_path: true,
    });
    literals.push(Literal {
        private: model_url.to_owned(),
        placeholder: MODEL_URL.to_owned(),
        is_path: false,
    });
    let scrubbed = scrub::transcript(transcript, &literals)?;
    let needle = concat!("\"version\":\"", env!("CARGO_PKG_VERSION"), "\"");
    Ok(scrubbed
        .lines()
        .map(|line| {
            if line.starts_with("{\"stdin\":") && line.contains("\"method\":\"initialize\"") {
                line.replacen(needle, "\"version\":\"$VERSION\"", 1)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + if scrubbed.ends_with('\n') { "\n" } else { "" })
}

struct Recording<'a> {
    adapter: AgyAdapter,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<std::io::Result<String>>,
    transcript: &'a mut String,
}

impl<'a> Recording<'a> {
    fn start(
        adapter: AgyAdapter,
        mut command: Process,
        transcript: &'a mut String,
    ) -> Result<Self, String> {
        let mut child = command
            .spawn()
            .map_err(|err| format!("{}: {err}", command.get_program().display()))?;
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
        let mut rec = Self {
            adapter,
            child,
            stdin,
            stdout,
            transcript,
        };
        rec.drain()?;
        Ok(rec)
    }

    fn drain(&mut self) -> Result<Vec<Event>, String> {
        let mut events = Vec::new();
        for output in self.adapter.drain_outputs() {
            match output {
                AdapterOutput::Event { event } => events.push(event),
                AdapterOutput::WriteBytes(write) => {
                    let text = std::str::from_utf8(&write.bytes).map_err(|err| err.to_string())?;
                    for line in text.lines() {
                        record::push(self.transcript, "stdin", line);
                    }
                    let stdin = self.stdin.as_mut().ok_or("agy stdin closed")?;
                    stdin
                        .write_all(&write.bytes)
                        .and_then(|()| stdin.flush())
                        .map_err(|err| format!("writing to agy: {err}"))?;
                }
                other => return Err(format!("unexpected adapter output {other:?}")),
            }
        }
        Ok(events)
    }

    fn read(&mut self, timeout: Duration) -> Result<Option<Vec<Event>>, String> {
        let line = match self.stdout.recv_timeout(timeout) {
            Ok(line) => line.map_err(|err| format!("reading from agy: {err}"))?,
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!("agy was silent for {timeout:?}"));
            }
        };
        record::push(self.transcript, "stdout", &line);
        self.adapter
            .feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        self.drain().map(Some)
    }

    fn wait_ready(&mut self) -> Result<NativeSessionId, String> {
        loop {
            let events = self
                .read(record::SILENCE_LIMIT)?
                .ok_or("agy exited before session start")?;
            for event in events {
                if let EventKind::SessionStarted { session_id, .. } = event.kind {
                    return Ok(session_id);
                }
            }
        }
    }

    fn send(&mut self, command: Command) -> Result<Vec<Event>, String> {
        let json = serde_json::to_string(&command).map_err(|err| err.to_string())?;
        record::push(self.transcript, "command", &json);
        self.adapter.handle_command(command);
        self.drain()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "keeps prompt scenario options explicit without a one-off config struct"
    )]
    fn run_prompt(
        &mut self,
        id: CommandId,
        text: &str,
        approvals: &[&str],
        answers: &[(&str, &[&str], Option<&str>)],
        steer_on_tool: Option<&str>,
        wait_for_wake: bool,
        cmd_seq: &mut usize,
    ) -> Result<(), String> {
        let mut events = self.send(Command::prompt(id, vec![ContentBlock::text(text)]))?;
        let mut approvals = approvals.iter();
        let mut pending_steer = steer_on_tool;
        let mut saw_turn_end = false;
        loop {
            for event in events {
                match event.kind {
                    EventKind::ToolCallStarted { .. } => {
                        if let Some(steer) = pending_steer.take() {
                            *cmd_seq += 1;
                            let id = CommandId::new(format!("cmd-{cmd_seq}"));
                            self.send(Command::new(
                                id,
                                CommandBody::Steer {
                                    content: vec![ContentBlock::text(steer)],
                                },
                            ))?;
                        }
                    }
                    EventKind::ApprovalRequested { request_id, .. } => {
                        let option = approvals
                            .next()
                            .ok_or("agy asked for approval more times than scripted")?;
                        *cmd_seq += 1;
                        self.send(Command::new(
                            CommandId::new(format!("cmd-{cmd_seq}")),
                            CommandBody::AnswerApproval {
                                request_id: RequestId::new(request_id.as_str()),
                                option_id: OptionId::new(*option),
                                message: None,
                            },
                        ))?;
                    }
                    EventKind::QuestionAsked { request_id, .. } => {
                        let question_answers = answers
                            .iter()
                            .map(|(qid, selected, text)| QuestionAnswer {
                                question_id: QuestionId::new(*qid),
                                selected: selected.iter().copied().map(OptionId::new).collect(),
                                text: text.map(str::to_owned),
                            })
                            .collect();
                        *cmd_seq += 1;
                        self.send(Command::new(
                            CommandId::new(format!("cmd-{cmd_seq}")),
                            CommandBody::AnswerQuestion {
                                request_id: RequestId::new(request_id.as_str()),
                                answers: question_answers,
                            },
                        ))?;
                    }
                    EventKind::TurnFinished {
                        outcome: TurnOutcome::Completed,
                    } => {
                        if !saw_turn_end {
                            saw_turn_end = true;
                            if !wait_for_wake {
                                return Ok(());
                            }
                        } else {
                            return Ok(());
                        }
                    }
                    EventKind::TurnFinished { outcome } => {
                        return Err(format!("Turn ended {outcome:?}"));
                    }
                    _ => {}
                }
            }
            events = self
                .read(record::SILENCE_LIMIT)?
                .ok_or("agy exited mid-Turn")?;
        }
    }

    fn finish(mut self) -> Result<(), String> {
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match self.stdout.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    record::push(self.transcript, "stdout", &line);
                    self.adapter
                        .feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
                    self.drain()?;
                }
                Ok(Err(err)) => return Err(format!("reading from agy: {err}")),
                Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout) => break,
            }
        }
        record::push(self.transcript, "eof", "true");
        self.adapter.finish_output(OutputStream::Stdout);
        self.drain()?;
        let _ = self.child.kill();
        let _ = self.child.wait();
        Ok(())
    }
}

impl Drop for Recording<'_> {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Best-effort cleanup of processes whose environment carries `scratch` (agy spawns commands in
/// separate sessions that outlive its process group).
pub(crate) fn kill_marked_processes(scratch: &Path) {
    let marker = scratch.to_string_lossy();
    let self_pid = std::process::id();
    #[cfg(target_os = "linux")]
    {
        let mut pids = BTreeSet::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(Ok(pid)) = name.to_str().map(str::parse::<u32>) else {
                    continue;
                };
                if pid == self_pid {
                    continue;
                }
                if let Ok(env) = std::fs::read(entry.path().join("environ"))
                    && env
                        .windows(marker.len())
                        .any(|win| win == marker.as_bytes())
                {
                    pids.insert(pid);
                }
            }
        }
        for pid in pids {
            // Safety: sends SIGKILL only to a descendant PID carrying this run's scratch dir.
            unsafe {
                libc::kill(pid.cast_signed(), libc::SIGKILL);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (marker, self_pid);
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use stead_harness::capabilities::{HarnessVersion, TestedVersionRange};

    use super::{check_version, scrub_transcript};

    #[test]
    fn check_version_rejects_versions_outside_tested_range() {
        let tested = TestedVersionRange::bounded(
            HarnessVersion::new(1, 5, 31),
            HarnessVersion::new(1, 6, 4),
        )
        .unwrap();
        assert_eq!(check_version("1.6.4", &tested), Ok(()));
        let err = check_version("1.7.0", &tested).unwrap_err();
        assert!(err.contains("1.7.0"), "{err}");
        assert!(err.contains("1.5.31 to 1.6.4"), "{err}");
    }

    #[test]
    fn scrub_transcript_redacts_scratch_url_and_init_version() {
        let ver = env!("CARGO_PKG_VERSION");
        let raw = format!(
            concat!(
                r#"{{"stdin":{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"clientInfo":{{"name":"stead","version":"{v}"}}}}}}}}"#,
                "\n",
                r#"{{"stdout":{{"cwd":"/tmp/rec-9/work","url":"http://127.0.0.1:5555"}}}}"#,
                "\n",
            ),
            v = ver
        );
        let out = scrub_transcript(&raw, Path::new("/tmp/rec-9"), "http://127.0.0.1:5555").unwrap();
        assert!(out.contains(r#""version":"$VERSION""#), "{out}");
        assert!(out.contains(r#""cwd":"/work""#), "{out}");
        assert!(out.contains(r#""url":"http://127.0.0.1:18156""#), "{out}");
    }
}
