use std::fs;
use std::path::Path;

use serde_json::json;
use stead_engine::{DefinitionError, LoadError, ModuleError, TriggerSpec, load_folder};
use tempfile::tempdir;

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[tokio::test]
async fn loads_single_workflow_with_all_options() {
    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "triage.ts",
        r#"
import { workflow, every, daily } from "stead";

interface TriagePayload {
    issue: string;
}

const payloadSchema = {
    toJSONSchema() {
        return {
            type: "object",
            properties: { issue: { type: "string" } },
            required: ["issue"],
        };
    },
};

const returnsSchema = {
    toJSONSchema() {
        return {
            type: "object",
            properties: { role: { type: "string" } },
        };
    },
};

export default workflow(
    "triage",
    {
        payload: payloadSchema,
        returns: returnsSchema,
        triggers: [
            every("1 minute"),
            daily("09:00", { weekdays: ["mon", "fri"] }),
        ],
        resumeAfter: ["5m", "10m", "30m"],
        asks: {
            external: "External issue — allow triage?",
        },
        concurrency: 2,
        onEnd: async (_payload: TriagePayload, _info: { outcome: string }) => {},
    },
    async (_payload: TriagePayload, _run: { id: string }) => {
        return { role: "ready-for-agent" };
    },
);
"#,
    );

    let loaded = load_folder(dir.path()).await.expect("folder should load");
    assert_eq!(loaded.entries().len(), 1);
    let entry = loaded.entry("triage.ts").expect("triage.ts entry");
    assert_eq!(entry.version.as_str().len(), 64);
    assert_eq!(entry.definitions.len(), 1);
    assert_eq!(entry.sources.len(), 1);
    assert!(entry.sources.contains_key("triage.ts"));

    let wf = loaded.workflow("triage").expect("triage workflow");
    assert_eq!(wf.entry_path, "triage.ts");
    assert_eq!(wf.version, entry.version);
    assert_eq!(wf.definition.name, "triage");
    assert_eq!(
        wf.definition.payload,
        Some(json!({
            "type": "object",
            "properties": { "issue": { "type": "string" } },
            "required": ["issue"]
        }))
    );
    assert_eq!(
        wf.definition.returns,
        Some(json!({
            "type": "object",
            "properties": { "role": { "type": "string" } }
        }))
    );
    assert_eq!(
        wf.definition.triggers,
        vec![
            TriggerSpec::Every {
                interval: "1 minute".to_owned(),
            },
            TriggerSpec::Daily {
                time: "09:00".to_owned(),
                weekdays: Some(vec!["mon".to_owned(), "fri".to_owned()]),
            },
        ]
    );
    assert_eq!(
        wf.definition.resume_after,
        Some(vec!["5m".to_owned(), "10m".to_owned(), "30m".to_owned()])
    );
    assert_eq!(
        wf.definition.asks.get("external").map(String::as_str),
        Some("External issue — allow triage?")
    );
    assert_eq!(wf.definition.concurrency, Some(2));
    assert!(wf.definition.has_on_end);
}

#[tokio::test]
async fn loads_array_export_and_distinguishes_omitted_vs_empty_resume_after() {
    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "suite.ts",
        r#"
import { workflow, daily } from "stead";

const smoke = workflow("smoke", {}, async () => "ok");

const holdImmediately = workflow(
    "hold-immediately",
    {
        payload: { type: "object", properties: { key: { type: "string" } } },
        triggers: [daily("06:30")],
        resumeAfter: [],
    },
    async () => {
        return smoke.name;
    },
);

export default [smoke, holdImmediately];
"#,
    );

    let loaded = load_folder(dir.path()).await.expect("suite should load");
    assert_eq!(loaded.entries().len(), 1);
    assert_eq!(loaded.workflows().len(), 2);

    let smoke = loaded.workflow("smoke").expect("smoke");
    assert_eq!(smoke.definition.resume_after, None);
    assert_eq!(smoke.definition.concurrency, None);
    assert!(!smoke.definition.has_on_end);
    assert!(smoke.definition.triggers.is_empty());
    assert!(smoke.definition.asks.is_empty());
    assert_eq!(smoke.definition.payload, None);

    let hold = loaded
        .workflow("hold-immediately")
        .expect("hold-immediately");
    assert_eq!(hold.definition.resume_after, Some(vec![]));
    assert_eq!(
        hold.definition.triggers,
        vec![TriggerSpec::Daily {
            time: "06:30".to_owned(),
            weekdays: None,
        }]
    );
    assert_eq!(
        hold.definition.payload,
        Some(json!({
            "type": "object",
            "properties": { "key": { "type": "string" } }
        }))
    );
    assert_eq!(smoke.version, hold.version);
}

#[tokio::test]
async fn ignores_subfolders_and_test_files_as_entry_points() {
    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "real.ts",
        r#"
import { workflow } from "stead";
import { label } from "./_lib/helper.ts";

export default workflow(label("real"), {}, async () => {});
"#,
    );
    write_file(
        dir.path(),
        "_lib/helper.ts",
        r#"
export function label(name: string): string {
    return name;
}
"#,
    );
    // Neither of these should ever be evaluated as an entry point.
    write_file(
        dir.path(),
        "_lib/unloaded.ts",
        r#"throw new Error("subfolder files must not run as entry points");"#,
    );
    write_file(
        dir.path(),
        "real.test.ts",
        r#"
import fs from "node:fs";
throw new Error("test files must not run as entry points: " + String(fs));
"#,
    );
    write_file(
        dir.path(),
        ".stead/stead.d.ts",
        r#"declare module "stead" {}"#,
    );
    write_file(dir.path(), "README.md", "# workflows\n");

    let loaded = load_folder(dir.path()).await.expect("folder should load");
    assert_eq!(loaded.entries().len(), 1);
    assert_eq!(loaded.entries()[0].path, "real.ts");
    assert!(loaded.workflow("real").is_some());
}

