//! TypeScript type stripping via `oxc` and source-map stack remapping.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ImportExpression, TSExternalModuleReference, TSImportType};
use oxc_ast_visit::Visit;
use oxc_ast_visit::walk::{walk_import_expression, walk_ts_import_type};
use oxc_codegen::{Codegen, CodegenOptions, CodegenReturn};
use oxc_parser::{ParseOptions, Source};
use oxc_semantic::SemanticBuilder;
use oxc_sourcemap::SourceMap;
use oxc_span::SourceType;
use oxc_transformer::{TransformOptions, Transformer};
use serde::{Deserialize, Serialize};

use crate::awaits::wrap_awaits;

/// A single stack frame in a JavaScript error trace, after source-map remapping when available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackFrame {
    /// Function or method name, if present in the frame.
    pub function: Option<String>,
    /// Source file path (relative to the workflows folder for user modules).
    pub file: String,
    /// 1-based line number in the source file, if available.
    pub line: Option<u32>,
    /// 1-based column number in the source file, if available.
    pub column: Option<u32>,
}

/// Failure while parsing or stripping TypeScript syntax from a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripError {
    /// Canonical relative path of the module that failed.
    pub file: String,
    /// Diagnostic messages emitted by `oxc`.
    pub diagnostics: Vec<String>,
}

impl fmt::Display for StripError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "failed to strip TypeScript in {}: {}",
            self.file,
            self.diagnostics.join("; ")
        )
    }
}

impl std::error::Error for StripError {}

/// JavaScript output, source map, and import specifiers from stripping one TypeScript module.
#[derive(Debug, Clone)]
pub(crate) struct StrippedModule {
    pub(crate) code: String,
    pub(crate) source_map: SourceMap<'static>,
    /// Module specifiers from the original TypeScript AST: static ones (including `import type`),
    /// those of `import()` calls, of `import("…")` types and of `import X = require("…")`.
    pub(crate) imports: Vec<String>,
}

/// Remapped stack trace string together with structured frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MappedStack {
    pub(crate) stack: String,
    pub(crate) frames: Vec<StackFrame>,
}

/// Collection of source maps keyed by canonical module name for remapping JS error stacks.
#[derive(Debug, Default, Clone)]
pub(crate) struct SourceMapTable {
    maps: BTreeMap<String, SourceMap<'static>>,
}

impl SourceMapTable {
    pub(crate) fn insert(&mut self, module_name: String, source_map: SourceMap<'static>) {
        self.maps.insert(module_name, source_map);
    }

    pub(crate) fn remap_stack(&self, raw_stack: &str) -> MappedStack {
        let mut frames = Vec::new();
        let mut lines = Vec::new();

        for raw_line in raw_stack.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(rest) = trimmed.strip_prefix("at ") else {
                lines.push(raw_line.to_owned());
                continue;
            };

            let (function, location) = self.split_frame(rest);
            let (file, line, column) = parse_location(location);
            let remapped = self.remap_frame(function, file, line, column);
            lines.push(format_frame(&remapped));
            frames.push(remapped);
        }

        MappedStack {
            stack: lines.join("\n"),
            frames,
        }
    }

    /// Splits `function (location)`. A file or function name may itself contain ` (`, so the split
    /// whose location names a mapped module wins, the longest such name first. Frames of other
    /// files split at the last ` (`.
    fn split_frame<'a>(&self, rest: &'a str) -> (Option<&'a str>, &'a str) {
        let Some(inner) = rest.strip_suffix(')') else {
            return (None, rest);
        };
        inner
            .match_indices(" (")
            .map(|(at, separator)| (&inner[..at], &inner[at + separator.len()..]))
            .find(|(_, location)| self.maps.contains_key(parse_location(location).0))
            .or_else(|| inner.rsplit_once(" ("))
            .map_or((None, rest), |(function, location)| {
                (Some(function), location)
            })
    }

    fn remap_frame(
        &self,
        function: Option<&str>,
        file: &str,
        line: Option<u32>,
        column: Option<u32>,
    ) -> StackFrame {
        if let (Some(line_1based), Some(map)) = (line, self.maps.get(file)) {
            let table = map.generate_lookup_table();
            let dst_line = line_1based.saturating_sub(1);
            let dst_col = column.unwrap_or(1).saturating_sub(1);
            if let Some(token) = map.lookup_source_view_token_approx(&table, dst_line, dst_col) {
                return StackFrame {
                    function: function.map(ToOwned::to_owned),
                    file: token.get_source().unwrap_or(file).to_owned(),
                    line: Some(token.get_src_line() + 1),
                    column: Some(token.get_src_col() + 1),
                };
            }
        }

        StackFrame {
            function: function.map(ToOwned::to_owned),
            file: file.to_owned(),
            line,
            column,
        }
    }
}

