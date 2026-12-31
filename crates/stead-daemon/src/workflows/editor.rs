//! The files that Steady keeps in the workflows folder, so that editors know the `stead` module.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Value, json};

use super::RETRY_INTERVAL;
use crate::settings::atomic::{self, Access};

/// The directory in the workflows folder that is all Steady's. It is meant to be git-ignored.
pub(super) const DIR: &str = ".stead";
/// The name of the file with the types of the `stead` module.
pub(super) const DECLARATIONS_NAME: &str = "stead.d.ts";
/// The name of the file that tells `tsc` and editors how to check.
pub(super) const CONFIG_NAME: &str = "tsconfig.json";

/// How Workflows are type-checked, by Steady and in editors alike.
pub(super) fn compiler_options() -> Value {
    json!({
        "target": "esnext",
        "module": "preserve",
        "moduleResolution": "bundler",
        "lib": ["esnext"],
        // Workflows run in Steady's engine, which has nothing of Node or the web.
        "types": [],
        "strict": true,
        "noEmit": true,
        "skipLibCheck": true,
        "allowImportingTsExtensions": true,
        // Each file is stripped of its types by itself.
        "isolatedModules": true,
    })
}

/// The files, and what each has to hold.
pub(super) struct EditorFiles {
    folder: PathBuf,
    files: [(PathBuf, String); 2],
    /// Why they couldn't be written last, which is logged once.
    failure: Option<String>,
    /// When to try again after a failure. Trying changes the folder, so trying at every change
    /// would go on forever.
    retry_at: Option<Instant>,
}

impl EditorFiles {
    /// The files in the workflows folder at `folder`, for a `stead` module with these
    /// `declarations`.
    pub(super) fn new(folder: &Path, declarations: &str) -> Self {
        // `include` leaves out directories whose name starts with a dot, unless it names the file.
        let config = json!({
            "compilerOptions": compiler_options(),
            "include": [".", format!("{DIR}/{DECLARATIONS_NAME}")],
        });
        let config = format!(
            "// Steady writes this file for editors, and undoes any change to it.\n{config:#}\n"
        );
        Self {
            files: [
                (
                    folder.join(DIR).join(DECLARATIONS_NAME),
                    declarations.to_owned(),
                ),
                (folder.join(CONFIG_NAME), config),
            ],
            folder: folder.to_path_buf(),
            failure: None,
            retry_at: None,
        }
    }

    /// Writes each file that is missing or stale, if there is a workflows folder. Loading doesn't
    /// need them, so a failure is only logged.
    pub(super) fn keep(&mut self) {
        let is_waiting = self.retry_at.is_some_and(|at| Instant::now() < at);
        if is_waiting || !self.folder.is_dir() {
            return;
        }
        let mut failure = None;
        for (path, contents) in &self.files {
            if let Err(error) = write_if_stale(path, contents) {
                failure.get_or_insert_with(|| format!("{}: {error}", path.display()));
            }
        }
        if let Some(reason) = &failure
            && failure != self.failure
        {
            tracing::warn!(%reason, "cannot write a file that editors need in the workflows folder");
        }
        self.retry_at = failure.is_some().then(|| Instant::now() + RETRY_INTERVAL);
        self.failure = failure;
    }
}

/// Makes `contents` the file at `path`, unless it is that already.
pub(super) fn write_if_stale(path: &Path, contents: &str) -> io::Result<()> {
    if fs::read(path).is_ok_and(|found| found == contents.as_bytes()) {
        return Ok(());
    }
    atomic::prepare(path, contents.as_bytes(), Access::Mode(0o644))?.put_in_place()
}
