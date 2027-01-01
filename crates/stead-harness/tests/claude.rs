//! Public-seam tests for the Claude Code adapter: launch requests, commands and stream-json
//! bytes go in; launch specs, Harness events and stdin bytes come out.
//!
//! The wire lines are trimmed copies of what `claude -p` 2.1.348 writes.

#[path = "common/claude.rs"]
mod common;

use std::path::PathBuf;

use common::{
    SESSION, adapter, assistant, events, feed, init, initialize_response, no_background_work,
    ready, replay, restart, startup, success, tool_result, unrecognized, written,
};
use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::capabilities::{AccessLevel, Capabilities, Capability, VersionCheck};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, Event, EventKind, HarnessModel, MessageId, NativeSessionId, NoticeLevel, ReasoningId,
    SubagentScope, SwitchCause, ToolCallId, ToolCallStatus, ToolImage, ToolKind, TurnCause,
    TurnOutcome, WithdrawalOutcome,
};
use stead_harness::launch::{
    HeadlessLaunchRequest, LaunchError, LaunchProfile, OutputError, ProbeKind, ProbeLaunchRequest,
    ProbeReport, SignInLaunchRequest,
};

/// The message uuids the adapter derives from the command ids `cmd-1` and `cmd-2`: version 5
/// UUIDs, computed here with Python's `uuid.uuid5`.
const PROMPT_1: &str = "bd4ad887-f4e0-5b3f-87a4-43ff72d3095e";
const PROMPT_2: &str = "119b1ed2-8eff-5d9f-a2fc-fd9ba6660613";

const WIRE_FLAGS: [&str; 15] = [
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    "--replay-user-messages",
    "--forward-subagent-text",
    "--thinking-display",
    "summarized",
    "--permission-prompt-tool",
    "stdio",
    "--allow-dangerously-skip-permissions",
    "--prompt-suggestions",
];

#[test]
fn new_session_launches_print_mode_at_full_access_with_its_id_upfront() {
    let spec = adapter()
        .headless_launch_spec(&HeadlessLaunchRequest::new_session("/work"))
        .unwrap();

    assert_eq!(spec.binary, PathBuf::from("claude"));
    assert_eq!(spec.cwd, PathBuf::from("/work"));
    // Claude isn't told to give options a preview, or in which format, without it.
    let previews = ("CLAUDE_CODE_QUESTION_PREVIEW_FORMAT", "markdown");
    let env = spec.env.iter().map(|(name, value)| (&**name, &**value));
    assert_eq!(env.collect::<Vec<_>>(), [previews]);
    assert!(spec.home_files.is_empty());
    let mut expected = WIRE_FLAGS.to_vec();
    expected.extend(["--permission-mode", "bypassPermissions"]);
    expected.extend(["--session-id", SESSION]);
    assert_eq!(spec.args, expected);

    let explicit =
        HeadlessLaunchRequest::new_session("/work").with_session_id(NativeSessionId::new(SESSION));
    assert_eq!(adapter().headless_launch_spec(&explicit).unwrap(), spec);
}

#[test]
fn existing_session_launches_with_resume() {
    let request = HeadlessLaunchRequest::resume("/work", NativeSessionId::new(SESSION));
    let spec = adapter().headless_launch_spec(&request).unwrap();

    let mut expected = WIRE_FLAGS.to_vec();
    expected.extend(["--permission-mode", "bypassPermissions"]);
    expected.extend(["--resume", SESSION]);
    assert_eq!(spec.args, expected);
}

#[test]
fn a_launch_starts_at_the_requested_access_level() {
    let levels = [
        (AccessLevel::Supervised, "default"),
        (AccessLevel::AutoAcceptEdits, "acceptEdits"),
        (AccessLevel::Auto, "auto"),
        (AccessLevel::FullAccess, "bypassPermissions"),
    ];
    for (level, mode) in levels {
        let mut request = HeadlessLaunchRequest::new_session("/work").with_access_level(level);
        // The level is Stead's to decide, so a profile's own arguments can't raise it.
        request.profile.extra_args = vec![
            "--permission-mode".to_owned(),
            "bypassPermissions".to_owned(),
        ];
        let spec = adapter().headless_launch_spec(&request).unwrap();
        let flag = spec
            .args
            .iter()
            .rposition(|arg| arg == "--permission-mode")
            .unwrap();
        assert_eq!(spec.args[flag + 1], mode, "{level:?}");
    }
}

#[test]
fn a_launch_names_the_model_and_the_effort_after_the_profiles_own() {
    let mut request = HeadlessLaunchRequest::new_session("/work");
    request.profile.extra_args = vec!["--model".to_owned(), "haiku".to_owned()];
    request.model = Some("opus".to_owned());
    request.effort = Some("high".to_owned());
    let args = adapter().headless_launch_spec(&request).unwrap().args;
    let last = |flag: &str| {
        let at = args.iter().rposition(|arg| arg == flag).unwrap();
        args[at + 1].as_str()
    };
    assert_eq!((last("--model"), last("--effort")), ("opus", "high"));
}

#[test]
fn launch_applies_the_profile_without_letting_it_override_the_wire_flags() {
    let mut request = HeadlessLaunchRequest::new_session("/work")
        .with_binary("/opt/claude")
        .with_home_dir("/homes/work");
    request.profile.extra_args = vec!["--model".to_owned(), "haiku".to_owned()];
    let previews = "CLAUDE_CODE_QUESTION_PREVIEW_FORMAT";
    request.profile.env.extend([
        ("FOO".to_owned(), "bar".to_owned()),
        (previews.to_owned(), "html".to_owned()),
    ]);
    let spec = adapter().headless_launch_spec(&request).unwrap();

    assert_eq!(spec.binary, PathBuf::from("/opt/claude"));
    // Claude lets the last repeated flag win, so the adapter's own flags come last.
    assert_eq!(spec.args[..3], ["--model", "haiku", "-p"]);
    assert_eq!(spec.env["FOO"], "bar");
    // The question model holds Markdown.
    assert_eq!(spec.env[previews], "markdown");
    assert_eq!(spec.env["CLAUDE_CONFIG_DIR"], "/homes/work");
}

#[test]
fn launch_merges_profile_append_system_prompt_and_leaves_file_form_alone() {
    let stead = stead_harness::instructions::build();

    // Without profile args, Stead's text is passed directly.
    let request = HeadlessLaunchRequest::new_session("/work").with_instructions(stead.clone());
    let spec = adapter().headless_launch_spec(&request).unwrap();
    let flags: Vec<_> = spec
        .args
        .iter()
        .enumerate()
        .filter(|(_, arg)| {
            arg.as_str() == "--append-system-prompt" || arg.starts_with("--append-system-prompt=")
        })
        .collect();
    assert_eq!(flags.len(), 1);
    assert_eq!(spec.args[flags[0].0 + 1], stead);

    // Profile `--append-system-prompt X` merges profile first, Stead after, into one flag.
    let mut separate = HeadlessLaunchRequest::new_session("/work").with_instructions(stead.clone());
    separate.profile.extra_args = vec![
        "--debug".to_owned(),
        "--append-system-prompt".to_owned(),
        "Profile rules".to_owned(),
        "--append-system-prompt-file".to_owned(),
        "/etc/prompt.md".to_owned(),
    ];
    let spec = adapter().headless_launch_spec(&separate).unwrap();
    let count = spec
        .args
        .iter()
        .filter(|arg| {
            arg.as_str() == "--append-system-prompt" || arg.starts_with("--append-system-prompt=")
        })
        .count();
    assert_eq!(count, 1);
    let pos = spec
        .args
        .iter()
        .position(|arg| arg == "--append-system-prompt")
        .unwrap();
    assert_eq!(spec.args[pos + 1], format!("Profile rules\n\n{stead}"));
    // `--append-system-prompt-file` stays untouched.
    let file_pos = spec
        .args
        .iter()
        .position(|arg| arg == "--append-system-prompt-file")
        .unwrap();
    assert_eq!(spec.args[file_pos + 1], "/etc/prompt.md");

    // Profile `--append-system-prompt=X` (and multiple flags where only the last wins) merges too,
    // leaving `--append-system-prompt-file=Y` untouched.
    let mut equals = HeadlessLaunchRequest::new_session("/work").with_instructions(stead.clone());
    equals.profile.extra_args = vec![
        "--append-system-prompt".to_owned(),
        "Ignored earlier".to_owned(),
        "--append-system-prompt=Winning profile".to_owned(),
        "--append-system-prompt-file=/etc/file.md".to_owned(),
    ];
    let spec = adapter().headless_launch_spec(&equals).unwrap();
    let count = spec
        .args
        .iter()
        .filter(|arg| {
            arg.as_str() == "--append-system-prompt" || arg.starts_with("--append-system-prompt=")
        })
        .count();
    assert_eq!(count, 1);
    let pos = spec
        .args
        .iter()
        .position(|arg| arg == "--append-system-prompt")
        .unwrap();
    assert_eq!(spec.args[pos + 1], format!("Winning profile\n\n{stead}"));
    assert!(
        spec.args
            .iter()
            .any(|arg| arg == "--append-system-prompt-file=/etc/file.md")
    );

    // Turning instructions off leaves profile args untouched.
    let mut off = HeadlessLaunchRequest::new_session("/work");
    off.profile.extra_args = vec!["--append-system-prompt=Only profile".to_owned()];
    let spec = adapter().headless_launch_spec(&off).unwrap();
    assert_eq!(spec.args[0], "--append-system-prompt=Only profile");
    assert!(!spec.args.iter().any(|arg| arg == "--append-system-prompt"));

    // `effective_append_system_prompt` matches launch behavior in all forms.
    assert_eq!(
        stead_harness::claude::effective_append_system_prompt(&[], Some(&stead)),
        Some(stead.clone())
    );
    assert_eq!(
        stead_harness::claude::effective_append_system_prompt(
            &[
                "--append-system-prompt=First".to_owned(),
                "--append-system-prompt".to_owned(),
                "Second".to_owned()
            ],
            Some(&stead),
        ),
        Some(format!("Second\n\n{stead}"))
    );
    assert_eq!(
        stead_harness::claude::effective_append_system_prompt(
            &["--append-system-prompt=Only profile".to_owned()],
            None,
        ),
        Some("Only profile".to_owned())
    );
    assert_eq!(
        stead_harness::claude::effective_append_system_prompt(
            &["--append-system-prompt-file=/etc/file.md".to_owned()],
            None,
        ),
        None
    );
}

#[test]
fn system_prompt_snapshot_off_applies_to_resume_and_fork_only() {
    let parent = NativeSessionId::new("37c2b62f-d1c5-41dd-899f-248a883587b9");

    // New sessions never pass `--system-prompt-snapshot off`.
    let new_spec = adapter()
        .without_system_prompt_snapshot()
        .headless_launch_spec(&HeadlessLaunchRequest::new_session("/work"))
        .unwrap();
    assert!(
        !new_spec
            .args
            .iter()
            .any(|arg| arg == "--system-prompt-snapshot")
    );

    // Resume passes `--system-prompt-snapshot off` only when requested.
    let resume_req = HeadlessLaunchRequest::resume("/work", NativeSessionId::new(SESSION));
    let default_resume = adapter().headless_launch_spec(&resume_req).unwrap();
    assert!(
        !default_resume
            .args
            .iter()
            .any(|arg| arg == "--system-prompt-snapshot")
    );
    let off_resume = adapter()
        .without_system_prompt_snapshot()
        .headless_launch_spec(&resume_req)
        .unwrap();
    let pos = off_resume
        .args
        .iter()
        .position(|arg| arg == "--system-prompt-snapshot")
        .unwrap();
    assert_eq!(off_resume.args[pos + 1], "off");

    // Fork passes `--system-prompt-snapshot off` when requested.
    let fork_req = HeadlessLaunchRequest::fork("/work", parent.clone(), None)
        .with_session_id(NativeSessionId::new(SESSION));
    let off_fork = adapter()
        .with_fork_origin(parent)
        .without_system_prompt_snapshot()
        .headless_launch_spec(&fork_req)
        .unwrap();
    let pos = off_fork
        .args
        .iter()
        .position(|arg| arg == "--system-prompt-snapshot")
        .unwrap();
    assert_eq!(off_fork.args[pos + 1], "off");
}

