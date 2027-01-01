//! The [`LaunchSpec`]s for `claude -p` and Claude's TUI, and what a one-shot prints.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{modes, wire};
use crate::capabilities::HarnessVersion;
use crate::event::{Anchor, AnchorKind, HarnessModel, NativeSessionId};
use crate::jsonl::{self, LineBuffer};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile, LaunchSpec, McpServerSpec,
    OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport,
    SignInLaunchRequest,
};

/// Flags every headless launch needs for the wire this adapter speaks.
const WIRE_FLAGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    // Print mode refuses stream-json output without it.
    "--verbose",
    "--include-partial-messages",
    "--replay-user-messages",
    // Without it a Subagent's messages only hold its tool calls and results.
    "--forward-subagent-text",
    // Without it Claude streams thinking blocks whose text is empty.
    "--thinking-display",
    "summarized",
    // Without it Claude denies what needs an approval, and has no way to ask a question.
    "--permission-prompt-tool",
    "stdio",
    // Without it Claude refuses to switch to full access later. It changes no other level.
    "--allow-dangerously-skip-permissions",
    // Without it Claude emits no `prompt_suggestion` message after a Turn.
    "--prompt-suggestions",
];

/// The variable that makes the ask tool tell the model when to give options a preview, and in
/// which format. Without it the tool still takes previews, but says nothing about them.
const QUESTION_PREVIEWS: (&str, &str) = ("CLAUDE_CODE_QUESTION_PREVIEW_FORMAT", "markdown");

/// The variable that turns off agent view, and with it background sessions.
const AGENT_VIEW_OFF: (&str, &str) = ("CLAUDE_CODE_DISABLE_AGENT_VIEW", "1");

/// Builds the launch spec for the session `own_id` that the adapter was created for.
pub(super) fn headless(
    own_id: &NativeSessionId,
    fork_origin: Option<&NativeSessionId>,
    pending_rewind: Option<&Anchor>,
    disable_system_prompt_snapshot: bool,
    request: &HeadlessLaunchRequest,
) -> Result<LaunchSpec, LaunchError> {
    check_session_uuid(own_id)?;
    let session_args = session_args(
        own_id,
        fork_origin,
        pending_rewind,
        disable_system_prompt_snapshot,
        &request.session,
    )?;

    let mut spec = base(&request.cwd, &request.profile)?;
    let stead_instructions = request
        .instructions
        .as_deref()
        .filter(|text| !text.is_empty());
    let merged_append_prompt = if let Some(stead) = stead_instructions {
        let (kept_args, profile_prompt) = split_append_system_prompt(&spec.args);
        spec.args = kept_args;
        combine_append_system_prompt(profile_prompt.as_deref(), Some(stead))
    } else {
        None
    };
    // Claude lets the last repeated flag win, so a profile can't change the wire or the level.
    spec.args.extend(WIRE_FLAGS.iter().map(ToString::to_string));
    let mode = modes::name(request.access_level);
    spec.args
        .extend(["--permission-mode".to_owned(), mode.to_owned()]);
    for (flag, value) in [("--model", &request.model), ("--effort", &request.effort)] {
        if let Some(value) = value {
            spec.args.extend([flag.to_owned(), value.clone()]);
        }
    }
    if let Some(mcp) = &request.mcp_server {
        append_mcp_args(&mut spec.args, mcp)?;
    }
    if let Some(prompt) = merged_append_prompt {
        spec.args
            .extend(["--append-system-prompt".to_owned(), prompt]);
    }
    spec.args.extend(session_args);
    // The question model holds Markdown, so a profile can't ask for another format.
    let (name, format) = QUESTION_PREVIEWS;
    spec.env.insert(name.to_owned(), format.to_owned());
    Ok(spec)
}

/// Removes `--append-system-prompt X` and `--append-system-prompt=X` flags from `extra_args`
/// (stopping at `--` and leaving `--append-system-prompt-file` untouched), returning the
/// remaining arguments and the last `--append-system-prompt` value if any.
fn split_append_system_prompt(extra_args: &[String]) -> (Vec<String>, Option<String>) {
    let mut kept = Vec::with_capacity(extra_args.len());
    let mut profile_prompt: Option<String> = None;
    let mut i = 0;
    while i < extra_args.len() {
        let arg = &extra_args[i];
        if arg == "--" {
            kept.extend_from_slice(&extra_args[i..]);
            break;
        }
        if arg == "--append-system-prompt" {
            if let Some(value) = extra_args.get(i + 1) {
                profile_prompt = Some(value.clone());
                i += 2;
                continue;
            }
        } else if let Some(value) = arg.strip_prefix("--append-system-prompt=") {
            profile_prompt = Some(value.to_owned());
            i += 1;
            continue;
        }
        kept.push(arg.clone());
        i += 1;
    }
    (kept, profile_prompt)
}

