//! The [`LaunchSpec`]s for pi, and what its one-shot prints.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use super::wire::{FAST_ID, Message, StopReason, WireEvent};
use crate::capabilities::HarnessVersion;
use crate::event::HarnessModel;
use crate::jsonl::{self, LineBuffer};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile, LaunchSpec, McpServerSpec,
    OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest, ProbeReport,
    SignInLaunchRequest, StateFile,
};
use crate::model_option::ModelOptionValue;

/// The Stead pi extension.
const EXTENSION: &str = include_str!("../../pi-extension/stead.ts");
/// Where it goes in Steady's state directory.
const EXTENSION_PATH: &str = "pi/stead.ts";
/// The extension flag that enables Anthropic fast mode.
const FAST_FLAG: &str = "--stead-fast";
/// The extension flag carrying Stead's injected MCP server configuration JSON.
const MCP_FLAG: &str = "--stead-mcp";
/// The extension flag carrying Stead's instructions text for `systemPromptOptions.sections`.
const INSTRUCTIONS_FLAG: &str = "--stead-instructions";

/// Flags that keep a one-shot to answering its prompt. The profile's extensions stay on, because
/// they can provide the model.
const ONE_SHOT_FLAGS: &[&str] = &[
    "--print",
    "--mode",
    "json",
    "--no-session",
    "--no-tools",
    "--no-mcp",
    "--no-skills",
    "--no-prompt-templates",
    "--no-context-files",
];

pub(super) fn headless(
    own: &HeadlessSession,
    request: &HeadlessLaunchRequest,
) -> Result<LaunchSpec, LaunchError> {
    if request.session != *own {
        return Err(LaunchError::InvalidRequest(format!(
            "the adapter drives {own:?}, not {:?}",
            request.session
        )));
    }
    let mut spec = with_extension(&request.cwd, &request.profile, request.state_dir.as_deref())?;
    spec.args.extend(["--mode".to_owned(), "rpc".to_owned()]);
    if let Some(trusted) = request.project_trust {
        spec.args
            .push(if trusted { "--approve" } else { "--no-approve" }.to_owned());
    }
    for (flag, value) in [("--model", &request.model), ("--thinking", &request.effort)] {
        if let Some(value) = value {
            spec.args.extend([flag.to_owned(), value.clone()]);
        }
    }
    for (id, value) in &request.model_options {
        match (id.as_str(), value) {
            (FAST_ID, ModelOptionValue::Switch(true)) => spec.args.push(FAST_FLAG.to_owned()),
            (FAST_ID, ModelOptionValue::Switch(false)) => {}
            _ => {
                return Err(LaunchError::Unsupported(format!(
                    "model option {id}={value:?}"
                )));
            }
        }
    }
    if let Some(mcp) = &request.mcp_server {
        append_mcp_flag(&mut spec.args, mcp)?;
    }
    if let Some(instructions) = request
        .instructions
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        // Pass as `--flag=value` so pi's CLI parser never mistakes text starting with `-` or `@`
        // for a separate flag or file reference.
        spec.args
            .push(format!("{INSTRUCTIONS_FLAG}={instructions}"));
    }
    let session_flags = match own {
        HeadlessSession::New { session_id } => vec![("--session-id", session_id.as_ref())],
        // `--session-id` would quietly start an empty session if this one is gone.
        HeadlessSession::Resume { session_id } => vec![("--session", Some(session_id))],
        // pi can only fork a whole session here. The adapter then cuts it at the anchor.
        HeadlessSession::Fork {
            parent_session_id,
            session_id,
            ..
        } => vec![
            ("--fork", Some(parent_session_id)),
            ("--session-id", session_id.as_ref()),
        ],
    };
    for (flag, id) in session_flags {
        if let Some(id) = id {
            spec.args.extend([flag.to_owned(), id.to_string()]);
        }
    }
    Ok(spec)
}

/// The TUI, for signing in. The Stead pi extension does nothing for that, so it gets none.
pub(super) fn sign_in(request: &SignInLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    base(&request.cwd, &request.profile)
}

