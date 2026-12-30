//! The [`LaunchSpec`]s for `claude -p` and Claude's TUI, and what a one-shot prints.

use std::path::Path;

use serde::Deserialize;
use uuid::Uuid;

use super::modes;
use crate::event::{Anchor, AnchorKind, NativeSessionId};
use crate::jsonl::{self, LineBuffer};
use crate::launch::{
    HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchProfile, LaunchSpec,
    OneShotLaunchRequest, OutputError, ProbeKind, ProbeLaunchRequest, SignInLaunchRequest,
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
    request: &HeadlessLaunchRequest,
) -> Result<LaunchSpec, LaunchError> {
    check_session_uuid(own_id)?;
    let session_args = session_args(own_id, fork_origin, pending_rewind, &request.session)?;

    let mut spec = base(&request.cwd, &request.profile)?;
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
    spec.args.extend(session_args);
    // The question model holds Markdown, so a profile can't ask for another format.
    let (name, format) = QUESTION_PREVIEWS;
    spec.env.insert(name.to_owned(), format.to_owned());
    Ok(spec)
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

/// `claude --version`, which needs no login.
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
