//! The headless [`LaunchSpec`] for `claude -p`.

use uuid::Uuid;

use super::modes;
use crate::event::NativeSessionId;
use crate::launch::{HeadlessLaunchRequest, HeadlessSession, LaunchError, LaunchSpec};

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
    // Without it Claude streams thinking blocks whose text is empty.
    "--thinking-display",
    "summarized",
    // Without it Claude denies what needs an approval, and has no way to ask a question.
    "--permission-prompt-tool",
    "stdio",
    // Without it Claude refuses to switch to full access later. It changes no other level.
    "--allow-dangerously-skip-permissions",
];

/// The variable that makes the ask tool tell the model when to give options a preview, and in
/// which format. Without it the tool still takes previews, but says nothing about them. It has
/// no flag. The Agent SDK sets it from its `toolConfig.askUserQuestion.previewFormat`.
const QUESTION_PREVIEWS: (&str, &str) = ("CLAUDE_CODE_QUESTION_PREVIEW_FORMAT", "markdown");

/// Builds the launch spec for the session `own_id` that the adapter was created for.
pub(super) fn headless(
    own_id: &NativeSessionId,
    request: &HeadlessLaunchRequest,
) -> Result<LaunchSpec, LaunchError> {
    let (flag, requested_id) = match &request.session {
        HeadlessSession::New { session_id } => ("--session-id", session_id.as_ref()),
        HeadlessSession::Resume { session_id } => ("--resume", Some(session_id)),
        HeadlessSession::Fork { .. } => {
            return Err(LaunchError::Unsupported("native Fork".to_owned()));
        }
    };
    if let Some(requested) = requested_id
        && requested != own_id
    {
        return Err(LaunchError::InvalidRequest(format!(
            "the adapter drives session {own_id}, not {requested}"
        )));
    }
    if Uuid::try_parse(own_id.as_str()).is_err() {
        return Err(LaunchError::InvalidRequest(format!(
            "Claude session ids are UUIDs, but got {own_id:?}"
        )));
    }

    let binary = request
        .profile
        .binary
        .clone()
        .unwrap_or_else(|| "claude".into());
    let mut spec = LaunchSpec::new(binary, request.cwd.clone());
    // Claude lets the last repeated flag win, so a profile can't change the wire or the level.
    spec.args.clone_from(&request.profile.extra_args);
    spec.args.extend(WIRE_FLAGS.iter().map(ToString::to_string));
    let mode = modes::name(request.access_level);
    spec.args
        .extend(["--permission-mode".to_owned(), mode.to_owned()]);
    spec.args.extend([flag.to_owned(), own_id.to_string()]);
    spec.env.clone_from(&request.profile.env);
    // The question model holds Markdown, so a profile can't ask for another format.
    let (name, format) = QUESTION_PREVIEWS;
    spec.env.insert(name.to_owned(), format.to_owned());
    if let Some(home) = &request.profile.home_dir {
        let home = home.to_str().ok_or_else(|| {
            LaunchError::InvalidRequest(format!("home directory {home:?} is not valid UTF-8"))
        })?;
        spec.env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), home.to_owned());
    }
    Ok(spec)
}