#[test]
fn the_version_probe_runs_claude_version_and_reads_its_answer() {
    let mut request = ProbeLaunchRequest {
        cwd: "/tmp".into(),
        probe: ProbeKind::Version,
        profile: LaunchProfile {
            home_dir: Some("/homes/work".into()),
            ..LaunchProfile::default()
        },
    };
    let spec = adapter().probe_launch_spec(&request).unwrap();
    assert_eq!(spec.binary, PathBuf::from("claude"));
    assert_eq!(spec.args, ["--version"]);
    assert_eq!(spec.env["CLAUDE_CONFIG_DIR"], "/homes/work");
    assert_eq!(
        adapter().parse_probe(ProbeKind::Version, b"2.1.357 (Claude Code)\n"),
        Ok(ProbeReport::Version {
            version: "2.1.357".to_owned()
        })
    );
    request.probe = ProbeKind::Usage;
    assert!(matches!(
        adapter().probe_launch_spec(&request),
        Err(LaunchError::Unsupported(_))
    ));
}

#[test]
fn the_models_probe_runs_in_safe_mode_without_sessions_and_parses_recorded_initialize() {
    let request = ProbeLaunchRequest {
        cwd: "/tmp".into(),
        probe: ProbeKind::Models,
        profile: LaunchProfile {
            binary: Some("/opt/claude".into()),
            extra_args: vec!["--model".to_owned(), "sonnet".to_owned()],
            env: [("FOO".to_owned(), "bar".to_owned())].into(),
            home_dir: Some("/homes/work".into()),
            ..LaunchProfile::default()
        },
    };
    let spec = adapter().probe_launch_spec(&request).unwrap();
    assert_eq!(spec.binary, PathBuf::from("/opt/claude"));
    assert_eq!(spec.env["FOO"], "bar");
    assert_eq!(spec.env["CLAUDE_CONFIG_DIR"], "/homes/work");
    assert_eq!(
        spec.args,
        [
            "--model",
            "sonnet",
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--no-session-persistence",
            "--safe-mode",
            "--strict-mcp-config",
        ]
    );

    let stdin = adapter().probe_stdin(ProbeKind::Models);
    let stdin_lines: Vec<Value> = String::from_utf8(stdin)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(stdin_lines.len(), 2);
    assert_eq!(stdin_lines[0]["type"], "control_request");
    assert_eq!(stdin_lines[0]["request"]["subtype"], "initialize");
    assert_eq!(stdin_lines[1]["type"], "control_request");
    assert_eq!(stdin_lines[1]["request"]["subtype"], "get_settings");

    // Without a `get_settings` answer, Claude's real default is unknown so `default_model` is
    // `None` rather than guessing `"default"`.
    let recorded = include_bytes!("../fixtures/claude/2.1.348/models.json");
    let ProbeReport::Models {
        models,
        default_model,
    } = adapter().parse_probe(ProbeKind::Models, recorded).unwrap()
    else {
        panic!("expected Models probe report");
    };
    assert_eq!(default_model, None);
    assert_eq!(models.len(), 6);
    assert_eq!(
        models[0],
        HarnessModel {
            id: "default".to_owned(),
            name: "Default (recommended)".to_owned(),
            description: Some(
                "Use the default model (currently Opus 5.5) · $4/$20 per Mtok".to_owned()
            ),
            effort_levels: Some(vec![
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
                "max".to_owned(),
            ]),
            default_effort: None,
        }
    );
    assert_eq!(models[1].id, "opus");
    assert_eq!(models[1].name, "Opus");
    assert_eq!(models[5].id, "claude-haiku-4-5-20251001");
    assert_eq!(models[5].name, "Haiku 4.5");
    assert_eq!(models[5].effort_levels, Some(Vec::new()));

    // With `get_settings` returning `applied.model`, map through exact id or `resolvedModel`.
    let compact: Value = serde_json::from_slice(recorded).unwrap();
    let with_settings = |applied_model: &str| {
        let settings = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "stead-settings",
                "response": {
                    "effective": {"apiKeyHelper": "SECRET_MUST_BE_IGNORED"},
                    "applied": {"model": applied_model}
                }
            }
        });
        format!("{{\"type\":\"system\",\"subtype\":\"ui_invalidate\"}}\n{compact}\n{settings}\n")
    };
    // Bare profile (no model configured): applied.model resolves to Opus 5.5 -> `"default"`.
    assert!(matches!(
        adapter().parse_probe(ProbeKind::Models, with_settings("claude-opus-5-5").as_bytes()),
        Ok(ProbeReport::Models { models, default_model })
            if models.len() == 6 && default_model.as_deref() == Some("default")
    ));
    // Profile with `--model sonnet`, `ANTHROPIC_MODEL=sonnet`, or `settings.json` `"model": "sonnet"`.
    assert!(matches!(
        adapter().parse_probe(ProbeKind::Models, with_settings("claude-sonnet-5-5").as_bytes()),
        Ok(ProbeReport::Models { models, default_model })
            if models.len() == 6 && default_model.as_deref() == Some("sonnet")
    ));
    // Profile pinned to an exact model id listed in `initialize.models`.
    assert!(matches!(
        adapter().parse_probe(
            ProbeKind::Models,
            with_settings("claude-haiku-4-5-20251001").as_bytes()
        ),
        Ok(ProbeReport::Models { models, default_model })
            if models.len() == 6 && default_model.as_deref() == Some("claude-haiku-4-5-20251001")
    ));
    // Claude appends a configured `opusplan`, which resolves to the same model as `sonnet`.
    for plan in ["opusplan", "opusplan[1m]"] {
        let mut appended = compact.clone();
        appended["response"]["response"]["models"]
            .as_array_mut()
            .unwrap()
            .splice(
                5..,
                [json!({
                    "value": plan,
                    "resolvedModel": "claude-sonnet-5-5",
                    "displayName": "Opus Plan Mode"
                })],
            );
        let settings = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "stead-settings",
                "response": {"applied": {"model": "claude-sonnet-5-5"}}
            }
        });
        let output = format!("{appended}\n{settings}\n");
        let report = adapter().parse_probe(ProbeKind::Models, output.as_bytes());
        let Ok(ProbeReport::Models { default_model, .. }) = report else {
            panic!("expected Models probe report, got {report:?}");
        };
        assert_eq!(default_model.as_deref(), Some(plan));
    }
    // Unlisted `applied.model` or failed `get_settings` falls back to `default_model: None`.
    assert!(matches!(
        adapter().parse_probe(ProbeKind::Models, with_settings("claude-unknown-9").as_bytes()),
        Ok(ProbeReport::Models { models, default_model })
            if models.len() == 6 && default_model.is_none()
    ));
    let failed_settings = format!(
        "{compact}\n{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"error\",\"request_id\":\"stead-settings\",\"error\":\"denied\"}}}}\n"
    );
    assert!(matches!(
        adapter().parse_probe(ProbeKind::Models, failed_settings.as_bytes()),
        Ok(ProbeReport::Models { models, default_model })
            if models.len() == 6 && default_model.is_none()
    ));

    let failed = br#"{"type":"control_response","response":{"subtype":"error","request_id":"stead-models","error":"not allowed"}}"#;
    assert!(matches!(
        adapter().parse_probe(ProbeKind::Models, failed),
        Err(OutputError::Failed(_))
    ));
    assert!(matches!(
        adapter().parse_probe(ProbeKind::Models, b"not json"),
        Err(OutputError::Malformed(_))
    ));
}

