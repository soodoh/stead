//! Turns a `terminal_open` request into what [`Terminals`](super::Terminals) spawns, and keeps the
//! input files that go with such requests.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, RequestError};
use stead_protocol::terminal::{
    MAX_INPUT_FILE_LEN, MAX_INPUT_FILE_NAME_LEN, TerminalId, TerminalInputFile, TerminalKind,
    TerminalOpen, TerminalOpenPlacement,
};
use stead_protocol::thread_log::ThreadId;

use crate::database::open_items::TerminalPlacement;
use crate::database::terminals::TerminalCommand;
use crate::database::{projects as db_projects, threads as db_threads};
use crate::paths;
use crate::worktrees::worktree_failed;

use super::{Context, SpawnTerminal};

struct ResolvedOpenOwner {
    project_id: Option<ProjectId>,
    thread_id: Option<ThreadId>,
    cwd: PathBuf,
}

/// Validates and resolves a wire [`TerminalOpen`] request into a [`SpawnTerminal`] plan and an
/// optional validated [`TerminalInputFile`].
pub(super) fn prepare_open(
    context: &Context,
    wire: TerminalOpen,
) -> rusqlite::Result<Result<(SpawnTerminal, Option<TerminalInputFile>), RequestError>> {
    if wire.ephemeral && wire.placement.is_some() {
        return Ok(Err(invalid_placement(
            "an ephemeral Terminal cannot be placed in Open items",
        )));
    }
    if !wire.ephemeral && wire.placement.is_none() {
        return Ok(Err(invalid_placement(
            "a non-ephemeral Terminal requires a placement",
        )));
    }
    if let Some(cmd) = &wire.command
        && cmd.trim().is_empty()
    {
        return Ok(Err(RequestError {
            code: ErrorCode::InvalidCommand,
            message: "a Terminal command cannot be blank".to_owned(),
            details: None,
        }));
    }
    if let Some(file) = &wire.input_file
        && let Err(error) = validate_input_file(file, wire.command.is_some())
    {
        return Ok(Err(error));
    }

    let ResolvedOpenOwner {
        project_id,
        thread_id,
        cwd,
    } = match resolve_open_owner_and_cwd(context, &wire)? {
        Ok(resolved) => resolved,
        Err(error) => return Ok(Err(error)),
    };

    if let Err(reason) = context.worktrees.bring_back(thread_id.as_ref(), &cwd) {
        return Ok(Err(worktree_failed(reason)));
    }
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Ok(Err(RequestError {
            code: ErrorCode::InvalidCwd,
            message: "the cwd isn't an absolute path to a directory".to_owned(),
            details: None,
        }));
    }

    let placement = match wire.placement {
        Some(TerminalOpenPlacement::ConversationPane) => Some(TerminalPlacement::ConversationPane),
        Some(TerminalOpenPlacement::NewTab { position }) => Some(TerminalPlacement::NewTab {
            position: position.into(),
            tab_id: None,
            name: None,
        }),
        Some(TerminalOpenPlacement::Split {
            terminal_id,
            direction,
        }) => Some(TerminalPlacement::Split {
            target: terminal_id,
            direction,
        }),
        Some(_) => {
            return Ok(Err(invalid_placement(
                "unsupported Terminal placement kind",
            )));
        }
        None => None,
    };

    let (kind, command) = match wire.command {
        Some(command) => (
            TerminalKind::Command,
            TerminalCommand::ShellCommand { command },
        ),
        None => (TerminalKind::Shell, TerminalCommand::Shell),
    };

    Ok(Ok((
        SpawnTerminal {
            project_id,
            thread_id,
            cwd,
            kind,
            command,
            ephemeral: wire.ephemeral,
            on_exit: wire.on_exit,
            size: None,
            placement,
            on_ended: None,
        },
        wire.input_file,
    )))
}

/// Resolves the owner Project/Thread and `cwd` (explicit, else Thread directory/Worktree, else
/// Project root, else `$HOME`) for a wire `terminal_open` request.
fn resolve_open_owner_and_cwd(
    context: &Context,
    wire: &TerminalOpen,
) -> rusqlite::Result<Result<ResolvedOpenOwner, RequestError>> {
    let explicit_project = match &wire.project_id {
        Some(project_id) => {
            let Some(project) = context
                .database
                .read(|conn| db_projects::get(conn, project_id))?
            else {
                return Ok(Err(RequestError {
                    code: ErrorCode::UnknownProject,
                    message: "there is no such Project".to_owned(),
                    details: None,
                }));
            };
            Some(project)
        }
        None => None,
    };

    let thread = match &wire.thread_id {
        Some(thread_id) => {
            let Some(meta) = context
                .database
                .read(|conn| db_threads::metadata(conn, thread_id))?
            else {
                return Ok(Err(RequestError {
                    code: ErrorCode::UnknownThread,
                    message: "there is no such Thread".to_owned(),
                    details: None,
                }));
            };
            let thread = meta.thread;
            if let Some(project) = &explicit_project
                && thread.project_id.as_ref() != Some(&project.id)
            {
                return Ok(Err(RequestError {
                    code: ErrorCode::UnknownThread,
                    message: "the Thread does not belong to this Project".to_owned(),
                    details: None,
                }));
            }
            if meta.archived_at.is_some() {
                return Ok(Err(super::spawn_failed(
                    super::ARCHIVED_THREAD_REFUSAL.to_owned(),
                )));
            }
            Some(thread)
        }
        None => None,
    };

    if !wire.ephemeral && thread.is_none() {
        return Ok(Err(invalid_placement(
            "placing a Terminal in a layout requires a Thread",
        )));
    }

    let resolved_project_id = match (&explicit_project, &thread) {
        (Some(project), _) => Some(project.id.clone()),
        (None, Some(thread)) => thread.project_id.clone(),
        (None, None) => None,
    };

    if !wire.ephemeral && resolved_project_id.is_none() {
        return Ok(Err(RequestError {
            code: ErrorCode::UnknownProject,
            message: "a non-ephemeral Terminal must belong to a Project".to_owned(),
            details: None,
        }));
    }

    // Precedence: explicit `cwd`, else Thread directory/Worktree, else Project root, else `$HOME`.
    let cwd = if let Some(explicit) = &wire.cwd {
        PathBuf::from(explicit)
    } else if let Some(thread) = &thread {
        PathBuf::from(&thread.cwd)
    } else if let Some(project) = &explicit_project {
        PathBuf::from(&project.path)
    } else {
        match (context.profiles.variables)("HOME").filter(|home| !home.is_empty()) {
            Some(home) => PathBuf::from(home),
            None => {
                return Ok(Err(RequestError {
                    code: ErrorCode::InvalidCwd,
                    message: "no cwd was given and HOME is not set".to_owned(),
                    details: None,
                }));
            }
        }
    };

    Ok(Ok(ResolvedOpenOwner {
        project_id: resolved_project_id,
        thread_id: thread.map(|thread| thread.id),
        cwd,
    }))
}

