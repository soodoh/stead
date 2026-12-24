//! Reusable local `$EDITOR` compare-and-swap edit flow.
//!
//! Callers implement [`CasTarget`] for what they edit (for example `steady.toml`, `config.toml`,
//! or a Workflow Store value), then call [`edit_with_editor`] (for CLI flows) or [`run_cas_edit`]
//! (when the caller supplies how to invoke the editor, such as a TUI page that suspends raw mode).

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// What the `$EDITOR` compare-and-swap flow loads and replaces.
pub trait CasTarget {
    /// Opaque revision token passed back on replacement.
    type Revision: Clone + Eq;

    /// Loads the current text and its revision.
    fn load(&mut self) -> Result<(Self::Revision, String), EditorError>;

    /// Replaces the target's text if it is still at `base`.
    fn replace(
        &mut self,
        base: &Self::Revision,
        text: &str,
    ) -> Result<SubmitResult<Self::Revision>, EditorError>;
}

/// Result of attempting [`CasTarget::replace`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitResult<R> {
    /// The target accepted the text and is now at this revision.
    ///
    /// Callers that need the stored text should call [`CasTarget::load`] again rather than
    /// assuming it matches what was submitted (for example, Steady moves credentials in
    /// `x-sensitive` settings into its secret store while writing).
    Saved(R),
    /// The target changed since `base`.
    Conflict {
        /// Human-readable description of the conflict.
        message: String,
    },
    /// The target rejected the submitted text (syntax or schema error).
    Invalid {
        /// Human-readable description of what is wrong, including line number when available.
        message: String,
    },
}

/// Outcome of a completed compare-and-swap edit session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditOutcome<R> {
    /// The changes were saved, yielding the new revision.
    Saved(R),
    /// No changes were made (or the user left reopened conflict content unchanged).
    Unchanged,
}

/// Why the editor is being reopened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteKind {
    /// The target changed concurrently since the edit started.
    Conflict,
    /// The target rejected the submitted text.
    Invalid,
}

/// Note shown when reopening the editor after a conflict or validation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReopenNote {
    /// Why the editor is being reopened.
    pub kind: NoteKind,
    /// Human-readable explanation from the target.
    pub message: String,
    /// Path to the user's unapplied draft when reopening after a conflict.
    pub previous_draft: Option<PathBuf>,
}

/// Options controlling the temp file and inline note formatting.
#[derive(Clone, Debug)]
pub struct EditorOptions {
    /// File name stem shown in the editor (for example `"steady"` or `"config"`).
    pub name: String,
    /// File extension without a leading dot (for example `"toml"` or `"json"`).
    pub extension: String,
    /// Line prefix for inline conflict/error banners (for example `"# "` for TOML).
    ///
    /// When `None`, no banner is inserted into the temp file; instead the [`ReopenNote`] is
    /// handed to the editor runner callback (or printed to stderr by [`edit_with_editor`]).
    pub comment_prefix: Option<String>,
}

impl EditorOptions {
    /// Standard options for a TOML file (`<name>.toml`) with `# ` comment banners.
    pub fn toml(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            extension: "toml".to_owned(),
            comment_prefix: Some("# ".to_owned()),
        }
    }
}

/// Why a compare-and-swap edit session failed.
#[derive(Debug)]
pub enum EditorError {
    /// Creating, writing, or reading the private temp file failed.
    TempFile(io::Error),
    /// Starting the editor failed.
    Launch {
        /// The editor command that failed to start.
        editor: String,
        /// The OS error.
        source: io::Error,
    },
    /// The editor exited with a non-zero status.
    EditorFailed(ExitStatus),
    /// After an `Invalid` rejection, the reopened file was saved without any edits.
    InvalidUnchanged(String),
    /// Loading from or saving to the [`CasTarget`] failed.
    Target(String),
}

impl fmt::Display for EditorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TempFile(error) => write!(f, "can't manage the temp file: {error}"),
            Self::Launch { editor, source } => write!(f, "can't run editor `{editor}`: {source}"),
            Self::EditorFailed(status) => write!(f, "editor exited with {status}"),
            Self::InvalidUnchanged(message) => {
                write!(f, "invalid content left unchanged: {message}")
            }
            Self::Target(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for EditorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TempFile(error) => Some(error),
            Self::Launch { source, .. } => Some(source),
            Self::EditorFailed(_) | Self::InvalidUnchanged(_) | Self::Target(_) => None,
        }
    }
}

/// Picks the editor command from `$EDITOR`, then `$VISUAL`, falling back to `"vi"`.
///
/// Empty or whitespace-only values are treated as unset.
pub fn resolve_editor(var: impl Fn(&str) -> Option<OsString>) -> String {
    for name in ["EDITOR", "VISUAL"] {
        if let Some(value) = var(name) {
            let text = value.to_string_lossy();
            if !text.trim().is_empty() {
                return text.into_owned();
            }
        }
    }
    "vi".to_owned()
}

/// Runs `editor` on `file`, returning its exit status.
///
/// An existing file path is executed directly (so paths containing spaces work without quoting);
/// otherwise `editor` is interpreted by `sh -c` with `file` passed safely as `$1` (so values such
/// as `code --wait` or `nvim -u NONE` work).
pub fn spawn_editor(editor: &str, file: &Path) -> io::Result<ExitStatus> {
    let mut command = if Path::new(editor).is_file() {
        let mut command = Command::new(editor);
        command.arg(file);
        command
    } else {
        // `$EDITOR` is user-controlled (as in git) and may include env prefixes or flags such as
        // `TERM=xterm vim` or `code --wait`; `file` is passed as `$1` so its path is never
        // interpreted by the shell. Avoid `exec`, which POSIX `sh` rejects before env assignments.
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("sh")
            .arg(file);
        command
    };
    command.status()
}

