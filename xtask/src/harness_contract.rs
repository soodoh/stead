//! `cargo xtask harness-contract [--harness <name>]`: runs a live Turn on a cheap model against
//! each of the five recorded Harnesses (`claude`, `pi`, `agy`, `pi-acp`, `claude-agent-acp`) and
//! prints a clean pass/fail summary with detected versions and tested-range status.
//!
//! This task spends real API calls with the host machine's logins and is excluded from PR CI.
//! The daily contract-test job runs it to detect upstream drift.

use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde::Serialize;
use stead_harness::acp::AcpAdapter;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::agy::AgyAdapter;
use stead_harness::capabilities::{TestedVersionRange, VersionCheck};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{Event, EventKind, NativeSessionId, TurnOutcome};
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession};
use stead_harness::pi::PiAdapter;
use uuid::Uuid;

use crate::record;
use crate::record_agy;

const TURN_TIMEOUT: Duration = Duration::from_secs(120);
const PROMPT: &str = "Reply with the single word: ok";
const USAGE: &str =
    "usage: cargo xtask harness-contract [--harness <claude|pi|agy|pi-acp|claude-agent-acp>]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContractHarness {
    Claude,
    Pi,
    Agy,
    PiAcp,
    ClaudeAgentAcp,
}

impl ContractHarness {
    pub const ALL: [Self; 5] = [
        Self::Claude,
        Self::Pi,
        Self::Agy,
        Self::PiAcp,
        Self::ClaudeAgentAcp,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Pi => "pi",
            Self::Agy => "agy",
            Self::PiAcp => "pi-acp",
            Self::ClaudeAgentAcp => "claude-agent-acp",
        }
    }

    fn parse(name: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|h| h.id() == name)
            .ok_or_else(|| format!("unknown harness {name:?}\n{USAGE}"))
    }

    fn requires_turn_usage(self) -> bool {
        matches!(
            self,
            Self::Claude | Self::Pi | Self::Agy | Self::ClaudeAgentAcp
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ContractArgs {
    pub harnesses: Vec<ContractHarness>,
}

pub fn parse_args(args: &[&str]) -> Result<ContractArgs, String> {
    let mut selected = None;
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        match arg {
            "--harness" => {
                if selected.is_some() {
                    return Err(format!("duplicate option `--harness`\n{USAGE}"));
                }
                let value = iter
                    .next()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("--harness requires a name\n{USAGE}"))?;
                selected = Some(ContractHarness::parse(value)?);
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option `{flag}`\n{USAGE}"));
            }
            extra => return Err(format!("unexpected argument `{extra}`\n{USAGE}")),
        }
    }
    Ok(ContractArgs {
        harnesses: selected.map_or_else(|| ContractHarness::ALL.to_vec(), |h| vec![h]),
    })
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VersionStatus {
    Tested,
    OutsideRange,
    Untested,
    Unparseable,
    Unknown,
}

impl VersionStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Tested => "tested",
            Self::OutsideRange => "outside_range",
            Self::Untested => "untested",
            Self::Unparseable => "unparseable",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct HarnessResult {
    pub harness: String,
    pub passed: bool,
    pub version: Option<String>,
    pub version_status: VersionStatus,
    pub elapsed_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn version_status(version: Option<&str>, tested: &TestedVersionRange) -> VersionStatus {
    let Some(version) = version else {
        return VersionStatus::Unknown;
    };
    match tested.check_str(version) {
        VersionCheck::Tested => VersionStatus::Tested,
        VersionCheck::OutsideRange => VersionStatus::OutsideRange,
        VersionCheck::Untested => VersionStatus::Untested,
        VersionCheck::Unparseable => VersionStatus::Unparseable,
    }
}

fn verify_turn_events(harness: ContractHarness, events: &[Event]) -> Result<(), String> {
    if !events
        .iter()
        .any(|e| matches!(e.kind, EventKind::SessionStarted { .. }))
    {
        return Err("missing SessionStarted event".to_owned());
    }
    if !events
        .iter()
        .any(|e| matches!(e.kind, EventKind::TurnStarted { .. }))
    {
        return Err("missing TurnStarted event".to_owned());
    }
    let text: String = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    if text.trim().is_empty() {
        return Err("assistant returned no text".to_owned());
    }
    match events.iter().find_map(|e| match &e.kind {
        EventKind::TurnFinished { outcome } => Some(outcome),
        _ => None,
    }) {
        Some(TurnOutcome::Completed) => {}
        Some(other) => return Err(format!("Turn ended {other:?}")),
        None => return Err("missing TurnFinished event".to_owned()),
    }
    if harness.requires_turn_usage()
        && !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnUsage { .. }))
    {
        return Err("missing TurnUsage event".to_owned());
    }
    Ok(())
}

