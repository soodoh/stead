//! Workflow folder discovery and relative ES module resolution.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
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
    /// A relative import lexically escaped above the workflows folder root.
    EscapesRoot {
        /// Canonical path of the importing module.
        importer: String,
        /// Rejected specifier.
        specifier: String,
    },
    /// A relative import did not match any TypeScript file in the workflows folder.
    NotFound {
        /// Canonical path of the importing module.
        importer: String,
        /// Unresolved relative specifier.
        specifier: String,
    },
    /// A Run's pinned version has no source for a module it needs.
    NotInVersion {
        /// Canonical path of the module.
        module: String,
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
            Self::NotInVersion { module } => {
                write!(f, "the Run's version has no source for module '{module}'")
            }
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

/// Raw source and stripped output cached together for one TypeScript module.
#[derive(Debug)]
pub(crate) struct CachedModule {
    pub(crate) raw: String,
    pub(crate) stripped: StrippedModule,
}

/// Shared cache of raw and stripped TypeScript modules for one folder load.
#[derive(Debug)]
pub(crate) struct FolderModules {
    root: PathBuf,
    cache: BTreeMap<String, CachedModule>,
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
        Ok(Self {
            root: root.to_path_buf(),
            cache: BTreeMap::new(),
        })
    }

    pub(crate) fn discover_entry_points(&self) -> Result<Vec<String>, ModuleError> {
        let mut entries = Vec::new();
        let read_dir = fs::read_dir(&self.root).map_err(|err| ModuleError::Io {
            path: self.root.clone(),
            message: err.to_string(),
        })?;

        for item in read_dir {
            let entry = item.map_err(|err| ModuleError::Io {
                path: self.root.clone(),
                message: err.to_string(),
            })?;
            let path = entry.path();
            let file_name = match entry.file_name().into_string() {
                Ok(name) => {
                    if !is_entry_point_name(&name) {
                        continue;
                    }
                    name
                }
                Err(raw_name) => {
                    // Ignore unrelated non-UTF-8 files/subfolders that are not `.ts` entry candidates.
                    if is_entry_point_bytes(raw_name.as_encoded_bytes()) {
                        return Err(ModuleError::InvalidUtf8Path { path });
                    }
                    continue;
                }
            };

            let meta = fs::metadata(&path).map_err(|err| ModuleError::Io {
                path: path.clone(),
                message: err.to_string(),
            })?;
            if meta.is_dir() {
                continue;
            }
            if !meta.is_file() {
                return Err(ModuleError::Io {
                    path,
                    message: "entry point is not a regular file".to_owned(),
                });
            }
            entries.push(file_name);
        }

        entries.sort();
        Ok(entries)
    }

    pub(crate) fn resolve(&self, importer: &str, specifier: &str) -> Result<String, ModuleError> {
        resolve_import(importer, specifier, |candidate| self.is_file(candidate))
    }

    fn is_file(&self, candidate: &str) -> Result<bool, ModuleError> {
        let path = self.root.join(candidate);
        let io_error = |err: std::io::Error| ModuleError::Io {
            path: path.clone(),
            message: err.to_string(),
        };
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(fs::metadata(&path).map_err(io_error)?.is_file()),
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                Ok(false)
            }
            Err(err) => Err(io_error(err)),
        }
    }

    pub(crate) fn load_ts_module(
        &mut self,
        canonical_name: &str,
    ) -> Result<&CachedModule, ModuleError> {
        match self.cache.entry(canonical_name.to_owned()) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let disk_path = self.root.join(canonical_name);
                let raw = fs::read_to_string(&disk_path).map_err(|err| ModuleError::Io {
                    path: disk_path,
                    message: err.to_string(),
                })?;
                let stripped = strip_typescript(canonical_name, &raw)?;
                Ok(entry.insert(CachedModule { raw, stripped }))
            }
        }
    }
}