#[tokio::test]
async fn resolves_relative_imports_across_subfolders_cycles_and_type_only_imports() {
    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "_lib/types.ts",
        r#"
export interface Ticket {
    number: number;
    title: string;
}
export type Priority = "high" | "low";
"#,
    );
    write_file(
        dir.path(),
        "_lib/nested/index.ts",
        r#"
export const SUFFIX: string = "v1";
"#,
    );
    write_file(
        dir.path(),
        "_lib/nested/sub.ts",
        r#"
import { SUFFIX } from ".";
export const NESTED_SUFFIX = SUFFIX;
"#,
    );
    write_file(
        dir.path(),
        "_lib/cycle_a.ts",
        r#"
import { partB } from "./cycle_b.ts";
export const partA = "alpha";
export function combined(): string {
    return `${partA}-${partB()}`;
}
"#,
    );
    write_file(
        dir.path(),
        "_lib/cycle_b.ts",
        r#"
import { partA } from "./cycle_a.ts";
export function partB(): string {
    return `${partA}-beta`;
}
"#,
    );
    write_file(
        dir.path(),
        "_lib/helper.ts",
        r#"
import type { Ticket } from "./types.ts";
import { Priority } from "./types.ts";
import { NESTED_SUFFIX } from "./nested/sub.ts";
import { combined } from "./cycle_a.js";

export function makeName(prefix: string, _p?: Priority, _t?: Ticket): string {
    return `${prefix}:${combined()}:${NESTED_SUFFIX}`;
}
"#,
    );
    write_file(
        dir.path(),
        "main.ts",
        r#"
import { workflow } from "stead";
import { makeName } from "./_lib/helper";

enum Kind {
    Sync = "sync",
}

const wfName = makeName(Kind.Sync);
export default workflow(wfName, {}, async () => {});
"#,
    );

    let loaded = load_folder(dir.path())
        .await
        .expect("relative imports should resolve");
    let expected_name = "sync:alpha-alpha-beta:v1";
    let wf = loaded
        .workflow(expected_name)
        .expect("workflow name computed from relative imports");
    let entry = loaded.entry("main.ts").unwrap();
    assert_eq!(wf.version, entry.version);
    assert!(entry.sources.contains_key("main.ts"));
    assert!(entry.sources.contains_key("_lib/helper.ts"));
    assert!(entry.sources.contains_key("_lib/types.ts"));
    assert!(entry.sources.contains_key("_lib/nested/sub.ts"));
    assert!(entry.sources.contains_key("_lib/nested/index.ts"));
    assert!(entry.sources.contains_key("_lib/cycle_a.ts"));
    assert!(entry.sources.contains_key("_lib/cycle_b.ts"));
}

#[tokio::test]
async fn rejects_npm_imports_node_builtins_and_root_escapes() {
    // 1. Node built-in with `node:` prefix.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "bad.ts",
            r#"
import fs from "node:fs";
import { workflow } from "stead";
export default workflow(String(fs), {}, async () => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::NodeBuiltin { ref specifier, .. }) if specifier == "node:fs"
            ),
            "expected NodeBuiltin error, got: {err:?}"
        );
    }

    // 2. Bare Node built-in with a long path (>255 bytes formatted error) still classifies as NodeBuiltin.
    {
        let dir = tempdir().unwrap();
        let long_path = "_lib/very_long_directory_name_to_push_past_quickjs_255_byte_error_limit/helper_module_with_long_name.ts";
        write_file(
            dir.path(),
            long_path,
            r#"import path from "path"; export const p = path;"#,
        );
        write_file(
            dir.path(),
            "bad.ts",
            &format!(
                "import {{ workflow }} from \"stead\";\nimport {{ p }} from \"./{long_path}\";\nexport default workflow(String(p), {{}}, async () => {{}});\n"
            ),
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::NodeBuiltin { ref importer, ref specifier })
                if importer == long_path && specifier == "path"
            ),
            "expected NodeBuiltin error even for long error strings, got: {err:?}"
        );
    }

    // 3. npm package import (including transitive import inside `_lib/`).
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "_lib/ext.ts",
            r#"import { z } from "zod"; export const schema = z;"#,
        );
        write_file(
            dir.path(),
            "bad.ts",
            r#"
import { workflow } from "stead";
import { schema } from "./_lib/ext.ts";
export default workflow(String(schema), {}, async () => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::ExternalImport { ref importer, ref specifier })
                if importer == "_lib/ext.ts" && specifier == "zod"
            ),
            "expected ExternalImport error from _lib/ext.ts, got: {err:?}"
        );
    }

    // 4. Forbidden `import type` of an npm package or Node built-in is also rejected.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "type_ext.ts",
            r#"
import type { Stats } from "node:fs";
import { workflow } from "stead";
export default workflow("type-ext", {}, async (_p: Stats) => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::NodeBuiltin { ref specifier, .. })
                if specifier == "node:fs"
            ),
            "expected NodeBuiltin error for `import type`, got: {err:?}"
        );
    }

    // 5. Relative path escape outside the workflows folder.
    {
        let parent = tempdir().unwrap();
        let workflows = parent.path().join("workflows");
        fs::create_dir_all(&workflows).unwrap();
        write_file(parent.path(), "secret.ts", "export const s = 'leaked';");
        write_file(
            &workflows,
            "escape.ts",
            r#"
import { workflow } from "stead";
import { s } from "../secret.ts";
export default workflow(s, {}, async () => {});
"#,
        );
        let err = load_folder(&workflows).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::EscapesRoot { ref specifier, .. })
                if specifier == "../secret.ts"
            ),
            "expected EscapesRoot error, got: {err:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn loads_dotfiles_symlinked_workflow_files() {
    use std::os::unix::fs::symlink;

    let parent = tempdir().unwrap();
    let dotfiles = parent.path().join("dotfiles");
    let workflows = parent.path().join("workflows");
    fs::create_dir_all(&dotfiles).unwrap();
    fs::create_dir_all(workflows.join("_lib")).unwrap();

    write_file(&dotfiles, "helper.ts", "export const NAME = 'linked';\n");
    write_file(
        &dotfiles,
        "entry.ts",
        r#"
import { workflow } from "stead";
import { NAME } from "./_lib/helper.ts";
export default workflow(NAME, {}, async () => {});
"#,
    );
    symlink(dotfiles.join("helper.ts"), workflows.join("_lib/helper.ts")).unwrap();
    symlink(dotfiles.join("entry.ts"), workflows.join("entry.ts")).unwrap();

    let loaded = load_folder(&workflows)
        .await
        .expect("symlinked dotfiles workflows should load");
    assert!(loaded.workflow("linked").is_some());
}

