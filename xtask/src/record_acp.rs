//! `cargo xtask record-harness [--bin <path>] <pi-acp | claude-agent-acp> <scenario>`: drives
//! a real ACP reference agent (`pi-acp` for v1, `claude-agent-acp` for v2) through
//! [`AcpAdapter`] against a scripted model on localhost and commits the scrubbed transcript under
//! `crates/stead-harness/fixtures/<harness>/<version>/<scenario>.jsonl`.
//!
//! Neither agent accepts `--version`, so the version comes from `initialize`'s agent info
//! (`EventKind::SessionStarted::harness_version`). Stead's own version in the `initialize`
//! request is replaced with `$VERSION`, matching `crates/stead-harness/tests/acp_replay.rs`.
//!
//! - `pi-acp` reads `PI_ACP_PI_COMMAND` (defaulting to `pi` on `PATH`) and runs in a throwaway
//!   `HOME` and `PI_CODING_AGENT_DIR` with `PI_OFFLINE=1` so no update banner leaks into the
//!   recording.
//! - `claude-agent-acp` reads `CLAUDE_CODE_EXECUTABLE` when set and runs in a throwaway `HOME`
//!   and `CLAUDE_CONFIG_DIR` with `ANTHROPIC_BASE_URL` pointing at the scripted server and
//!   `ANTHROPIC_AUTH_TOKEN=dummy`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};

use serde_json::json;
use stead_harness::acp::AcpAdapter;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::capabilities::AccessLevel;
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{EventKind, NativeSessionId, TurnOutcome};
use stead_harness::launch::HeadlessSession;
use stead_harness::request::{ApprovalOptionKind, OptionId, RequestId};

use crate::record;
use crate::scripted_model::{Reply, ScriptedModel};
use crate::scrub::{self, Literal};

const MODEL_URL: &str = "http://127.0.0.1:18156";
const HOME: &str = "user";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    PiAcp,
    ClaudeAgentAcp,
}

impl Agent {
    pub fn id(self) -> &'static str {
        match self {
            Self::PiAcp => "pi-acp",
            Self::ClaudeAgentAcp => "claude-agent-acp",
        }
    }

    pub fn default_bin(self) -> &'static str {
        self.id()
    }
}

struct Scenario {
    name: &'static str,
    access_level: Option<AccessLevel>,
    replies: fn() -> Vec<Reply>,
    processes: &'static [&'static [Step]],
}

enum Step {
    Prompt {
        text: &'static str,
        answers: &'static [(ApprovalOptionKind, Option<&'static str>)],
    },
    Resume,
    Fork,
    RewindAfterFirstTurn,
}

const fn prompt(text: &'static str) -> Step {
    Step::Prompt { text, answers: &[] }
}

const PI_ACP_SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "streaming",
        access_level: None,
        replies: pi_acp_streaming,
        processes: &[&[prompt("TOOLS please"), prompt("Reply with ok")]],
    },
    Scenario {
        name: "resume",
        access_level: None,
        replies: pi_acp_resume,
        processes: &[
            &[prompt("Remember heron")],
            &[Step::Resume, prompt("Which word?")],
        ],
    },
];

const CLAUDE_ACP_SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "streaming",
        access_level: None,
        replies: claude_acp_streaming,
        processes: &[&[prompt("Run echo hi"), prompt("Reply with ok")]],
    },
    Scenario {
        name: "approvals",
        access_level: Some(AccessLevel::Supervised),
        replies: claude_acp_approvals,
        processes: &[&[Step::Prompt {
            text: "Create one.txt and two.txt using Bash",
            answers: &[
                (ApprovalOptionKind::AllowOnce, None),
                (ApprovalOptionKind::DenyOnce, Some("Skip two.")),
            ],
        }]],
    },
    Scenario {
        name: "subagents",
        access_level: None,
        replies: claude_acp_subagents,
        processes: &[&[prompt("Ask a subagent to reply 49")]],
    },
    Scenario {
        name: "fork_and_rewind",
        access_level: None,
        replies: claude_acp_fork_and_rewind,
        processes: &[
            &[
                prompt("Turn 1"),
                prompt("Turn 2"),
                Step::RewindAfterFirstTurn,
                prompt("Turn 2 again"),
            ],
            &[Step::Fork, prompt("After fork")],
        ],
    },
];

