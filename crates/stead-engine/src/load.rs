//! Loading a workflows folder into validated Workflow definitions and source-closure versions.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::Path;
use std::rc::Rc;

use crate::definition::{DefinitionError, WorkflowDefinition};
use crate::js::{EngineError, JsEngine, JsError, ModuleHost, QuickJsEngine};
use crate::modules::{FolderModules, ModuleError, STEAD_MODULE_NAME, resolve_import};
use crate::strip::{MappedStack, SourceMapTable, strip_typescript};
use crate::version::VersionHash;

/// One loaded top-level `.ts` entry point with its source closure, version hash, and definitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedEntry {
    /// Canonical relative path of the entry point (e.g. `"triage.ts"`).
    pub path: String,
    /// Deterministic SHA-256 version hash over [`Self::sources`].
    pub version: VersionHash,
    /// Full source closure: this entry file plus every relative module it imports.
    pub sources: BTreeMap<String, String>,
    /// Workflow definitions exported by this entry point via `export default`.
    pub definitions: Vec<WorkflowDefinition>,
}

/// A Workflow definition indexed by its unique name together with its entry point and version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorkflow {
    /// Canonical relative path of the entry point that exported this Workflow.
    pub entry_path: String,
    /// Version hash of the entry point's source closure.
    pub version: VersionHash,
    /// The parsed Workflow definition metadata.
    pub definition: WorkflowDefinition,
}

/// All-or-nothing result of loading a workflows folder. The default one has no Workflows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedFolder {
    entries: Vec<LoadedEntry>,
    workflows: BTreeMap<String, RegisteredWorkflow>,
}

impl LoadedFolder {
    /// Returns every loaded top-level entry point, ordered by canonical relative path.
    pub fn entries(&self) -> &[LoadedEntry] {
        &self.entries
    }

    /// Looks up a loaded entry point by canonical relative path.
    pub fn entry(&self, path: &str) -> Option<&LoadedEntry> {
        self.entries.iter().find(|entry| entry.path == path)
    }

    /// Returns every Workflow registered across the folder, keyed by unique name.
    pub fn workflows(&self) -> &BTreeMap<String, RegisteredWorkflow> {
        &self.workflows
    }

    /// Looks up a registered Workflow by name.
    pub fn workflow(&self, name: &str) -> Option<&RegisteredWorkflow> {
        self.workflows.get(name)
    }
}

/// Failure while loading a workflows folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// Module discovery, import resolution, or TypeScript stripping failed.
    Module(ModuleError),
    /// An entry point exported an invalid or missing Workflow definition.
    Definition(DefinitionError),
    /// Two Workflow definitions in the folder declared the same name.
    DuplicateWorkflow {
        /// The colliding Workflow name.
        name: String,
        /// First entry point that registered this name.
        first_entry: String,
        /// Entry point where the duplicate was encountered.
        second_entry: String,
    },
    /// Uncaught JavaScript error while evaluating an entry point (with source-mapped stack).
    Script {
        /// Entry point being evaluated when the error was thrown.
        entry: String,
        /// Source-mapped JavaScript exception.
        error: Box<JsError>,
    },
    /// Internal JS engine runtime error.
    Runtime {
        /// Entry point being loaded when the error occurred.
        entry: String,
        /// Engine error description.
        message: String,
    },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Module(err) => err.fmt(f),
            Self::Definition(err) => err.fmt(f),
            Self::DuplicateWorkflow {
                name,
                first_entry,
                second_entry,
            } => write!(
                f,
                "duplicate workflow name '{name}' declared in '{first_entry}' and '{second_entry}'"
            ),
            Self::Script { entry, error } => {
                write!(f, "uncaught JS error while loading '{entry}': {error}")
            }
            Self::Runtime { entry, message } => {
                write!(f, "JS runtime error while loading '{entry}': {message}")
            }
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Module(err) => Some(err),
            Self::Definition(err) => Some(err),
            Self::Script { error, .. } => Some(error.as_ref()),
            Self::DuplicateWorkflow { .. } | Self::Runtime { .. } => None,
        }
    }
}

/// Returns the canonical relative path of every Workflow entry point in `root`, in order: its
/// top-level `.ts` files, apart from `*.test.ts`, `*.d.ts` and those whose name starts with a dot.
pub fn entry_points(root: impl AsRef<Path>) -> Result<Vec<String>, LoadError> {
    FolderModules::open(root.as_ref())
        .and_then(|folder| folder.discover_entry_points())
        .map_err(LoadError::Module)
}