fn combine_append_system_prompt(profile: Option<&str>, stead: Option<&str>) -> Option<String> {
    let profile = profile.filter(|text| !text.is_empty());
    let stead = stead.filter(|text| !text.is_empty());
    match (profile, stead) {
        (Some(profile), Some(stead)) => Some(format!("{profile}\n\n{stead}")),
        (Some(profile), None) => Some(profile.to_owned()),
        (None, Some(stead)) => Some(stead.to_owned()),
        (None, None) => None,
    }
}

/// The effective `--append-system-prompt` text Claude receives for a profile's `extra_args` and
/// optional Stead `instructions`.
///
/// Mirrors Claude's rule that only the last `--append-system-prompt` wins and puts the profile's
/// text first and Stead's after it. Leaves `--append-system-prompt-file` untouched.
pub fn effective_append_system_prompt(
    extra_args: &[String],
    instructions: Option<&str>,
) -> Option<String> {
    let (_, profile_prompt) = split_append_system_prompt(extra_args);
    combine_append_system_prompt(profile_prompt.as_deref(), instructions)
}

/// Appends additive `--mcp-config` (never `--strict-mcp-config`) and per-tool `--allowedTools`
/// entries by explicit name (never a wildcard) for Stead's MCP server.
fn append_mcp_args(args: &mut Vec<String>, mcp: &McpServerSpec) -> Result<(), LaunchError> {
    let command = mcp.command.to_str().ok_or_else(|| {
        LaunchError::InvalidRequest(format!("MCP command {:?} is not valid UTF-8", mcp.command))
    })?;
    let mut entry = serde_json::Map::new();
    entry.insert("type".to_owned(), Value::String("stdio".to_owned()));
    entry.insert("command".to_owned(), Value::String(command.to_owned()));
    entry.insert("args".to_owned(), json!(mcp.args));
    if !mcp.env.is_empty() {
        entry.insert(
            "env".to_owned(),
            serde_json::to_value(&mcp.env).expect("MCP env map serializes"),
        );
    }
    let mut servers = serde_json::Map::new();
    servers.insert(mcp.name.clone(), Value::Object(entry));
    let config = json!({ "mcpServers": Value::Object(servers) });
    args.extend(["--mcp-config".to_owned(), config.to_string()]);
    if !mcp.pre_approved_tools.is_empty() {
        let rules: Vec<String> = mcp
            .pre_approved_tools
            .iter()
            .map(|tool| format!("mcp__{}__{tool}", mcp.name))
            .collect();
        args.extend(["--allowedTools".to_owned(), rules.join(",")]);
    }
    Ok(())
}

fn check_session_uuid(id: &NativeSessionId) -> Result<(), LaunchError> {
    if Uuid::try_parse(id.as_str()).is_err() {
        return Err(LaunchError::InvalidRequest(format!(
            "Claude session ids are UUIDs, but got {id:?}"
        )));
    }
    Ok(())
}

fn check_target_id(
    own_id: &NativeSessionId,
    requested: Option<&NativeSessionId>,
) -> Result<(), LaunchError> {
    if let Some(requested) = requested
        && requested != own_id
    {
        return Err(LaunchError::InvalidRequest(format!(
            "the adapter drives session {own_id}, not {requested}"
        )));
    }
    Ok(())
}

fn check_claude_anchor(anchor: &Anchor, what: &str) -> Result<(), LaunchError> {
    if anchor.kind != AnchorKind::ClaudeUuid {
        return Err(LaunchError::Unsupported(format!(
            "{what} at a {:?} anchor",
            anchor.kind
        )));
    }
    if anchor.value.is_empty() {
        return Err(LaunchError::InvalidRequest(format!(
            "{what} anchor must not be empty"
        )));
    }
    Ok(())
}