pub fn format_report(results: &[HarnessResult]) -> String {
    let mut out =
        String::from("HARNESS           STATUS  VERSION      RANGE          MS      DETAIL\n");
    for row in results {
        let status = if row.passed { "PASS" } else { "FAIL" };
        let version = row.version.as_deref().unwrap_or("-");
        let detail = row.error.as_deref().unwrap_or("");
        out.push_str(&format!(
            "{:<17} {:<7} {:<12} {:<14} {:<7} {}\n",
            row.harness,
            status,
            version,
            row.version_status.as_str(),
            row.elapsed_ms,
            detail
        ));
    }
    if let Ok(json) = serde_json::to_string(results) {
        out.push_str(&format!("CONTRACT_JSON={json}\n"));
    }
    out
}

pub fn run(args: &[&str]) -> Result<(), String> {
    let parsed = parse_args(args)?;
    let mut results = Vec::new();
    let mut any_failed = false;
    for harness in parsed.harnesses {
        let result = run_one(harness);
        if !result.passed {
            any_failed = true;
        }
        results.push(result);
    }
    print!("{}", format_report(&results));
    if any_failed {
        Err("one or more harness contract checks failed".to_owned())
    } else {
        Ok(())
    }
}

fn run_one(harness: ContractHarness) -> HarnessResult {
    let started = Instant::now();
    let (version, tested, outcome) = match harness {
        ContractHarness::Claude => run_claude(),
        ContractHarness::Pi => run_pi(),
        ContractHarness::Agy => run_agy(),
        ContractHarness::PiAcp => run_acp(ContractHarness::PiAcp),
        ContractHarness::ClaudeAgentAcp => run_acp(ContractHarness::ClaudeAgentAcp),
    };
    let status = version_status(version.as_deref(), &tested);
    let (passed, error) = match outcome {
        Ok(()) => (true, None),
        Err(err) => (false, Some(err)),
    };
    HarnessResult {
        harness: harness.id().to_owned(),
        passed,
        version,
        version_status: status,
        elapsed_ms: started.elapsed().as_millis(),
        error,
    }
}

fn run_claude() -> (Option<String>, TestedVersionRange, Result<(), String>) {
    let session_id = NativeSessionId::new(Uuid::new_v4().to_string());
    let adapter = ClaudeAdapter::new(session_id);
    let tested = adapter.tested_versions();
    let scratch = match record::scratch_dir() {
        Ok(dir) => dir,
        Err(err) => return (None, tested, Err(err)),
    };
    let mut request = HeadlessLaunchRequest::new_session(&scratch);
    request.model =
        Some(std::env::var("STEAD_CONTRACT_CLAUDE_MODEL").unwrap_or_else(|_| "haiku".to_owned()));
    let spec = match adapter.headless_launch_spec(&request) {
        Ok(spec) => spec,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return (None, tested, Err(err.to_string()));
        }
    };
    let mut cmd = Process::new(&spec.binary);
    cmd.args(&spec.args)
        .envs(&spec.env)
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (version, res) = drive_turn(ContractHarness::Claude, adapter, cmd, None);
    let _ = std::fs::remove_dir_all(&scratch);
    (version, tested, res)
}

fn run_pi() -> (Option<String>, TestedVersionRange, Result<(), String>) {
    let adapter = PiAdapter::new(HeadlessSession::New { session_id: None });
    let tested = adapter.tested_versions();
    let scratch = match record::scratch_dir() {
        Ok(dir) => dir,
        Err(err) => return (None, tested, Err(err)),
    };
    let work = scratch.join("work");
    let state = scratch.join("state");
    let _ = std::fs::create_dir_all(&work);
    let mut request = HeadlessLaunchRequest::new_session(&work);
    request.state_dir = Some(state.clone());
    if let Ok(model) = std::env::var("STEAD_CONTRACT_PI_MODEL") {
        request.model = Some(model);
    }
    let spec = match adapter.headless_launch_spec(&request) {
        Ok(spec) => spec,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return (None, tested, Err(err.to_string()));
        }
    };
    for file in &spec.state_files {
        let path = state.join(&file.relative_path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(err) = std::fs::write(&path, file.contents.as_bytes()) {
            let _ = std::fs::remove_dir_all(&scratch);
            return (None, tested, Err(err.to_string()));
        }
    }
    let mut cmd = Process::new(&spec.binary);
    cmd.args(&spec.args)
        .envs(&spec.env)
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (version, res) = drive_turn(ContractHarness::Pi, adapter, cmd, None);
    let _ = std::fs::remove_dir_all(&scratch);
    (version, tested, res)
}