/// Loads every top-level `.ts` Workflow entry point in `root`, stripping TypeScript types with
/// `oxc`, evaluating modules in QuickJS-NG, validating `export default` Workflow definitions,
/// rejecting duplicate Workflow names, and hashing each entry point's full source closure.
pub async fn load_folder(root: impl AsRef<Path>) -> Result<LoadedFolder, LoadError> {
    load_folder_with_engine(root.as_ref(), &QuickJsEngine).await
}

async fn load_folder_with_engine<E: JsEngine>(
    root: &Path,
    engine: &E,
) -> Result<LoadedFolder, LoadError> {
    let folder = FolderModules::open(root).map_err(LoadError::Module)?;
    let entry_paths = folder.discover_entry_points().map_err(LoadError::Module)?;
    let shared_folder = Rc::new(RefCell::new(folder));

    let mut entries = Vec::with_capacity(entry_paths.len());
    let mut workflows: BTreeMap<String, RegisteredWorkflow> = BTreeMap::new();

    for entry_path in entry_paths {
        let host = Rc::new(RefCell::new(EntryHost::new(Rc::clone(&shared_folder))));
        let definitions = engine
            .load_entry(&entry_path, Rc::clone(&host))
            .await
            .map_err(|err| match err {
                EngineError::Module(e) => LoadError::Module(e),
                EngineError::Definition(e) => LoadError::Definition(e),
                EngineError::Script(e) => LoadError::Script {
                    entry: entry_path.clone(),
                    error: Box::new(e),
                },
                EngineError::Runtime(message) => LoadError::Runtime {
                    entry: entry_path.clone(),
                    message,
                },
            })?;

        let sources = host
            .borrow_mut()
            .finalize_closure()
            .map_err(LoadError::Module)?;
        let version = VersionHash::compute(&entry_path, &sources);

        for def in &definitions {
            if let Some(existing) = workflows.get(&def.name) {
                return Err(LoadError::DuplicateWorkflow {
                    name: def.name.clone(),
                    first_entry: existing.entry_path.clone(),
                    second_entry: entry_path,
                });
            }
            workflows.insert(
                def.name.clone(),
                RegisteredWorkflow {
                    entry_path: entry_path.clone(),
                    version: version.clone(),
                    definition: def.clone(),
                },
            );
        }

        entries.push(LoadedEntry {
            path: entry_path,
            version,
            sources,
            definitions,
        });
    }

    Ok(LoadedFolder { entries, workflows })
}

struct EntryHost {
    folder: Rc<RefCell<FolderModules>>,
    closure: BTreeMap<String, String>,
    source_maps: SourceMapTable,
}

impl EntryHost {
    fn new(folder: Rc<RefCell<FolderModules>>) -> Self {
        Self {
            folder,
            closure: BTreeMap::new(),
            source_maps: SourceMapTable::default(),
        }
    }

    /// Walks all imports (including type-only imports erased before JS execution, and `import()`
    /// calls that didn't run) starting from the loaded modules so the returned closure covers the
    /// full TypeScript import graph.
    fn finalize_closure(&mut self) -> Result<BTreeMap<String, String>, ModuleError> {
        let mut queue: VecDeque<String> = self.closure.keys().cloned().collect();
        let mut folder = self.folder.borrow_mut();

        while let Some(module_name) = queue.pop_front() {
            let imports = folder
                .load_ts_module(&module_name)?
                .stripped
                .imports
                .clone();

            for specifier in imports {
                let resolved = folder.resolve(&module_name, &specifier)?;
                if resolved == STEAD_MODULE_NAME {
                    continue;
                }
                if !self.closure.contains_key(&resolved) {
                    let cached = folder.load_ts_module(&resolved)?;
                    self.closure.insert(resolved.clone(), cached.raw.clone());
                    queue.push_back(resolved);
                }
            }
        }

        Ok(std::mem::take(&mut self.closure))
    }
}

impl ModuleHost for EntryHost {
    fn resolve(&mut self, importer: &str, specifier: &str) -> Result<String, ModuleError> {
        self.folder.borrow().resolve(importer, specifier)
    }