fn pi_acp_streaming() -> Vec<Reply> {
    vec![
        Reply::reasoning("I need ")
            .and_reasoning("a tool.")
            .and_text("Running it.")
            .and_tool_call("bash", json!({"command": "echo one"}))
            .usage(1000, 600, 20),
        Reply::text("The tool ")
            .and_text("is done.")
            .usage(1200, 800, 15),
        Reply::text("ok").usage(1400, 900, 10),
    ]
}

fn pi_acp_resume() -> Vec<Reply> {
    vec![
        Reply::text("ok").usage(100, 40, 5),
        Reply::text("heron").usage(200, 80, 5),
    ]
}

fn claude_acp_streaming() -> Vec<Reply> {
    vec![
        Reply::reasoning("Thinking...")
            .and_text("Running.")
            .and_tool_call("Bash", json!({"command": "echo hi"}))
            .usage(150, 40, 12)
            .cache_write(10),
        Reply::text("First done.").usage(285, 80, 15).cache_write(5),
        Reply::text("Second done.").usage(420, 120, 20),
    ]
}

fn claude_acp_approvals() -> Vec<Reply> {
    vec![
        Reply::tool_call("Bash", json!({"command": "touch one.txt"})).usage(120, 20, 10),
        Reply::tool_call("Bash", json!({"command": "touch two.txt"})).usage(160, 40, 10),
        Reply::text("done").usage(200, 60, 5),
    ]
}

fn claude_acp_subagents() -> Vec<Reply> {
    vec![
        Reply::tool_call(
            "Agent",
            json!({
                "description": "count",
                "prompt": "Reply with the number 49 only."
            }),
        )
        .usage(150, 30, 15),
        Reply::text("49").usage(80, 0, 4),
        Reply::text("49").usage(220, 60, 6),
    ]
}

fn claude_acp_fork_and_rewind() -> Vec<Reply> {
    vec![
        Reply::text("Reply 1").usage(100, 0, 5),
        Reply::text("Reply 2").usage(140, 40, 5),
        Reply::text("Reply 2 again").usage(140, 40, 6),
        Reply::text("After fork").usage(180, 60, 6),
    ]
}

fn scenarios(agent: Agent) -> &'static [Scenario] {
    match agent {
        Agent::PiAcp => PI_ACP_SCENARIOS,
        Agent::ClaudeAgentAcp => CLAUDE_ACP_SCENARIOS,
    }
}

pub fn run(root: &Path, agent: Agent, scenario: &str, bin: Option<&Path>) -> Result<(), String> {
    let binary = bin.unwrap_or_else(|| Path::new(agent.default_bin()));
    let known = scenarios(agent);
    let scenario = known
        .iter()
        .find(|entry| entry.name == scenario)
        .ok_or_else(|| {
            let names: Vec<&str> = known.iter().map(|s| s.name).collect();
            format!("unknown scenario {scenario:?}; known: {}", names.join(", "))
        })?;

    let scratch = record::scratch_dir()?;
    let recorded = record_scenario(agent, scenario, &scratch, binary);
    let _ = std::fs::remove_dir_all(&scratch);
    let (version, transcript) = recorded?;

    let dir = root
        .join("crates/stead-harness/fixtures")
        .join(agent.id())
        .join(&version);
    let path = dir.join(format!("{}.jsonl", scenario.name));
    let io = |err: std::io::Error| format!("{}: {err}", path.display());
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(&path, transcript).map_err(io)?;
    println!("Wrote {}", path.display());
    let pin = format!("{}/{}/{}", agent.id(), version, scenario.name);
    record::pin_events(root, "acp_replay", "events_and_wire_bytes_match", &pin)
}