fn run_agy() -> (Option<String>, TestedVersionRange, Result<(), String>) {
    let scratch = match record::scratch_dir() {
        Ok(dir) => dir,
        Err(err) => return (None, TestedVersionRange::Untested, Err(err)),
    };
    let work = scratch.join("work");
    let _ = std::fs::create_dir_all(&work);
    let adapter = match AgyAdapter::new(&work, HeadlessSession::New { session_id: None }) {
        Ok(adapter) => adapter,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return (None, TestedVersionRange::Untested, Err(err.to_string()));
        }
    };
    let tested = adapter.tested_versions();
    let agy_path = match record_agy::resolve_agy_bin(None) {
        Ok(path) => path,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return (None, tested, Err(err));
        }
    };
    let copied = match record_agy::copy_agy_bin(&agy_path, &scratch) {
        Ok(path) => path,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return (None, tested, Err(err));
        }
    };
    let tmp = scratch.join("tmp");
    let _ = std::fs::create_dir_all(&tmp);
    let mut cmd = Process::new(&copied);
    // Keep HOME inherited for live auth, and put scratch in TMPDIR so kill_marked_processes
    // matches daemon descendants spawned in separate sessions.
    cmd.args(["acp", "--process-per-session"])
        .env("TMPDIR", &tmp)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let model = std::env::var("STEAD_CONTRACT_AGY_MODEL").ok();
    let (version, res) = drive_turn(ContractHarness::Agy, adapter, cmd, model.as_deref());
    record_agy::kill_marked_processes(&scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    (version, tested, res)
}

fn run_acp(harness: ContractHarness) -> (Option<String>, TestedVersionRange, Result<(), String>) {
    let scratch = match record::scratch_dir() {
        Ok(dir) => dir,
        Err(err) => return (None, TestedVersionRange::Untested, Err(err)),
    };
    let adapter = match AcpAdapter::new(&scratch, HeadlessSession::New { session_id: None }) {
        Ok(adapter) => adapter,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return (None, TestedVersionRange::Untested, Err(err.to_string()));
        }
    };
    let tested = adapter.tested_versions();
    let mut cmd = Process::new(harness.id());
    cmd.current_dir(&scratch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let model = match harness {
        ContractHarness::ClaudeAgentAcp => Some(
            std::env::var("STEAD_CONTRACT_CLAUDE_ACP_MODEL").unwrap_or_else(|_| "haiku".to_owned()),
        ),
        _ => std::env::var("STEAD_CONTRACT_PI_ACP_MODEL").ok(),
    };
    let (version, res) = drive_turn(harness, adapter, cmd, model.as_deref());
    let _ = std::fs::remove_dir_all(&scratch);
    (version, tested, res)
}

fn drive_turn<A: Adapter>(
    harness: ContractHarness,
    mut adapter: A,
    mut command: Process,
    model: Option<&str>,
) -> (Option<String>, Result<(), String>) {
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return (
                None,
                Err(format!("{}: {err}", command.get_program().display())),
            );
        }
    };
    let mut stdin: Option<ChildStdin> = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut events = Vec::new();
    let mut version = None;
    let outcome = (|| -> Result<(), String> {
        let flush =
            |adapter: &mut A, stdin: &mut Option<ChildStdin>| -> Result<Vec<Event>, String> {
                let mut batch = Vec::new();
                for output in adapter.drain_outputs() {
                    match output {
                        AdapterOutput::Event { event } => batch.push(event),
                        AdapterOutput::WriteBytes(write) => {
                            if let Some(stdin) = stdin.as_mut() {
                                stdin
                                    .write_all(&write.bytes)
                                    .and_then(|()| stdin.flush())
                                    .map_err(|err| format!("writing to {}: {err}", harness.id()))?;
                            }
                        }
                        _ => {}
                    }
                }
                Ok(batch)
            };
        let deadline = Instant::now() + TURN_TIMEOUT;
        let read_next = |rx: &Receiver<std::io::Result<String>>| -> Result<String, String> {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| format!("timed out after {TURN_TIMEOUT:?}"))?;
            match rx.recv_timeout(remaining) {
                Ok(Ok(line)) => Ok(line),
                Ok(Err(err)) => Err(format!("reading stdout: {err}")),
                Err(RecvTimeoutError::Disconnected) => Err("process exited early".to_owned()),
                Err(RecvTimeoutError::Timeout) => Err(format!("timed out after {TURN_TIMEOUT:?}")),
            }
        };

        events.extend(flush(&mut adapter, &mut stdin)?);
        while !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::SessionStarted { .. }))
        {
            let line = read_next(&rx)?;
            adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
            events.extend(flush(&mut adapter, &mut stdin)?);
        }
        version = events.iter().find_map(|e| match &e.kind {
            EventKind::SessionStarted {
                harness_version, ..
            } => harness_version.clone(),
            _ => None,
        });
        if let Some(model) = model {
            adapter.handle_command(Command::new(
                CommandId::new("contract-model"),
                CommandBody::SetModel {
                    model: model.to_owned(),
                },
            ));
            events.extend(flush(&mut adapter, &mut stdin)?);
        }
        adapter.handle_command(Command::prompt(
            CommandId::new("contract-1"),
            vec![ContentBlock::text(PROMPT)],
        ));
        events.extend(flush(&mut adapter, &mut stdin)?);
        while !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnFinished { .. }))
        {
            let line = read_next(&rx)?;
            adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
            events.extend(flush(&mut adapter, &mut stdin)?);
        }
        verify_turn_events(harness, &events)
    })();

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    (version, outcome)
}