#[test]
fn sign_in_opens_the_tui_with_agent_view_off() {
    let mut request = SignInLaunchRequest {
        cwd: "/work".into(),
        profile: LaunchProfile::default(),
    };
    let spec = adapter().sign_in_launch_spec(&request).unwrap();

    assert_eq!(spec.binary, PathBuf::from("claude"));
    assert_eq!(spec.cwd, PathBuf::from("/work"));
    // No print mode and no session: the TUI is what signs in.
    assert!(spec.args.is_empty(), "{:?}", spec.args);
    let env = spec.env.iter().map(|(name, value)| (&**name, &**value));
    let agent_view_off = ("CLAUDE_CODE_DISABLE_AGENT_VIEW", "1");
    assert_eq!(env.collect::<Vec<_>>(), [agent_view_off]);
    assert!(spec.home_files.is_empty() && spec.state_files.is_empty());

    request.profile.binary = Some("/opt/claude".into());
    request.profile.home_dir = Some("/homes/work".into());
    request.profile.extra_args = vec!["--debug".to_owned()];
    request.profile.env.extend([
        ("FOO".to_owned(), "bar".to_owned()),
        // A profile can't turn agent view back on.
        ("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_owned(), "0".to_owned()),
    ]);
    let spec = adapter().sign_in_launch_spec(&request).unwrap();

    assert_eq!(spec.binary, PathBuf::from("/opt/claude"));
    assert_eq!(spec.args, ["--debug"]);
    assert_eq!(spec.env["FOO"], "bar");
    assert_eq!(spec.env["CLAUDE_CONFIG_DIR"], "/homes/work");
    assert_eq!(spec.env["CLAUDE_CODE_DISABLE_AGENT_VIEW"], "1");
}

#[test]
fn launch_rejects_a_session_id_claude_would_refuse_or_that_is_not_the_adapters() {
    let other = HeadlessLaunchRequest::resume(
        "/work",
        NativeSessionId::new("37c2b62f-d1c5-41dd-899f-248a883587b9"),
    );
    assert!(matches!(
        adapter().headless_launch_spec(&other),
        Err(LaunchError::InvalidRequest(_))
    ));

    let not_a_uuid = ClaudeAdapter::new(NativeSessionId::new("my-session"));
    assert!(matches!(
        not_a_uuid.headless_launch_spec(&HeadlessLaunchRequest::new_session("/work")),
        Err(LaunchError::InvalidRequest(_))
    ));
}

// --- Handshake and commands ---------------------------------------------------------------

fn all_capabilities() -> Capabilities {
    Capabilities::from_iter([
        Capability::Streaming,
        Capability::Reasoning,
        Capability::Interrupt,
        Capability::Resume,
        Capability::PathAttachments,
        Capability::NativeAttachments,
        Capability::Steer,
        Capability::WithdrawSteer,
        Capability::ReportsSteerRead,
        Capability::Approvals,
        Capability::Questions,
        Capability::SupervisedAccess,
        Capability::AutoAcceptEditsAccess,
        Capability::AutoAccess,
        Capability::FullAccess,
        Capability::PlanMode,
        Capability::SetModel,
        Capability::SetEffort,
        Capability::SetModelOption,
        Capability::Compact,
        Capability::Rename,
        Capability::FreshSession,
        Capability::StopSubagent,
        Capability::BackgroundSubagent,
        Capability::StopBackgroundWork,
        Capability::Rewind,
        Capability::Fork,
        Capability::SuggestedReplies,
    ])
}

/// The permission mode that `initialize_response` reports, as an event.
fn at_full_access() -> Event {
    Event::new(EventKind::ModeChanged {
        access_level: Some(AccessLevel::FullAccess),
        plan_mode: false,
    })
}

/// The start of a Turn that no message and no `init` came before.
fn unexplained_turn() -> Event {
    let cause = TurnCause::Harness;
    Event::new(EventKind::TurnStarted { cause })
}

fn session_started(capabilities: Capabilities) -> Event {
    Event::new(EventKind::SessionStarted {
        session_id: NativeSessionId::new(SESSION),
        harness_version: Some("2.1.348".to_owned()),
        capabilities,
    })
}

#[test]
fn handshake_sends_initialize_and_reports_the_session() {
    let mut adapter = adapter();
    let [request, ..] = startup(&mut adapter);
    assert_eq!(request["type"], "control_request");
    assert_eq!(
        request["request"],
        json!({"subtype": "initialize", "perTaskStopAffordance": true})
    );

    feed(&mut adapter, &[initialize_response(&request["request_id"])]);
    assert_eq!(
        events(&mut adapter),
        [
            session_started(all_capabilities()),
            no_background_work(),
            at_full_access()
        ]
    );
    assert_eq!(
        adapter.tested_versions().check_str("2.1.348"),
        VersionCheck::Tested
    );
}

#[test]
fn live_capabilities_drop_reasoning_when_no_model_can_think() {
    let mut adapter = adapter();
    let [request, ..] = startup(&mut adapter);
    let mut response = initialize_response(&request["request_id"]);
    response["response"]["response"]["models"] = json!([{"value": "default", "supportsAdaptiveThinking": false, "supportsEffort": true,
            "supportsAutoMode": true}]);
    feed(&mut adapter, &[response]);

    let mut narrowed = all_capabilities();
    narrowed.remove(Capability::Reasoning);
    assert_eq!(
        events(&mut adapter),
        [
            session_started(narrowed),
            no_background_work(),
            at_full_access()
        ]
    );
}

#[test]
fn a_refused_initialize_is_logged_and_the_first_turn_reports_the_session() {
    let mut adapter = adapter();
    let [request, ..] = startup(&mut adapter);
    let refusal = json!({"type": "control_response", "response": {
        "subtype": "error", "request_id": request["request_id"], "error": "not now",
    }});
    feed(&mut adapter, &[refusal.clone(), init(), init()]);

    assert_eq!(
        events(&mut adapter),
        [
            unrecognized("control_response", refusal),
            session_started(all_capabilities()),
            no_background_work(),
        ]
    );
}

#[test]
fn an_initialize_answer_of_another_shape_is_logged_and_the_first_turn_reports_the_session() {
    let mut adapter = adapter();
    let [request, ..] = startup(&mut adapter);
    let mut answer = initialize_response(&request["request_id"]);
    answer["response"]["response"]["models"] = json!("all");
    feed(&mut adapter, &[answer.clone(), init()]);
    assert_eq!(
        events(&mut adapter),
        [
            unrecognized("control_response", answer),
            session_started(all_capabilities()),
            no_background_work(),
        ]
    );
}

#[test]
fn prompt_writes_a_user_message_whose_uuid_comes_from_the_command() {
    let mut adapter = ready();
    let image = json!({"type": "image", "source": {
        "type": "base64", "media_type": "image/png", "data": "aGk=",
    }});
    adapter.handle_command(Command::prompt(
        CommandId::new("cmd-1"),
        vec![
            ContentBlock::text("two\nlines"),
            ContentBlock::attachment(Attachment::native(image.clone())),
            ContentBlock::attachment(Attachment::path("/work/a b.txt")),
        ],
    ));

    let (command_id, message) = written(&mut adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-1")));
    assert_eq!(
        message,
        json!({
            "type": "user",
            "uuid": PROMPT_1,
            "parent_tool_use_id": null,
            "message": {"role": "user", "content": [
                {"type": "text", "text": "two\nlines"},
                image,
                {"type": "text", "text": "@\"/work/a b.txt\""},
            ]},
        })
    );
}

#[test]
fn interrupt_writes_a_control_request_and_consumes_its_answer() {
    let mut adapter = ready();
    adapter.handle_command(Command::interrupt(CommandId::new("cmd-1")));
    let (command_id, first) = written(&mut adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-1")));
    assert_eq!(first["type"], "control_request");
    assert_eq!(first["request"], json!({"subtype": "interrupt"}));

    adapter.handle_command(Command::interrupt(CommandId::new("cmd-2")));
    let (_, second) = written(&mut adapter);
    assert_ne!(first["request_id"], second["request_id"]);

    let answer = json!({"type": "control_response", "response": {
        "subtype": "success",
        "request_id": first["request_id"],
        "response": {"still_queued": []},
    }});
    feed(&mut adapter, std::slice::from_ref(&answer));
    assert_eq!(events(&mut adapter), []);

    // The request is settled, so a second answer to it is unexpected.
    feed(&mut adapter, std::slice::from_ref(&answer));
    assert_eq!(
        events(&mut adapter),
        [unrecognized("control_response", answer)]
    );
}

// --- Turns --------------------------------------------------------------------------------

/// A streaming event. Its uuid never reaches the Harness session, so it must not become an
/// anchor.
fn stream(event: Value) -> Value {
    json!({"type": "stream_event", "event": event, "parent_tool_use_id": null,
        "session_id": SESSION, "uuid": "eeeeeeee-0000-4000-8000-000000000000"})
}

fn message_start(id: &str) -> Value {
    stream(json!({"type": "message_start", "message": {"id": id, "content": []}}))
}

fn block_start(index: u32, block: Value) -> Value {
    stream(json!({"type": "content_block_start", "index": index, "content_block": block}))
}

fn block_delta(index: u32, delta: Value) -> Value {
    stream(json!({"type": "content_block_delta", "index": index, "delta": delta}))
}

fn block_stop(index: u32) -> Value {
    stream(json!({"type": "content_block_stop", "index": index}))
}

fn turn_finished(outcome: TurnOutcome) -> Event {
    Event::new(EventKind::TurnFinished { outcome })
}

fn user_message(command_id: Option<&str>, uuid: &str, text: &str) -> Event {
    Event::new(EventKind::UserMessage {
        command_id: command_id.map(CommandId::new),
        content: vec![ContentBlock::text(text)],
    })
    .with_anchor(Anchor::claude_uuid(uuid))
}

fn text_started(id: &str) -> Event {
    Event::new(EventKind::AssistantMessageStarted {
        message_id: MessageId::new(id),
    })
}

fn text_delta(id: &str, delta: &str) -> Event {
    Event::new(EventKind::AssistantTextDelta {
        message_id: MessageId::new(id),
        delta: delta.to_owned(),
    })
}

fn text_finished(id: &str) -> Event {
    Event::new(EventKind::AssistantMessageFinished {
        message_id: MessageId::new(id),
    })
}

/// One Turn that thinks, writes, calls two tools and answers, as Claude streams it.
fn full_turn() -> Vec<Value> {
    vec![
        json!({"type": "command_lifecycle", "command_uuid": PROMPT_1, "state": "started"}),
        init(),
        json!({"type": "system", "subtype": "status", "status": "requesting"}),
        replay(PROMPT_1, json!([{"type": "text", "text": "Go · “now”"}])),
        message_start("msg_1"),
        block_start(
            0,
            json!({"type": "thinking", "thinking": "", "signature": ""}),
        ),
        json!({"type": "system", "subtype": "thinking_tokens", "estimated_tokens": 50}),
        block_delta(0, json!({"type": "thinking_delta", "thinking": "Hm"})),
        block_delta(0, json!({"type": "thinking_delta", "thinking": "m."})),
        block_delta(0, json!({"type": "signature_delta", "signature": "c2ln"})),
        assistant(
            "msg_1",
            "a-think",
            json!({"type": "thinking", "thinking": "Hmm."}),
        ),
        block_stop(0),
        block_start(1, json!({"type": "text", "text": ""})),
        block_delta(1, json!({"type": "text_delta", "text": "On "})),
        block_delta(1, json!({"type": "text_delta", "text": "it…"})),
        assistant("msg_1", "a-text", json!({"type": "text", "text": "On it…"})),
        block_stop(1),
        block_start(
            2,
            json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}),
        ),
        block_delta(
            2,
            json!({"type": "input_json_delta", "partial_json": "{\"command\""}),
        ),
        assistant(
            "msg_1",
            "a-bash",
            json!({"type": "tool_use", "id": "toolu_1", "name": "Bash",
            "input": {"command": "echo one", "description": "Print one", "timeout": 1.5}}),
        ),
        block_stop(2),
        assistant(
            "msg_1",
            "a-read",
            json!({"type": "tool_use", "id": "toolu_2", "name": "Read",
            "input": {"file_path": "/nope"}}),
        ),
        stream(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}})),
        stream(json!({"type": "message_stop"})),
        tool_result("u-read", "toolu_2", json!("No such file."), true),
        tool_result(
            "u-bash",
            "toolu_1",
            json!([{"type": "text", "text": "one"}]),
            false,
        ),
        message_start("msg_2"),
        block_start(0, json!({"type": "text", "text": ""})),
        block_delta(0, json!({"type": "text_delta", "text": "Done."})),
        assistant("msg_2", "a-done", json!({"type": "text", "text": "Done."})),
        block_stop(0),
        stream(json!({"type": "message_stop"})),
        success(),
        json!({"type": "command_lifecycle", "command_uuid": PROMPT_1, "state": "completed"}),
    ]
}

fn full_turn_events() -> Vec<Event> {
    let anchored = |kind, uuid| Event::new(kind).with_anchor(Anchor::claude_uuid(uuid));
    let thought = || ReasoningId::new("msg_1:0");
    vec![
        Event::new(EventKind::TurnStarted {
            cause: TurnCause::Message,
        }),
        user_message(Some("cmd-1"), PROMPT_1, "Go · “now”"),
        Event::new(EventKind::ReasoningStarted {
            reasoning_id: thought(),
        }),
        Event::new(EventKind::ReasoningDelta {
            reasoning_id: thought(),
            delta: "Hm".to_owned(),
        }),
        Event::new(EventKind::ReasoningDelta {
            reasoning_id: thought(),
            delta: "m.".to_owned(),
        }),
        anchored(
            EventKind::ReasoningFinished {
                reasoning_id: thought(),
            },
            "a-think",
        ),
        text_started("msg_1"),
        text_delta("msg_1", "On "),
        text_delta("msg_1", "it…"),
        text_finished("msg_1").with_anchor(Anchor::claude_uuid("a-text")),
        anchored(
            EventKind::ToolCallStarted {
                call_id: ToolCallId::new("toolu_1"),
                tool_name: "Bash".to_owned(),
                tool_kind: ToolKind::Command,
                input: json!({"command": "echo one", "description": "Print one", "timeout": 1.5}),
                title: "Print one".to_owned(),
            },
            "a-bash",
        ),
        anchored(
            EventKind::ToolCallStarted {
                call_id: ToolCallId::new("toolu_2"),
                tool_name: "Read".to_owned(),
                tool_kind: ToolKind::Read,
                input: json!({"file_path": "/nope"}),
                title: "/nope".to_owned(),
            },
            "a-read",
        ),
        anchored(
            EventKind::ToolOutputDelta {
                call_id: ToolCallId::new("toolu_2"),
                delta: "No such file.".to_owned(),
            },
            "u-read",
        ),
        anchored(
            EventKind::ToolCallFinished {
                call_id: ToolCallId::new("toolu_2"),
                status: ToolCallStatus::Failed,
                result: Some(json!("No such file.")),
                images: Vec::new(),
            },
            "u-read",
        ),
        anchored(
            EventKind::ToolOutputDelta {
                call_id: ToolCallId::new("toolu_1"),
                delta: "one".to_owned(),
            },
            "u-bash",
        ),
        anchored(
            EventKind::ToolCallFinished {
                call_id: ToolCallId::new("toolu_1"),
                status: ToolCallStatus::Completed,
                result: Some(json!([{"type": "text", "text": "one"}])),
                images: Vec::new(),
            },
            "u-bash",
        ),
        text_started("msg_2"),
        text_delta("msg_2", "Done."),
        text_finished("msg_2").with_anchor(Anchor::claude_uuid("a-done")),
        turn_finished(TurnOutcome::Completed),
    ]
}

/// A ready adapter that sent `cmd-1`.
fn prompted() -> ClaudeAdapter {
    let mut adapter = ready();
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-1"), "Go · “now”"));
    adapter.drain_outputs();
    adapter
}

#[test]
fn a_turn_streams_reasoning_text_and_tool_calls_with_anchors() {
    let mut adapter = prompted();
    feed(&mut adapter, &full_turn());
    assert_eq!(events(&mut adapter), full_turn_events());
}