fn parse_location(location: &str) -> (&str, Option<u32>, Option<u32>) {
    if let Some((before_last, last)) = location.rsplit_once(':')
        && let Ok(last_num) = last.parse::<u32>()
    {
        if let Some((file, line_str)) = before_last.rsplit_once(':')
            && !file.is_empty()
            && let Ok(line_num) = line_str.parse::<u32>()
        {
            return (file, Some(line_num), Some(last_num));
        }
        if !before_last.is_empty() {
            return (before_last, Some(last_num), None);
        }
    }
    (location, None, None)
}

fn format_frame(frame: &StackFrame) -> String {
    let location = match (frame.line, frame.column) {
        (Some(line), Some(col)) => format!("{}:{line}:{col}", frame.file),
        (Some(line), None) => format!("{}:{line}", frame.file),
        (None, _) => frame.file.clone(),
    };
    match &frame.function {
        Some(func) => format!("    at {func} ({location})"),
        None => format!("    at {location}"),
    }
}

fn check_diagnostics<I, D>(module_name: &str, diagnostics: I) -> Result<(), StripError>
where
    I: IntoIterator<Item = D>,
    D: fmt::Display,
{
    let messages: Vec<String> = diagnostics.into_iter().map(|d| d.to_string()).collect();
    if messages.is_empty() {
        Ok(())
    } else {
        Err(StripError {
            file: module_name.to_owned(),
            diagnostics: messages,
        })
    }
}

/// The imports of a module that its module record leaves out: `import()` calls, `import("…")` types
/// and `import X = require("…")`. Only a string literal says, before the code runs, which file has to
/// be part of the version.
#[derive(Default)]
struct InlineImports {
    specifiers: Vec<String>,
    /// Where each `import()` of anything else starts.
    computed: Vec<u32>,
}

impl<'a> Visit<'a> for InlineImports {
    fn visit_import_expression(&mut self, import: &ImportExpression<'a>) {
        let specifier = match &import.source {
            Expression::StringLiteral(literal) => literal.value.as_str(),
            _ => None,
        };
        match specifier {
            Some(specifier) => self.specifiers.push(specifier.to_owned()),
            None => self.computed.push(import.span.start),
        }
        walk_import_expression(self, import);
    }

    fn visit_ts_import_type(&mut self, import: &TSImportType<'a>) {
        // A lone surrogate is written as `\uXXXX` text, and the load fails to find that file.
        self.specifiers
            .push(import.source.value.display().to_string());
        walk_ts_import_type(self, import);
    }

    fn visit_ts_external_module_reference(&mut self, reference: &TSExternalModuleReference<'a>) {
        self.specifiers
            .push(reference.expression.value.display().to_string());
    }
}

/// The 1-based line and column at a byte offset.
fn line_and_column(source: &str, offset: u32) -> (usize, usize) {
    let before = &source[..offset as usize];
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let line = before.matches('\n').count() + 1;
    (line, before[line_start..].chars().count() + 1)
}