#[cfg(test)]
mod tests {
    use stead_harness::capabilities::{Capabilities, HarnessVersion, TestedVersionRange};
    use stead_harness::event::{Event, EventKind, NativeSessionId, TurnCause, TurnOutcome};

    use super::{
        ContractArgs, ContractHarness, HarnessResult, USAGE, VersionStatus, format_report,
        parse_args, verify_turn_events, version_status,
    };

    #[test]
    fn parse_args_supports_all_or_one_harness() {
        assert_eq!(
            parse_args(&[]),
            Ok(ContractArgs {
                harnesses: ContractHarness::ALL.to_vec(),
            })
        );
        assert_eq!(
            parse_args(&["--harness", "pi-acp"]),
            Ok(ContractArgs {
                harnesses: vec![ContractHarness::PiAcp],
            })
        );
        for bad in [
            &["--harness"][..],
            &["--harness", ""][..],
            &["--harness", "codex"][..],
            &["--harness", "pi", "--harness", "agy"][..],
            &["--bogus"][..],
            &["pi"][..],
        ] {
            let err = parse_args(bad).unwrap_err();
            assert!(err.contains(USAGE), "{bad:?}: {err}");
        }
    }

    #[test]
    fn version_status_classifies_tested_outside_untested_and_unknown() {
        let range = TestedVersionRange::bounded(
            HarnessVersion::new(1, 5, 31),
            HarnessVersion::new(1, 6, 4),
        )
        .unwrap();
        assert_eq!(version_status(Some("1.6.4"), &range), VersionStatus::Tested);
        assert_eq!(
            version_status(Some("1.7.0"), &range),
            VersionStatus::OutsideRange
        );
        assert_eq!(
            version_status(Some("nightly"), &range),
            VersionStatus::Unparseable
        );
        assert_eq!(version_status(None, &range), VersionStatus::Unknown);
        assert_eq!(
            version_status(Some("0.0.36"), &TestedVersionRange::Untested),
            VersionStatus::Untested
        );
    }

    fn completed_turn(with_usage: bool) -> Vec<Event> {
        let mut events = vec![
            Event::new(EventKind::SessionStarted {
                session_id: NativeSessionId::new("s1"),
                harness_version: Some("1.0.0".to_owned()),
                capabilities: Capabilities::empty(),
            }),
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message,
            }),
            Event::new(EventKind::AssistantTextDelta {
                message_id: stead_harness::event::MessageId::new("m1"),
                delta: "ok".to_owned(),
            }),
        ];
        if with_usage {
            events.push(Event::new(EventKind::TurnUsage {
                input_tokens: 10,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: 1,
                model: "small".to_owned(),
                cost: None,
                speed: None,
            }));
        }
        events.push(Event::new(EventKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        }));
        events
    }

    #[test]
    fn verify_turn_events_requires_usage_only_where_expected() {
        assert!(verify_turn_events(ContractHarness::Claude, &completed_turn(true)).is_ok());
        assert!(
            verify_turn_events(ContractHarness::Claude, &completed_turn(false))
                .unwrap_err()
                .contains("TurnUsage")
        );
        assert!(
            verify_turn_events(ContractHarness::Agy, &completed_turn(false))
                .unwrap_err()
                .contains("TurnUsage")
        );
        assert!(verify_turn_events(ContractHarness::PiAcp, &completed_turn(false)).is_ok());
    }

    #[test]
    fn format_report_includes_table_and_json_summary() {
        let report = format_report(&[HarnessResult {
            harness: "pi-acp".to_owned(),
            passed: true,
            version: Some("0.0.36".to_owned()),
            version_status: VersionStatus::Untested,
            elapsed_ms: 420,
            error: None,
        }]);
        assert!(report.contains("PASS"), "{report}");
        assert!(report.contains("pi-acp"), "{report}");
        assert!(report.contains("CONTRACT_JSON="), "{report}");
        assert!(report.contains(r#""version":"0.0.36""#), "{report}");
        assert!(
            report.contains(r#""version_status":"untested""#),
            "{report}"
        );
    }
}
