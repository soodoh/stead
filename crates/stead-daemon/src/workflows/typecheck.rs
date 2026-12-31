//! Type-checking Workflows with TypeScript's `tsc`, against the types of the `stead` module.
//!
//! A release has the pinned `tsc` and `stead.d.ts` under `libexec/stead/`, which
//! `mise run dist:tsc` fills. `workflows.tsc` names another `tsc`.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use stead_engine::{LoadError, ModuleError};

use super::editor::{self, CONFIG_NAME, DECLARATIONS_NAME};
use super::status::{LoadFailure, Problem};
use crate::paths;
use crate::profile::{Variables, expand_home, find_on_path};
use crate::projects::git::output_cancellable;
use crate::upgrade::Upgrader;

/// The name of the compiler.
const TSC_NAME: &str = "tsc";
/// How long a check may take. It takes far less, also on a busy machine.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The types that a build has which isn't installed with any.
const OWN_DECLARATIONS: &str = include_str!("../../../../packages/workflow/src/stead.d.ts");

/// The types of the `stead` module that ship with `steady_binary`.
pub(super) fn declarations(steady_binary: &Path) -> String {
    shipped(steady_binary)
        .find_map(|dir| fs::read_to_string(dir.join(DECLARATIONS_NAME)).ok())
        .unwrap_or_else(|| OWN_DECLARATIONS.to_owned())
}

/// The `tsc` to check with: the one that `setting` names, or else the one that ships with
/// `steady_binary`. A dev build ships with none, so it also takes one that is on PATH.
pub(super) fn find_tsc(
    setting: Option<&str>,
    steady_binary: &Path,
    variables: &Variables,
) -> Result<PathBuf, LoadFailure> {
    if let Some(setting) = setting {
        let tsc = expand_home(setting, variables);
        if tsc.is_absolute() && tsc.is_file() {
            return Ok(tsc);
        }
        return Err(LoadFailure::to_check(format!(
            "there is no `tsc` at `{setting}`, which `workflows.tsc` names by its absolute path"
        )));
    }
    let shipped = shipped(steady_binary).map(|dir| dir.join(TSC_NAME));
    let on_path = || {
        let is_dev_build = cfg!(debug_assertions);
        find_on_path(TSC_NAME, &variables("PATH").filter(|_| is_dev_build)?)
    };
    shipped
        .into_iter()
        .find(|tsc| tsc.is_file())
        .or_else(on_path)
        .ok_or_else(|| {
            LoadFailure::to_check(
                "there is no `tsc` to type-check with; `workflows.tsc` can name one, or \
                 `workflows.typecheck = false` turns the check off"
                    .to_owned(),
            )
        })
}

/// Where what ships with `steady_binary` can be.
fn shipped(steady_binary: &Path) -> impl Iterator<Item = PathBuf> {
    paths::binary_paths(steady_binary)
        .into_iter()
        .flat_map(|binary| {
            let dirs = binary.parent().map(paths::libexec_dirs);
            dirs.into_iter().flatten().collect::<Vec<_>>()
        })
}

/// What a check takes, apart from the files.
pub(super) struct TypeCheck<'a> {
    /// The compiler.
    pub(super) tsc: &'a Path,
    /// The real path of the workflows folder.
    pub(super) root: &'a Path,
    /// A directory for what the compiler is told. It isn't in the workflows folder, whose files
    /// for editors anybody can change, and which may be read-only.
    pub(super) work_dir: &'a Path,
    /// The types of the `stead` module.
    pub(super) declarations: &'a str,
}

impl TypeCheck<'_> {
    /// Checks the `files` in the workflows folder, with all that they import.
    pub(super) fn run(
        &self,
        files: impl Iterator<Item = PathBuf>,
        upgrader: &Upgrader,
        is_stopping: &dyn Fn() -> bool,
    ) -> Result<(), LoadFailure> {
        // JSON can't name a path that isn't UTF-8.
        if self.root.to_str().is_none() {
            let root = self.root.display();
            return Err(LoadFailure::to_check(format!(
                "`tsc` can't check a workflows folder with a non-UTF-8 path: {root}"
            )));
        }
        let files = files.map(|file| {
            let path = self.root.join(file).into_os_string().into_string();
            path.map_err(|path| {
                LoadError::Module(ModuleError::InvalidUtf8Path { path: path.into() })
            })
        });
        let files = std::iter::once(Ok(DECLARATIONS_NAME.to_owned()))
            .chain(files)
            .collect::<Result<Vec<_>, _>>()?;
        let config = json!({
            "compilerOptions": editor::compiler_options(),
            "files": files,
        });
        let config_path = self.work_dir.join(CONFIG_NAME);
        editor::write_if_stale(&self.work_dir.join(DECLARATIONS_NAME), self.declarations)
            .and_then(|()| editor::write_if_stale(&config_path, &config.to_string()))
            .map_err(|error| {
                let dir = self.work_dir.display();
                LoadFailure::to_check(format!("cannot write what `tsc` reads in {dir}: {error}"))
            })?;
        let mut command = Command::new(self.tsc);
        command
            .args(["--noEmit", "--pretty", "false", "--project"].map(OsStr::new))
            .arg(&config_path)
            // It names files relative to this.
            .current_dir(self.root)
            .stdin(Stdio::null());
        let deadline = Instant::now() + TIMEOUT;
        let output = output_cancellable(
            command,
            TSC_NAME,
            Some(deadline),
            true,
            Some(upgrader),
            is_stopping,
        )
        .map_err(LoadFailure::to_check)?;
        if output.status.success() {
            return Ok(());
        }
        let printed = String::from_utf8_lossy(&output.stdout);
        Err(LoadFailure::of(problems(&printed)).unwrap_or_else(|| {
            let printed = format!("{printed}{}", String::from_utf8_lossy(&output.stderr));
            let (status, printed) = (output.status, printed.trim());
            LoadFailure::to_check(format!("`tsc` failed with {status}: {printed}"))
        }))
    }
}

/// The errors that `tsc` printed. Each starts a line, as `<file>(<line>,<column>): error TS<code>:
/// <message>` or without its place, and indented lines after that say more of it.
fn problems(printed: &str) -> Vec<Problem> {
    let mut problems: Vec<Problem> = Vec::new();
    for line in printed.lines() {
        if line.starts_with(' ') {
            if let Some(problem) = problems.last_mut() {
                problem.message.push('\n');
                problem.message.push_str(line);
            }
        } else if let Some(message) = line.strip_prefix("error ") {
            problems.push(Problem::new(message));
        } else if let Some((place, message)) = line.split_once("): error ")
            && let Some((file, position)) = place.rsplit_once('(')
            && let Some((line, column)) = position.split_once(',')
        {
            problems.push(Problem {
                file: Some(file.to_owned()),
                line: line.parse().ok(),
                column: column.parse().ok(),
                message: message.to_owned(),
            });
        }
    }
    problems
}