#[test]
fn each_text_block_of_one_message_is_its_own_message() {
    let mut adapter = ready();
    let text = || json!({"type": "text", "text": ""});
    feed(
        &mut adapter,
        &[
            message_start("msg_1"),
            block_start(0, text()),
            block_delta(0, json!({"type": "text_delta", "text": "a"})),
            assistant("msg_1", "a-1", json!({"type": "text", "text": "a"})),
            block_start(3, text()),
            block_delta(3, json!({"type": "text_delta", "text": "b"})),
            assistant("msg_1", "a-2", json!({"type": "text", "text": "b"})),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [
            unexplained_turn(),
            text_started("msg_1"),
            text_delta("msg_1", "a"),
            text_finished("msg_1").with_anchor(Anchor::claude_uuid("a-1")),
            text_started("msg_1:3"),
            text_delta("msg_1:3", "b"),
            text_finished("msg_1:3").with_anchor(Anchor::claude_uuid("a-2")),
        ]
    );
}

#[test]
fn thinking_without_visible_text_emits_no_reasoning() {
    let mut adapter = ready();
    feed(
        &mut adapter,
        &[
            message_start("msg_1"),
            block_start(0, json!({"type": "thinking", "thinking": ""})),
            block_delta(0, json!({"type": "thinking_delta", "thinking": ""})),
            assistant("msg_1", "a-1", json!({"type": "thinking", "thinking": ""})),
            assistant(
                "msg_1",
                "a-2",
                json!({"type": "redacted_thinking", "data": "x"}),
            ),
        ],
    );
    assert_eq!(events(&mut adapter), [unexplained_turn()]);
}

#[test]
fn a_message_claude_did_not_stream_arrives_whole() {
    // Claude writes its own errors this way, under a `<synthetic>` model.
    let mut adapter = ready();
    let failure = json!({"type": "result", "subtype": "success", "is_error": true,
        "terminal_reason": "api_error", "result": "Not logged in"});
    feed(
        &mut adapter,
        &[
            assistant(
                "synthetic",
                "a-1",
                json!({"type": "text", "text": "Not logged in"}),
            ),
            failure,
        ],
    );
    let anchor = || Anchor::claude_uuid("a-1");
    assert_eq!(
        events(&mut adapter),
        [
            unexplained_turn(),
            text_started("a-1").with_anchor(anchor()),
            text_delta("a-1", "Not logged in").with_anchor(anchor()),
            text_finished("a-1").with_anchor(anchor()),
            turn_finished(TurnOutcome::Failed {
                error: "Not logged in".to_owned()
            }),
        ]
    );
}

#[test]
fn result_reports_interrupts_and_failures() {
    let outcome = |result: Value| {
        let mut adapter = ready();
        feed(&mut adapter, &[result]);
        let mut events = events(&mut adapter);
        assert_eq!(events.remove(0), unexplained_turn());
        events
    };
    for reason in ["aborted_streaming", "aborted_tools"] {
        assert_eq!(
            outcome(
                json!({"type": "result", "subtype": "error_during_execution",
                "is_error": true, "terminal_reason": reason, "errors": ["[ede_diagnostic]"]})
            ),
            [turn_finished(TurnOutcome::Interrupted)]
        );
    }
    assert_eq!(
        outcome(
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
            "errors": ["first", "second"]})
        ),
        [turn_finished(TurnOutcome::Failed {
            error: "first\nsecond".to_owned()
        })]
    );
    assert_eq!(
        outcome(json!({"type": "result", "subtype": "error_max_turns", "is_error": false})),
        [turn_finished(TurnOutcome::Failed {
            error: "error_max_turns".to_owned()
        })]
    );
}

#[test]
fn a_prompt_queued_behind_an_interrupted_turn_starts_the_next_one() {
    let mut adapter = prompted();
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "Next"));
    adapter.handle_command(Command::interrupt(CommandId::new("cmd-3")));
    adapter.drain_outputs();
    feed(
        &mut adapter,
        &[
            init(),
            replay(PROMPT_1, json!([{"type": "text", "text": "Go"}])),
            message_start("msg_1"),
            block_start(0, json!({"type": "text", "text": ""})),
            block_delta(0, json!({"type": "text_delta", "text": "We"})),
            // Claude's own marker, not something the user sent.
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "text", "text": "[Request interrupted by user]"},
            ]}, "parent_tool_use_id": null, "uuid": "u-marker"}),
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
                "terminal_reason": "aborted_streaming"}),
            init(),
            // Claude replays a slash command as plain text rather than as blocks.
            replay(PROMPT_2, json!("Next")),
            success(),
            replay(
                "5b9d8c1e-0000-4000-8000-000000000000",
                json!("from elsewhere"),
            ),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message
            }),
            // The text that was sent, whatever the echo says.
            user_message(Some("cmd-1"), PROMPT_1, "Go · “now”"),
            text_started("msg_1"),
            text_delta("msg_1", "We"),
            text_finished("msg_1"),
            turn_finished(TurnOutcome::Interrupted),
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message
            }),
            user_message(Some("cmd-2"), PROMPT_2, "Next"),
            turn_finished(TurnOutcome::Completed),
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message
            }),
            user_message(
                None,
                "5b9d8c1e-0000-4000-8000-000000000000",
                "from elsewhere"
            ),
        ]
    );
}

#[test]
fn replayed_attachments_stay_native_blocks() {
    let mut adapter = ready();
    let image = json!({"type": "image", "source": {
        "type": "base64", "media_type": "image/png", "data": "aGk=",
    }});
    feed(&mut adapter, &[replay(PROMPT_1, json!([image]))]);
    assert_eq!(
        events(&mut adapter)[1].kind,
        EventKind::UserMessage {
            command_id: None,
            content: vec![ContentBlock::attachment(
                Attachment::native_with_media_type("image/png", image)
            )],
        }
    );
}

#[test]
fn subagent_activity_carries_its_scope_and_never_starts_a_turn() {
    let mut adapter = ready();
    let scoped = |mut line: Value| {
        line["parent_tool_use_id"] = json!("toolu_agent");
        line
    };
    feed(
        &mut adapter,
        &[
            // The Subagent's own prompt. The parent's tool call already carries it.
            scoped(
                json!({"type": "user", "uuid": "s-0", "message": {"role": "user",
                "content": [{"type": "text", "text": "Run it"}]}}),
            ),
            scoped(assistant(
                "msg_s",
                "s-1",
                json!({"type": "tool_use", "id": "toolu_s",
                "name": "mcp__github__get_issue", "input": {"number": 1}}),
            )),
            scoped(tool_result("s-2", "toolu_s", json!(""), false)),
        ],
    );
    let scope = || SubagentScope::new("toolu_agent");
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::ToolCallStarted {
                call_id: ToolCallId::new("toolu_s"),
                tool_name: "mcp__github__get_issue".to_owned(),
                tool_kind: ToolKind::Mcp,
                input: json!({"number": 1}),
                title: "mcp__github__get_issue".to_owned(),
            })
            .with_scope(scope())
            .with_anchor(Anchor::claude_uuid("s-1")),
            Event::new(EventKind::ToolCallFinished {
                call_id: ToolCallId::new("toolu_s"),
                status: ToolCallStatus::Completed,
                result: Some(json!("")),
                images: Vec::new(),
            })
            .with_scope(scope())
            .with_anchor(Anchor::claude_uuid("s-2")),
        ]
    );
}

#[test]
fn a_tools_images_come_apart_from_its_result() {
    let image = |media_type: &str, data: &str| {
        json!({"type": "image", "source": {
            "type": "base64", "media_type": media_type, "data": data,
        }})
    };
    let content = json!([
        image("image/png", "iVBORw=="),
        {"type": "text", "text": "Two pages"},
        image("image/jpeg", "/9j/"),
        // Not base64.
        image("image/png", "?"),
    ]);
    let left = |media_type: &str| {
        json!({"type": "image", "source": {
            "type": "base64", "media_type": media_type,
        }})
    };
    let result = json!([
        left("image/png"),
        {"type": "text", "text": "Two pages"},
        left("image/jpeg"),
        left("image/png"),
    ]);
    // A Subagent's tools return them in the same way.
    for scope in [None, Some("toolu_agent")] {
        let mut adapter = ready();
        let mut line = tool_result("u-1", "toolu_1", content.clone(), false);
        line["parent_tool_use_id"] = json!(scope);
        feed(&mut adapter, &[line]);
        let finished = events(&mut adapter)
            .into_iter()
            .find(|event| matches!(event.kind, EventKind::ToolCallFinished { .. }));
        let mut expected = Event::new(EventKind::ToolCallFinished {
            call_id: ToolCallId::new("toolu_1"),
            status: ToolCallStatus::Completed,
            result: Some(result.clone()),
            images: vec![
                ToolImage {
                    data: b"\x89PNG".to_vec(),
                },
                ToolImage {
                    data: b"\xff\xd8\xff".to_vec(),
                },
            ],
        })
        .with_anchor(Anchor::claude_uuid("u-1"));
        expected.scope = scope.map(SubagentScope::new);
        assert_eq!(finished, Some(expected));
    }
}

#[test]
fn tools_are_categorised_and_titled_from_their_input() {
    let call = |name: &str, input: Value| {
        let mut adapter = ready();
        let block = json!({"type": "tool_use", "id": "toolu_1", "name": name, "input": input});
        feed(&mut adapter, &[assistant("msg_1", "a-1", block)]);
        match events(&mut adapter).pop().unwrap().kind {
            EventKind::ToolCallStarted {
                tool_kind, title, ..
            } => (tool_kind, title),
            other => panic!("expected a tool call, got {other:?}"),
        }
    };
    let cases = [
        (
            "Bash",
            json!({"command": "ls\npwd"}),
            ToolKind::Command,
            "ls",
        ),
        ("Edit", json!({"file_path": "/a"}), ToolKind::Edit, "/a"),
        ("Write", json!({"file_path": "/a"}), ToolKind::Edit, "/a"),
        (
            "NotebookEdit",
            json!({"notebook_path": "/n"}),
            ToolKind::Edit,
            "/n",
        ),
        (
            "WebFetch",
            json!({"url": "https://x.y"}),
            ToolKind::Read,
            "https://x.y",
        ),
        (
            "Grep",
            json!({"pattern": "fn", "path": "/a"}),
            ToolKind::Search,
            "fn",
        ),
        (
            "WebSearch",
            json!({"query": "rust"}),
            ToolKind::Search,
            "rust",
        ),
        (
            "Task",
            json!({"description": "Review", "prompt": "…"}),
            ToolKind::Other,
            "Review",
        ),
        ("CronList", json!({}), ToolKind::Other, "CronList"),
    ];
    for (name, input, kind, title) in cases {
        assert_eq!(call(name, input), (kind, title.to_owned()), "{name}");
    }
}

#[test]
fn a_turn_that_ends_without_a_tools_result_fails_the_call() {
    let mut adapter = ready();
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}});
    feed(
        &mut adapter,
        &[
            assistant("msg_1", "a-1", call),
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
                "terminal_reason": "aborted_tools"}),
        ],
    );
    assert_eq!(
        events(&mut adapter)[2..],
        [
            Event::new(EventKind::ToolCallFinished {
                call_id: ToolCallId::new("toolu_1"),
                status: ToolCallStatus::Failed,
                result: None,
                images: Vec::new(),
            }),
            turn_finished(TurnOutcome::Interrupted),
        ]
    );
}

#[test]
fn text_blocks_that_arrive_whole_in_one_line_get_their_own_ids() {
    let mut adapter = ready();
    let mut line = assistant("msg_1", "a-1", json!({"type": "text", "text": "a"}));
    line["message"]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "text", "text": "b"}));
    feed(&mut adapter, &[line]);
    let started: Vec<MessageId> = events(&mut adapter)
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::AssistantMessageStarted { message_id } => Some(message_id),
            _ => None,
        })
        .collect();
    assert_eq!(started, [MessageId::new("a-1"), MessageId::new("a-1:1")]);
}

#[test]
fn replays_of_messages_nobody_sent_are_not_user_messages() {
    let mut adapter = ready();
    let note = json!([{"type": "text", "text": "<task-notification>"}]);
    let mut synthetic = replay("u-1", note.clone());
    synthetic["isSynthetic"] = json!(true);
    let mut notification = replay("u-2", note);
    notification["origin"] = json!({"kind": "task-notification"});
    let mut typed = replay("u-3", json!("hi"));
    typed["origin"] = json!({"kind": "human"});
    feed(&mut adapter, &[synthetic, notification, typed]);
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message
            }),
            user_message(None, "u-3", "hi"),
        ]
    );
}

#[test]
fn text_cut_inside_a_surrogate_pair_does_not_lose_its_line() {
    // JavaScript writes half of a cut emoji as a lone `\\ud83d`, which isn't valid JSON text.
    let mut adapter = ready();
    let line = |result: &str| {
        format!(
            r#"{{"type":"result","subtype":"success","is_error":true,"result":"{result}"}}{}"#,
            '\n'
        )
    };
    let cases = [
        (r"cut \ud83d", "cut \u{fffd}"),
        (r"\ude00 \ud83d\ude00 \ud83dx", "\u{fffd} 😀 \u{fffd}x"),
        (r"\ud83d\ud83d\ude00", "\u{fffd}😀"),
        (r"\\ud83d \ud83d\n", "\\ud83d \u{fffd}\n"),
    ];
    for (escaped, error) in cases {
        adapter.feed_output(OutputStream::Stdout, line(escaped).as_bytes());
        let error = error.to_owned();
        assert_eq!(
            events(&mut adapter).pop(),
            Some(turn_finished(TurnOutcome::Failed { error })),
            "{escaped}"
        );
    }
}