pub(super) fn one_shot(request: &OneShotLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    let mut spec = with_extension(&request.cwd, &request.profile, request.state_dir.as_deref())?;
    spec.args
        .extend(ONE_SHOT_FLAGS.iter().map(ToString::to_string));
    // pi would take one that starts with `@` for a file, and one with `/` for a command.
    let prompt = if request.prompt.starts_with(['@', '/']) {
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

/// Flags that start pi's RPC loop long enough to answer `get_available_models` and `get_state`
/// without creating a session file. User extensions stay enabled because they can register models.
const MODELS_PROBE_FLAGS: &[&str] = &[
    "--mode",
    "rpc",
    "--no-session",
    "--no-tools",
    "--no-mcp",
    "--no-skills",
    "--no-prompt-templates",
    "--no-context-files",
];

/// Request ids sent for [`ProbeKind::Models`].
const MODELS_REQUEST_ID: &str = "stead-models";
const STATE_REQUEST_ID: &str = "stead-state";

/// Canonical pi thinking levels, matching `@earendil-works/pi-ai`'s `EXTENDED_THINKING_LEVELS`.
const EXTENDED_THINKING_LEVELS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// pi's default thinking level when none is configured (`DEFAULT_THINKING_LEVEL`).
const DEFAULT_THINKING_LEVEL: &str = "medium";

/// `pi --version` or a no-session RPC probe (`get_available_models` + `get_state`), neither of
/// which needs the Stead pi extension.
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
            let mut bytes = jsonl::line(&json!({
                "id": MODELS_REQUEST_ID,
                "type": "get_available_models",
            }));
            bytes.extend(jsonl::line(&json!({
                "id": STATE_REQUEST_ID,
                "type": "get_state",
            })));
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
struct RpcResponse {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    command: Option<String>,
    success: bool,
    #[serde(default)]
    data: Value,
    #[serde(default)]
    error: Option<String>,
}

/// Whitelisted fields of `get_available_models.data`; provider headers, base URLs, and other
/// metadata are ignored.
#[derive(Deserialize)]
struct AvailableModelsData {
    models: Vec<AvailableModel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AvailableModel {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    thinking_level_map: Option<BTreeMap<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeStateData {
    #[serde(default)]
    model: Option<ProbeStateModel>,
    #[serde(default)]
    thinking_level: Option<String>,
}

#[derive(Deserialize)]
struct ProbeStateModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    reasoning: Option<bool>,
}

fn parse_models(stdout: &[u8]) -> Result<ProbeReport, OutputError> {
    let mut responses = Vec::new();
    if let Ok(value) = serde_json::from_slice::<Value>(stdout)
        && let Ok(resp) = RpcResponse::deserialize(value)
        && resp.kind == "response"
    {
        responses.push(resp);
    } else {
        let mut lines = LineBuffer::default();
        let mut complete = lines.push(stdout);
        complete.push(lines.take());
        for line in complete {
            let Some(value) = jsonl::parse(&line) else {
                continue;
            };
            if let Ok(resp) = RpcResponse::deserialize(value)
                && resp.kind == "response"
            {
                responses.push(resp);
            }
        }
    }

    let models_resp = responses
        .iter()
        .find(|resp| {
            resp.command.as_deref() == Some("get_available_models")
                || resp.id.as_deref() == Some(MODELS_REQUEST_ID)
        })
        .ok_or_else(|| {
            OutputError::Malformed("it has no get_available_models response".to_owned())
        })?;
    if !models_resp.success {
        return Err(OutputError::Failed(
            models_resp
                .error
                .clone()
                .unwrap_or_else(|| "get_available_models failed".to_owned()),
        ));
    }

    let available: AvailableModelsData =
        serde_json::from_value(models_resp.data.clone()).map_err(|_| {
            OutputError::Malformed("get_available_models response has unexpected shape".to_owned())
        })?;

    let state = responses
        .iter()
        .find(|resp| {
            resp.success
                && (resp.command.as_deref() == Some("get_state")
                    || resp.id.as_deref() == Some(STATE_REQUEST_ID))
        })
        .and_then(|resp| serde_json::from_value::<ProbeStateData>(resp.data.clone()).ok());

    let default_model = state
        .as_ref()
        .and_then(|state| state.model.as_ref())
        .and_then(|model| canonical_model_id(model.provider.as_deref(), model.id.as_deref()?));

    let base_thinking = state
        .as_ref()
        .filter(|state| {
            state
                .model
                .as_ref()
                .is_some_and(|model| model.reasoning == Some(true))
        })
        .and_then(|state| state.thinking_level.as_deref())
        .map(str::trim)
        .filter(|level| !level.is_empty())
        .unwrap_or(DEFAULT_THINKING_LEVEL);

    let mut models = Vec::with_capacity(available.models.len());
    for entry in available.models {
        let Some(id) = canonical_model_id(entry.provider.as_deref(), &entry.id) else {
            continue;
        };
        let name = entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| entry.id.trim().to_owned(), str::to_owned);
        let levels = supported_thinking_levels(entry.reasoning, entry.thinking_level_map.as_ref());
        let default_effort = clamp_thinking_level(&levels, base_thinking);
        models.push(HarnessModel {
            id,
            name,
            description: None,
            effort_levels: Some(levels),
            default_effort,
        });
    }

    Ok(ProbeReport::Models {
        models,
        default_model,
    })
}

fn canonical_model_id(provider: Option<&str>, id: &str) -> Option<String> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let provider = provider.map(str::trim).filter(|p| !p.is_empty());
    Some(match provider {
        Some(provider) => format!("{provider}/{id}"),
        None => id.to_owned(),
    })
}

/// Computes supported pi thinking levels using `@earendil-works/pi-ai`'s
/// `getSupportedThinkingLevels` rules:
/// - `reasoning: false` -> `["off"]`
/// - `null` in `thinkingLevelMap` marks a level unsupported
/// - `xhigh` and `max` require a non-null entry in `thinkingLevelMap`
fn supported_thinking_levels(
    reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Value>>,
) -> Vec<String> {
    if !reasoning {
        return vec!["off".to_owned()];
    }
    EXTENDED_THINKING_LEVELS
        .iter()
        .filter(|&&level| {
            let mapped = thinking_level_map.and_then(|map| map.get(level));
            if matches!(mapped, Some(Value::Null)) {
                return false;
            }
            if matches!(level, "xhigh" | "max") {
                return mapped.is_some();
            }
            true
        })
        .map(|&level| level.to_owned())
        .collect()
}

/// Clamps `requested` into `available` following `@earendil-works/pi-ai`'s `clampThinkingLevel`:
/// exact match, else first supported level at or above `requested`, else nearest below.
fn clamp_thinking_level(available: &[String], requested: &str) -> Option<String> {
    if available.is_empty() {
        return None;
    }
    if available.iter().any(|level| level == requested) {
        return Some(requested.to_owned());
    }
    let Some(index) = EXTENDED_THINKING_LEVELS
        .iter()
        .position(|&level| level == requested)
    else {
        return available.first().cloned();
    };
    for &level in &EXTENDED_THINKING_LEVELS[index..] {
        if available.iter().any(|supported| supported == level) {
            return Some(level.to_owned());
        }
    }
    for &level in EXTENDED_THINKING_LEVELS[..index].iter().rev() {
        if available.iter().any(|supported| supported == level) {
            return Some(level.to_owned());
        }
    }
    available.first().cloned()
}

/// The text of the last answer in a one-shot's JSON event stream.
pub(super) fn parse_one_shot(stdout: &[u8]) -> Result<String, OutputError> {
    let mut lines = LineBuffer::default();
    let mut complete = lines.push(stdout);
    complete.push(lines.take());
    let answer = complete
        .iter()
        .rev()
        .filter_map(|line| serde_json::from_value::<WireEvent>(jsonl::parse(line)?).ok())
        .find_map(|event| match event {
            WireEvent::MessageEnd {
                message: Message::Assistant(answer),
            } => Some(answer),
            _ => None,
        })
        .ok_or_else(|| OutputError::Malformed("it has no answer".to_owned()))?;
    if let Some(StopReason::Error | StopReason::Aborted) = answer.stop_reason {
        let error = answer.error_message.unwrap_or_else(|| "no reason".into());
        return Err(OutputError::Failed(error));
    }
    let texts: Vec<&str> = answer
        .content
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect();
    let text = texts.concat().trim().to_owned();
    if text.is_empty() {
        return Err(OutputError::Malformed("the answer has no text".to_owned()));
    }
    Ok(text)
}

/// A launch that loads the Stead pi extension from Steady's state directory. It comes before any
/// other extension, because pi takes the first of several tools with the same name.
fn with_extension(
    cwd: &Path,
    profile: &LaunchProfile,
    state_dir: Option<&Path>,
) -> Result<LaunchSpec, LaunchError> {
    let state_dir = state_dir.ok_or_else(|| {
        LaunchError::InvalidRequest(
            "pi needs Steady's state directory, for the Stead pi extension".to_owned(),
        )
    })?;
    let extension = state_dir.join(EXTENSION_PATH);
    let mut spec = base(cwd, profile)?;
    let flag = ["--extension".to_owned(), utf8(&extension)?.to_owned()];
    spec.args.splice(..0, flag);
    spec.state_files.push(StateFile {
        relative_path: EXTENSION_PATH.into(),
        contents: EXTENSION.to_owned(),
    });
    Ok(spec)
}

/// What the profile sets. The arguments that set the wire come after its own, because pi lets the
/// last repeated flag win.
fn base(cwd: &Path, profile: &LaunchProfile) -> Result<LaunchSpec, LaunchError> {
    let binary = profile.binary.clone().unwrap_or_else(|| "pi".into());
    let mut spec = LaunchSpec::new(binary, cwd);
    spec.args.clone_from(&profile.extra_args);
    spec.env.clone_from(&profile.env);
    if let Some(home) = &profile.home_dir {
        spec.env
            .insert("PI_CODING_AGENT_DIR".to_owned(), utf8(home)?.to_owned());
    }
    Ok(spec)
}

fn append_mcp_flag(args: &mut Vec<String>, mcp: &McpServerSpec) -> Result<(), LaunchError> {
    let command = utf8(&mcp.command)?;
    let mut obj = serde_json::Map::new();
    obj.insert("name".to_owned(), Value::String(mcp.name.clone()));
    obj.insert("command".to_owned(), Value::String(command.to_owned()));
    obj.insert("args".to_owned(), json!(mcp.args));
    if !mcp.env.is_empty() {
        obj.insert(
            "env".to_owned(),
            serde_json::to_value(&mcp.env).expect("MCP env map serializes"),
        );
    }
    args.extend([MCP_FLAG.to_owned(), Value::Object(obj).to_string()]);
    Ok(())
}

fn utf8(path: &PathBuf) -> Result<&str, LaunchError> {
    path.to_str()
        .ok_or_else(|| LaunchError::InvalidRequest(format!("{path:?} is not valid UTF-8")))
}