impl NoteKind {
    fn label(self) -> &'static str {
        match self {
            Self::Conflict => "Conflict",
            Self::Invalid => "Invalid",
        }
    }
}

/// Opens `target` in the resolved `$EDITOR` with compare-and-swap retry on conflict or invalid
/// content.
pub fn edit_with_editor<T: CasTarget>(
    target: &mut T,
    options: &EditorOptions,
) -> Result<EditOutcome<T::Revision>, EditorError> {
    let editor = resolve_editor(|name| std::env::var_os(name));
    run_cas_edit(target, options, |path, note| {
        if options.comment_prefix.is_none()
            && let Some(note) = note
        {
            print_note(&mut io::stderr(), note);
        }
        spawn_editor(&editor, path).map_err(|source| EditorError::Launch {
            editor: editor.clone(),
            source,
        })
    })
}

/// Runs the compare-and-swap edit loop against `target` using `run_editor` to edit the temp file.
///
/// On [`SubmitResult::Conflict`], the user's draft is preserved in a sibling file inside the same
/// private temp directory and the editor is reopened with the latest text and a [`ReopenNote`].
/// On [`SubmitResult::Invalid`], the editor is reopened with the user's draft and the error note.
pub fn run_cas_edit<T: CasTarget>(
    target: &mut T,
    options: &EditorOptions,
    mut run_editor: impl FnMut(&Path, Option<&ReopenNote>) -> Result<ExitStatus, EditorError>,
) -> Result<EditOutcome<T::Revision>, EditorError> {
    let stem = sanitize_component(&options.name, "edit");
    let extension = sanitize_component(options.extension.trim_start_matches('.'), "txt");
    let temp = PrivateTempDir::create(&stem).map_err(EditorError::TempFile)?;
    let edit_path = temp.dir.join(format!("{stem}.{extension}"));

    let (mut base, mut base_text) = target.load()?;
    let mut draft = base_text.clone();
    let mut note: Option<ReopenNote> = None;

    loop {
        let banner = note.as_ref().and_then(|note| {
            options
                .comment_prefix
                .as_deref()
                .map(|prefix| render_banner(prefix, note))
        });
        let mut initial =
            String::with_capacity(banner.as_deref().map_or(0, str::len) + draft.len());
        if let Some(banner) = &banner {
            initial.push_str(banner);
        }
        initial.push_str(&draft);
        write_private(&edit_path, initial.as_bytes()).map_err(EditorError::TempFile)?;

        let status = run_editor(&edit_path, note.as_ref())?;
        if !status.success() {
            return Err(EditorError::EditorFailed(status));
        }

        let edited = fs::read_to_string(&edit_path).map_err(EditorError::TempFile)?;
        if let Some(current_note) = &note
            && current_note.kind == NoteKind::Invalid
            && edited == initial
        {
            return Err(EditorError::InvalidUnchanged(current_note.message.clone()));
        }

        let candidate = match &banner {
            Some(banner) => edited.strip_prefix(banner.as_str()).unwrap_or(&edited),
            None => &edited,
        };
        if candidate == base_text {
            return Ok(EditOutcome::Unchanged);
        }

        match target.replace(&base, candidate)? {
            SubmitResult::Saved(revision) => return Ok(EditOutcome::Saved(revision)),
            SubmitResult::Conflict { message } => {
                let (new_base, latest_text) = target.load()?;
                let previous_draft = if candidate != latest_text {
                    let prev_path = temp.dir.join(format!("{stem}.previous.{extension}"));
                    write_private(&prev_path, candidate.as_bytes())
                        .ok()
                        .map(|()| prev_path)
                } else {
                    None
                };
                base = new_base;
                base_text = latest_text.clone();
                draft = latest_text;
                note = Some(ReopenNote {
                    kind: NoteKind::Conflict,
                    message,
                    previous_draft,
                });
            }
            SubmitResult::Invalid { message } => {
                draft = candidate.to_owned();
                note = Some(ReopenNote {
                    kind: NoteKind::Invalid,
                    message,
                    previous_draft: None,
                });
            }
        }
    }
}

fn render_banner(prefix: &str, note: &ReopenNote) -> String {
    let mut out = String::new();
    let label = note.kind.label();
    for (index, line) in note.message.lines().enumerate() {
        if index == 0 {
            out.push_str(prefix);
            out.push_str(label);
            out.push_str(": ");
            out.push_str(line);
        } else {
            out.push_str(prefix);
            out.push_str(line);
        }
        out.push('\n');
    }
    if let Some(prev) = &note.previous_draft {
        out.push_str(prefix);
        out.push_str("Your previous edit was saved to: ");
        out.push_str(&prev.display().to_string());
        out.push('\n');
    }
    out.push_str(prefix);
    match note.kind {
        NoteKind::Conflict => {
            out.push_str("Latest content is below. Save and exit to apply changes, or leave unchanged to cancel.\n");
        }
        NoteKind::Invalid => {
            out.push_str("Fix the issue below and save, or leave unchanged to cancel.\n");
        }
    }
    out
}

fn print_note(out: &mut impl Write, note: &ReopenNote) {
    let _ = writeln!(out, "stead: {}: {}", note.kind.label(), note.message);
    if let Some(prev) = &note.previous_draft {
        let _ = writeln!(out, "stead: previous edit saved to {}", prev.display());
    }
}

fn sanitize_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .collect();
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

struct PrivateTempDir {
    dir: PathBuf,
}

impl PrivateTempDir {
    fn create(stem: &str) -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir = base.join(format!("stead-{stem}-{pid}-{nanos}-{seq}"));
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self { dir }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not create a unique temporary directory",
        ))
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
