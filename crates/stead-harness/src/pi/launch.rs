//! The [`LaunchSpec`]s for pi, and what its one-shot prints.

use serde_json::Value;

use super::wire::{FAST_ID, Message, StopReason, WireEvent};
use crate::jsonl::{self, LineBuffer};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile, LaunchSpec,
    OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest, SignInLaunchRequest,
    StateFile,
};
use crate::model_option::ModelOptionValue;
use std::path::{Path, PathBuf};

/// The Stead pi extension.
const EXTENSION: &str = include_str!("../../pi-extension/stead.ts");
/// Where it goes in Steady's state directory.
const EXTENSION_PATH: &str = "pi/stead.ts";
/// The extension flag that enables Anthropic fast mode.
const FAST_FLAG: &str = "--stead-fast";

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

/// `pi --version` exits before it loads any extension, so it gets none.
pub(super) fn probe(request: &ProbeLaunchRequest) -> Result<LaunchSpec, LaunchError> {
    if request.probe != ProbeKind::Version {
        return Err(LaunchError::Unsupported(format!(
            "{:?} probe",
            request.probe
        )));
    }
    let mut spec = base(&request.cwd, &request.profile)?;
    spec.args.push("--version".to_owned());
    Ok(spec)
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

fn utf8(path: &PathBuf) -> Result<&str, LaunchError> {
    path.to_str()
        .ok_or_else(|| LaunchError::InvalidRequest(format!("{path:?} is not valid UTF-8")))
}