/// Strip TypeScript syntax from `source`, wrap its awaits, and keep a source map pointing back to `module_name`.
pub(crate) fn strip_typescript(
    module_name: &str,
    source: &str,
) -> Result<StrippedModule, StripError> {
    let allocator = Allocator::default();
    let source_type = if module_name.ends_with(".d.ts") {
        SourceType::d_ts()
    } else {
        SourceType::ts()
    };
    let parser_ret =
        Source::from_str(source, source_type, &allocator).parse_with_options(ParseOptions {
            build_module_record: true,
            ..ParseOptions::default()
        });
    check_diagnostics(module_name, parser_ret.diagnostics)?;

    let mut imports: Vec<String> = parser_ret
        .module_record
        .as_ref()
        .map(|record| {
            record
                .requested_modules
                .keys()
                .map(|spec| spec.as_str().to_owned())
                .collect()
        })
        .unwrap_or_default();

    let mut program = parser_ret.program;
    let mut inline = InlineImports::default();
    inline.visit_program(&program);
    check_diagnostics(
        module_name,
        inline.computed.iter().map(|&offset| {
            let (line, column) = line_and_column(source, offset);
            format!(
                "{module_name}:{line}:{column}: `import()` needs a string literal, so that the file is part of the workflow's version"
            )
        }),
    )?;
    imports.append(&mut inline.specifiers);
    imports.sort();
    imports.dedup();

    // Before the transformer, which could rewrite what has to be refused. Its scopes have to see the
    // wrapped code, too.
    let refused = wrap_awaits(&mut program, &allocator);
    check_diagnostics(
        module_name,
        refused.iter().map(|refused| {
            let (line, column) = line_and_column(source, refused.offset);
            let construct = refused.construct;
            format!(
                "{module_name}:{line}:{column}: {construct} can't be used in a workflow; await each value in a plain loop"
            )
        }),
    )?;

    let semantic_ret = SemanticBuilder::new()
        .with_excess_capacity(2.0)
        .with_enum_eval(true)
        .build(&program);
    check_diagnostics(module_name, semantic_ret.diagnostics)?;

    let scoping = semantic_ret.semantic.into_scoping();
    let transform_options = TransformOptions::default();
    let transform_ret = Transformer::new(&allocator, Path::new(module_name), &transform_options)
        .build_with_scoping(scoping, &mut program);
    check_diagnostics(module_name, transform_ret.diagnostics)?;

    let codegen_options = CodegenOptions {
        source_map_path: Some(PathBuf::from(module_name)),
        ..CodegenOptions::default()
    };
    let CodegenReturn { code, map, .. } =
        Codegen::new().with_options(codegen_options).build(&program);
    let source_map = map.map(SourceMap::into_owned).unwrap_or_default();

    Ok(StrippedModule {
        code,
        source_map,
        imports,
    })
}

#[cfg(test)]
mod tests {
    use super::{SourceMapTable, StackFrame, strip_typescript};

    #[test]
    fn strips_types_and_preserves_original_line_mapping() {
        let ts = "\
interface Payload {
    issue: string;
    count: number;
    nested: {
        flag: boolean;
    };
}

type ResultKind = \"ok\" | \"skip\";

import type { Unused } from \"./types.ts\";

export function compute(p: Payload): ResultKind {
    const label = p.issue as string;
    if (label.length > 0) {
        throw new Error(\"boom\");
    }
    return \"ok\" satisfies ResultKind;
}
";
        let stripped = strip_typescript("triage.ts", ts).expect("valid TS should strip");
        assert!(!stripped.code.contains("interface Payload"));
        assert!(!stripped.code.contains("import type"));
        assert!(stripped.code.contains("throw new Error(\"boom\")"));
        assert_eq!(stripped.imports, vec!["./types.ts"]);

        // Find the 1-based generated line containing the throw statement.
        let gen_line = stripped
            .code
            .lines()
            .position(|line| line.contains("throw new Error(\"boom\")"))
            .expect("stripped code must contain throw line") as u32
            + 1;
        // Original line is 16 (1-based) in `ts` above.
        assert!(
            gen_line < 16,
            "expected stripped line ({gen_line}) to shift earlier than original line 16"
        );

        let mut table = SourceMapTable::default();
        table.insert("triage.ts".to_owned(), stripped.source_map);

        let raw_stack = format!(
            "    at compute (triage.ts:{gen_line}:1)\n    at <eval> (triage.ts:1:1)\n    at nativeFn (native)\n"
        );
        let mapped = table.remap_stack(&raw_stack);

        assert_eq!(mapped.frames.len(), 3);
        assert_eq!(mapped.frames[0].function.as_deref(), Some("compute"));
        assert_eq!(mapped.frames[0].file, "triage.ts");
        assert_eq!(mapped.frames[0].line, Some(16));
        assert!(
            mapped.stack.contains("at compute (triage.ts:16:"),
            "remapped stack should point to original line 16:\n{}",
            mapped.stack
        );
        assert_eq!(
            mapped.frames[2],
            StackFrame {
                function: Some("nativeFn".to_owned()),
                file: "native".to_owned(),
                line: None,
                column: None,
            }
        );
    }

