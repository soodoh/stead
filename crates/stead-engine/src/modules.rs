//! Workflow folder discovery and relative ES module resolution.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::strip::{StripError, StrippedModule, strip_typescript};

/// The specifier of the built-in module workflows import.
pub(crate) const STEAD_MODULE_NAME: &str = "stead";

const NODE_BUILTINS: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "sqlite",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

/// Failure while discovering, resolving, or loading a module in the workflows folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleError {
    /// The workflows folder does not exist or is not a directory.
    InvalidFolder {
        /// Path that was passed to the loader.
        path: PathBuf,
        /// Reason the path cannot be loaded as a workflows folder.
        reason: String,
    },
    /// A module imported a Node.js built-in (such as `node:fs` or `path`).
    NodeBuiltin {
        /// Canonical path of the importing module.
        importer: String,
        /// Rejected import specifier.
        specifier: String,
    },
    /// A module imported a bare/npm package, URL, or absolute path.
    ExternalImport {
        /// Canonical path of the importing module.
        importer: String,
        /// Rejected import specifier.
        specifier: String,
    },
    /// A relative import or symlink escaped the workflows folder root.
    EscapesRoot {
        /// Canonical path of the importing module (or entry filename).
        importer: String,
        /// Rejected specifier or path.
        specifier: String,
    },
    /// A relative import did not match any TypeScript file in the workflows folder.
    NotFound {
        /// Canonical path of the importing module.
        importer: String,
        /// Unresolved relative specifier.
        specifier: String,
    },
    /// A file path inside the workflows folder was not valid UTF-8.
    InvalidUtf8Path {
        /// Offending filesystem path.
        path: PathBuf,
    },
    /// TypeScript stripping failed while loading a module.
    Strip(StripError),
    /// Filesystem I/O failure.
    Io {
        /// Path involved in the I/O operation.
        path: PathBuf,
        /// OS error description.
        message: String,
    },
}

impl fmt::Display for ModuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFolder { path, reason } => {
                write!(f, "invalid workflows folder {}: {reason}", path.display())
            }
            Self::NodeBuiltin {
                importer,
                specifier,
            } => write!(
                f,
                "module '{importer}' imports Node built-in '{specifier}', which is not supported; use the 'stead' module instead"
            ),
            Self::ExternalImport {
                importer,
                specifier,
            } => write!(
                f,
                "module '{importer}' imports '{specifier}'; only relative imports and 'stead' are supported"
            ),
            Self::EscapesRoot {
                importer,
                specifier,
            } => write!(
                f,
                "import '{specifier}' from '{importer}' escapes the workflows folder"
            ),
            Self::NotFound {
                importer,
                specifier,
            } => write!(
                f,
                "could not resolve relative import '{specifier}' from '{importer}'"
            ),
            Self::InvalidUtf8Path { path } => {
                write!(f, "non-UTF-8 path in workflows folder: {}", path.display())
            }
            Self::Strip(err) => err.fmt(f),
            Self::Io { path, message } => {
                write!(f, "I/O error for {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for ModuleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Strip(err) => Some(err),
            _ => None,
        }
    }
}

impl From<StripError> for ModuleError {
    fn from(err: StripError) -> Self {
        Self::Strip(err)
    }
}

/// Shared cache of raw and stripped TypeScript modules for one folder load.
#[derive(Debug)]
pub(crate) struct FolderModules {
    canonical_root: PathBuf,
    raw_sources: BTreeMap<String, String>,
    stripped: BTreeMap<String, StrippedModule>,
}

impl FolderModules {
    pub(crate) fn open(root: &Path) -> Result<Self, ModuleError> {
        let metadata = fs::metadata(root).map_err(|err| ModuleError::InvalidFolder {
            path: root.to_path_buf(),
            reason: err.to_string(),
        })?;
        if !metadata.is_dir() {
            return Err(ModuleError::InvalidFolder {
                path: root.to_path_buf(),
                reason: "path is not a directory".to_owned(),
            });
        }
        let canonical_root = fs::canonicalize(root).map_err(|err| ModuleError::Io {
            path: root.to_path_buf(),
            message: err.to_string(),
        })?;
        Ok(Self {
            canonical_root,
            raw_sources: BTreeMap::new(),
            stripped: BTreeMap::new(),
        })
    }