// --- Unknown messages and the end of output -------------------------------------------------

#[test]
fn unknown_messages_are_reported_and_the_session_goes_on() {
    let unknown = [
        ("hologram", json!({"type": "hologram", "x": 1})),
        (
            "system/hologram",
            json!({"type": "system", "subtype": "hologram"}),
        ),
        ("stream_event/hologram", stream(json!({"type": "hologram"}))),
        // A known type whose shape changed.
        ("assistant", json!({"type": "assistant", "message": "text"})),
    ];
    let mut adapter = prompted();
    for (wire_type, line) in unknown {
        feed(&mut adapter, std::slice::from_ref(&line));
        assert_eq!(events(&mut adapter), [unrecognized(wire_type, line)]);
    }

    // An unknown block doesn't hide the rest of its message.
    let hologram = json!({"type": "hologram"});
    let mut line = assistant("msg_1", "a-1", hologram.clone());
    line["message"]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}}));
    feed(&mut adapter, &[line]);
    let after = events(&mut adapter);
    assert_eq!(after[1], unrecognized("assistant/hologram", hologram));
    assert!(matches!(after[2].kind, EventKind::ToolCallStarted { .. }));

    // Nor does one that Claude adds to the conversation itself.
    let mut line = tool_result("u-1", "toolu_1", json!("ok"), false);
    line["message"]["content"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"type": "hologram"}));
    feed(&mut adapter, &[line]);
    let after = events(&mut adapter);
    assert_eq!(
        after[0],
        unrecognized("user/hologram", json!({"type": "hologram"}))
    );
    assert!(matches!(
        after.last().unwrap().kind,
        EventKind::ToolCallFinished { .. }
    ));

    adapter.feed_output(OutputStream::Stdout, b"warning: not JSON\n\n \r\n");
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::Unrecognized {
            wire_type: None,
            raw: json!("warning: not JSON"),
        })]
    );

    feed(&mut adapter, &[success()]);
    assert_eq!(
        events(&mut adapter),
        [turn_finished(TurnOutcome::Completed)]
    );
}

#[test]
fn known_messages_without_an_event_are_ignored() {
    let mut adapter = ready();
    feed(
        &mut adapter,
        &[
            json!({"type": "keep_alive"}),
            json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed"}}),
            json!({"type": "tool_progress", "tool_use_id": "t", "elapsed_time_seconds": 3}),
            json!({"type": "system", "subtype": "task_started", "task_id": "t"}),
            stream(json!({"type": "ping"})),
        ],
    );
    adapter.feed_output(OutputStream::Stderr, b"{\"type\":\"result\"}\n");
    assert_eq!(adapter.drain_outputs(), []);
}

#[test]
fn output_ending_mid_turn_settles_everything_still_open() {
    let mut adapter = ready();
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "Bash",
        "input": {"command": "sleep 9"}});
    feed(
        &mut adapter,
        &[
            assistant("msg_1", "a-1", call),
            message_start("msg_2"),
            block_start(0, json!({"type": "text", "text": ""})),
            block_delta(0, json!({"type": "text_delta", "text": "Wai"})),
        ],
    );
    adapter.feed_output(OutputStream::Stdout, b"{\"type\":\"ass");
    adapter.drain_outputs();

    adapter.finish_output(OutputStream::Stderr);
    assert_eq!(adapter.drain_outputs(), []);

    adapter.finish_output(OutputStream::Stdout);
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::Unrecognized {
                wire_type: None,
                raw: json!("{\"type\":\"ass"),
            }),
            text_finished("msg_2"),
            Event::new(EventKind::ToolCallFinished {
                call_id: ToolCallId::new("toolu_1"),
                status: ToolCallStatus::Failed,
                result: None,
                images: Vec::new(),
            }),
            turn_finished(TurnOutcome::Failed {
                error: "Claude's output ended before the Turn finished".to_owned()
            }),
        ]
    );

    adapter.finish_output(OutputStream::Stdout);
    assert_eq!(adapter.drain_outputs(), []);
}

#[test]
fn output_ending_between_turns_emits_nothing() {
    let mut adapter = prompted();
    feed(&mut adapter, &full_turn());
    adapter.drain_outputs();
    adapter.finish_output(OutputStream::Stdout);
    assert_eq!(adapter.drain_outputs(), []);
}

// --- Saving and restoring -------------------------------------------------------------------

/// Two Turns, the first interrupted while its answer is outstanding, as raw stdout records.
/// The adapter that reads them is `interrupted_adapter`.
fn two_turns(interrupt_id: &Value) -> Vec<Vec<u8>> {
    let mut lines = full_turn();
    let result = lines.len() - 2;
    lines[result] = json!({"type": "result", "subtype": "error_during_execution",
        "is_error": true, "terminal_reason": "aborted_streaming"});
    lines.insert(
        result - 4,
        json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": interrupt_id, "response": {"still_queued": [PROMPT_2]}}}),
    );
    lines.push(init());
    lines.push(replay(PROMPT_2, json!([{"type": "text", "text": "Next"}])));
    lines.push(json!({"type": "hologram", "size": 5.094074428837206e-10}));
    lines.push(success());
    lines
        .iter()
        .map(|line| format!("{line}\n").into_bytes())
        .collect()
}

/// An adapter with two prompts and an interrupt outstanding, and the interrupt's request id.
fn interrupted_adapter() -> (ClaudeAdapter, Value) {
    let mut adapter = prompted();
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "Next"));
    adapter.drain_outputs();
    adapter.handle_command(Command::interrupt(CommandId::new("cmd-3")));
    let (_, request) = written(&mut adapter);
    (adapter, request["request_id"].clone())
}

#[test]
fn resuming_at_every_record_boundary_matches_an_uninterrupted_pass() {
    let (start, interrupt_id) = interrupted_adapter();
    let records = two_turns(&interrupt_id);

    let mut uninterrupted = start.clone();
    for record in &records {
        uninterrupted.feed_output(OutputStream::Stdout, record);
    }
    let expected = uninterrupted.drain_outputs();
    assert!(expected.len() > 20);

    for split in 0..=records.len() {
        let mut adapter = start.clone();
        for record in &records[..split] {
            adapter.feed_output(OutputStream::Stdout, record);
        }
        let mut actual = adapter.drain_outputs();
        let mut restored = restart(&adapter);
        for record in &records[split..] {
            restored.feed_output(OutputStream::Stdout, record);
        }
        actual.extend(restored.drain_outputs());
        assert_eq!(actual, expected, "resuming at record {split}");
    }
}

#[test]
fn resuming_mid_line_or_with_undrained_outputs_matches_an_uninterrupted_pass() {
    let (start, interrupt_id) = interrupted_adapter();
    let bytes = two_turns(&interrupt_id).concat();

    let mut uninterrupted = start.clone();
    uninterrupted.feed_output(OutputStream::Stdout, &bytes);
    let expected = uninterrupted.drain_outputs();

    // Inside every multi-byte character, and at regular offsets elsewhere.
    let inside_character = |split: &usize| bytes[*split] & 0b1100_0000 == 0b1000_0000;
    let splits = (0..bytes.len()).filter(|split| split % 13 == 0 || inside_character(split));
    for split in splits {
        let mut adapter = start.clone();
        adapter.feed_output(OutputStream::Stdout, &bytes[..split]);
        // Nothing is drained first, so the queue has to survive too.
        let mut restored = restart(&adapter);
        restored.feed_output(OutputStream::Stdout, &bytes[split..]);
        assert_eq!(
            restored.drain_outputs(),
            expected,
            "resuming at byte {split}"
        );
    }

    // Reads that split and join lines arbitrarily.
    for size in [1, 7, 4096] {
        let mut adapter = start.clone();
        for chunk in bytes.chunks(size) {
            adapter.feed_output(OutputStream::Stdout, chunk);
        }
        assert_eq!(adapter.drain_outputs(), expected, "reads of {size} bytes");
    }
}

#[test]
fn a_restart_keeps_the_outstanding_handshake_and_numbers_requests_onwards() {
    let mut adapter = adapter();
    let [initialize, ..] = startup(&mut adapter);

    let mut restored = restart(&adapter);
    // The handshake was already written, so it isn't sent again.
    assert_eq!(restored.drain_outputs(), []);
    restored.handle_command(Command::interrupt(CommandId::new("cmd-1")));
    let (_, interrupt) = written(&mut restored);
    assert_ne!(interrupt["request_id"], initialize["request_id"]);

    feed(
        &mut restored,
        &[initialize_response(&initialize["request_id"])],
    );
    assert_eq!(
        events(&mut restored),
        [
            session_started(all_capabilities()),
            no_background_work(),
            at_full_access()
        ]
    );
}

#[test]
fn a_command_claude_does_not_support_yet_writes_nothing_and_gets_a_notice() {
    let mut adapter = ClaudeAdapter::new(NativeSessionId::new(SESSION));
    adapter.drain_outputs();
    adapter.handle_command(Command::new(
        CommandId::new("c1"),
        CommandBody::SteerSubagent {
            subagent: SubagentScope::new("toolu_a"),
            content: vec![ContentBlock::text("hurry")],
        },
    ));
    let outputs = adapter.drain_outputs();
    assert!(
        matches!(
            outputs.as_slice(),
            [AdapterOutput::Event { event }]
                if matches!(event.kind, EventKind::Notice { level: NoticeLevel::Warning, .. })
        ),
        "{outputs:?}"
    );
}

// --- Native Fork and Rewind ----------------------------------------------------------------

const PARENT_SESSION: &str = "37c2b62f-d1c5-41dd-899f-248a883587b9";
const CUT_ANCHOR: &str = "00000000-0000-4000-8000-000000000042";

#[test]
fn native_fork_launches_with_resume_fork_session_and_optional_cut_point() {
    let parent = NativeSessionId::new(PARENT_SESSION);
    let fork_id = NativeSessionId::new(SESSION);
    let cut = Anchor::claude_uuid(CUT_ANCHOR);

    let mut at_cut = HeadlessLaunchRequest::fork("/work", parent.clone(), Some(cut));
    at_cut.profile.extra_args = vec![
        "--resume".to_owned(),
        "wrong".to_owned(),
        "--resume-session-at".to_owned(),
        "wrong".to_owned(),
    ];
    let spec = ClaudeAdapter::new(fork_id.clone())
        .with_fork_origin(parent.clone())
        .headless_launch_spec(&at_cut)
        .unwrap();

    let mut expected = vec!["--resume", "wrong", "--resume-session-at", "wrong"];
    expected.extend(WIRE_FLAGS);
    expected.extend([
        "--permission-mode",
        "bypassPermissions",
        "--resume",
        PARENT_SESSION,
        "--fork-session",
        "--resume-session-at",
        CUT_ANCHOR,
        "--session-id",
        SESSION,
    ]);
    assert_eq!(spec.args, expected);

    // Explicit matching session_id and whole-session fork (no --resume-session-at).
    let whole = HeadlessLaunchRequest::fork("/work", parent.clone(), None).with_session_id(fork_id);
    let spec = adapter()
        .with_fork_origin(parent)
        .headless_launch_spec(&whole)
        .unwrap();
    let mut expected = WIRE_FLAGS.to_vec();
    expected.extend([
        "--permission-mode",
        "bypassPermissions",
        "--resume",
        PARENT_SESSION,
        "--fork-session",
        "--session-id",
        SESSION,
    ]);
    assert_eq!(spec.args, expected);
}