#[tokio::test]
async fn rejects_duplicate_workflow_names_across_files_and_within_same_array() {
    // Across two different entry points.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "a.ts",
            r#"
import { workflow } from "stead";
export default workflow("shared-name", {}, async () => {});
"#,
        );
        write_file(
            dir.path(),
            "b.ts",
            r#"
import { workflow } from "stead";
export default [
    workflow("unique", {}, async () => {}),
    workflow("shared-name", {}, async () => {}),
];
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert_eq!(
            err,
            LoadError::DuplicateWorkflow {
                name: "shared-name".to_owned(),
                first_entry: "a.ts".to_owned(),
                second_entry: "b.ts".to_owned(),
            }
        );
    }

    // Within one entry point's array export.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "dup.ts",
            r#"
import { workflow } from "stead";
export default [
    workflow("same", {}, async () => {}),
    workflow("same", {}, async () => {}),
];
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert_eq!(
            err,
            LoadError::DuplicateWorkflow {
                name: "same".to_owned(),
                first_entry: "dup.ts".to_owned(),
                second_entry: "dup.ts".to_owned(),
            }
        );
    }
}

#[tokio::test]
async fn rejects_missing_invalid_or_forged_definitions_and_unknown_options() {
    // Missing export default.
    {
        let dir = tempdir().unwrap();
        write_file(dir.path(), "no-default.ts", "export const x = 1;");
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(matches!(
            err,
            LoadError::Definition(DefinitionError::MissingDefaultExport { ref entry })
            if entry == "no-default.ts"
        ));
    }

    // Plain object or Symbol.for forgery cannot bypass workflow().
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "forged.ts",
            r#"
export default {
    [Symbol.for("stead.workflow")]: true,
    name: "fake",
    options: { asks: 123 },
    body: async () => {},
};
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(matches!(
            err,
            LoadError::Definition(DefinitionError::InvalidDefaultExport { ref entry, .. })
            if entry == "forged.ts"
        ));
    }

    // Forged trigger object not created by every() or daily() is rejected.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "forged_trigger.ts",
            r#"
import { workflow } from "stead";
export default workflow(
    "bad-trigger",
    { triggers: [{ kind: "every", interval: "1m" }] as any },
    async () => {},
);
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(matches!(
            err,
            LoadError::Script { ref error, .. }
            if error.name.as_deref() == Some("TypeError") && error.message.contains("trigger")
        ));
    }

    // Removed T3 `version` option rejected by workflow().
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "old-version.ts",
            r#"
import { workflow } from "stead";
export default workflow("legacy", { version: 1 } as any, async () => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        match err {
            LoadError::Script { entry, error } => {
                assert_eq!(entry, "old-version.ts");
                assert_eq!(error.name.as_deref(), Some("TypeError"));
                assert!(error.message.contains("version"), "got: {}", error.message);
            }
            other => panic!("expected Script TypeError for unknown option, got: {other:?}"),
        }
    }
}

#[tokio::test]
async fn version_hash_tracks_full_source_closure_deterministically() {
    let dir1 = tempdir().unwrap();
    let dir2 = tempdir().unwrap();

    for root in [dir1.path(), dir2.path()] {
        write_file(root, "_lib/types.ts", "export interface Meta { v: 1 }\n");
        write_file(root, "_lib/deep.ts", "export const DEEP = 'v1';\n");
        write_file(
            root,
            "_lib/shared.ts",
            "import type { Meta } from './types.ts';\nimport { DEEP } from './deep.ts';\nexport const SHARED = `s:${DEEP}`;\nexport type SharedMeta = Meta;\n",
        );
        write_file(root, "_lib/unused.ts", "export const UNUSED = 1;\n");
        write_file(
            root,
            "uses_shared.ts",
            r#"
import { workflow } from "stead";
import { SHARED } from "./_lib/shared.ts";
export default workflow("uses-shared", { asks: { a: SHARED } }, async () => {});
"#,
        );
        write_file(
            root,
            "also_uses_shared.ts",
            r#"
import { workflow } from "stead";
import { SHARED } from "./_lib/shared.ts";
export default workflow("also-uses-shared", { asks: { b: SHARED } }, async () => {});
"#,
        );
        write_file(
            root,
            "standalone.ts",
            r#"
import { workflow } from "stead";
export default workflow("standalone", {}, async () => {});
"#,
        );
    }

    let first = load_folder(dir1.path()).await.unwrap();
    let second_copy = load_folder(dir2.path()).await.unwrap();

    // Deterministic across different directory paths on disk.
    assert_eq!(
        first.entry("uses_shared.ts").unwrap().version,
        second_copy.entry("uses_shared.ts").unwrap().version
    );
    assert_eq!(
        first.entry("also_uses_shared.ts").unwrap().version,
        second_copy.entry("also_uses_shared.ts").unwrap().version
    );
    assert_eq!(
        first.entry("standalone.ts").unwrap().version,
        second_copy.entry("standalone.ts").unwrap().version
    );

    let v_uses_initial = first.entry("uses_shared.ts").unwrap().version.clone();
    let v_also_initial = first.entry("also_uses_shared.ts").unwrap().version.clone();
    let v_standalone_initial = first.entry("standalone.ts").unwrap().version.clone();

    // Changing an unimported file changes NO entry point's hash.
    write_file(dir1.path(), "_lib/unused.ts", "export const UNUSED = 2;\n");
    let after_unused = load_folder(dir1.path()).await.unwrap();
    assert_eq!(
        after_unused.entry("uses_shared.ts").unwrap().version,
        v_uses_initial
    );
    assert_eq!(
        after_unused.entry("also_uses_shared.ts").unwrap().version,
        v_also_initial
    );
    assert_eq!(
        after_unused.entry("standalone.ts").unwrap().version,
        v_standalone_initial
    );

    // Changing a type-only imported file changes the hash of entry points that import it.
    write_file(
        dir1.path(),
        "_lib/types.ts",
        "export interface Meta { v: 2 }\n",
    );
    let after_types = load_folder(dir1.path()).await.unwrap();
    let v_uses_after_types = after_types.entry("uses_shared.ts").unwrap().version.clone();
    assert_ne!(v_uses_after_types, v_uses_initial);
    assert_eq!(
        after_types.entry("standalone.ts").unwrap().version,
        v_standalone_initial
    );

    // Changing a transitively imported value file changes BOTH entry points that depend on it,
    // and leaves the independent entry point untouched.
    write_file(dir1.path(), "_lib/deep.ts", "export const DEEP = 'v2';\n");
    let after_deep = load_folder(dir1.path()).await.unwrap();
    assert_ne!(
        after_deep.entry("uses_shared.ts").unwrap().version,
        v_uses_after_types
    );
    assert_ne!(
        after_deep.entry("also_uses_shared.ts").unwrap().version,
        v_also_initial
    );
    assert_eq!(
        after_deep.entry("standalone.ts").unwrap().version,
        v_standalone_initial
    );

    // Changing one entry point changes only that entry point's hash.
    let v_uses_after_deep = after_deep.entry("uses_shared.ts").unwrap().version.clone();
    write_file(
        dir1.path(),
        "standalone.ts",
        r#"
import { workflow } from "stead";
export default workflow("standalone", { concurrency: 1 }, async () => {});
"#,
    );
    let after_standalone = load_folder(dir1.path()).await.unwrap();
    assert_eq!(
        after_standalone.entry("uses_shared.ts").unwrap().version,
        v_uses_after_deep
    );
    assert_ne!(
        after_standalone.entry("standalone.ts").unwrap().version,
        v_standalone_initial
    );
}