    fn load(&mut self, canonical_name: &str) -> Result<String, ModuleError> {
        let mut folder = self.folder.borrow_mut();
        let cached = folder.load_ts_module(canonical_name)?;
        let code = cached.stripped.code.clone();
        if !self.closure.contains_key(canonical_name) {
            self.closure
                .insert(canonical_name.to_owned(), cached.raw.clone());
            self.source_maps.insert(
                canonical_name.to_owned(),
                cached.stripped.source_map.clone(),
            );
        }
        Ok(code)
    }

    fn remap_stack(&self, raw_stack: &str) -> MappedStack {
        self.source_maps.remap_stack(raw_stack)
    }
}

/// Provides the modules of a pinned version from its journaled sources.
pub(crate) struct PinnedModules {
    sources: BTreeMap<String, String>,
    source_maps: SourceMapTable,
}

impl PinnedModules {
    pub(crate) fn new(sources: BTreeMap<String, String>) -> Self {
        Self {
            sources,
            source_maps: SourceMapTable::default(),
        }
    }
}

impl ModuleHost for PinnedModules {
    fn resolve(&mut self, importer: &str, specifier: &str) -> Result<String, ModuleError> {
        resolve_import(importer, specifier, |candidate| {
            Ok(self.sources.contains_key(candidate))
        })
    }

    fn load(&mut self, canonical_name: &str) -> Result<String, ModuleError> {
        let source = self
            .sources
            .get(canonical_name)
            .ok_or_else(|| ModuleError::NotInVersion {
                module: canonical_name.to_owned(),
            })?;
        let stripped = strip_typescript(canonical_name, source)?;
        self.source_maps
            .insert(canonical_name.to_owned(), stripped.source_map);
        Ok(stripped.code)
    }

    fn remap_stack(&self, raw_stack: &str) -> MappedStack {
        self.source_maps.remap_stack(raw_stack)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::rc::Rc;

    use tempfile::tempdir;

    use super::{LoadError, load_folder_with_engine};
    use crate::definition::WorkflowDefinition;
    use crate::js::{EngineError, JsEngine, ModuleHost};

    struct StubEngine;

    impl JsEngine for StubEngine {
        async fn load_entry<H: ModuleHost + 'static>(
            &self,
            entry_path: &str,
            host: Rc<RefCell<H>>,
        ) -> Result<Vec<WorkflowDefinition>, EngineError> {
            let _js = host
                .borrow_mut()
                .load(entry_path)
                .map_err(EngineError::Module)?;
            Ok(vec![WorkflowDefinition {
                name: format!("stub:{entry_path}"),
                payload: None,
                returns: None,
                triggers: Vec::new(),
                resume_after: None,
                asks: BTreeMap::new(),
                concurrency: None,
                has_on_end: false,
            }])
        }
    }

    #[tokio::test]
    async fn loader_works_with_any_swapped_js_engine_implementation() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("alpha.ts"), "export const x: number = 1;").unwrap();

        let loaded = load_folder_with_engine(dir.path(), &StubEngine)
            .await
            .expect("stub engine loads folder");
        assert_eq!(loaded.entries().len(), 1);
        assert!(loaded.workflow("stub:alpha.ts").is_some());

        // Verify duplicate check lives in the engine-neutral loader, not in QuickJS.
        struct DupEngine;
        impl JsEngine for DupEngine {
            async fn load_entry<H: ModuleHost + 'static>(
                &self,
                entry_path: &str,
                host: Rc<RefCell<H>>,
            ) -> Result<Vec<WorkflowDefinition>, EngineError> {
                let _js = host
                    .borrow_mut()
                    .load(entry_path)
                    .map_err(EngineError::Module)?;
                Ok(vec![WorkflowDefinition {
                    name: "same".to_owned(),
                    payload: None,
                    returns: None,
                    triggers: Vec::new(),
                    resume_after: None,
                    asks: BTreeMap::new(),
                    concurrency: None,
                    has_on_end: false,
                }])
            }
        }

        fs::write(dir.path().join("beta.ts"), "export const y: number = 2;").unwrap();
        let err = load_folder_with_engine(dir.path(), &DupEngine)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            LoadError::DuplicateWorkflow {
                name: "same".to_owned(),
                first_entry: "alpha.ts".to_owned(),
                second_entry: "beta.ts".to_owned(),
            }
        );
    }
}