fn pi_models_json(url: &str) -> String {
    json!({"providers": {"scripted": {
        "baseUrl": url,
        "api": "openai-completions",
        "apiKey": "dummy",
        "compat": {"supportsDeveloperRole": false, "supportsReasoningEffort": true},
        "models": [{
            "id": "small",
            "reasoning": true,
            "input": ["text", "image"],
            "cost": {"input": 1, "output": 5, "cacheRead": 0.1, "cacheWrite": 1.25},
            "contextWindow": 200_000,
            "maxTokens": 8000,
        }],
    }}})
    .to_string()
}

fn record_scenario(
    agent: Agent,
    scenario: &Scenario,
    scratch: &Path,
    binary: &Path,
) -> Result<(String, String), String> {
    let work = scratch.join("work");
    let home = scratch.join(HOME);
    let write = |path: PathBuf, contents: &[u8]| {
        let io = |err: std::io::Error| format!("{}: {err}", path.display());
        std::fs::create_dir_all(path.parent().expect("under scratch")).map_err(io)?;
        std::fs::write(&path, contents).map_err(io)
    };
    std::fs::create_dir_all(&work).map_err(|err| format!("{}: {err}", work.display()))?;
    let model = ScriptedModel::start((scenario.replies)()).map_err(|err| err.to_string())?;

    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(path) = std::env::var_os("PATH").and_then(|p| p.into_string().ok()) {
        env.push(("PATH".to_owned(), path));
    }
    let home_str = home.to_str().ok_or("scratch HOME is not UTF-8")?;
    env.push(("HOME".to_owned(), home_str.to_owned()));
    match agent {
        Agent::PiAcp => {
            let pi_dir = home.join(".pi/agent");
            write(
                pi_dir.join("models.json"),
                pi_models_json(&model.url).as_bytes(),
            )?;
            write(
                pi_dir.join("settings.json"),
                br#"{"defaultProvider":"scripted","defaultModel":"small"}"#,
            )?;
            let pi_dir_str = pi_dir.to_str().ok_or("scratch PI dir is not UTF-8")?;
            env.push(("PI_CODING_AGENT_DIR".to_owned(), pi_dir_str.to_owned()));
            env.push(("PI_OFFLINE".to_owned(), "1".to_owned()));
            if let Ok(pi_bin) = std::env::var("PI_ACP_PI_COMMAND") {
                env.push(("PI_ACP_PI_COMMAND".to_owned(), pi_bin));
            }
        }
        Agent::ClaudeAgentAcp => {
            let config = home.join(".claude");
            let onboarding = json!({
                "hasCompletedOnboarding": true,
                "hasSeenAutoDefaultNudge": true,
                "projects": {work.to_string_lossy().into_owned(): {"hasTrustDialogAccepted": true}},
            })
            .to_string();
            write(config.join(".claude.json"), onboarding.as_bytes())?;
            write(home.join(".claude.json"), onboarding.as_bytes())?;
            write(
                config.join("settings.json"),
                br#"{"permissions":{"defaultMode":"default"}}"#,
            )?;
            let config_str = config.to_str().ok_or("scratch config dir is not UTF-8")?;
            env.push(("CLAUDE_CONFIG_DIR".to_owned(), config_str.to_owned()));
            env.push((
                "ANTHROPIC_BASE_URL".to_owned(),
                model.gemini_url().to_owned(),
            ));
            env.push(("ANTHROPIC_AUTH_TOKEN".to_owned(), "dummy-token".to_owned()));
            if let Ok(claude_bin) = std::env::var("CLAUDE_CODE_EXECUTABLE") {
                env.push(("CLAUDE_CODE_EXECUTABLE".to_owned(), claude_bin));
            }
        }
    }

    let mut transcript = String::new();
    let mut version = None;
    let mut session_id: Option<NativeSessionId> = None;
    let mut cmd_seq = 0usize;

    for (proc_idx, steps) in scenario.processes.iter().enumerate() {
        let mut launch_session = HeadlessSession::New { session_id: None };
        let mut launch_json = json!({"cwd": &work});
        let mut start_steps = *steps;
        if proc_idx > 0 {
            let prev = session_id
                .clone()
                .ok_or("first process did not report a session id")?;
            match start_steps.first() {
                Some(Step::Resume) => {
                    launch_session = HeadlessSession::Resume {
                        session_id: prev.clone(),
                    };
                    launch_json["session_id"] = json!(prev);
                    start_steps = &start_steps[1..];
                }
                Some(Step::Fork) => {
                    launch_session = HeadlessSession::Fork {
                        parent_session_id: prev.clone(),
                        at: None,
                        session_id: None,
                    };
                    launch_json["fork_from"] = json!(prev);
                    start_steps = &start_steps[1..];
                }
                _ => return Err("later process must start with Resume or Fork".to_owned()),
            }
        }
        let mut adapter = AcpAdapter::new(&work, launch_session).map_err(|err| err.to_string())?;
        if let Some(level) = scenario.access_level {
            adapter = adapter.with_access_level(level);
            launch_json["access_level"] = json!(level);
        }
        let mut proc = Process::new(binary);
        proc.env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .current_dir(&work)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        record::push(&mut transcript, "launch", &launch_json.to_string());
        let mut rec = Recording::start(adapter, proc, &mut transcript)?;
        let (started_id, started_ver) = rec.wait_ready()?;
        session_id = Some(started_id);
        if version.is_none() {
            version = started_ver;
        }
        let mut turn_end_anchors = Vec::new();
        for step in start_steps {
            match step {
                Step::Prompt { text, answers } => {
                    cmd_seq += 1;
                    let id = CommandId::new(format!("cmd-{cmd_seq}"));
                    let anchor = rec.prompt(id, text, answers, &mut cmd_seq)?;
                    if let Some(anchor) = anchor {
                        turn_end_anchors.push(anchor);
                    }
                }
                Step::RewindAfterFirstTurn => {
                    let target = turn_end_anchors
                        .first()
                        .cloned()
                        .ok_or("no first Turn assistant anchor to rewind to")?;
                    cmd_seq += 1;
                    let id = CommandId::new(format!("cmd-{cmd_seq}"));
                    rec.rewind(id, target)?;
                }
                Step::Resume | Step::Fork => {
                    return Err("Resume/Fork must start a process".to_owned());
                }
            }
        }
        rec.finish()?;
    }

    let version = version.ok_or_else(|| format!("{} reported no version", agent.id()))?;
    let model_url = model.gemini_url().to_owned();
    model.finish()?;
    let scrubbed = scrub_transcript(&transcript, scratch, &model_url)?;
    Ok((version, scrubbed))
}