#[test]
fn native_fork_rejects_invalid_ids_or_foreign_anchors() {
    let parent = NativeSessionId::new(PARENT_SESSION);
    let other = NativeSessionId::new("44444444-4444-4444-8444-444444444444");

    // A plain adapter without with_fork_origin cannot launch a Fork (would skip SessionSwitched).
    assert!(matches!(
        adapter().headless_launch_spec(&HeadlessLaunchRequest::fork("/work", parent.clone(), None)),
        Err(LaunchError::InvalidRequest(_))
    ));

    // Non-UUID parent session id.
    let bad_id = NativeSessionId::new("not-a-uuid");
    let bad_parent = HeadlessLaunchRequest::fork("/work", bad_id.clone(), None);
    assert!(matches!(
        adapter()
            .with_fork_origin(bad_id)
            .headless_launch_spec(&bad_parent),
        Err(LaunchError::InvalidRequest(_))
    ));

    // Forking into the parent's own session id would collide with it.
    let same = NativeSessionId::new(SESSION);
    let same_id = HeadlessLaunchRequest::fork("/work", same.clone(), None);
    assert!(matches!(
        adapter()
            .with_fork_origin(same)
            .headless_launch_spec(&same_id),
        Err(LaunchError::InvalidRequest(_))
    ));

    // Explicit session_id doesn't match the adapter's id.
    let wrong_target =
        HeadlessLaunchRequest::fork("/work", parent.clone(), None).with_session_id(other.clone());
    assert!(matches!(
        adapter()
            .with_fork_origin(parent.clone())
            .headless_launch_spec(&wrong_target),
        Err(LaunchError::InvalidRequest(_))
    ));

    // Anchor of another harness's scheme is unsupported.
    let foreign_anchor =
        HeadlessLaunchRequest::fork("/work", parent.clone(), Some(Anchor::pi_entry_id("e1")));
    assert!(matches!(
        adapter()
            .with_fork_origin(parent.clone())
            .headless_launch_spec(&foreign_anchor),
        Err(LaunchError::Unsupported(_))
    ));

    // Empty Claude anchor is invalid.
    let empty_anchor =
        HeadlessLaunchRequest::fork("/work", parent.clone(), Some(Anchor::claude_uuid("")));
    assert!(matches!(
        adapter()
            .with_fork_origin(parent.clone())
            .headless_launch_spec(&empty_anchor),
        Err(LaunchError::InvalidRequest(_))
    ));

    // Fork origin set on the adapter must match the launch request.
    let forked = adapter().with_fork_origin(parent);
    assert!(matches!(
        forked.headless_launch_spec(&HeadlessLaunchRequest::fork("/work", other, None)),
        Err(LaunchError::InvalidRequest(_))
    ));
    assert!(matches!(
        forked.headless_launch_spec(&HeadlessLaunchRequest::resume(
            "/work",
            NativeSessionId::new(SESSION)
        )),
        Err(LaunchError::InvalidRequest(_))
    ));
}

#[test]
fn a_forked_adapter_emits_session_switched_when_the_session_starts() {
    let mut forked = adapter().with_fork_origin(NativeSessionId::new(PARENT_SESSION));
    let [request, ..] = startup(&mut forked);

    // Survives a restart before initialize answers, and emits SessionSwitched once.
    let mut restored = restart(&forked);
    feed(
        &mut restored,
        &[initialize_response(&request["request_id"]), init()],
    );
    assert_eq!(
        events(&mut restored),
        [
            session_started(all_capabilities()),
            Event::new(EventKind::SessionSwitched {
                from: NativeSessionId::new(PARENT_SESSION),
                to: NativeSessionId::new(SESSION),
                cause: SwitchCause::Fork,
            }),
            no_background_work(),
            at_full_access(),
        ]
    );
}

#[test]
fn rewind_to_when_idle_persists_the_pending_cut_and_requests_exit() {
    let mut adapter = ready();
    let cut = Anchor::claude_uuid(CUT_ANCHOR);
    assert_eq!(adapter.pending_rewind(), None);

    adapter.handle_command(Command::new(
        CommandId::new("cmd-rewind"),
        CommandBody::RewindTo {
            anchor: cut.clone(),
        },
    ));
    let outputs = adapter.drain_outputs();
    assert!(
        matches!(
            outputs.as_slice(),
            [AdapterOutput::RequestExit(exit)]
                if !exit.force && exit.reason.contains(CUT_ANCHOR)
        ),
        "{outputs:?}"
    );
    assert_eq!(adapter.pending_rewind(), Some(&cut));

    // Pending cut survives state serialization and process EOF, and shapes the next resume spec.
    let mut restored = restart(&adapter);
    assert_eq!(restored.pending_rewind(), Some(&cut));
    let resume = HeadlessLaunchRequest::resume("/work", NativeSessionId::new(SESSION));
    let spec = restored.headless_launch_spec(&resume).unwrap();
    assert_eq!(
        &spec.args[spec.args.len() - 4..],
        ["--resume", SESSION, "--resume-session-at", CUT_ANCHOR]
    );

    // Updating the cut before exit replaces the target without requesting exit a second time.
    let earlier = Anchor::claude_uuid("00000000-0000-4000-8000-000000000010");
    restored.handle_command(Command::new(
        CommandId::new("cmd-rewind-2"),
        CommandBody::RewindTo {
            anchor: earlier.clone(),
        },
    ));
    assert_eq!(restored.drain_outputs(), []);
    assert_eq!(restored.pending_rewind(), Some(&earlier));

    restored.finish_output(OutputStream::Stdout);
    assert_eq!(restored.pending_rewind(), Some(&earlier));
}

#[test]
fn rewind_to_rejects_foreign_or_empty_anchors_without_requesting_exit() {
    for bad in [Anchor::pi_entry_id("e1"), Anchor::claude_uuid("")] {
        let mut adapter = ready();
        adapter.handle_command(Command::new(
            CommandId::new("cmd-rewind"),
            CommandBody::RewindTo {
                anchor: bad.clone(),
            },
        ));
        let outputs = adapter.drain_outputs();
        assert!(
            matches!(
                outputs.as_slice(),
                [AdapterOutput::Event { event }]
                    if matches!(event.kind, EventKind::Notice { level: NoticeLevel::Warning, .. })
            ),
            "{bad:?}: {outputs:?}"
        );
        assert_eq!(adapter.pending_rewind(), None);
    }
}

#[test]
fn rewind_to_mid_turn_waits_for_the_turn_to_finish_and_holds_subsequent_commands() {
    let mut adapter = prompted();
    feed(
        &mut adapter,
        &[
            init(),
            replay(PROMPT_1, json!([{"type": "text", "text": "Hi"}])),
        ],
    );
    adapter.drain_outputs();

    let cut = Anchor::claude_uuid(CUT_ANCHOR);
    adapter.handle_command(Command::new(
        CommandId::new("cmd-rewind"),
        CommandBody::RewindTo {
            anchor: cut.clone(),
        },
    ));
    assert_eq!(adapter.drain_outputs(), []);
    assert_eq!(adapter.pending_rewind(), Some(&cut));

    // New conversation-mutating commands (including mid-Turn steers) wait for the rewound process.
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-2"), "After cut"));
    adapter.handle_command(Command::new(
        CommandId::new("cmd-2b"),
        CommandBody::Steer {
            content: vec![ContentBlock::text("Don't steer pre-rewind turn")],
        },
    ));
    adapter.handle_command(Command::new(
        CommandId::new("cmd-3"),
        CommandBody::Rename {
            title: "Renamed".to_owned(),
        },
    ));
    assert_eq!(adapter.drain_outputs(), []);
    assert_eq!(
        adapter.held_commands(),
        [
            CommandId::new("cmd-2"),
            CommandId::new("cmd-2b"),
            CommandId::new("cmd-3"),
        ]
    );

    // Interrupting the in-flight Turn still reaches Claude so the Turn can settle.
    adapter.handle_command(Command::interrupt(CommandId::new("cmd-4")));
    let (id, request) = written(&mut adapter);
    assert_eq!(id, Some(CommandId::new("cmd-4")));
    assert_eq!(request["request"], json!({"subtype": "interrupt"}));

    // Mid-turn assistant activity on the old process does not clear the pending rewind.
    let mut restored = restart(&adapter);
    assert!(!restored.exit_requested());
    assert_eq!(restored.pending_rewind(), Some(&cut));
    assert_eq!(
        restored.held_commands(),
        [
            CommandId::new("cmd-2"),
            CommandId::new("cmd-2b"),
            CommandId::new("cmd-3"),
        ]
    );
    feed(
        &mut restored,
        &[
            assistant("msg_1", "a-1", json!({"type": "text", "text": "Partial"})),
            success(),
        ],
    );
    let outputs = restored.drain_outputs();
    assert!(
        matches!(outputs.last(), Some(AdapterOutput::RequestExit(exit)) if !exit.force),
        "{outputs:?}"
    );
    assert!(restored.exit_requested());
    assert!(restart(&restored).exit_requested());
    assert_eq!(restored.pending_rewind(), Some(&cut));
}

#[test]
fn a_resumed_adapter_keeps_its_pending_rewind_until_a_turn_persists_on_disk() {
    let cut = Anchor::claude_uuid(CUT_ANCHOR);
    let resume = HeadlessLaunchRequest::resume("/work", NativeSessionId::new(SESSION));
    let mut resumed = adapter().with_pending_rewind(cut.clone());

    assert_eq!(resumed.pending_rewind(), Some(&cut));
    let spec = resumed.headless_launch_spec(&resume).unwrap();
    assert_eq!(
        &spec.args[spec.args.len() - 4..],
        ["--resume", SESSION, "--resume-session-at", CUT_ANCHOR]
    );
    // Pending rewind only applies to Resume, not New or Fork.
    assert!(matches!(
        resumed.headless_launch_spec(&HeadlessLaunchRequest::new_session("/work")),
        Err(LaunchError::InvalidRequest(_))
    ));
    assert!(matches!(
        resumed.headless_launch_spec(&HeadlessLaunchRequest::fork(
            "/work",
            NativeSessionId::new(PARENT_SESSION),
            None
        )),
        Err(LaunchError::InvalidRequest(_))
    ));
    assert!(matches!(
        adapter()
            .with_pending_rewind(Anchor::pi_entry_id("e1"))
            .headless_launch_spec(&resume),
        Err(LaunchError::Unsupported(_))
    ));
    assert!(matches!(
        adapter()
            .with_pending_rewind(Anchor::claude_uuid(""))
            .headless_launch_spec(&resume),
        Err(LaunchError::InvalidRequest(_))
    ));

    // Handshake alone writes nothing to the transcript, so the cut stays pending across restarts.
    let [request, _, _, settings] = startup(&mut resumed);
    feed(
        &mut resumed,
        &[
            initialize_response(&request["request_id"]),
            common::settings_response(
                &settings["request_id"],
                json!({"model": "claude-haiku-5-5", "effort": "high"}),
            ),
        ],
    );
    resumed.drain_outputs();
    let mut resumed = restart(&resumed);
    assert_eq!(resumed.pending_rewind(), Some(&cut));

    // Rewinding again to the exact cut this process already launched at needs no restart.
    resumed.handle_command(Command::new(
        CommandId::new("cmd-same"),
        CommandBody::RewindTo {
            anchor: cut.clone(),
        },
    ));
    assert_eq!(resumed.drain_outputs(), []);
    assert_eq!(resumed.pending_rewind(), Some(&cut));

    // If the process dies before any prompt persists, the cut stays pending.
    let mut died_early = resumed.clone();
    died_early.finish_output(OutputStream::Stdout);
    assert_eq!(died_early.pending_rewind(), Some(&cut));

    // A prompt goes through normally; system/init does not persist it yet, user echo does.
    resumed.handle_command(Command::prompt_text(CommandId::new("cmd-1"), "Branch"));
    let (id, _) = written(&mut resumed);
    assert_eq!(id, Some(CommandId::new("cmd-1")));
    feed(&mut resumed, &[init()]);
    resumed.drain_outputs();
    assert_eq!(resumed.pending_rewind(), Some(&cut));

    feed(
        &mut resumed,
        &[replay(
            PROMPT_1,
            json!([{"type": "text", "text": "Branch"}]),
        )],
    );
    resumed.drain_outputs();
    assert_eq!(resumed.pending_rewind(), None);
    let resumed = restart(&resumed);
    assert_eq!(resumed.pending_rewind(), None);
    let spec = resumed.headless_launch_spec(&resume).unwrap();
    assert!(!spec.args.iter().any(|arg| arg == "--resume-session-at"));
}