#[tokio::test]
async fn uncaught_sync_and_async_errors_produce_source_mapped_ts_stacks() {
    // Multi-file synchronous stack trace with heavy TypeScript type declarations shifting lines.
    {
        let dir = tempdir().unwrap();
        // Line 1..15 in _lib/leaf.ts: throw is on line 14.
        write_file(
            dir.path(),
            "_lib/leaf.ts",
            "\
export interface LeafConfig {
    alpha: string;
    beta: number;
    gamma: boolean;
    delta: string[];
}

export type LeafMode = \"strict\" | \"loose\";

export function explode(cfg: LeafConfig, mode: LeafMode): never {
    const label: string = `${cfg.alpha}:${mode}`;
    if (label.length > 0) {
        // Intentional error on line 14.
        throw new Error(`leaf failure: ${label}`);
    }
    throw new Error(\"unreachable\");
}
",
        );

        // Line 1..14 in _lib/middle.ts: call to explode() is on line 13.
        write_file(
            dir.path(),
            "_lib/middle.ts",
            "\
import { explode, type LeafConfig, type LeafMode } from \"./leaf.ts\";

interface WrapperA {
    one: number;
    two: number;
    three: number;
}

type WrapperB = WrapperA & { four: string };

export function invokeLeaf(name: string, _unused?: WrapperB): never {
    const cfg: LeafConfig = { alpha: name, beta: 1, gamma: true, delta: [] };
    return explode(cfg, \"strict\" as LeafMode);
}
",
        );

        // Line 1..13 in boom.ts: call to invokeLeaf() is on line 12.
        write_file(
            dir.path(),
            "boom.ts",
            "\
import { workflow } from \"stead\";
import { invokeLeaf } from \"./_lib/middle.ts\";

interface TopTypes {
    a: string;
    b: string;
    c: string;
    d: string;
}

const _hint: TopTypes | null = null;
const name = invokeLeaf(\"triage\");
export default workflow(name, {}, async () => {});
",
        );

        let err = load_folder(dir.path()).await.unwrap_err();
        let LoadError::Script { entry, error } = err else {
            panic!("expected LoadError::Script, got: {err:?}");
        };
        assert_eq!(entry, "boom.ts");
        assert_eq!(error.name.as_deref(), Some("Error"));
        assert_eq!(error.message, "leaf failure: triage:strict");

        let leaf_frame = error
            .frames
            .iter()
            .find(|f| f.file == "_lib/leaf.ts")
            .unwrap_or_else(|| panic!("missing _lib/leaf.ts frame in:\n{}", error.stack));
        assert_eq!(leaf_frame.function.as_deref(), Some("explode"));
        assert_eq!(
            leaf_frame.line,
            Some(14),
            "expected _lib/leaf.ts:14 in:\n{}",
            error.stack
        );

        let middle_frame = error
            .frames
            .iter()
            .find(|f| f.file == "_lib/middle.ts")
            .unwrap_or_else(|| panic!("missing _lib/middle.ts frame in:\n{}", error.stack));
        assert_eq!(middle_frame.function.as_deref(), Some("invokeLeaf"));
        assert_eq!(
            middle_frame.line,
            Some(13),
            "expected _lib/middle.ts:13 in:\n{}",
            error.stack
        );

        let entry_frame = error
            .frames
            .iter()
            .find(|f| f.file == "boom.ts")
            .unwrap_or_else(|| panic!("missing boom.ts frame in:\n{}", error.stack));
        assert_eq!(
            entry_frame.line,
            Some(12),
            "expected boom.ts:12 in:\n{}",
            error.stack
        );

        assert!(error.stack.contains("_lib/leaf.ts:14:"));
        assert!(error.stack.contains("_lib/middle.ts:13:"));
        assert!(error.stack.contains("boom.ts:12:"));
    }

    // Async rejection via top-level `await` (exercises rquickjs `futures` + source mapping).
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "async_boom.ts",
            "\
import { workflow } from \"stead\";

interface Padding {
    a: number;
    b: number;
    c: number;
    d: number;
    e: number;
}

type MorePadding = Padding & { f: string };

async function loadConfig(_p?: MorePadding): Promise<string> {
    await Promise.resolve();
    throw new Error(\"async init failed\");
}

const name = await loadConfig();
export default workflow(name, {}, async () => {});
",
        );

        let err = load_folder(dir.path()).await.unwrap_err();
        let LoadError::Script { entry, error } = err else {
            panic!("expected LoadError::Script for async rejection, got: {err:?}");
        };
        assert_eq!(entry, "async_boom.ts");
        assert_eq!(error.message, "async init failed");
        let async_frame = error
            .frames
            .iter()
            .find(|f| f.function.as_deref() == Some("loadConfig"))
            .unwrap_or_else(|| panic!("missing loadConfig frame in:\n{}", error.stack));
        assert_eq!(async_frame.file, "async_boom.ts");
        assert_eq!(
            async_frame.line,
            Some(15),
            "expected async_boom.ts:15 in:\n{}",
            error.stack
        );
    }
}

#[tokio::test]
async fn a_file_with_a_parenthesis_in_its_name_is_named_in_the_stack() {
    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "daily (copy).ts",
        "\
type A = 1;
export const a: number = 1;
throw new Error(\"boom\");
",
    );

    let err = load_folder(dir.path()).await.unwrap_err();
    let LoadError::Script { error, .. } = err else {
        panic!("expected LoadError::Script, got: {err:?}");
    };
    let frame = &error.frames[0];
    assert_eq!(frame.function.as_deref(), Some("<anonymous>"));
    assert_eq!(frame.file, "daily (copy).ts");
    assert_eq!(frame.line, Some(3), "in:\n{}", error.stack);
    assert!(
        error.stack.contains("(daily (copy).ts:3:"),
        "{}",
        error.stack
    );
}

#[tokio::test]
async fn handles_empty_folder_and_invalid_folder() {
    let dir = tempdir().unwrap();
    let loaded = load_folder(dir.path()).await.expect("empty folder loads");
    assert!(loaded.entries().is_empty());
    assert!(loaded.workflows().is_empty());

    let missing = dir.path().join("does-not-exist");
    let err = load_folder(&missing).await.unwrap_err();
    assert!(matches!(
        err,
        LoadError::Module(ModuleError::InvalidFolder { .. })
    ));
}

#[tokio::test]
async fn rejects_dynamic_external_imports_and_reports_ts_syntax_errors_in_imports() {
    // Uncaught dynamic import of a Node built-in is rejected with NodeBuiltin.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "dyn.ts",
            r#"
import { workflow } from "stead";
const mod = await import("node:child_process");
export default workflow(String(mod), {}, async () => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::NodeBuiltin { ref specifier, .. })
                if specifier == "node:child_process"
            ),
            "expected NodeBuiltin for dynamic import, got: {err:?}"
        );
    }

    // Caught dynamic import followed by a regular JS error surfaces the JS error, not the caught import.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "caught_then_throw.ts",
            "\
import { workflow } from \"stead\";