fn session_args(
    own_id: &NativeSessionId,
    fork_origin: Option<&NativeSessionId>,
    pending_rewind: Option<&Anchor>,
    disable_system_prompt_snapshot: bool,
    session: &HeadlessSession,
) -> Result<Vec<String>, LaunchError> {
    match session {
        HeadlessSession::New { session_id } => {
            if let Some(parent) = fork_origin {
                return Err(LaunchError::InvalidRequest(format!(
                    "the adapter forks session {parent}, so it cannot launch a new session"
                )));
            }
            if pending_rewind.is_some() {
                return Err(LaunchError::InvalidRequest(
                    "cannot apply a pending rewind cut to a new session".to_owned(),
                ));
            }
            check_target_id(own_id, session_id.as_ref())?;
            Ok(vec!["--session-id".to_owned(), own_id.to_string()])
        }
        HeadlessSession::Resume { session_id } => {
            if let Some(parent) = fork_origin {
                return Err(LaunchError::InvalidRequest(format!(
                    "the adapter forks session {parent}, so it cannot resume without forking"
                )));
            }
            check_target_id(own_id, Some(session_id))?;
            let mut args = vec!["--resume".to_owned(), own_id.to_string()];
            if let Some(anchor) = pending_rewind {
                check_claude_anchor(anchor, "native Rewind")?;
                args.extend(["--resume-session-at".to_owned(), anchor.value.clone()]);
            }
            if disable_system_prompt_snapshot {
                args.extend(["--system-prompt-snapshot".to_owned(), "off".to_owned()]);
            }
            Ok(args)
        }
        HeadlessSession::Fork {
            parent_session_id,
            at,
            session_id,
        } => {
            if pending_rewind.is_some() {
                return Err(LaunchError::InvalidRequest(
                    "cannot apply a pending rewind cut to a forked session".to_owned(),
                ));
            }
            check_target_id(own_id, session_id.as_ref())?;
            let Some(expected) = fork_origin else {
                return Err(LaunchError::InvalidRequest(format!(
                    "construct the adapter with ClaudeAdapter::with_fork_origin({parent_session_id}) \
                     to launch a native Fork"
                )));
            };
            if expected != parent_session_id {
                return Err(LaunchError::InvalidRequest(format!(
                    "the adapter forks session {expected}, not {parent_session_id}"
                )));
            }
            check_session_uuid(parent_session_id)?;
            if parent_session_id == own_id {
                return Err(LaunchError::InvalidRequest(format!(
                    "a forked Claude session needs a new session id, not {own_id}"
                )));
            }
            let mut args = vec![
                "--resume".to_owned(),
                parent_session_id.to_string(),
                "--fork-session".to_owned(),
            ];
            if let Some(anchor) = at {
                check_claude_anchor(anchor, "native Fork")?;
                args.extend(["--resume-session-at".to_owned(), anchor.value.clone()]);
            }
            args.extend(["--session-id".to_owned(), own_id.to_string()]);
            if disable_system_prompt_snapshot {
                args.extend(["--system-prompt-snapshot".to_owned(), "off".to_owned()]);
            }
            Ok(args)
        }
    }
}

/// The interactive TUI, for signing in.
pub(super) fn sign_in(request: &SignInLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    let mut spec = base(&request.cwd, &request.profile)?;
    let (name, value) = AGENT_VIEW_OFF;
    spec.env.insert(name.to_owned(), value.to_owned());
    Ok(spec)
}

/// Flags that answer a single `initialize` control request without running user or project
/// hooks, starting MCP servers, or writing a session file.
const MODELS_PROBE_FLAGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--safe-mode",
    "--strict-mcp-config",
];

/// Request ids sent for [`ProbeKind::Models`].
const MODELS_REQUEST_ID: &str = "stead-models";
const SETTINGS_REQUEST_ID: &str = "stead-settings";

/// `claude --version` (needs no login) or `claude -p --safe-mode` for `initialize`'s `models`
/// and `get_settings`'s `applied.model`.
pub(super) fn probe(request: &ProbeLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    let mut spec = base(&request.cwd, &request.profile)?;
    match request.probe {
        ProbeKind::Version => spec.args.push("--version".to_owned()),
        ProbeKind::Models => spec
            .args
            .extend(MODELS_PROBE_FLAGS.iter().map(ToString::to_string)),
        ProbeKind::Usage => {
            return Err(LaunchError::Unsupported(format!(
                "{:?} probe",
                request.probe
            )));
        }
    }
    Ok(spec)
}

pub(super) fn probe_stdin(probe: ProbeKind) -> Vec<u8> {
    match probe {
        ProbeKind::Models => {
            let mut bytes = jsonl::line(&wire::control_request(
                MODELS_REQUEST_ID,
                &json!({"subtype": "initialize"}),
            ));
            bytes.extend_from_slice(&jsonl::line(&wire::control_request(
                SETTINGS_REQUEST_ID,
                &json!({"subtype": "get_settings"}),
            )));
            bytes
        }
        ProbeKind::Version | ProbeKind::Usage => Vec::new(),
    }
}