/// Scrubs the transcript and replaces Stead's own version in the `initialize` request with
/// `$VERSION` so version bumps do not invalidate recorded ACP transcripts.
pub fn scrub_transcript(
    transcript: &str,
    scratch: &Path,
    model_url: &str,
) -> Result<String, String> {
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
    Ok(replace_init_version(&scrubbed))
}

pub(crate) fn replace_init_version(transcript: &str) -> String {
    let needle = concat!("\"version\":\"", env!("CARGO_PKG_VERSION"), "\"");
    transcript
        .lines()
        .map(|line| {
            if line.starts_with("{\"stdin\":") && line.contains("\"method\":\"initialize\"") {
                line.replace(needle, "\"version\":\"$VERSION\"")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + if transcript.ends_with('\n') { "\n" } else { "" }
}

struct Recording<'a> {
    adapter: AcpAdapter,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<std::io::Result<String>>,
    transcript: &'a mut String,
}

impl<'a> Recording<'a> {
    fn start(
        adapter: AcpAdapter,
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

    fn drain(&mut self) -> Result<Vec<stead_harness::event::Event>, String> {
        let mut events = Vec::new();
        for output in self.adapter.drain_outputs() {
            match output {
                AdapterOutput::Event { event } => events.push(event),
                AdapterOutput::WriteBytes(write) => {
                    let text = std::str::from_utf8(&write.bytes).map_err(|err| err.to_string())?;
                    for line in text.lines() {
                        record::push(self.transcript, "stdin", line);
                    }
                    let stdin = self.stdin.as_mut().ok_or("agent stdin closed")?;
                    stdin
                        .write_all(&write.bytes)
                        .and_then(|()| stdin.flush())
                        .map_err(|err| format!("writing to agent: {err}"))?;
                }
                other => return Err(format!("unexpected adapter output {other:?}")),
            }
        }
        Ok(events)
    }

    fn read(&mut self) -> Result<Option<Vec<stead_harness::event::Event>>, String> {
        let line = match self.stdout.recv_timeout(record::SILENCE_LIMIT) {
            Ok(line) => line.map_err(|err| format!("reading from agent: {err}"))?,
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!("agent was silent for {:?}", record::SILENCE_LIMIT));
            }
        };
        record::push(self.transcript, "stdout", &line);
        self.adapter
            .feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        self.drain().map(Some)
    }

    fn wait_ready(&mut self) -> Result<(NativeSessionId, Option<String>), String> {
        loop {
            let events = self.read()?.ok_or("agent exited before session start")?;
            for event in events {
                if let EventKind::SessionStarted {
                    session_id,
                    harness_version,
                    ..
                } = event.kind
                {
                    return Ok((session_id, harness_version));
                }
            }
        }
    }

    fn send(&mut self, command: Command) -> Result<Vec<stead_harness::event::Event>, String> {
        let json = serde_json::to_string(&command).map_err(|err| err.to_string())?;
        record::push(self.transcript, "command", &json);
        self.adapter.handle_command(command);
        self.drain()
    }

    fn prompt(
        &mut self,
        id: CommandId,
        text: &str,
        answers: &[(ApprovalOptionKind, Option<&str>)],
        cmd_seq: &mut usize,
    ) -> Result<Option<stead_harness::event::Anchor>, String> {
        let mut events = self.send(Command::prompt(id, vec![ContentBlock::text(text)]))?;
        let mut answers = answers.iter();
        let mut assistant_anchor = None;
        loop {
            for event in events {
                match event.kind {
                    EventKind::AssistantMessageFinished { .. } => {
                        assistant_anchor = event.anchor.or(assistant_anchor);
                    }
                    EventKind::ApprovalRequested {
                        request_id,
                        options,
                        ..
                    } => {
                        let (want_kind, message) = answers
                            .next()
                            .ok_or("agent asked for approval more times than scripted")?;
                        let option_id = options
                            .iter()
                            .find(|opt| opt.kind == *want_kind)
                            .map(|opt| opt.id.clone())
                            .ok_or_else(|| {
                                format!("no option of kind {want_kind:?} in {options:?}")
                            })?;
                        *cmd_seq += 1;
                        let body = CommandBody::AnswerApproval {
                            request_id: RequestId::new(request_id.as_str()),
                            option_id: OptionId::new(option_id.as_str()),
                            message: message.map(str::to_owned),
                        };
                        self.send(Command::new(CommandId::new(format!("cmd-{cmd_seq}")), body))?;
                    }
                    EventKind::TurnFinished {
                        outcome: TurnOutcome::Completed,
                    } => return Ok(assistant_anchor),
                    EventKind::TurnFinished { outcome } => {
                        return Err(format!("Turn ended {outcome:?}"));
                    }
                    _ => {}
                }
            }
            events = self.read()?.ok_or("agent exited mid-Turn")?;
        }
    }

    fn rewind(
        &mut self,
        id: CommandId,
        target: stead_harness::event::Anchor,
    ) -> Result<(), String> {
        let start = self.transcript.len();
        let mut events = self.send(Command::new(id, CommandBody::RewindTo { anchor: target }))?;
        let rewind_id = self.transcript[start..]
            .lines()
            .rev()
            .find(|line| {
                line.starts_with("{\"stdin\":") && line.contains(r#""method":"session/rewind""#)
            })
            .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .and_then(|value| value["stdin"].get("id").cloned());
        loop {
            for event in events {
                if matches!(event.kind, EventKind::Notice { .. }) {
                    return Err(format!("rewind notice: {:?}", event.kind));
                }
            }
            let Some(ref expected_id) = rewind_id else {
                return Err("session/rewind was not written to agent stdin".to_owned());
            };
            let settled = self.transcript[start..]
                .lines()
                .rev()
                .filter(|line| line.starts_with("{\"stdout\":"))
                .find_map(|line| {
                    let value = serde_json::from_str::<serde_json::Value>(line).ok()?;
                    let msg = &value["stdout"];
                    if msg.get("method").is_none() && msg.get("id") == Some(expected_id) {
                        return Some(msg.get("error").filter(|error| !error.is_null()).cloned());
                    }
                    None
                });
            if let Some(error) = settled {
                return match error {
                    Some(err) => Err(format!("session/rewind error: {err}")),
                    None => Ok(()),
                };
            }
            events = self.read()?.ok_or("agent exited during rewind")?;
        }
    }

    fn finish(mut self) -> Result<(), String> {
        self.stdin = None;
        while self.read()?.is_some() {}
        record::push(self.transcript, "eof", "true");
        self.adapter.finish_output(OutputStream::Stdout);
        self.drain()?;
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{replace_init_version, scrub_transcript};

    #[test]
    fn replace_init_version_only_rewrites_initialize_request() {
        let ver = env!("CARGO_PKG_VERSION");
        let input = format!(
            concat!(
                r#"{{"stdin":{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"clientInfo":{{"name":"stead","version":"{v}"}}}}}}}}"#,
                "\n",
                r#"{{"stdout":{{"jsonrpc":"2.0","result":{{"agentInfo":{{"name":"pi-acp","version":"{v}"}}}}}}}}"#,
                "\n",
            ),
            v = ver
        );
        let output = replace_init_version(&input);
        assert!(
            output.contains(r#""clientInfo":{"name":"stead","version":"$VERSION"}"#),
            "{output}"
        );
        assert!(
            output.contains(&format!(
                r#""agentInfo":{{"name":"pi-acp","version":"{ver}"}}"#
            )),
            "{output}"
        );
    }

    #[test]
    fn replace_init_version_rewrites_every_version_in_the_initialize_request() {
        let ver = env!("CARGO_PKG_VERSION");
        let input = format!(
            r#"{{"stdin":{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"info":{{"name":"stead","version":"{ver}"}},"clientInfo":{{"name":"stead","version":"{ver}"}}}}}}}}"#
        );
        assert_eq!(
            replace_init_version(&input),
            r#"{"stdin":{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"info":{"name":"stead","version":"$VERSION"},"clientInfo":{"name":"stead","version":"$VERSION"}}}}"#
        );
    }

    #[test]
    fn scrub_transcript_redacts_scratch_url_and_init_version() {
        let ver = env!("CARGO_PKG_VERSION");
        let raw = format!(
            concat!(
                r#"{{"stdin":{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"info":{{"name":"stead","version":"{v}"}}}}}}}}"#,
                "\n",
                r#"{{"stdout":{{"cwd":"/tmp/rec-1/work","url":"http://127.0.0.1:4321"}}}}"#,
                "\n",
            ),
            v = ver
        );
        let out = scrub_transcript(&raw, Path::new("/tmp/rec-1"), "http://127.0.0.1:4321").unwrap();
        assert!(out.contains(r#""version":"$VERSION""#), "{out}");
        assert!(out.contains(r#""cwd":"/work""#), "{out}");
        assert!(out.contains(r#""url":"http://127.0.0.1:18156""#), "{out}");
    }

    #[test]
    fn rewind_waits_for_session_rewind_response_and_fails_on_rpc_error() {
        use std::process::{Command as Process, Stdio};

        use stead_harness::acp::AcpAdapter;
        use stead_harness::command::CommandId;
        use stead_harness::launch::HeadlessSession;

        use super::Recording;

        let make_script = |rewind_reply: &str| {
            format!(
                concat!(
                    r#"read -r _init"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"protocolVersion":2,"info":{{"name":"agent","version":"1.0.0"}},"capabilities":{{"session":{{"fork":{{}}}}}}}}}}'"#,
                    "\n",
                    r#"read -r _new"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"sessionId":"s1"}}}}'"#,
                    "\n",
                    r#"read -r _prompt1"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{{"sessionUpdate":"user_message","messageId":"u1","content":[{{"type":"text","text":"one"}}]}}}}}}'"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"messageId":"u1"}}}}'"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{{"sessionUpdate":"state_update","state":"running","background":[]}}}}}}'"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{{"sessionUpdate":"agent_message_chunk","messageId":"a1","content":{{"type":"text","text":"r1"}}}}}}}}'"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{{"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn","background":[]}}}}}}'"#,
                    "\n",
                    r#"read -r _prompt2"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{{"sessionUpdate":"user_message","messageId":"u2","content":[{{"type":"text","text":"two"}}]}}}}}}'"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{{"sessionUpdate":"cursor_update","cursorId":"before:u2","capabilities":{{"rewind":{{}}}},"anchor":{{"type":"user_message","messageId":"u2","position":"before"}}}}}}}}'"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"messageId":"u2"}}}}'"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{{"sessionUpdate":"state_update","state":"running","background":[]}}}}}}'"#,
                    "\n",
                    r#"printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s1","update":{{"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn","background":[]}}}}}}'"#,
                    "\n",
                    r#"read -r _rewind"#,
                    "\n",
                    "{rewind_reply}\n",
                ),
                rewind_reply = rewind_reply
            )
        };

        let run_case = |rewind_reply: &str| {
            let mut transcript = String::new();
            let adapter =
                AcpAdapter::new("/work", HeadlessSession::New { session_id: None }).unwrap();
            let mut proc = Process::new("sh");
            proc.args(["-c", &make_script(rewind_reply)])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut rec = Recording::start(adapter, proc, &mut transcript).unwrap();
            rec.wait_ready().unwrap();
            let mut seq = 1usize;
            let anchor = rec
                .prompt(CommandId::new("cmd-1"), "one", &[], &mut seq)
                .unwrap()
                .unwrap();
            let _ = rec
                .prompt(CommandId::new("cmd-2"), "two", &[], &mut seq)
                .unwrap();
            let res = rec.rewind(CommandId::new("cmd-3"), anchor);
            let after_rewind = rec.transcript.clone();
            let _ = rec.finish();
            (res, after_rewind)
        };

        let (ok, after_rewind) = run_case(
            r#"printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"session_rewound","cursorId":"before:u2"}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{}}'"#,
        );
        assert!(ok.is_ok(), "{ok:?}\n{after_rewind}");
        assert!(
            after_rewind.contains(r#""session_rewound""#),
            "{after_rewind}"
        );
        assert!(
            after_rewind.contains(r#""id":4,"result":{}"#),
            "{after_rewind}"
        );

        let (null_err_ok, _) =
            run_case(r#"printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{},"error":null}'"#);
        assert!(null_err_ok.is_ok(), "{null_err_ok:?}");

        let (err, _) = run_case(
            r#"printf '%s\n' '{"jsonrpc":"2.0","id":4,"error":{"code":-32000,"message":"nope"}}'"#,
        );
        let err = err.unwrap_err();
        assert!(
            err.contains("nope") || err.contains("rewind"),
            "unexpected err: {err}"
        );
    }
}