interface Pad {
    a: number;
    b: number;
    c: number;
}

try {
    await import(\"node:fs\");
} catch {}

const _p: Pad = { a: 1, b: 2, c: 3 };
throw new Error(\"real error after caught import\");
export default workflow(\"never\", {}, async () => {});
",
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        match err {
            LoadError::Script { entry, error } => {
                assert_eq!(entry, "caught_then_throw.ts");
                assert_eq!(error.message, "real error after caught import");
                assert!(
                    error
                        .frames
                        .iter()
                        .any(|f| f.file == "caught_then_throw.ts" && f.line == Some(14)),
                    "expected remapped line 14 in:\n{}",
                    error.stack
                );
            }
            other => panic!("expected Script error, got: {other:?}"),
        }
    }

    // Verbose (>256 byte) StripError in an imported `_lib/` file still reports ModuleError::Strip
    // despite QuickJS's 255-byte error message truncation.
    {
        let dir = tempdir().unwrap();
        let long_bad_path = format!("_lib/{}/bad.ts", "nested_segment_".repeat(16));
        write_file(dir.path(), &long_bad_path, "export const broken: = ;");
        write_file(
            dir.path(),
            "entry.ts",
            &format!(
                "import {{ workflow }} from \"stead\";\nimport {{ broken }} from \"./{long_bad_path}\";\nexport default workflow(String(broken), {{}}, async () => {{}});\n"
            ),
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::Strip(ref strip_err))
                if strip_err.file == long_bad_path && strip_err.to_string().len() > 256
            ),
            "expected StripError (>256 bytes) for {long_bad_path}, got: {err:?}"
        );
    }

    // Non-Error thrown value (e.g. string) is reported cleanly without panicking.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "throw_string.ts",
            r#"throw "plain string error";"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        match err {
            LoadError::Script { entry, error } => {
                assert_eq!(entry, "throw_string.ts");
                assert_eq!(error.name, None);
                assert_eq!(error.message, "plain string error");
            }
            other => panic!("expected Script error, got: {other:?}"),
        }
    }
}

#[tokio::test]
async fn accepts_empty_array_export_and_rejects_invalid_option_values() {
    // Empty array export is valid and still hashes the entry point.
    {
        let dir = tempdir().unwrap();
        write_file(dir.path(), "empty.ts", "export default [];\n");
        let loaded = load_folder(dir.path()).await.unwrap();
        assert_eq!(loaded.entries().len(), 1);
        assert!(loaded.entries()[0].definitions.is_empty());
        assert!(loaded.workflows().is_empty());
    }

    // Invalid concurrency (0) fails with a TypeError.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "bad_concurrency.ts",
            r#"
import { workflow } from "stead";
export default workflow("bad", { concurrency: 0 }, async () => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(matches!(
            err,
            LoadError::Script { ref error, .. }
            if error.name.as_deref() == Some("TypeError") && error.message.contains("concurrency")
        ));
    }

    // Invalid onEnd (non-function) fails with a TypeError.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "bad_on_end.ts",
            r#"
import { workflow } from "stead";
export default workflow("bad", { onEnd: "nope" as any }, async () => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(matches!(
            err,
            LoadError::Script { ref error, .. }
            if error.name.as_deref() == Some("TypeError") && error.message.contains("onEnd")
        ));
    }

    // Ask kind named "__proto__" is preserved instead of silently dropped on Object.prototype.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "proto_ask.ts",
            r#"
import { workflow } from "stead";
export default workflow("proto-ask", { asks: { ["__proto__"]: "Check proto" } }, async () => {});
"#,
        );
        let loaded = load_folder(dir.path()).await.unwrap();
        let wf = loaded.workflow("proto-ask").unwrap();
        assert_eq!(
            wf.definition.asks.get("__proto__").map(String::as_str),
            Some("Check proto")
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn broken_top_level_and_imported_ts_symlinks_fail_while_non_entry_symlinks_are_ignored() {
    use std::os::unix::fs::symlink;

    // Broken top-level `.ts` symlink fails the all-or-nothing folder load with ModuleError::Io.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "good.ts",
            r#"
import { workflow } from "stead";
export default workflow("good", {}, async () => {});
"#,
        );
        symlink(
            dir.path().join("does-not-exist.ts"),
            dir.path().join("triage.ts"),
        )
        .unwrap();

        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::Io { ref path, .. })
                if path.file_name().and_then(|n| n.to_str()) == Some("triage.ts")
            ),
            "expected ModuleError::Io for broken top-level .ts symlink, got: {err:?}"
        );
    }

    // Broken non-entry symlinks (README.md, *.test.ts, *.d.ts) are ignored.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "good.ts",
            r#"
