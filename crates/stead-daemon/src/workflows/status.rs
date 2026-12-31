//! What a load of the workflows folder came to: the active Workflows, and the load error in
//! [Needs you](crate::needs_you).

use std::fmt;
use std::path::Path;

use serde::Serialize;
use serde_json::{Map, json};
use stead_engine::{DefinitionError, LoadError, LoadedFolder, ModuleError};
use stead_protocol::Timestamp;

use crate::database::{Database, workflows};
use crate::needs_you::{self, Content, Kind, NewItem, Owner};

/// The id of the Needs you item, of which there is one at most.
const NEEDS_YOU_ID: &str = "workflow_load_error";
/// The most problems that the item lists.
const MAX_PROBLEMS: usize = 50;
/// The longest message of a problem that the item lists, in bytes.
const MAX_MESSAGE_LEN: usize = 2000;

/// Something that is wrong with the Workflows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Problem {
    /// The file it is in, by its path in the workflows folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) file: Option<String>,
    /// The line there, from 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) line: Option<u32>,
    /// The column there, from 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) column: Option<u32>,
    /// What is wrong.
    pub(super) message: String,
}

impl Problem {
    /// A problem that no one file has.
    pub(super) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    fn in_file(file: &str, message: impl fmt::Display) -> Self {
        Self {
            file: Some(file.to_owned()),
            ..Self::new(message.to_string())
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(file) = &self.file {
            f.write_str(file)?;
            if let Some(line) = self.line {
                write!(f, ":{line}")?;
                if let Some(column) = self.column {
                    write!(f, ":{column}")?;
                }
            }
            f.write_str(": ")?;
        }
        f.write_str(&self.message)
    }
}

/// Why the Workflows are refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LoadFailure {
    /// What is wrong, which is one thing at least.
    problems: Vec<Problem>,
    /// Whether it can go away without a change to the Workflows, such as a missing `tsc`.
    pub(super) can_pass: bool,
}

impl LoadFailure {
    /// The failure with these problems, if there are any.
    pub(super) fn of(problems: Vec<Problem>) -> Option<Self> {
        (!problems.is_empty()).then_some(Self {
            problems,
            can_pass: false,
        })
    }

    /// The failure to check the Workflows at all, for a reason that isn't in them.
    pub(super) fn to_check(message: String) -> Self {
        Self {
            problems: vec![Problem::new(message)],
            can_pass: true,
        }
    }
}

impl fmt::Display for LoadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, problem) in self.problems.iter().enumerate() {
            if index > 0 {
                f.write_str("\n")?;
            }
            problem.fmt(f)?;
        }
        Ok(())
    }
}

impl From<Problem> for LoadFailure {
    fn from(problem: Problem) -> Self {
        Self {
            problems: vec![problem],
            can_pass: false,
        }
    }
}

impl From<LoadError> for LoadFailure {
    fn from(error: LoadError) -> Self {
        let problem = match &error {
            LoadError::Module(
                ModuleError::NodeBuiltin { importer, .. }
                | ModuleError::ExternalImport { importer, .. }
                | ModuleError::EscapesRoot { importer, .. }
                | ModuleError::NotFound { importer, .. },
            ) if is_users_module(importer) => Problem::in_file(importer, &error),
            LoadError::Module(ModuleError::Strip(strip)) => Problem::in_file(&strip.file, &error),
            LoadError::Module(_) => Problem::new(error.to_string()),
            LoadError::Definition(
                DefinitionError::MissingDefaultExport { entry }
                | DefinitionError::InvalidDefaultExport { entry, .. }
                | DefinitionError::InvalidDefinition { entry, .. },
            )
            | LoadError::Runtime { entry, .. } => Problem::in_file(entry, &error),
            LoadError::DuplicateWorkflow { second_entry, .. } => {
                Problem::in_file(second_entry, &error)
            }
            LoadError::Script { entry, error } => match error
                .frames
                .iter()
                .find(|frame| is_users_module(&frame.file))
            {
                Some(frame) => Problem {
                    line: frame.line,
                    column: frame.column,
                    ..Problem::in_file(&frame.file, error)
                },
                None => Problem::in_file(entry, error),
            },
        };
        problem.into()
    }
}

/// Whether a module that the engine names is a file of the user's. Those are all `.ts` files. The
/// others are the `stead` module's, the engine's own and an `eval`'s, such as `<input>`.
fn is_users_module(name: &str) -> bool {
    name.ends_with(".ts")
}

/// Makes the Workflows that were `loaded` from `folder` the active ones and withdraws the load
/// error, or has Needs you say why they are refused. Returns whether the database took it.
pub(super) fn publish(
    database: &Database,
    folder: &Path,
    loaded: Result<LoadedFolder, LoadFailure>,
    now: Timestamp,
) -> bool {
    let written = match loaded {
        Ok(loaded) => {
            let count = loaded.workflows().len();
            tracing::info!(folder = %folder.display(), count, "Workflows loaded");
            database.write(move |tx| {
                workflows::replace_definitions(tx, &loaded)?;
                needs_you::resolve(tx, NEEDS_YOU_ID, now)?;
                Ok(Ok(()))
            })
        }
        Err(error) => {
            tracing::error!(folder = %folder.display(), %error, "the Workflows are refused; the last good ones stay");
            let item = item(folder, error);
            database.write(move |tx| needs_you::put(tx, item, now))
        }
    };
    match written {
        Ok(Ok(())) => true,
        Ok(Err(_)) => {
            tracing::error!("the Workflows' load error is too large for Needs you");
            true
        }
        Err(error) => {
            tracing::error!(%error, "cannot save what loading the Workflows came to");
            false
        }
    }
}

/// The Needs you item for `error`. Its `file` and `line` are where the first problem is.
fn item(folder: &Path, error: LoadFailure) -> NewItem {
    let summary = error.to_string();
    let mut problems = error.problems;
    let first = problems.iter().find(|problem| problem.file.is_some());
    let mut details = Map::new();
    let file = first
        .and_then(|problem| problem.file.as_ref())
        .map_or_else(|| folder.to_path_buf(), |file| folder.join(file));
    details.insert("file".to_owned(), file.display().to_string().into());
    if let Some(line) = first.and_then(|problem| problem.line) {
        details.insert("line".to_owned(), line.into());
    }
    let left_out = problems.len().saturating_sub(MAX_PROBLEMS);
    problems.truncate(MAX_PROBLEMS);
    for problem in &mut problems {
        if problem.message.len() > MAX_MESSAGE_LEN {
            let end = problem.message.floor_char_boundary(MAX_MESSAGE_LEN);
            problem.message.truncate(end);
            problem.message.push('…');
        }
    }
    if left_out > 0 {
        problems.push(Problem::new(format!("and {left_out} more")));
    }
    details.insert("errors".to_owned(), json!(problems));
    NewItem {
        id: NEEDS_YOU_ID.to_owned(),
        kind: Kind::WORKFLOW_LOAD_ERROR,
        owner: Owner::Environment,
        content: Content {
            title: "The workflows were refused".to_owned(),
            summary: Some(summary),
            details,
        },
    }
}