#[test]
fn a_boot_failure_on_a_missing_rewind_anchor_does_not_settle_the_cut_or_save_the_session() {
    let cut = Anchor::claude_uuid(CUT_ANCHOR);
    let mut resumed = adapter().with_pending_rewind(cut.clone());
    resumed.drain_outputs();

    let failed = json!({
        "type": "result",
        "subtype": "error_during_execution",
        "is_error": true,
        "num_turns": 0,
        "session_id": SESSION,
        "errors": [format!("No message found with message.uuid of: {CUT_ANCHOR}")],
    });
    feed(&mut resumed, &[failed]);
    let emitted = events(&mut resumed);
    assert!(matches!(
        emitted.last().map(|event| &event.kind),
        Some(EventKind::TurnFinished {
            outcome: TurnOutcome::Failed { error }
        }) if error.contains(CUT_ANCHOR)
    ));
    assert_eq!(resumed.pending_rewind(), Some(&cut));
    assert!(!resumed.has_saved_session());
}

#[test]
fn a_saved_state_from_before_rewind_and_fork_still_restores() {
    let adapter = ready();
    let mut blob = adapter.save_state().unwrap();
    let object = blob.payload.as_object_mut().unwrap();
    object.remove("held_commands");
    object.remove("held_messages");
    object.remove("session_saved");
    if let Some(identity) = object.get_mut("identity").and_then(Value::as_object_mut) {
        identity.remove("pending_rewind");
        identity.remove("fork_origin");
        identity.remove("restart_for_held");
        identity.remove("exit_requested");
    }
    let restored = ClaudeAdapter::restore_state(&blob).unwrap();
    assert_eq!(restored.pending_rewind(), None);
    assert!(restored.held_commands().is_empty());
    assert!(restored.has_saved_session());
}

#[test]
fn a_session_switch_clears_a_pending_rewind_and_withdrawn_prompts_release_a_deferred_exit() {
    let cut = Anchor::claude_uuid(CUT_ANCHOR);

    // Switching sessions via conversation_reset + init clears a pending rewind cut.
    let mut resumed = adapter().with_pending_rewind(cut.clone());
    let [request, ..] = startup(&mut resumed);
    feed(&mut resumed, &[initialize_response(&request["request_id"])]);
    resumed.drain_outputs();
    let new_session = "55555555-5555-4555-8555-555555555555";
    let mut next_init = init();
    next_init["session_id"] = json!(new_session);
    feed(
        &mut resumed,
        &[
            json!({"type": "conversation_reset", "user_message_uuid": null}),
            next_init,
        ],
    );
    resumed.drain_outputs();
    assert_eq!(resumed.pending_rewind(), None);

    // If RewindTo arrives while an unread prompt is in flight, dropping that prompt unread
    // makes the adapter idle and emits the deferred RequestExit.
    let mut waiting = prompted();
    waiting.handle_command(Command::new(
        CommandId::new("cmd-rewind"),
        CommandBody::RewindTo {
            anchor: cut.clone(),
        },
    ));
    assert_eq!(waiting.drain_outputs(), []);
    feed(
        &mut waiting,
        &[json!({"type": "command_lifecycle", "command_uuid": PROMPT_1, "state": "cancelled"})],
    );
    let outputs = waiting.drain_outputs();
    assert!(
        matches!(outputs.last(), Some(AdapterOutput::RequestExit(exit)) if !exit.force),
        "{outputs:?}"
    );

    // If an in-flight /clear switches sessions after RewindTo already held commands, the
    // pending rewind is cancelled with a warning and the process still requests exit so
    // Steady delivers the held commands to the next process instead of stranding them.
    let mut clearing = ready();
    clearing.handle_command(Command::new(
        CommandId::new("cmd-fresh"),
        CommandBody::FreshSession,
    ));
    let (_, clear_line) = written(&mut clearing);
    let clear_uuid = clear_line["uuid"].as_str().unwrap().to_owned();
    clearing.handle_command(Command::new(
        CommandId::new("cmd-rewind"),
        CommandBody::RewindTo { anchor: cut },
    ));
    clearing.handle_command(Command::prompt_text(CommandId::new("cmd-held"), "Next"));
    assert_eq!(clearing.drain_outputs(), []);
    assert_eq!(clearing.held_commands(), [CommandId::new("cmd-held")]);

    let mut clear_init = init();
    clear_init["session_id"] = json!(new_session);
    feed(
        &mut clearing,
        &[
            json!({"type": "conversation_reset", "user_message_uuid": clear_uuid}),
            clear_init,
            replay(&clear_uuid, json!([{"type": "text", "text": "/clear"}])),
            success(),
        ],
    );
    let outputs = clearing.drain_outputs();
    assert_eq!(clearing.pending_rewind(), None);
    assert!(
        outputs.iter().any(|output| matches!(
            output,
            AdapterOutput::Event { event }
                if matches!(event.kind, EventKind::Notice { level: NoticeLevel::Warning, .. })
        )),
        "{outputs:?}"
    );
    assert!(
        matches!(outputs.last(), Some(AdapterOutput::RequestExit(exit)) if !exit.force),
        "{outputs:?}"
    );
}

#[test]
fn cancelled_rewind_with_held_commands_keeps_holding_until_eof_and_emits_single_exit() {
    let cut = Anchor::claude_uuid(CUT_ANCHOR);
    let second_cut = Anchor::claude_uuid("00000000-0000-4000-8000-000000000055");
    let third_cut = Anchor::claude_uuid("00000000-0000-4000-8000-000000000066");
    let new_session = "55555555-5555-4555-8555-555555555555";
    let third_session = "66666666-6666-4666-8666-666666666666";

    // (1) After RequestExit fires for a cancelled rewind with held commands, further commands
    // arriving before EOF must still be held rather than written ahead of held_commands, and
    // a subsequent RewindTo must not emit a second RequestExit.
    let mut clearing = ready();
    clearing.handle_command(Command::new(
        CommandId::new("cmd-fresh"),
        CommandBody::FreshSession,
    ));
    let (_, clear_line) = written(&mut clearing);
    let clear_uuid = clear_line["uuid"].as_str().unwrap().to_owned();
    clearing.handle_command(Command::new(
        CommandId::new("cmd-rewind"),
        CommandBody::RewindTo {
            anchor: cut.clone(),
        },
    ));
    clearing.handle_command(Command::prompt_text(CommandId::new("cmd-held-1"), "First"));
    assert_eq!(clearing.drain_outputs(), []);

    let mut clear_init = init();
    clear_init["session_id"] = json!(new_session);
    feed(
        &mut clearing,
        &[
            json!({"type": "conversation_reset", "user_message_uuid": clear_uuid}),
            clear_init,
            replay(&clear_uuid, json!([{"type": "text", "text": "/clear"}])),
            success(),
        ],
    );
    let outputs = clearing.drain_outputs();
    let exits: Vec<_> = outputs
        .iter()
        .filter(|output| matches!(output, AdapterOutput::RequestExit(_)))
        .collect();
    assert_eq!(exits.len(), 1, "{outputs:?}");

    // Post-RequestExit commands before EOF are still held (including across StateBlob restore).
    clearing.handle_command(Command::prompt_text(CommandId::new("cmd-held-2"), "Second"));
    clearing.handle_command(Command::new(
        CommandId::new("cmd-held-3"),
        CommandBody::Steer {
            content: vec![ContentBlock::text("Steer")],
        },
    ));
    clearing.handle_command(Command::new(
        CommandId::new("cmd-held-4"),
        CommandBody::Rename {
            title: "Later".to_owned(),
        },
    ));
    assert_eq!(clearing.drain_outputs(), []);

    let mut restored = restart(&clearing);
    restored.handle_command(Command::new(
        CommandId::new("cmd-held-5"),
        CommandBody::SetModel {
            model: "claude-opus-4-6".to_owned(),
        },
    ));
    assert_eq!(restored.drain_outputs(), []);
    assert_eq!(
        restored.held_commands(),
        [
            CommandId::new("cmd-held-1"),
            CommandId::new("cmd-held-2"),
            CommandId::new("cmd-held-3"),
            CommandId::new("cmd-held-4"),
            CommandId::new("cmd-held-5"),
        ]
    );

    // A later RewindTo before EOF updates the pending cut without requesting exit twice.
    restored.handle_command(Command::new(
        CommandId::new("cmd-rewind-2"),
        CommandBody::RewindTo {
            anchor: second_cut.clone(),
        },
    ));
    assert_eq!(restored.drain_outputs(), []);
    assert_eq!(restored.pending_rewind(), Some(&second_cut));

    // (2) While restart_for_held is waiting for the in-flight Turn to end:
    // - another session switch emits no spurious "Skipped the pending Rewind" warning;
    // - a superseding RewindTo emits a single RequestExit with the new rewind reason, never a
    //   second exit with the stale cancelled-rewind reason.
    let mut busy = ready();
    busy.handle_command(Command::new(
        CommandId::new("cmd-fresh"),
        CommandBody::FreshSession,
    ));
    let (_, clear_line) = written(&mut busy);
    let clear_uuid = clear_line["uuid"].as_str().unwrap().to_owned();
    busy.handle_command(Command::new(
        CommandId::new("cmd-rewind"),
        CommandBody::RewindTo { anchor: cut },
    ));
    busy.handle_command(Command::prompt_text(CommandId::new("cmd-held"), "Queued"));
    assert_eq!(busy.drain_outputs(), []);

    let mut init_two = init();
    init_two["session_id"] = json!(new_session);
    feed(
        &mut busy,
        &[
            json!({"type": "conversation_reset", "user_message_uuid": clear_uuid}),
            init_two,
        ],
    );
    let first_switch = busy.drain_outputs();
    assert!(
        first_switch.iter().any(|output| matches!(
            output,
            AdapterOutput::Event { event }
                if matches!(event.kind, EventKind::Notice { level: NoticeLevel::Warning, .. })
        )),
        "{first_switch:?}"
    );
    assert!(
        !first_switch
            .iter()
            .any(|output| matches!(output, AdapterOutput::RequestExit(_))),
        "{first_switch:?}"
    );

    // Second session switch while restart_for_held is set must NOT warn about a pending Rewind.
    let mut init_three = init();
    init_three["session_id"] = json!(third_session);
    feed(
        &mut busy,
        &[
            json!({"type": "conversation_reset", "user_message_uuid": null}),
            init_three,
        ],
    );
    let second_switch = busy.drain_outputs();
    assert!(
        !second_switch.iter().any(|output| matches!(
            output,
            AdapterOutput::Event { event }
                if matches!(event.kind, EventKind::Notice { .. })
        )),
        "{second_switch:?}"
    );

    // Supersede restart_for_held with a new RewindTo before the Turn finishes.
    busy.handle_command(Command::new(
        CommandId::new("cmd-rewind-new"),
        CommandBody::RewindTo {
            anchor: second_cut.clone(),
        },
    ));
    assert_eq!(busy.drain_outputs(), []);
    let mut busy = restart(&busy);
    feed(
        &mut busy,
        &[
            replay(&clear_uuid, json!([{"type": "text", "text": "/clear"}])),
            success(),
        ],
    );
    let finish_outputs = busy.drain_outputs();
    let exits: Vec<_> = finish_outputs
        .iter()
        .filter_map(|output| match output {
            AdapterOutput::RequestExit(exit) => Some(exit),
            _ => None,
        })
        .collect();
    assert_eq!(exits.len(), 1, "{finish_outputs:?}");
    assert!(exits[0].reason.contains(&second_cut.value), "{exits:?}");

    // Another RewindTo after exit was requested still emits no duplicate RequestExit.
    busy.handle_command(Command::new(
        CommandId::new("cmd-rewind-third"),
        CommandBody::RewindTo {
            anchor: third_cut.clone(),
        },
    ));
    assert_eq!(busy.drain_outputs(), []);
    assert_eq!(busy.pending_rewind(), Some(&third_cut));
}