import { workflow } from "stead";
export default workflow("good", {}, async () => {});
"#,
        );
        symlink(dir.path().join("missing.md"), dir.path().join("README.md")).unwrap();
        symlink(
            dir.path().join("missing.ts"),
            dir.path().join("good.test.ts"),
        )
        .unwrap();
        symlink(dir.path().join("missing.d.ts"), dir.path().join("env.d.ts")).unwrap();

        let loaded = load_folder(dir.path())
            .await
            .expect("broken non-entry symlinks should be ignored");
        assert_eq!(loaded.entries().len(), 1);
        assert!(loaded.workflow("good").is_some());
    }

    // Broken relative-import symlink inside `_lib/` fails with ModuleError::Io.
    {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("_lib")).unwrap();
        symlink(
            dir.path().join("missing_helper.ts"),
            dir.path().join("_lib/helper.ts"),
        )
        .unwrap();
        write_file(
            dir.path(),
            "entry.ts",
            r#"
import { workflow } from "stead";
import { x } from "./_lib/helper.ts";
export default workflow(String(x), {}, async () => {});
"#,
        );

        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::Io { ref path, .. })
                if path.file_name().and_then(|n| n.to_str()) == Some("helper.ts")
            ),
            "expected ModuleError::Io for broken imported symlink, got: {err:?}"
        );
    }
}

#[tokio::test]
async fn concurrent_and_overlapping_dynamic_imports_preserve_module_errors() {
    // Promise.all rejects with the first dynamic import's ModuleError even after the second import
    // job has also failed in the same turn.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "parallel_imports.ts",
            r#"
import { workflow } from "stead";
await Promise.all([import("node:fs"), import("zod")]);
export default workflow("never", {}, async () => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::NodeBuiltin { ref specifier, .. })
                if specifier == "node:fs"
            ),
            "expected NodeBuiltin for Promise.all dynamic imports, got: {err:?}"
        );
    }

    // Overlapping caught second dynamic import must not clobber the first dynamic import's error.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "overlap_imports.ts",
            r#"
import { workflow } from "stead";
const first = import("node:fs");
try {
    await import("zod");
} catch {}
await first;
export default workflow("never", {}, async () => {});
"#,
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                LoadError::Module(ModuleError::NodeBuiltin { ref specifier, .. })
                if specifier == "node:fs"
            ),
            "expected NodeBuiltin for overlapping dynamic imports, got: {err:?}"
        );
    }
}

#[tokio::test]
async fn supports_ambient_dts_type_only_imports_in_source_closure_and_hash() {
    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "_lib/base.d.ts",
        r#"
export declare const BASE_TAG: string;
export interface BaseConfig {
    name: string;
}
"#,
    );
    write_file(
        dir.path(),
        "_lib/ambient.d.ts",
        r#"
import type { BaseConfig } from "./base.d.ts";
export const VERSION: string;
export interface Config extends BaseConfig {
    retries: number;
}
"#,
    );
    write_file(
        dir.path(),
        "uses_dts.ts",
        r#"
import { workflow } from "stead";
import type { Config } from "./_lib/ambient.d.ts";

const makeName = (cfg?: Config): string => cfg?.name ?? "uses-dts";
export default workflow(makeName(), {}, async () => {});
"#,
    );

    let first = load_folder(dir.path())
        .await
        .expect("ambient .d.ts type-only import should load cleanly");
    let entry = first.entry("uses_dts.ts").expect("uses_dts.ts entry");
    assert!(entry.sources.contains_key("uses_dts.ts"));
    assert!(entry.sources.contains_key("_lib/ambient.d.ts"));
    assert!(entry.sources.contains_key("_lib/base.d.ts"));
    let v1 = entry.version.clone();

    // Modifying the ambient `.d.ts` file changes the entry point's version hash.
    write_file(
        dir.path(),
        "_lib/ambient.d.ts",
        r#"
import type { BaseConfig } from "./base.d.ts";
export const VERSION: string;
export interface Config extends BaseConfig {
    retries: number;
    timeoutMs: number;
}
"#,
    );
    let second = load_folder(dir.path()).await.unwrap();
    assert_ne!(second.entry("uses_dts.ts").unwrap().version, v1);
}

/// Loads a folder whose one entry point runs `code` and then defines a Workflow, on a thread of its
/// own. A load that never ends fails here.
fn load_with(code: &str) -> impl FnOnce() -> LoadError + use<> {
    let dir = tempdir().unwrap();
    let source = format!(
        "import {{ workflow }} from \"stead\";\n{code}\nexport default workflow(\"w\", {{}}, async () => {{}});\n"
    );
    write_file(dir.path(), "endless.ts", &source);
    let (sender, loaded) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _ = sender.send(runtime.block_on(load_folder(dir.path())));
    });
    move || {
        let patience = std::time::Duration::from_secs(40);
        let loaded = loaded.recv_timeout(patience).expect("the load ends");
        loaded.unwrap_err()
    }
}

#[test]
fn an_entry_point_that_never_finishes_evaluating_is_refused() {
    let endless = [
        "for (;;) { try { for (;;) {} } catch {} }",
        "(async () => { for (;;) await Promise.resolve(); })();",
        "for (;;) await Promise.resolve();",
    ];
    for error in endless.map(load_with) {
        let expected = LoadError::Runtime {
            entry: "endless.ts".to_owned(),
            message: "evaluating it took longer than 5 s".to_owned(),
        };
        assert_eq!(error(), expected);
    }
}