    pub(crate) fn discover_entry_points(&self) -> Result<Vec<String>, ModuleError> {
        let mut entries = Vec::new();
        let read_dir = fs::read_dir(&self.canonical_root).map_err(|err| ModuleError::Io {
            path: self.canonical_root.clone(),
            message: err.to_string(),
        })?;

        for item in read_dir {
            let entry = item.map_err(|err| ModuleError::Io {
                path: self.canonical_root.clone(),
                message: err.to_string(),
            })?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(file_name) = entry.file_name().into_string().ok() else {
                return Err(ModuleError::InvalidUtf8Path { path });
            };
            if !is_entry_point_name(&file_name) {
                continue;
            }
            let canonical_file = fs::canonicalize(&path).map_err(|err| ModuleError::Io {
                path: path.clone(),
                message: err.to_string(),
            })?;
            if !canonical_file.starts_with(&self.canonical_root) {
                return Err(ModuleError::EscapesRoot {
                    importer: file_name.clone(),
                    specifier: file_name,
                });
            }
            entries.push(file_name);
        }

        entries.sort();
        Ok(entries)
    }

    pub(crate) fn resolve(&self, importer: &str, specifier: &str) -> Result<String, ModuleError> {
        if specifier == STEAD_MODULE_NAME {
            return Ok(STEAD_MODULE_NAME.to_owned());
        }
        if is_node_builtin(specifier) {
            return Err(ModuleError::NodeBuiltin {
                importer: importer.to_owned(),
                specifier: specifier.to_owned(),
            });
        }
        if !specifier.starts_with("./") && !specifier.starts_with("../") {
            return Err(ModuleError::ExternalImport {
                importer: importer.to_owned(),
                specifier: specifier.to_owned(),
            });
        }

        let normalized = normalize_relative(importer, specifier)?;
        for candidate in candidate_paths(&normalized) {
            let disk_path = self.canonical_root.join(&candidate);
            if disk_path.is_file() {
                let canonical = fs::canonicalize(&disk_path).map_err(|err| ModuleError::Io {
                    path: disk_path,
                    message: err.to_string(),
                })?;
                if !canonical.starts_with(&self.canonical_root) {
                    return Err(ModuleError::EscapesRoot {
                        importer: importer.to_owned(),
                        specifier: specifier.to_owned(),
                    });
                }
                return Ok(candidate);
            }
        }

        Err(ModuleError::NotFound {
            importer: importer.to_owned(),
            specifier: specifier.to_owned(),
        })
    }

    pub(crate) fn load_ts_module(
        &mut self,
        canonical_name: &str,
    ) -> Result<(&str, &StrippedModule), ModuleError> {
        if !self.stripped.contains_key(canonical_name) {
            let disk_path = self.canonical_root.join(canonical_name);
            let raw = fs::read_to_string(&disk_path).map_err(|err| ModuleError::Io {
                path: disk_path,
                message: err.to_string(),
            })?;
            let stripped = strip_typescript(canonical_name, &raw)?;
            self.raw_sources.insert(canonical_name.to_owned(), raw);
            self.stripped.insert(canonical_name.to_owned(), stripped);
        }
        let raw = self
            .raw_sources
            .get(canonical_name)
            .expect("inserted above")
            .as_str();
        let stripped = self.stripped.get(canonical_name).expect("inserted above");
        Ok((raw, stripped))
    }
}

fn is_entry_point_name(name: &str) -> bool {
    name.ends_with(".ts") && !name.ends_with(".test.ts") && !name.ends_with(".d.ts")
}

fn is_node_builtin(specifier: &str) -> bool {
    if specifier.starts_with("node:") {
        return true;
    }
    let root = specifier.split('/').next().unwrap_or(specifier);
    NODE_BUILTINS.binary_search(&root).is_ok()
}

fn normalize_relative(importer: &str, specifier: &str) -> Result<String, ModuleError> {
    let mut segments: Vec<&str> = match importer.rsplit_once('/') {
        Some((dir, _)) => dir.split('/').filter(|s| !s.is_empty()).collect(),
        None => Vec::new(),
    };

    for part in specifier.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if segments.pop().is_none() {
                return Err(ModuleError::EscapesRoot {
                    importer: importer.to_owned(),
                    specifier: specifier.to_owned(),
                });
            }
            continue;
        }
        if part.contains('\\') || part.contains('\0') {
            return Err(ModuleError::NotFound {
                importer: importer.to_owned(),
                specifier: specifier.to_owned(),
            });
        }
        segments.push(part);
    }

    if segments.is_empty() {
        return Err(ModuleError::NotFound {
            importer: importer.to_owned(),
            specifier: specifier.to_owned(),
        });
    }

    Ok(segments.join("/"))
}