#[test]
fn withdraw_steer_removes_held_prompts_and_steers_without_touching_other_held_commands() {
    let mut adapter = prompted();
    feed(
        &mut adapter,
        &[
            init(),
            replay(PROMPT_1, json!([{"type": "text", "text": "Hi"}])),
        ],
    );
    adapter.drain_outputs();

    adapter.handle_command(Command::new(
        CommandId::new("cmd-rewind"),
        CommandBody::RewindTo {
            anchor: Anchor::claude_uuid(CUT_ANCHOR),
        },
    ));
    adapter.handle_command(Command::new(
        CommandId::new("cmd-steer"),
        CommandBody::Steer {
            content: vec![ContentBlock::text("Wait")],
        },
    ));
    adapter.handle_command(Command::prompt_text(
        CommandId::new("cmd-prompt"),
        "Follow up",
    ));
    adapter.handle_command(Command::new(
        CommandId::new("cmd-rename"),
        CommandBody::Rename {
            title: "Keep me".to_owned(),
        },
    ));
    adapter.handle_command(Command::new(
        CommandId::new("cmd-model"),
        CommandBody::SetModel {
            model: "claude-opus-4-6".to_owned(),
        },
    ));
    assert_eq!(adapter.drain_outputs(), []);
    assert_eq!(
        adapter.held_commands(),
        [
            CommandId::new("cmd-steer"),
            CommandId::new("cmd-prompt"),
            CommandId::new("cmd-rename"),
            CommandId::new("cmd-model"),
        ]
    );

    // Held message tracking survives StateBlob serialization.
    let mut restored = restart(&adapter);

    // Withdrawing a held Steer emits Withdrawn, writes nothing, and drops it from held_commands().
    restored.handle_command(Command::new(
        CommandId::new("cmd-withdraw-steer"),
        CommandBody::WithdrawSteer {
            steer: CommandId::new("cmd-steer"),
        },
    ));
    assert_eq!(
        restored.drain_outputs(),
        [AdapterOutput::Event {
            event: Event::new(EventKind::SteerWithdrawalFinished {
                steer: CommandId::new("cmd-steer"),
                outcome: WithdrawalOutcome::Withdrawn,
            }),
        }]
    );
    assert_eq!(
        restored.held_commands(),
        [
            CommandId::new("cmd-prompt"),
            CommandId::new("cmd-rename"),
            CommandId::new("cmd-model"),
        ]
    );

    // A second withdrawal of the same message reports AlreadyRead.
    restored.handle_command(Command::new(
        CommandId::new("cmd-withdraw-steer-again"),
        CommandBody::WithdrawSteer {
            steer: CommandId::new("cmd-steer"),
        },
    ));
    assert_eq!(
        restored.drain_outputs(),
        [AdapterOutput::Event {
            event: Event::new(EventKind::SteerWithdrawalFinished {
                steer: CommandId::new("cmd-steer"),
                outcome: WithdrawalOutcome::AlreadyRead,
            }),
        }]
    );

    // Withdrawing a held Prompt works the same way.
    restored.handle_command(Command::new(
        CommandId::new("cmd-withdraw-prompt"),
        CommandBody::WithdrawSteer {
            steer: CommandId::new("cmd-prompt"),
        },
    ));
    assert_eq!(
        restored.drain_outputs(),
        [AdapterOutput::Event {
            event: Event::new(EventKind::SteerWithdrawalFinished {
                steer: CommandId::new("cmd-prompt"),
                outcome: WithdrawalOutcome::Withdrawn,
            }),
        }]
    );
    assert_eq!(
        restored.held_commands(),
        [CommandId::new("cmd-rename"), CommandId::new("cmd-model")]
    );

    // WithdrawSteer cannot remove non-message held commands (Rename, SetModel).
    for non_message in ["cmd-rename", "cmd-model"] {
        restored.handle_command(Command::new(
            CommandId::new(format!("withdraw-{non_message}")),
            CommandBody::WithdrawSteer {
                steer: CommandId::new(non_message),
            },
        ));
        assert_eq!(
            restored.drain_outputs(),
            [AdapterOutput::Event {
                event: Event::new(EventKind::SteerWithdrawalFinished {
                    steer: CommandId::new(non_message),
                    outcome: WithdrawalOutcome::AlreadyRead,
                }),
            }]
        );
    }
    assert_eq!(
        restored.held_commands(),
        [CommandId::new("cmd-rename"), CommandId::new("cmd-model")]
    );

    // The removal persists across another StateBlob round-trip.
    let after_withdraw = restart(&restored);
    assert_eq!(
        after_withdraw.held_commands(),
        [CommandId::new("cmd-rename"), CommandId::new("cmd-model")]
    );
}

#[test]
fn api_retry_emits_a_warning_notice_inside_the_turn() {
    let mut adapter = ready();
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-1"), "Hi"));
    adapter.drain_outputs();

    // When the first request of a Turn is retried, Claude writes `api_retry` after `init` and
    // before the `user` replay.
    let mut turn_init = init();
    turn_init["user_message_uuids"] = json!([PROMPT_1]);
    let overloaded = json!({
        "type": "system",
        "subtype": "api_retry",
        "attempt": 1,
        "max_retries": 10,
        "retry_delay_ms": 2000,
        "error_status": 529,
        "error": "overloaded",
        "session_id": SESSION,
        "uuid": "00000000-0000-4000-8000-000000000010",
    });
    let rate_limited = json!({
        "type": "system",
        "subtype": "api_retry",
        "attempt": 2,
        "max_retries": 10,
        "retry_delay_ms": 508,
        "error_status": 429,
        "error": "rate_limit",
        "session_id": SESSION,
        "uuid": "00000000-0000-4000-8000-000000000011",
    });
    let server_error = json!({
        "type": "system",
        "subtype": "api_retry",
        "attempt": 1,
        "max_retries": 10,
        "retry_delay_ms": 1144,
        "error_status": 500,
        "error": "server_error",
        "session_id": SESSION,
        "uuid": "00000000-0000-4000-8000-000000000012",
    });
    let connection_error = json!({
        "type": "system",
        "subtype": "api_retry",
        "attempt": 1,
        "max_retries": 3,
        "retry_delay_ms": 1000,
        "error_status": null,
        "error": "unknown",
        "session_id": SESSION,
        "uuid": "00000000-0000-4000-8000-000000000013",
    });
    feed(
        &mut adapter,
        &[
            turn_init,
            overloaded,
            replay(PROMPT_1, json!([{"type": "text", "text": "Hi"}])),
            rate_limited,
            server_error,
            connection_error,
            success(),
        ],
    );

    let warning = |text: &str| {
        Event::new(EventKind::Notice {
            level: NoticeLevel::Warning,
            text: text.to_owned(),
        })
    };
    let emitted = events(&mut adapter);
    assert_eq!(
        emitted[..6],
        [
            Event::new(EventKind::TurnStarted {
                cause: TurnCause::Message,
            }),
            warning("Claude is overloaded · retrying in 2s"),
            user_message(Some("cmd-1"), PROMPT_1, "Hi"),
            warning("Claude hit a rate limit · retrying in 1s (attempt 2 of 10)"),
            warning("Claude's API returned 500 · retrying in 1s"),
            warning("Claude couldn't reach the API · retrying in 1s"),
        ]
    );
    assert!(matches!(
        emitted.last().map(|event| &event.kind),
        Some(EventKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        })
    ));
}

#[test]
fn prompt_suggestion_maps_to_suggested_reply_and_drops_subagent_or_blank() {
    let mut adapter = ready();
    feed(
        &mut adapter,
        &[
            json!({
                "type": "prompt_suggestion",
                "suggestion": "Write tests for hello.txt",
                "uuid": "00000000-0000-4000-8000-000000000020",
                "session_id": SESSION,
                "written_at": "2026-12-30T03:07:35.548Z",
            }),
            json!({
                "type": "prompt_suggestion",
                "suggestion": "Subagent via parent_tool_use_id",
                "parent_tool_use_id": "toolu_parent",
                "uuid": "00000000-0000-4000-8000-000000000021",
                "session_id": SESSION,
            }),
            json!({
                "type": "prompt_suggestion",
                "suggestion": "Subagent via agent_id",
                "agent_id": "agent-1",
                "uuid": "00000000-0000-4000-8000-000000000022",
                "session_id": SESSION,
            }),
            json!({
                "type": "prompt_suggestion",
                "suggestion": "   ",
                "uuid": "00000000-0000-4000-8000-000000000023",
                "session_id": SESSION,
            }),
            json!({
                "type": "prompt_suggestion",
                "suggestion": "Add a README",
                "uuid": "00000000-0000-4000-8000-000000000024",
                "session_id": SESSION,
            }),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [
            Event::new(EventKind::SuggestedReply {
                text: "Write tests for hello.txt".to_owned(),
            }),
            Event::new(EventKind::SuggestedReply {
                text: "Add a README".to_owned(),
            }),
        ]
    );
}

#[test]
fn headless_launch_injects_mcp_additively_with_named_allow_rules_and_keeps_profile_rules() {
    use std::collections::BTreeMap;
    use stead_harness::launch::McpServerSpec;

    let mut request = HeadlessLaunchRequest::new_session("/work").with_mcp_server(McpServerSpec {
        name: "stead".to_owned(),
        command: PathBuf::from("/usr/local/bin/steady"),
        args: vec!["mcp".to_owned()],
        env: BTreeMap::from([("STEAD_TEST".to_owned(), "1".to_owned())]),
        pre_approved_tools: vec!["link".to_owned(), "thread_read".to_owned()],
    });
    request.profile.extra_args = vec![
        "--mcp-config".to_owned(),
        "/profile/mcp.json".to_owned(),
        "--allowedTools".to_owned(),
        "Read".to_owned(),
        "--disallowedTools".to_owned(),
        "mcp__stead__link".to_owned(),
    ];

    let spec = adapter().headless_launch_spec(&request).unwrap();
    assert!(
        !spec.args.iter().any(|arg| arg == "--strict-mcp-config"),
        "headless launch must never pass --strict-mcp-config: {:?}",
        spec.args
    );
    // Profile's own MCP config, allow rules, and deny rules stay intact ahead of Stead's.
    assert_eq!(
        &spec.args[..6],
        [
            "--mcp-config",
            "/profile/mcp.json",
            "--allowedTools",
            "Read",
            "--disallowedTools",
            "mcp__stead__link",
        ]
    );
    let mcp_pos = spec
        .args
        .iter()
        .rposition(|arg| arg == "--mcp-config")
        .expect("Stead --mcp-config flag");
    assert!(mcp_pos > 0);
    let mcp_json: Value = serde_json::from_str(&spec.args[mcp_pos + 1]).expect("valid JSON");
    assert_eq!(
        mcp_json,
        json!({
            "mcpServers": {
                "stead": {
                    "type": "stdio",
                    "command": "/usr/local/bin/steady",
                    "args": ["mcp"],
                    "env": { "STEAD_TEST": "1" },
                }
            }
        })
    );
    let allow_pos = spec
        .args
        .iter()
        .rposition(|arg| arg == "--allowedTools")
        .expect("Stead --allowedTools flag");
    assert!(allow_pos > 2);
    let allow_val = &spec.args[allow_pos + 1];
    assert_eq!(allow_val, "mcp__stead__link,mcp__stead__thread_read");
    assert!(!allow_val.contains('*'), "must never use wildcard allow");

    // Without mcp_server, neither flag is injected.
    let disabled = adapter()
        .headless_launch_spec(&HeadlessLaunchRequest::new_session("/work"))
        .unwrap();
    assert!(!disabled.args.iter().any(|arg| arg == "--mcp-config"));
    assert!(!disabled.args.iter().any(|arg| arg == "--allowedTools"));
}

#[test]
fn init_mcp_server_failure_emits_mcp_server_rejected_once() {
    let mut adapter = ready().with_mcp_server("stead");

    // Connected or another server failing emits nothing.
    feed(
        &mut adapter,
        &[json!({
            "type": "system",
            "subtype": "init",
            "session_id": SESSION,
            "mcp_servers": [
                {"name": "other", "status": "failed"},
                {"name": "stead", "status": "connected"},
            ],
        })],
    );
    assert!(
        !events(&mut adapter)
            .iter()
            .any(|e| matches!(e.kind, EventKind::McpServerRejected { .. }))
    );

    // Failed stead server emits McpServerRejected once, even if a later init repeats it.
    let failed_init = json!({
        "type": "system",
        "subtype": "init",
        "session_id": SESSION,
        "mcp_servers": [
            {"name": "stead", "status": "failed"},
        ],
    });
    feed(&mut adapter, &[failed_init.clone(), failed_init]);
    let rejected: Vec<_> = events(&mut adapter)
        .into_iter()
        .filter(|e| matches!(e.kind, EventKind::McpServerRejected { .. }))
        .collect();
    assert_eq!(
        rejected,
        vec![Event::new(EventKind::McpServerRejected {
            server: "stead".to_owned(),
            reason: "Claude reported MCP server \"stead\" as failed".to_owned(),
        })]
    );
}