#[tokio::test]
async fn reports_unhandled_detached_promise_rejections_with_source_mapped_stacks() {
    // Detached unawaited async error is caught and source-mapped to the original `.ts` line.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "detached.ts",
            "\
import { workflow } from \"stead\";

interface Pad {
    a: number;
    b: number;
    c: number;
    d: number;
}

async function init(_p?: Pad): Promise<void> {
    await Promise.resolve();
    throw new Error(\"detached rejection\");
}

init();
export default workflow(\"detached\", {}, async () => {});
",
        );

        let err = load_folder(dir.path()).await.unwrap_err();
        let LoadError::Script { entry, error } = err else {
            panic!("expected LoadError::Script for detached rejection, got: {err:?}");
        };
        assert_eq!(entry, "detached.ts");
        assert_eq!(error.message, "detached rejection");
        assert!(
            error
                .frames
                .iter()
                .any(|f| f.file == "detached.ts" && f.line == Some(12)),
            "expected remapped detached.ts:12 in:\n{}",
            error.stack
        );
    }

    // A rejected promise that has `.catch()` attached later is not reported as unhandled.
    {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "handled_later.ts",
            r#"
import { workflow } from "stead";
const p = Promise.reject(new Error("handled"));
p.catch(() => {});
export default workflow("handled-later", {}, async () => {});
"#,
        );

        let loaded = load_folder(dir.path())
            .await
            .expect("handled promise rejection should not fail load");
        assert!(loaded.workflow("handled-later").is_some());
    }
}

#[tokio::test]
async fn cancelling_load_with_unhandled_rejection_drops_cleanly_without_aborting() {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    struct FlagWaker(AtomicBool);

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "hang_after_reject.ts",
        r#"
import { workflow } from "stead";
Promise.reject(new Error("boom"));
await new Promise(() => {});
export default workflow("never", {}, async () => {});
"#,
    );

    let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&flag));
    let mut cx = Context::from_waker(&waker);

    {
        let mut fut = pin!(load_folder(dir.path()));
        loop {
            flag.0.store(false, Ordering::SeqCst);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(other) => {
                    panic!("expected pending future for never-settling module, got: {other:?}")
                }
                Poll::Pending => {
                    if !flag.0.load(Ordering::SeqCst) {
                        break;
                    }
                }
            }
        }
        // Dropping `fut` here cancels `load_folder` while `unhandled` holds live
        // `Persistent<Value<'static>>` handles; must release them before `JS_FreeRuntime`.
    }
}

#[tokio::test]
async fn files_reached_only_through_import_calls_are_part_of_the_version() {
    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "example.ts",
        r#"
import { workflow } from "stead";
import { open } from "./_lib/door";
export default workflow("example", {}, async () => {
    const { x } = await import("./_lib/x");
    return [x, await open(), await import("stead")];
});
"#,
    );
    write_file(dir.path(), "_lib/x.ts", "export const x = 1;\n");
    write_file(
        dir.path(),
        "_lib/door.ts",
        r#"export const open = async () => (await import("./hall.js")).hall();"#,
    );
    write_file(
        dir.path(),
        "_lib/hall.ts",
        r#"export const hall = async () => (await import("./room")).room;"#,
    );
    write_file(dir.path(), "_lib/room/index.ts", "export const room = 1;\n");

    let first = load_folder(dir.path()).await.unwrap();
    let entry = first.entry("example.ts").unwrap();
    assert_eq!(
        entry.sources.keys().collect::<Vec<_>>(),
        [
            "_lib/door.ts",
            "_lib/hall.ts",
            "_lib/room/index.ts",
            "_lib/x.ts",
            "example.ts"
        ]
    );

    let mut version = entry.version.clone();
    for path in ["_lib/x.ts", "_lib/room/index.ts"] {
        write_file(dir.path(), path, "export const x = 2, room = 2;\n");
        let next = load_folder(dir.path()).await.unwrap();
        let changed = next.entry("example.ts").unwrap().version.clone();
        assert_ne!(changed, version, "{path}");
        version = changed;
    }
}

#[tokio::test]
async fn an_import_call_that_names_no_file_is_refused_at_load() {
    for argument in ["path", "`./_lib/x`", r#""./_lib/" + "x""#] {
        let dir = tempdir().unwrap();
        write_file(dir.path(), "_lib/x.ts", "export const x = 1;\n");
        write_file(
            dir.path(),
            "_lib/door.ts",
            &format!(
                "export const open = async (path: string) =>\n    await import({argument});\n"
            ),
        );
        write_file(
            dir.path(),
            "example.ts",
            r#"
import { workflow } from "stead";
import { open } from "./_lib/door";
export default workflow("example", {}, async () => open("./x"));
"#,
        );
        let error = load_folder(dir.path()).await.unwrap_err().to_string();
        assert!(error.contains("_lib/door.ts:2:11: "), "{argument}: {error}");
        assert!(error.contains("string literal"), "{argument}: {error}");
    }
}

#[tokio::test]
async fn an_import_call_that_never_runs_is_checked_like_a_static_import() {
    for specifier in ["./_lib/missing", "zod", "node:fs", "../outside"] {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "example.ts",
            &format!(
                r#"
import {{ workflow }} from "stead";
export default workflow("example", {{}}, async () => await import("{specifier}"));
"#
            ),
        );
        let err = load_folder(dir.path()).await.unwrap_err();
        let LoadError::Module(err) = err else {
            panic!("{specifier}: {err:?}");
        };
        assert!(err.to_string().contains(specifier), "{err}");
    }
}

#[tokio::test]
async fn files_named_only_by_import_types_are_part_of_the_version() {
    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "example.ts",
        r#"
import { workflow } from "stead";
const config: import("./_lib/types").Config = { retries: 1 };
type Values = typeof import("./_lib/values");
type Boxed = import("./_lib/box").Box<Array<import("./_lib/item").Item>>;
const wait: import("stead").Duration = "5m";
export default workflow("example", {}, async () => config.retries);
"#,
    );
    let leaves = [
        "_lib/box.ts",
        "_lib/item.ts",
        "_lib/nested.ts",
        "_lib/values.ts",
    ];
    for path in leaves {
        write_file(dir.path(), path, "export type Box<T> = T;\n");
    }
    write_file(
        dir.path(),
        "_lib/types.ts",
        r#"export type Config = { retries: number; nested?: import("./nested").Box<1> };"#,
    );

    let first = load_folder(dir.path()).await.unwrap();
    let entry = first.entry("example.ts").unwrap();
    assert_eq!(
        entry.sources.keys().collect::<Vec<_>>(),
        [
            "_lib/box.ts",
            "_lib/item.ts",
            "_lib/nested.ts",
            "_lib/types.ts",
            "_lib/values.ts",
            "example.ts"
        ]
    );

    let mut version = entry.version.clone();
    for path in leaves.into_iter().chain(["_lib/types.ts"]) {
        write_file(dir.path(), path, "export type Box<T> = [T];\n");
        let next = load_folder(dir.path()).await.unwrap();
        let changed = next.entry("example.ts").unwrap().version.clone();
        assert_ne!(changed, version, "{path}");
        version = changed;
    }
}