pub(super) fn parse_probe(probe: ProbeKind, stdout: &[u8]) -> Result<ProbeReport, OutputError> {
    match probe {
        ProbeKind::Version => HarnessVersion::find_in(&String::from_utf8_lossy(stdout))
            .map(|version| ProbeReport::Version {
                version: version.to_string(),
            })
            .ok_or_else(|| OutputError::Malformed("it has no version".to_owned())),
        ProbeKind::Models => parse_models(stdout),
        ProbeKind::Usage => Err(OutputError::Unsupported("Usage probe".to_owned())),
    }
}

#[derive(Deserialize)]
struct ProbeControlMessage {
    #[serde(rename = "type")]
    kind: String,
    response: Option<wire::ControlResponse>,
}

/// Whitelisted model fields from Claude's `initialize` response; the rest of the response is
/// ignored so account details, commands, or settings are never parsed or returned.
#[derive(Deserialize)]
struct ProbeInitializeResponse {
    models: Option<Vec<ProbeModel>>,
}

#[derive(Deserialize)]
struct ProbeModel {
    value: String,
    #[serde(default, rename = "resolvedModel")]
    resolved_model: Option<String>,
    #[serde(default, rename = "displayName")]
    display_name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "supportsEffort")]
    supports_effort: Option<bool>,
    #[serde(default, rename = "supportedEffortLevels")]
    supported_effort_levels: Option<Vec<String>>,
}

/// Whitelisted `applied.model` field from Claude's `get_settings` response; all other user
/// settings, sources, and environment values in that response are ignored.
#[derive(Deserialize)]
struct ProbeSettingsResponse {
    applied: Option<ProbeAppliedSettings>,
}

#[derive(Deserialize)]
struct ProbeAppliedSettings {
    model: Option<String>,
}

fn parse_models(stdout: &[u8]) -> Result<ProbeReport, OutputError> {
    let mut responses = Vec::new();
    if let Ok(value) = serde_json::from_slice::<Value>(stdout)
        && let Ok(msg) = ProbeControlMessage::deserialize(value)
        && msg.kind == "control_response"
        && let Some(response) = msg.response
    {
        responses.push(response);
    } else {
        let mut lines = LineBuffer::default();
        let mut complete = lines.push(stdout);
        complete.push(lines.take());
        for line in complete {
            let Some(value) = jsonl::parse(&line) else {
                continue;
            };
            if let Ok(msg) = ProbeControlMessage::deserialize(value)
                && msg.kind == "control_response"
                && let Some(response) = msg.response
            {
                responses.push(response);
            }
        }
    }

    fn control_request_id(response: &wire::ControlResponse) -> &str {
        match response {
            wire::ControlResponse::Success { request_id, .. }
            | wire::ControlResponse::Error { request_id, .. } => request_id.as_str(),
        }
    }

    let init_pos = responses
        .iter()
        .position(|response| control_request_id(response) == MODELS_REQUEST_ID)
        .or_else(|| {
            responses
                .iter()
                .position(|response| control_request_id(response) != SETTINGS_REQUEST_ID)
        })
        .ok_or_else(|| OutputError::Malformed("it has no initialize response".to_owned()))?;
    let init_response = responses.remove(init_pos);

    let applied_model = responses
        .into_iter()
        .find(|response| control_request_id(response) == SETTINGS_REQUEST_ID)
        .and_then(|response| match response {
            wire::ControlResponse::Success {
                response: Some(payload),
                ..
            } => serde_json::from_value::<ProbeSettingsResponse>(payload)
                .ok()
                .and_then(|settings| settings.applied)
                .and_then(|applied| applied.model)
                .map(|model| model.trim().to_owned())
                .filter(|model| !model.is_empty()),
            _ => None,
        });

    let payload = match init_response {
        wire::ControlResponse::Success { response, .. } => response
            .ok_or_else(|| OutputError::Malformed("initialize response is empty".to_owned()))?,
        wire::ControlResponse::Error { error, .. } => {
            return Err(OutputError::Failed(
                error.unwrap_or_else(|| "initialize failed".to_owned()),
            ));
        }
    };

    let init: ProbeInitializeResponse = serde_json::from_value(payload).map_err(|_| {
        OutputError::Malformed("initialize models have unexpected shape".to_owned())
    })?;
    let raw_models = init
        .models
        .ok_or_else(|| OutputError::Malformed("initialize response has no models".to_owned()))?;

    let mut models = Vec::with_capacity(raw_models.len());
    let mut resolved_models: Vec<Option<String>> = Vec::with_capacity(raw_models.len());
    for entry in raw_models {
        let id = entry.value.trim().to_owned();
        if id.is_empty() {
            continue;
        }
        let name = entry
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| id.clone(), str::to_owned);
        let description = entry
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let effort_levels = match (entry.supports_effort, entry.supported_effort_levels) {
            (Some(false), _) | (None, None) => Some(Vec::new()),
            (_, Some(levels)) => Some(levels),
            (Some(true), None) => None,
        };
        let resolved = entry
            .resolved_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        models.push(HarnessModel {
            id,
            name,
            description,
            effort_levels,
            default_effort: None,
        });
        resolved_models.push(resolved);
    }
    // Map `applied.model`, which carries only the resolved id, to a listed id:
    // 1. An exact `value` match, such as a pinned model id.
    // 2. The last entry, if it resolves to that model: Claude appends the configured model when
    //    it isn't a standard entry, and `opusplan` resolves to the same model as `sonnet`.
    // 3. The first entry that resolves to it, so `"default"` wins over an alias of the same model.
    let default_model = applied_model.as_deref().and_then(|applied| {
        models
            .iter()
            .find(|model| model.id == applied)
            .or_else(|| {
                let resolves = |resolved: &Option<String>| resolved.as_deref() == Some(applied);
                if resolved_models.last().is_some_and(resolves) {
                    return models.last();
                }
                models.get(resolved_models.iter().position(resolves)?)
            })
            .map(|model| model.id.clone())
    });
    Ok(ProbeReport::Models {
        models,
        default_model,
    })
}