    #[test]
    fn splits_frames_whose_names_contain_a_parenthesis() {
        let mut table = SourceMapTable::default();
        for name in ["copy).ts", "daily (copy).ts"] {
            let module = strip_typescript(name, "throw 1;").expect("module strips");
            table.insert(name.to_owned(), module.source_map);
        }

        let mapped = table.remap_stack(
            "    at <anonymous> (daily (copy).ts:1:1)\n    at retry (once) (daily (copy).ts:1:1)\n    at retry (once) (native)\n    at daily (copy).ts:1:1\n",
        );

        let names: Vec<_> = mapped
            .frames
            .iter()
            .map(|frame| (frame.function.as_deref(), frame.file.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                (Some("<anonymous>"), "daily (copy).ts"),
                (Some("retry (once)"), "daily (copy).ts"),
                (Some("retry (once)"), "native"),
                (None, "daily (copy).ts"),
            ]
        );
    }

    #[test]
    fn rejects_invalid_typescript_syntax() {
        let err = strip_typescript("broken.ts", "export const x: = ;")
            .expect_err("invalid TS syntax must fail");
        assert_eq!(err.file, "broken.ts");
        assert!(!err.diagnostics.is_empty());
    }

    #[test]
    fn remaps_multi_file_and_bare_location_frames() {
        let helper_ts = "\
export type Config = {
    retries: number;
    delayMs: number;
};

export function failNow(cfg: Config): never {
    throw new Error(String(cfg.retries));
}
";
        let entry_ts = "\
import { failNow, type Config } from \"./_lib/helper.ts\";

interface Extra {
    a: string;
    b: string;
    c: string;
}

export function start(cfg: Config): void {
    failNow(cfg);
}
";
        let helper = strip_typescript("_lib/helper.ts", helper_ts).expect("helper strips");
        let entry = strip_typescript("entry.ts", entry_ts).expect("entry strips");

        let helper_gen_line = helper
            .code
            .lines()
            .position(|l| l.contains("throw new Error"))
            .unwrap() as u32
            + 1;
        let entry_gen_line = entry
            .code
            .lines()
            .position(|l| l.contains("failNow(cfg)"))
            .unwrap() as u32
            + 1;

        let mut table = SourceMapTable::default();
        table.insert("_lib/helper.ts".to_owned(), helper.source_map);
        table.insert("entry.ts".to_owned(), entry.source_map);

        let raw_stack = format!(
            "    at failNow (_lib/helper.ts:{helper_gen_line}:1)\n    at entry.ts:{entry_gen_line}:1\n"
        );
        let mapped = table.remap_stack(&raw_stack);

        assert_eq!(mapped.frames[0].file, "_lib/helper.ts");
        assert_eq!(mapped.frames[0].line, Some(7));
        assert_eq!(mapped.frames[1].function, None);
        assert_eq!(mapped.frames[1].file, "entry.ts");
        assert_eq!(mapped.frames[1].line, Some(10));
    }
}