#[tokio::test]
async fn an_import_type_that_names_no_file_is_refused_at_load() {
    for specifier in ["./_lib/missing", "zod", "node:fs", "../outside"] {
        for annotation in ["import(\"{}\").T", "Array<typeof import(\"{}\")>"] {
            let annotation = annotation.replace("{}", specifier);
            let dir = tempdir().unwrap();
            write_file(
                dir.path(),
                "example.ts",
                &format!(
                    r#"
import {{ workflow }} from "stead";
let value: {annotation};
export default workflow("example", {{}}, async () => {{}});
"#
                ),
            );
            let err = load_folder(dir.path()).await.unwrap_err();
            let LoadError::Module(err) = err else {
                panic!("{annotation}: {err:?}");
            };
            assert!(err.to_string().contains(specifier), "{err}");
        }
    }
}

/// An entry that holds `declaration`, or that only type-imports the module that does: an
/// `export import` is a `require` call in a module that runs.
fn write_import_equals(root: &Path, holder: &str, declaration: &str) {
    let import = if holder == "example.ts" {
        declaration
    } else {
        write_file(root, holder, declaration);
        r#"import type * as Held from "./_lib/held";"#
    };
    write_file(
        root,
        "example.ts",
        &format!(
            r#"
import {{ workflow }} from "stead";
{import}
export default workflow("example", {{}}, async () => {{}});
"#
        ),
    );
}

const IMPORT_EQUALS: [(&str, &str); 4] = [
    ("example.ts", r#"import type X = require("{}");"#),
    (
        "example.ts",
        r#"import X = require("{}"); let value: X.Config;"#,
    ),
    ("example.ts", r#"export import type X = require("{}");"#),
    ("_lib/held.ts", r#"export import X = require("{}");"#),
];

#[tokio::test]
async fn files_named_only_by_import_equals_declarations_are_part_of_the_version() {
    for (holder, declaration) in IMPORT_EQUALS {
        let specifier = if holder == "example.ts" {
            "./_lib/types"
        } else {
            "./types"
        };
        let declaration = declaration.replace("{}", specifier);
        let dir = tempdir().unwrap();
        write_import_equals(dir.path(), holder, &declaration);
        write_file(dir.path(), "_lib/types.ts", "export type Config = 1;\n");

        let first = load_folder(dir.path()).await.expect(&declaration);
        let entry = first.entry("example.ts").unwrap();
        assert!(
            entry.sources.contains_key("_lib/types.ts"),
            "{declaration}: {:?}",
            entry.sources.keys()
        );

        write_file(dir.path(), "_lib/types.ts", "export type Config = 2;\n");
        let next = load_folder(dir.path()).await.unwrap();
        assert_ne!(
            next.entry("example.ts").unwrap().version,
            entry.version,
            "{declaration}"
        );
    }
}

#[tokio::test]
async fn an_import_equals_declaration_that_names_no_file_is_refused_at_load() {
    for specifier in ["./missing", "zod", "node:fs", "../../outside"] {
        for (holder, declaration) in IMPORT_EQUALS {
            let declaration = declaration.replace("{}", specifier);
            let dir = tempdir().unwrap();
            write_import_equals(dir.path(), holder, &declaration);
            let err = load_folder(dir.path()).await.unwrap_err();
            let LoadError::Module(err) = err else {
                panic!("{declaration}: {err:?}");
            };
            assert!(err.to_string().contains(specifier), "{err}");
        }
    }
}

#[tokio::test]
async fn rejects_malformed_every_and_daily_triggers_at_load() {
    let invalid = [
        r#"every("")"#,
        r#"every("0s")"#,
        r#"every("0ms")"#,
        r#"every("0 minutes")"#,
        r#"every("-5m")"#,
        r#"every("1.5h")"#,
        r#"every("5")"#,
        r#"every("minutes")"#,
        r#"every("soon")"#,
        r#"daily("")"#,
        r#"daily("9:00")"#,
        r#"daily("24:00")"#,
        r#"daily("09:60")"#,
        r#"daily("09:00:00")"#,
        r#"daily(" 09:00")"#,
        r#"daily("09:00 ")"#,
        r#"daily("09:0")"#,
        r#"daily("09:00", { weekdays: [] })"#,
        r#"daily("09:00", { weekdays: ["monday"] as any })"#,
        r#"daily("09:00", { weekdays: ["Mon"] as any })"#,
        r#"daily("09:00", { weekdays: ["tues"] as any })"#,
        r#"daily("09:00", { weekdays: ["mon", "funday"] as any })"#,
        r#"daily("09:00", { weekdays: [""] as any })"#,
    ];

    for expr in invalid {
        let dir = tempdir().unwrap();
        write_file(
            dir.path(),
            "bad.ts",
            &format!(
                r#"
import {{ workflow, every, daily }} from "stead";
export default workflow("bad", {{ triggers: [{expr}] }}, async () => {{}});
"#
            ),
        );
        let err = load_folder(dir.path())
            .await
            .expect_err(&format!("{expr} should be rejected"));
        assert!(
            matches!(
                err,
                LoadError::Script { ref error, .. }
                if error.name.as_deref() == Some("TypeError")
            ),
            "{expr}: expected Script TypeError, got {err:?}"
        );
    }

    let dir = tempdir().unwrap();
    write_file(
        dir.path(),
        "valid.ts",
        r#"
import { workflow, every, daily } from "stead";
export default workflow(
    "valid",
    {
        triggers: [
            every("250ms"),
            every("3 seconds"),
            every("5m"),
            every("45 minutes"),
            every("2h"),
            every("1 day"),
            daily("00:00"),
            daily("23:59", { weekdays: ["mon", "tue", "wed", "thu", "fri", "sat", "sun"] }),
        ],
    },
    async () => {},
);
"#,
    );
    load_folder(dir.path())
        .await
        .expect("valid triggers should load");
}