/// Flags that keep a one-shot to answering its prompt: nothing set up for the project or the
/// user, no tools, no commands and no session left behind.
const ONE_SHOT_FLAGS: &[&str] = &[
    "-p",
    "--output-format",
    "json",
    "--no-session-persistence",
    "--safe-mode",
    "--strict-mcp-config",
    "--disable-slash-commands",
    "--tools",
    "",
];

pub(super) fn one_shot(request: &OneShotLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    let mut spec = base(&request.cwd, &request.profile)?;
    spec.args
        .extend(ONE_SHOT_FLAGS.iter().map(ToString::to_string));
    // Claude would read a file that an `@` in the prompt names into it.
    spec.env.insert(
        "CLAUDE_CODE_DISABLE_FILE_MENTIONS".to_owned(),
        "1".to_owned(),
    );
    // And would take one that starts with `/` for a command.
    let prompt = if request.prompt.starts_with('/') {
        format!(" {}", request.prompt)
    } else {
        request.prompt.clone()
    };
    spec.args.extend([
        "--model".to_owned(),
        request.model.clone(),
        "--".to_owned(),
        prompt,
    ]);
    Ok(spec)
}

/// The line that a one-shot prints.
#[derive(Deserialize)]
#[serde(tag = "type", rename = "result")]
struct OneShotResult {
    #[serde(default)]
    subtype: String,
    #[serde(default)]
    is_error: bool,
    result: Option<String>,
}

pub(super) fn parse_one_shot(stdout: &[u8]) -> Result<String, OutputError> {
    let mut lines = LineBuffer::default();
    let mut complete = lines.push(stdout);
    complete.push(lines.take());
    let answer = complete
        .iter()
        .rev()
        .filter_map(|line| OneShotResult::deserialize(jsonl::parse(line)?).ok())
        .next()
        .ok_or_else(|| OutputError::Malformed("it has no result".to_owned()))?;
    let text = answer.result.unwrap_or_default().trim().to_owned();
    // An API error is a `success` with `is_error` set, and the error as its text.
    if answer.is_error || answer.subtype != "success" {
        let error = Some(text).filter(|text| !text.is_empty());
        return Err(OutputError::Failed(error.unwrap_or(answer.subtype)));
    }
    if text.is_empty() {
        return Err(OutputError::Malformed("the answer has no text".to_owned()));
    }
    Ok(text)
}

/// What the profile sets. Its arguments come first.
fn base(cwd: &Path, profile: &LaunchProfile) -> Result<LaunchSpec, LaunchError> {
    let binary = profile.binary.clone().unwrap_or_else(|| "claude".into());
    let mut spec = LaunchSpec::new(binary, cwd);
    spec.args.clone_from(&profile.extra_args);
    spec.env.clone_from(&profile.env);
    if let Some(home) = &profile.home_dir {
        let home = home.to_str().ok_or_else(|| {
            LaunchError::InvalidRequest(format!("home directory {home:?} is not valid UTF-8"))
        })?;
        spec.env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), home.to_owned());
    }
    Ok(spec)
}