fn candidate_paths(normalized: &str) -> Vec<String> {
    if normalized.ends_with(".ts") {
        vec![normalized.to_owned()]
    } else if let Some(stem) = normalized.strip_suffix(".js") {
        vec![format!("{stem}.ts")]
    } else {
        vec![format!("{normalized}.ts"), format!("{normalized}/index.ts")]
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{FolderModules, ModuleError, STEAD_MODULE_NAME};

    #[test]
    fn discovers_only_top_level_non_test_ts_files_sorted() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("zebra.ts"), "export default [];").unwrap();
        fs::write(dir.path().join("alpha.ts"), "export default [];").unwrap();
        fs::write(dir.path().join("alpha.test.ts"), "export default [];").unwrap();
        fs::write(dir.path().join("types.d.ts"), "export type X = number;").unwrap();
        fs::write(dir.path().join("README.md"), "# docs").unwrap();
        fs::create_dir_all(dir.path().join("_lib")).unwrap();
        fs::write(dir.path().join("_lib/helper.ts"), "export const n = 1;").unwrap();
        fs::create_dir_all(dir.path().join(".stead")).unwrap();
        fs::write(dir.path().join(".stead/stead.d.ts"), "").unwrap();

        let modules = FolderModules::open(dir.path()).unwrap();
        assert_eq!(
            modules.discover_entry_points().unwrap(),
            vec!["alpha.ts", "zebra.ts"]
        );
    }

    #[test]
    fn resolves_stead_and_relative_imports_and_rejects_external_node_and_escapes() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("_lib/nested")).unwrap();
        fs::write(dir.path().join("entry.ts"), "").unwrap();
        fs::write(dir.path().join("_lib/helper.ts"), "export const x = 1;").unwrap();
        fs::write(
            dir.path().join("_lib/nested/index.ts"),
            "export const y = 2;",
        )
        .unwrap();

        let resolver = FolderModules::open(dir.path()).unwrap();

        // Built-in stead module.
        assert_eq!(
            resolver.resolve("entry.ts", "stead").unwrap(),
            STEAD_MODULE_NAME
        );

        // Explicit .ts, extensionless, .js->.ts convention, and directory index.ts.
        assert_eq!(
            resolver.resolve("entry.ts", "./_lib/helper.ts").unwrap(),
            "_lib/helper.ts"
        );
        assert_eq!(
            resolver.resolve("entry.ts", "./_lib/helper").unwrap(),
            "_lib/helper.ts"
        );
        assert_eq!(
            resolver.resolve("entry.ts", "./_lib/helper.js").unwrap(),
            "_lib/helper.ts"
        );
        assert_eq!(
            resolver.resolve("entry.ts", "./_lib/nested").unwrap(),
            "_lib/nested/index.ts"
        );
        assert_eq!(
            resolver
                .resolve("_lib/nested/index.ts", "../helper.ts")
                .unwrap(),
            "_lib/helper.ts"
        );

        // Reject Node built-ins.
        assert!(matches!(
            resolver.resolve("entry.ts", "node:fs"),
            Err(ModuleError::NodeBuiltin { .. })
        ));
        assert!(matches!(
            resolver.resolve("entry.ts", "fs/promises"),
            Err(ModuleError::NodeBuiltin { .. })
        ));
        assert!(matches!(
            resolver.resolve("entry.ts", "path"),
            Err(ModuleError::NodeBuiltin { .. })
        ));

        // Reject npm/bare/absolute imports.
        assert!(matches!(
            resolver.resolve("entry.ts", "zod"),
            Err(ModuleError::ExternalImport { .. })
        ));
        assert!(matches!(
            resolver.resolve("entry.ts", "@scope/pkg"),
            Err(ModuleError::ExternalImport { .. })
        ));
        assert!(matches!(
            resolver.resolve("entry.ts", "/etc/passwd"),
            Err(ModuleError::ExternalImport { .. })
        ));

        // Reject escaping root.
        assert!(matches!(
            resolver.resolve("entry.ts", "../outside.ts"),
            Err(ModuleError::EscapesRoot { .. })
        ));
        assert!(matches!(
            resolver.resolve("_lib/helper.ts", "../../outside.ts"),
            Err(ModuleError::EscapesRoot { .. })
        ));

        // Reject missing relative file.
        assert!(matches!(
            resolver.resolve("entry.ts", "./_lib/missing.ts"),
            Err(ModuleError::NotFound { .. })
        ));
    }
}