/// Resolves an import to a module's canonical name, asking `is_file` which paths there are.
pub(crate) fn resolve_import(
    importer: &str,
    specifier: &str,
    is_file: impl Fn(&str) -> Result<bool, ModuleError>,
) -> Result<String, ModuleError> {
    if specifier == STEAD_MODULE_NAME {
        return Ok(STEAD_MODULE_NAME.to_owned());
    }
    if is_node_builtin(specifier) {
        return Err(ModuleError::NodeBuiltin {
            importer: importer.to_owned(),
            specifier: specifier.to_owned(),
        });
    }
    if !is_relative_specifier(specifier) {
        return Err(ModuleError::ExternalImport {
            importer: importer.to_owned(),
            specifier: specifier.to_owned(),
        });
    }

    let normalized = normalize_relative(importer, specifier)?;
    let is_dir_specifier = specifier == "."
        || specifier == ".."
        || specifier.ends_with('/')
        || specifier.ends_with("/.")
        || specifier.ends_with("/..");

    for candidate in candidate_paths(&normalized, is_dir_specifier) {
        if is_file(&candidate)? {
            return Ok(candidate);
        }
    }

    Err(ModuleError::NotFound {
        importer: importer.to_owned(),
        specifier: specifier.to_owned(),
    })
}

fn is_entry_point_name(name: &str) -> bool {
    is_entry_point_bytes(name.as_bytes())
}

fn is_entry_point_bytes(bytes: &[u8]) -> bool {
    // A name with a dot first is a lock or an unfinished file of an editor.
    !bytes.starts_with(b".")
        && bytes.ends_with(b".ts")
        && !bytes.ends_with(b".test.ts")
        && !bytes.ends_with(b".d.ts")
}

fn is_relative_specifier(specifier: &str) -> bool {
    specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../")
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

    Ok(segments.join("/"))
}

fn candidate_paths(normalized: &str, is_dir_specifier: bool) -> Vec<String> {
    if normalized.is_empty() {
        return vec!["index.ts".to_owned(), "index.d.ts".to_owned()];
    }
    if is_dir_specifier {
        return vec![
            format!("{normalized}/index.ts"),
            format!("{normalized}/index.d.ts"),
        ];
    }
    if normalized.ends_with(".ts") {
        vec![normalized.to_owned()]
    } else if let Some(stem) = normalized.strip_suffix(".js") {
        vec![format!("{stem}.ts"), format!("{stem}.d.ts")]
    } else {
        vec![
            format!("{normalized}.ts"),
            format!("{normalized}.d.ts"),
            format!("{normalized}/index.ts"),
            format!("{normalized}/index.d.ts"),
        ]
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
        // A directory whose name happens to end with `.ts` is still skipped as a subfolder.
        fs::create_dir_all(dir.path().join("folder.ts")).unwrap();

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
        fs::write(dir.path().join("_lib/index.ts"), "export const r = 0;").unwrap();
        fs::write(dir.path().join("_lib/helper.ts"), "export const x = 1;").unwrap();
        fs::write(
            dir.path().join("_lib/ambient.d.ts"),
            "export const V: string;",
        )
        .unwrap();
        fs::write(dir.path().join("_lib/nested.ts"), "export const f = 9;").unwrap();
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

        // Explicit .ts, extensionless, .js->.ts convention, .d.ts, directory index.ts,
        // bare `.`/`..`, and trailing slash preferring directory index over sibling file.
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
            resolver.resolve("entry.ts", "./_lib/ambient.d.ts").unwrap(),
            "_lib/ambient.d.ts"
        );
        assert_eq!(
            resolver.resolve("entry.ts", "./_lib/ambient").unwrap(),
            "_lib/ambient.d.ts"
        );
        assert_eq!(
            resolver.resolve("entry.ts", "./_lib/nested").unwrap(),
            "_lib/nested.ts"
        );
        assert_eq!(
            resolver.resolve("entry.ts", "./_lib/nested/").unwrap(),
            "_lib/nested/index.ts"
        );
        assert_eq!(
            resolver.resolve("_lib/nested/sub.ts", ".").unwrap(),
            "_lib/nested/index.ts"
        );
        assert_eq!(
            resolver.resolve("_lib/nested/sub.ts", "..").unwrap(),
            "_lib/index.ts"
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
            resolver.resolve("entry.ts", ".."),
            Err(ModuleError::EscapesRoot { .. })
        ));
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