fn validate_input_file(file: &TerminalInputFile, has_command: bool) -> Result<(), RequestError> {
    if !has_command {
        return Err(invalid_input_file(
            "an input file requires a command to substitute `{file}` into",
        ));
    }
    if file.bytes.len() > MAX_INPUT_FILE_LEN {
        return Err(invalid_input_file(format!(
            "input file exceeds the {MAX_INPUT_FILE_LEN}-byte limit"
        )));
    }
    let name = &file.name;
    if name.trim().is_empty() || name.len() > MAX_INPUT_FILE_NAME_LEN {
        return Err(invalid_input_file(format!(
            "input file name must be non-blank and at most {MAX_INPUT_FILE_NAME_LEN} bytes"
        )));
    }
    if name == "."
        || name == ".."
        || name
            .bytes()
            .any(|b| b == b'/' || b == b'\\' || b < 0x20 || b == 0x7f)
    {
        return Err(invalid_input_file(
            "input file name must be a single safe filename without path separators or control characters",
        ));
    }
    Ok(())
}

/// Owns a freshly created mode-`0600` input file until transferred to a running `PtyRunner`.
/// Dropping it while armed deletes the file so failed spawns never leak files in the runtime dir.
pub(super) struct InputFileGuard(Option<PathBuf>);

impl InputFileGuard {
    pub(super) fn path(&self) -> &Path {
        self.0
            .as_deref()
            .expect("InputFileGuard still armed when queried")
    }

    pub(super) fn disarm(&mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for InputFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            remove_file_if_present(&path);
        }
    }
}

pub(super) fn write_input_file(
    dir: &Path,
    terminal_id: &TerminalId,
    input: &TerminalInputFile,
) -> io::Result<InputFileGuard> {
    paths::ensure_private_dir(dir)?;
    let path = dir.join(format!("{}-{}", terminal_id.as_str(), input.name));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    // Guard immediately after creation so any write or permission error deletes the partial file.
    let guard = InputFileGuard(Some(path.clone()));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    file.write_all(&input.bytes)?;
    file.flush()?;
    Ok(guard)
}

/// Quotes `path` as a single shell word safe for `<shell> -lc` substitution.
pub(super) fn shell_quote(path: &str, shell: &Path) -> String {
    let is_fish = shell
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "fish");
    let mut out = String::with_capacity(path.len() + 2);
    out.push('\'');
    for ch in path.chars() {
        match ch {
            '\'' => out.push_str("'\\''"),
            '\\' if is_fish => out.push_str("\\\\"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

pub(super) fn remove_file_if_present(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %error, "cannot delete Terminal input file");
    }
}

pub(super) fn remove_input_files_for_terminal(dir: &Path, terminal_id: &TerminalId) {
    let prefix = format!("{}-", terminal_id.as_str());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
        {
            remove_file_if_present(&entry.path());
        }
    }
}

pub(super) fn sweep_stale_input_files(dir: &Path, active: &HashSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !active.contains(&path) {
            remove_file_if_present(&path);
        }
    }
}

pub(super) fn invalid_placement(message: impl Into<String>) -> RequestError {
    RequestError {
        code: ErrorCode::InvalidPlacement,
        message: message.into(),
        details: None,
    }
}

fn invalid_input_file(message: impl Into<String>) -> RequestError {
    RequestError {
        code: ErrorCode::InvalidInputFile,
        message: message.into(),
        details: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_quoted_for_the_shell_that_reads_it() {
        let path = r"/run/it's $HOME\n";
        for (shell, quoted) in [
            ("/bin/sh", r"'/run/it'\''s $HOME\n'"),
            // A backslash escapes another one between fish's single quotes, unlike in POSIX.
            ("/usr/bin/fish", r"'/run/it'\''s $HOME\\n'"),
        ] {
            assert_eq!(shell_quote(path, Path::new(shell)), quoted, "{shell}");
        }
    }
}
