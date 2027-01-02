// Stress-runs the integration test binaries whose sources changed since the base commit, and the
// unit tests in the changed src/ files that os_paths in ci.yml lists, so that a racy test fails
// before it merges instead of passing its one CI run.
//
// The base is $STRESS_BASE when set (for a PR, CI passes the first parent of the merge commit
// it checks out), otherwise the merge base with origin/main. With no base to compare against,
// all of them are stress-run, as with $STRESS_ALL set. $STRESS_COUNT is the number of iterations.
//
// With --check-hubs, it runs no tests. It checks instead that each tests/common/mod.rs with
// submodules holds nothing but their declarations and re-exports, which is what lets an edit to one
// submodule narrow to the binaries that use it.
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, relative } from "node:path/posix";
import { isAtOrUnder, parseOsPaths } from "./check-os-paths.ts";
import { runWithSurvivorCheck } from "./with-macos-tmpdir.ts";

const DEFAULT_ITERATIONS = 20;
const TEST_SOURCES = ":(glob)crates/*/tests/**/*.rs";
const SRC_SOURCES = ":(glob)crates/*/src/**/*.rs";
const HUB_SOURCES = ":(glob)crates/*/tests/common/mod.rs";
// The scope job in ci.yml looks for the same attributes.
const TEST_ATTRIBUTE = /^[ \t]*#\[(?:tokio::)?test(?=[\](])/m;

export interface TestBinary {
	package: string;
	name: string;
	/** The crate root's path, relative to the repository root. */
	root: string;
}

/** A lib or bin target, whose unit tests are in its src/ files. */
export interface SourceTarget {
	package: string;
	name: string;
	kind: "lib" | "bin";
	/** The crate root's path, relative to the repository root. */
	root: string;
}

/** The unit tests under one module path of a lib or bin target. */
export interface UnitTests
	extends Pick<SourceTarget, "package" | "name" | "kind"> {
	/** Such as `mcp::shim`, or empty for every test in the target. */
	module: string;
}

/** A binary's package and name, which together are unique in the workspace. */
type BinaryName = Pick<TestBinary, "package" | "name">;

/** A test that the stress run leaves out, named with the binary it is in. */
export type PureTest = BinaryName & { test: string };

// Binaries that are pure single-threaded computation, so that running one again can't end
// differently: no threads, async tasks, processes, sockets, mutating files, HashMap iteration
// order, randomness, or wall clock. Each still runs once in check:test, once in check:test-musl
// and once in the nightly macOS run.
// The exceptions are stead-harness::{agy,agy_orders,opencode} and the six stead-engine suites
// noted beside them below.
const PURE_BINARIES: BinaryName[] = [
	// stead-protocol: frame serde, codec, golden files (read-only unless UPDATE_SCHEMA is set),
	// truncation, wire conventions, and the in-memory ClientSession state machine.
	// Left stressed: layout_ops and thread_log_fold (proptest), protocol_fixtures,
	// server_backpressure, and server_terminals (HashMap-backed ServerSession harnesses).
	...[
		"client_session",
		"codec",
		"environment_index_frames",
		"handshake_frames",
		"layout_golden",
		"project_frames",
		"request_frames",
		"restart_frames",
		"stream_frames",
		"terminal_frames",
		"thread_frames",
		"thread_log_golden",
		"thread_log_limit",
		"wire_conventions",
	].map((name) => ({ package: "stead-protocol", name })),
	// stead-harness: in-memory adapter state machines, wire parsers, static replay transcripts
	// (sorted; read-only unless UPDATE_HARNESS_EVENTS is set), model serde, and version notices.
	// Left stressed: driver (tokio::test + tokio::spawn), adapters (scans src/ on disk), and the
	// reader/session_check suites (filesystem, temp dirs, clocks, processes, threads), except
	// agy, agy_orders and opencode. agy and agy_orders write only to per-test temp directories on
	// one thread; agy also opens per-test conversation_summaries.db SQLite files (dropped before
	// polling, no concurrent writer) and has one Home::pinned() test aged 1 hour in the past whose
	// finish_child_work() call does not check freshness. opencode writes SQLite files and reads
	// the wall clock, but each test builds its own database in its own temp directory and reads it
	// on one thread with no concurrent writer, and its times are far from the reader's freshness
	// thresholds, so there is no race to find.
	...[
		"acp",
		"acp_catalogue",
		"acp_replay",
		"adapter",
		"agy",
		"agy_orders",
		"agy_replay",
		"claude",
		"claude_background",
		"claude_controls",
		"claude_orders",
		"claude_replay",
		"claude_session",
		"claude_steers",
		"model",
		"opencode",
		"pi",
		"pi_replay",
		"version_notices",
	].map((name) => ({ package: "stead-harness", name })),
	// stead-engine: deterministic workflow engine runs over MemoryHost (manual clock, SplitMix64
	// random(), sorted entry-point discovery) on tokio's single-threaded current_thread runtime
	// (features `macros`, `rt` only); stead.js overrides Date.now/Math.random and deletes
	// globalThis.performance. These six suites only write per-test tempdir() workflow sources on
	// one thread via common::load / fs::write / fs::create_dir; schedules uses AtomicBool only for
	// its single-threaded WakeFlag, and waits uses Arc<Mutex<...>> only for single-threaded
	// ExecGate and exec recording. Left stressed: load (OS filesystem and symlink behaviour, in
	// os_paths).
	...["lifecycle", "replay", "schedules", "schema", "triggers", "waits"].map(
		(name) => ({ package: "stead-engine", name }),
	),
	// stead-cli: key binding resolution and schema form state, both in memory.
	...["keymap", "schema_form"].map((name) => ({ package: "stead-cli", name })),
	// stead-vt: emulators fed bytes on the test's own thread.
	...["client", "emulator", "vt_fixtures"].map((name) => ({
		package: "stead-vt",
		name,
	})),
];

// Individual pure tests inside binaries that are otherwise still stress-run.
const PURE_TESTS: PureTest[] = [];

interface StrippedSource {
	/** Comments replaced with spaces; string literal contents preserved for `#[path = "..."]`. */
	withStrings: string;
	/** Comments and string literal contents replaced with spaces. */
	withoutStrings: string;
	/** Exact source slices of all string, raw string, and char literals in order. */
	literals: string[];
}

function blankRange(chars: string[], from: number, to: number): void {
	for (let k = from; k < to; k++) {
		if (chars[k] !== "\n") chars[k] = " ";
	}
}

/**
 * Strips Rust line comments and nested block comments while keeping string literals intact in
 * `withStrings` and blanking their contents in `withoutStrings`. Both strings keep the original
 * length and newline positions, so match indices align between them.
 */
export function stripRustComments(source: string): StrippedSource {
	const withStrings = source.split("");
	const withoutStrings = source.split("");
	const literals: string[] = [];
	const blankBoth = (from: number, to: number) => {
		blankRange(withStrings, from, to);
		blankRange(withoutStrings, from, to);
	};
	const blankStringContents = (from: number, to: number) => {
		blankRange(withoutStrings, from, to);
	};

	const len = source.length;
	let i = 0;
	while (i < len) {
		const ch = source[i];
		const next = source[i + 1];
		// Line comment
		if (ch === "/" && next === "/") {
			const start = i;
			i += 2;
			while (i < len && source[i] !== "\n") i++;
			blankBoth(start, i);
			continue;
		}
		// Block comment (Rust allows nesting)
		if (ch === "/" && next === "*") {
			const start = i;
			i += 2;
			let depth = 1;
			while (i < len && depth > 0) {
				if (source[i] === "/" && source[i + 1] === "*") {
					depth++;
					i += 2;
				} else if (source[i] === "*" && source[i + 1] === "/") {
					depth--;
					i += 2;
				} else {
					i++;
				}
			}
			blankBoth(start, i);
			continue;
		}
		// Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
		const atIdentBoundary =
			i === 0 || !/[A-Za-z0-9_]/.test(source[i - 1] ?? "");
		if (
			atIdentBoundary &&
			(ch === "r" || ((ch === "b" || ch === "c") && next === "r"))
		) {
			let j = ch === "r" ? i + 1 : i + 2;
			let hashes = 0;
			while (j < len && source[j] === "#") {
				hashes++;
				j++;
			}
			if (source[j] === '"') {
				const bodyStart = j + 1;
				j = bodyStart;
				const close = `"${"#".repeat(hashes)}`;
				const end = source.indexOf(close, j);
				const bodyEnd = end === -1 ? len : end;
				const litEnd = end === -1 ? len : end + close.length;
				literals.push(source.slice(i, litEnd));
				blankStringContents(bodyStart, bodyEnd);
				i = litEnd;
				continue;
			}
		}
		// Regular string literal
		if (ch === '"') {
			const start = i;
			const bodyStart = i + 1;
			i = bodyStart;
			while (i < len) {
				if (source[i] === "\\") {
					i += 2;
					continue;
				}
				if (source[i] === '"') break;
				i++;
			}
			blankStringContents(bodyStart, i);
			if (i < len) i++;
			literals.push(source.slice(start, i));
			continue;
		}
		// Char or byte literal, without confusing lifetime ticks like `'a`.
		if (ch === "'") {
			if (next === "\\" && i + 2 < len) {
				let j = i + 3;
				while (
					j < len &&
					j < i + 12 &&
					source[j] !== "'" &&
					source[j] !== "\n"
				) {
					j++;
				}
				if (source[j] === "'") {
					blankStringContents(i + 1, j);
					literals.push(source.slice(i, j + 1));
					i = j + 1;
					continue;
				}
			} else if (next !== undefined && next !== "\n" && source[i + 2] === "'") {
				blankStringContents(i + 1, i + 2);
				literals.push(source.slice(i, i + 3));
				i += 3;
				continue;
			}
		}
		i++;
	}

	return {
		withStrings: withStrings.join(""),
		withoutStrings: withoutStrings.join(""),
		literals,
	};
}

interface ModDecl {
	name: string;
	target: string | null;
	hasPathAttr: boolean;
	hasMacroUse: boolean;
	isCfgTest: boolean;
}

const MOD_DECL =
	/((?:#\[(?:[^\]"]|"[^"]*")*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;/g;

function resolveModTarget(
	file: string,
	modName: string,
	pathAttr: string | undefined,
	isDirOwning: boolean,
	hasFile: (path: string) => boolean,
): string | null {
	const dir = dirname(file);
	// Per the Rust Reference, non-inline `#[path = "..."] mod name;` always resolves from
	// `dirname(file)`, even inside a non-`mod.rs` helper module.
	if (pathAttr !== undefined) return join(dir, pathAttr);
	const searchDir = isDirOwning ? dir : file.slice(0, -3);
	const fileMod = join(searchDir, `${modName}.rs`);
	if (hasFile(fileMod)) return fileMod;
	const dirMod = join(searchDir, modName, "mod.rs");
	if (hasFile(dirMod)) return dirMod;
	return null;
}

function sliceModAttrs(match: RegExpMatchArray, withStrings: string): string {
	if (match.index === undefined) return "";
	return withStrings.slice(match.index, match.index + (match[1] ?? "").length);
}

function extractPathAttr(
	match: RegExpMatchArray,
	withStrings: string,
): string | undefined {
	const attrsWithoutStrings = match[1] ?? "";
	if (
		!/#\[path\s*=\s*"[^"]*"\]/.test(attrsWithoutStrings) ||
		match.index === undefined
	) {
		return undefined;
	}
	const attrsWithStrings = sliceModAttrs(match, withStrings);
	return /#\[path\s*=\s*"([^"]*)"\]/.exec(attrsWithStrings)?.[1];
}

function parsePathTargets(file: string, stripped: StrippedSource): string[] {
	const dir = dirname(file);
	const targets: string[] = [];
	for (const match of stripped.withoutStrings.matchAll(MOD_DECL)) {
		const pathAttr = extractPathAttr(match, stripped.withStrings);
		if (pathAttr !== undefined) targets.push(join(dir, pathAttr));
	}
	return targets;
}

function parseModDecls(
	file: string,
	stripped: StrippedSource,
	isDirOwning: boolean,
	hasFile: (path: string) => boolean,
): ModDecl[] {
	const decls: ModDecl[] = [];
	const { withStrings, withoutStrings } = stripped;
	for (const match of withoutStrings.matchAll(MOD_DECL)) {
		const attrsWithoutStrings = match[1] ?? "";
		const modName = match[2];
		if (!modName) continue;
		const hasMacroUse = /#\[macro_use\]/.test(attrsWithoutStrings);
		const isCfgTest = /#\[cfg\([^\]]*\btest\b/.test(attrsWithoutStrings);
		const pathAttr = extractPathAttr(match, withStrings);
		const target = resolveModTarget(
			file,
			modName,
			pathAttr,
			isDirOwning,
			hasFile,
		);
		decls.push({
			name: modName,
			target,
			hasPathAttr: pathAttr !== undefined,
			hasMacroUse,
			isCfgTest,
		});
	}
	return decls;
}

interface NarrowedNames {
	modExports: Set<string>;
	valueExports: Set<string>;
	globMods: Set<string>;
}

interface NarrowedEffect extends NarrowedNames {
	all: false;
	directMods: Set<string>;
	narrowedMods: Map<string, NarrowedNames>;
}

type FileEffect = { all: true; exportsMacro: boolean } | NarrowedEffect;

const USE_STMT = /\b(?:(pub(?:\([^)]*\))?)\s+)?use\s+([^;]+);/g;
const INNER_MACRO_USE = /#!\[macro_use\]/;
const MACRO_EXPORT_OR_INNER_USE = /#\[macro_export\]|#!\[macro_use\]/;
const PATH_CHAIN = /(?:::)?[A-Za-z_]\w*(?:\s*::\s*[A-Za-z_]\w*)+/g;
const EXTERNAL_USE_ROOTS = new Set(["std", "core", "alloc"]);

function escapeRegExp(value: string): string {
	return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function hasIdentifier(code: string, identifiers: Set<string>): boolean {
	for (const id of identifiers) {
		if (new RegExp(`\\b${escapeRegExp(id)}\\b`).test(code)) return true;
	}
	return false;
}

function mergeNarrowedNames(
	target: NarrowedNames,
	source: NarrowedNames,
): boolean {
	const beforeMods = target.modExports.size;
	const beforeValues = target.valueExports.size;
	const beforeGlobs = target.globMods.size;
	for (const id of source.modExports) target.modExports.add(id);
	for (const id of source.valueExports) target.valueExports.add(id);
	for (const name of source.globMods) target.globMods.add(name);
	return (
		target.modExports.size !== beforeMods ||
		target.valueExports.size !== beforeValues ||
		target.globMods.size !== beforeGlobs
	);
}

function hasGlobImport(uses: ParsedUse[], modNames: Set<string>): boolean {
	const targets = new Set(modNames);
	let grew = true;
	while (grew) {
		grew = false;
		for (const stmt of uses) {
			for (const item of stmt.items) {
				if (item.isGlob || !item.exported) continue;
				const root = item.segments[0] ?? "";
				if (EXTERNAL_USE_ROOTS.has(root)) continue;
				const last = item.segments[item.segments.length - 1] ?? "";
				const target =
					last === "self"
						? (item.segments[item.segments.length - 2] ?? "")
						: last;
				if (targets.has(target) && !targets.has(item.exported)) {
					targets.add(item.exported);
					grew = true;
				}
			}
		}
	}
	for (const stmt of uses) {
		for (const item of stmt.items) {
			if (!item.isGlob) continue;
			const root = item.segments[0] ?? "";
			if (EXTERNAL_USE_ROOTS.has(root)) continue;
			// Only the module being globbed: in `common::other::*`, that is `other`, not the hub.
			const parent = item.segments[item.segments.length - 2];
			if (parent !== undefined && targets.has(parent)) return true;
		}
	}
	return false;
}

/**
 * Whether `code` references any affected module name (via a `use` path or a `::`-qualified
 * path chain whose leading segment isn't `std`/`core`/`alloc`, ignoring method calls and final
 * segments like `common::claude()`), any re-exported non-module identifier, or a glob import of
 * `globTargets`.
 */
function matchesEffect(
	code: string,
	names: NarrowedNames,
	globTargets?: Set<string>,
): boolean {
	if (hasIdentifier(code, names.valueExports)) return true;
	if (names.modExports.size === 0 && !globTargets?.size) return false;

	const uses = parseUseStatements(code);
	if (globTargets && hasGlobImport(uses, globTargets)) return true;
	if (names.modExports.size === 0) return false;

	for (const stmt of uses) {
		for (const item of stmt.items) {
			const root = item.segments[0] ?? "";
			if (EXTERNAL_USE_ROOTS.has(root)) continue;
			if (item.segments.some((seg) => names.modExports.has(seg))) return true;
		}
	}

	for (const match of code.matchAll(PATH_CHAIN)) {
		const segments = splitPathSegments(match[0].replace(/^::/, ""));
		if (segments.length < 2) continue;
		if (EXTERNAL_USE_ROOTS.has(segments[0] ?? "")) continue;
		if (segments.slice(0, -1).some((seg) => names.modExports.has(seg))) {
			return true;
		}
	}
	return false;
}

function splitPathSegments(path: string): string[] {
	return path
		.split("::")
		.map((s) => s.trim())
		.filter(Boolean);
}

interface UseItem {
	segments: string[];
	exported: string;
	isGlob: boolean;
}

function parseUseItems(rawTree: string, prefix: string[] = []): UseItem[] {
	const items: UseItem[] = [];
	let depth = 0;
	let start = 0;
	const pushPart = (part: string) => {
		const trimmed = part.trim();
		if (!trimmed) return;
		const open = trimmed.indexOf("{");
		if (open !== -1) {
			const close = trimmed.lastIndexOf("}");
			if (close === -1) return;
			const head = trimmed
				.slice(0, open)
				.replace(/::\s*$/, "")
				.trim();
			const headSegments = head ? splitPathSegments(head) : [];
			const inner = trimmed.slice(open + 1, close);
			items.push(...parseUseItems(inner, [...prefix, ...headSegments]));
			return;
		}
		const [leftRaw = "", aliasRaw] = trimmed.split(/\s+as\s+/);
		const leftSegments = [...prefix, ...splitPathSegments(leftRaw)];
		const leaf = leftSegments[leftSegments.length - 1] ?? "";
		if (leaf === "*") {
			items.push({ segments: leftSegments, exported: "*", isGlob: true });
			return;
		}
		const exported = aliasRaw
			? aliasRaw.trim()
			: leaf === "self"
				? (leftSegments[leftSegments.length - 2] ?? "")
				: leaf;
		items.push({ segments: leftSegments, exported, isGlob: false });
	};

	for (let i = 0; i < rawTree.length; i++) {
		const ch = rawTree[i];
		if (ch === "{") depth++;
		else if (ch === "}") depth--;
		else if (ch === "," && depth === 0) {
			pushPart(rawTree.slice(start, i));
			start = i + 1;
		}
	}
	pushPart(rawTree.slice(start));
	return items;
}

interface ParsedUse {
	start: number;
	end: number;
	isPub: boolean;
	rawPath: string;
	items: UseItem[];
}

function parseUseStatements(code: string): ParsedUse[] {
	const uses: ParsedUse[] = [];
	for (const match of code.matchAll(USE_STMT)) {
		if (match.index === undefined) continue;
		const isPub = match[1] !== undefined;
		const rawPath = (match[2] ?? "").trim();
		uses.push({
			start: match.index,
			end: match.index + match[0].length,
			isPub,
			rawPath,
			items: parseUseItems(rawPath),
		});
	}
	return uses;
}

function blankModDecl(chars: string[], modName: string): void {
	const re = new RegExp(
		`(?:pub(?:\\([^)]*\\))?\\s+)?mod\\s+${escapeRegExp(modName)}\\s*;`,
		"g",
	);
	const text = chars.join("");
	for (const match of text.matchAll(re)) {
		if (match.index !== undefined) {
			blankRange(chars, match.index, match.index + match[0].length);
		}
	}
}

/**
 * Checks whether a hub `mod.rs` only declares and/or `pub use`-re-exports its affected child
 * modules, and expands across sibling submodules that reference those affected modules or their
 * re-exported identifiers. Returns `null` when the hub itself depends on them (or uses a glob
 * re-export, private import, or `#[macro_use]`), so callers fall back to selecting every binary
 * that imports the hub.
 */
function analyzeHub(
	hubFile: string,
	state: NarrowedEffect,
	getStripped: (file: string) => StrippedSource | null,
	getMods: (file: string) => ModDecl[],
	collectSubtree: (root: string, skip: string) => Set<string>,
): NarrowedNames | null {
	const hubStripped = getStripped(hubFile);
	if (!hubStripped) return null;
	const code = hubStripped.withoutStrings;
	const bodyChars = code.split("");
	const uses = parseUseStatements(code);
	const childDecls = getMods(hubFile);

	const affectedMods = new Set<string>([
		...state.directMods,
		...state.narrowedMods.keys(),
	]);
	const names: NarrowedNames = {
		modExports: new Set(state.directMods),
		valueExports: new Set(),
		globMods: new Set(),
	};
	for (const [modName, narrowed] of state.narrowedMods) {
		names.globMods.add(modName);
		mergeNarrowedNames(names, narrowed);
	}

	const processed = new Set<string>();
	let grew = true;
	while (grew) {
		grew = false;
		for (const modName of affectedMods) {
			if (processed.has(modName)) continue;
			processed.add(modName);
			if (childDecls.some((d) => d.name === modName && d.hasMacroUse)) {
				return null;
			}
			const isDirect =
				state.directMods.has(modName) || !state.narrowedMods.has(modName);
			const narrowed = isDirect ? undefined : state.narrowedMods.get(modName);
			const normalizedPrefix = (item: UseItem) =>
				item.segments[0] === "self" ? item.segments.slice(1) : item.segments;
			const isModuleAlias = (item: UseItem) => {
				const segs = normalizedPrefix(item);
				return (
					(segs.length === 1 || (segs.length === 2 && segs[1] === "self")) &&
					item.exported !== modName
				);
			};

			// Guard against top-level grouped `use {mod::A, other::B};` mentioning modName.
			const groupedUses = uses.filter(
				(u) =>
					u.rawPath.replace(/^self::/, "").startsWith("{") &&
					new RegExp(`\\b${escapeRegExp(modName)}\\b`).test(u.rawPath),
			);
			if (groupedUses.length > 0) return null;

			if (isDirect) blankModDecl(bodyChars, modName);

			for (const stmt of uses) {
				const relevant = stmt.items.filter(
					(item) => normalizedPrefix(item)[0] === modName,
				);
				if (relevant.length === 0) continue;

				const matching = isDirect
					? relevant
					: relevant.filter((item) => {
							if (item.isGlob) return true;
							// Aliasing a narrowed module itself (`pub use sub as s;` or `sub::{self as s}`)
							// can hide calls.
							if (isModuleAlias(item)) return true;
							return normalizedPrefix(item)
								.slice(1)
								.some(
									(seg) =>
										narrowed?.modExports.has(seg) ||
										narrowed?.valueExports.has(seg) ||
										narrowed?.globMods.has(seg),
								);
						});
				if (matching.length === 0) continue;
				if (!stmt.isPub) return null;
				if (matching.some((item) => item.isGlob)) return null;
				if (!isDirect && matching.some(isModuleAlias)) return null;
				for (const item of matching) {
					if (!item.exported) continue;
					const leaf = item.segments[item.segments.length - 1] ?? "";
					if (leaf === "self" || names.modExports.has(leaf)) {
						names.modExports.add(item.exported);
					} else {
						names.valueExports.add(item.exported);
					}
				}
				blankRange(bodyChars, stmt.start, stmt.end);
			}
		}

		// If the hub itself still references any affected module, re-exported identifier, or
		// glob-imports a narrowed child module, fall back to all importers.
		if (matchesEffect(bodyChars.join(""), names, names.globMods)) return null;

		// Propagate to sibling submodules inside this hub that reference affected modules,
		// re-exported identifiers, or glob-import `super` or a narrowed child module.
		const siblingGlobTargets = new Set(["super", ...names.globMods]);
		for (const decl of childDecls) {
			if (!decl.target || affectedMods.has(decl.name)) continue;
			const subtree = collectSubtree(decl.target, hubFile);
			let touched = false;
			for (const file of subtree) {
				const stripped = getStripped(file);
				if (!stripped) continue;
				if (matchesEffect(stripped.withoutStrings, names, siblingGlobTargets)) {
					touched = true;
					break;
				}
			}
			if (touched) {
				affectedMods.add(decl.name);
				names.modExports.add(decl.name);
				grew = true;
			}
		}
	}

	return names;
}

function setsEqual(a: Set<string>, b: Set<string>): boolean {
	if (a.size !== b.size) return false;
	for (const value of a) {
		if (!b.has(value)) return false;
	}
	return true;
}

function narrowedNamesEqual(a: NarrowedNames, b: NarrowedNames): boolean {
	return (
		setsEqual(a.modExports, b.modExports) &&
		setsEqual(a.valueExports, b.valueExports) &&
		setsEqual(a.globMods, b.globMods)
	);
}

const PLAIN_MOD_DECL = /^(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;$/;

interface PlainModGap {
	list: Array<{ key: string; name: string }>;
	counts: Map<string, { count: number; name: string }>;
}

const newPlainModGap = (): PlainModGap => ({ list: [], counts: new Map() });

function splitHubLines(stripped: StrippedSource): {
	nonModLines: string[];
	plainModGaps: PlainModGap[];
} {
	const nonModLines: string[] = [];
	const plainModGaps: PlainModGap[] = [newPlainModGap()];
	const { withStrings, withoutStrings } = stripped;
	let depth = 0;
	let start = 0;
	while (start <= withStrings.length) {
		const nl = withStrings.indexOf("\n", start);
		const end = nl === -1 ? withStrings.length : nl;
		const lineWith = withStrings.slice(start, end).trim();
		const lineWithout = withoutStrings.slice(start, end).trim();
		if (lineWith !== "") {
			const plainMatch = depth === 0 ? PLAIN_MOD_DECL.exec(lineWithout) : null;
			if (plainMatch?.[1]) {
				const key = lineWithout.replace(/\s+/g, " ");
				const gap = plainModGaps[plainModGaps.length - 1];
				if (gap) {
					gap.list.push({ key, name: plainMatch[1] });
					const prev = gap.counts.get(key);
					gap.counts.set(key, {
						count: (prev?.count ?? 0) + 1,
						name: plainMatch[1],
					});
				}
			} else {
				nonModLines.push(lineWith);
				plainModGaps.push(newPlainModGap());
			}
		}
		for (let i = start; i < end; i++) {
			const ch = withoutStrings[i];
			if (ch === "{" || ch === "(" || ch === "[") depth++;
			else if (ch === "}" || ch === ")" || ch === "]") {
				depth = Math.max(0, depth - 1);
			}
		}
		if (nl === -1) break;
		start = nl + 1;
	}
	return { nonModLines, plainModGaps };
}

function modAttrsByName(stripped: StrippedSource): Map<string, string[]> {
	const attrs = new Map<string, string[]>();
	for (const match of stripped.withoutStrings.matchAll(MOD_DECL)) {
		const modName = match[2];
		if (!modName || match.index === undefined) continue;
		const rawAttrs = sliceModAttrs(match, stripped.withStrings)
			.replace(/\s+/g, " ")
			.trim();
		const list = attrs.get(modName) ?? [];
		list.push(rawAttrs);
		attrs.set(modName, list);
	}
	for (const list of attrs.values()) list.sort();
	return attrs;
}

function stringArraysEqual(a: string[], b: string[]): boolean {
	if (a.length !== b.length) return false;
	for (let i = 0; i < a.length; i++) {
		if (a[i] !== b[i]) return false;
	}
	return true;
}

/**
 * If a `mod.rs` edit only adds and/or removes unattributed top-level plain `mod name;` lines
 * (ignoring comments and blank lines, while comparing string literals intact and rejecting
 * attribute shifts onto or off any `mod` declaration), returns the affected module names;
 * otherwise returns `null` so callers fall back to selecting all hub importers.
 */
function changedPlainModDecls(
	baseStripped: StrippedSource,
	headStripped: StrippedSource,
): Set<string> | null {
	if (
		MACRO_EXPORT_OR_INNER_USE.test(baseStripped.withoutStrings) ||
		MACRO_EXPORT_OR_INNER_USE.test(headStripped.withoutStrings) ||
		!stringArraysEqual(baseStripped.literals, headStripped.literals)
	) {
		return null;
	}
	const base = splitHubLines(baseStripped);
	const head = splitHubLines(headStripped);
	if (!stringArraysEqual(base.nonModLines, head.nonModLines)) return null;

	const changedMods = new Set<string>();
	for (let i = 0; i < base.plainModGaps.length; i++) {
		const baseGap = base.plainModGaps[i];
		const headGap = head.plainModGaps[i];
		if (!baseGap || !headGap) return null;
		const unchangedKeys = new Set<string>();
		const allKeys = new Set([
			...baseGap.counts.keys(),
			...headGap.counts.keys(),
		]);
		for (const key of allKeys) {
			const baseEntry = baseGap.counts.get(key);
			const headEntry = headGap.counts.get(key);
			if ((baseEntry?.count ?? 0) === (headEntry?.count ?? 0)) {
				unchangedKeys.add(key);
				continue;
			}
			const modName = baseEntry?.name ?? headEntry?.name;
			if (!modName) return null;
			changedMods.add(modName);
		}
		const baseOrder = baseGap.list
			.filter((entry) => unchangedKeys.has(entry.key))
			.map((entry) => entry.key);
		const headOrder = headGap.list
			.filter((entry) => unchangedKeys.has(entry.key))
			.map((entry) => entry.key);
		if (!stringArraysEqual(baseOrder, headOrder)) return null;
	}
	if (changedMods.size === 0) return null;

	const baseAttrs = modAttrsByName(baseStripped);
	const headAttrs = modAttrsByName(headStripped);
	for (const modName of changedMods) {
		if (
			(baseAttrs.get(modName) ?? []).some((a) => a !== "") ||
			(headAttrs.get(modName) ?? []).some((a) => a !== "")
		) {
			return null;
		}
	}
	const allModNames = new Set([...baseAttrs.keys(), ...headAttrs.keys()]);
	for (const modName of allModNames) {
		if (changedMods.has(modName)) continue;
		if (
			!stringArraysEqual(
				baseAttrs.get(modName) ?? [],
				headAttrs.get(modName) ?? [],
			)
		) {
			return null;
		}
	}
	return changedMods;
}

/**
 * The binaries to stress-run for the `changed` files. `sources` holds the text of the test
 * sources, to trace `mod` and `#[path]` declarations transitively across crates and narrow
 * shared hub submodule edits to binaries that reference them. `baseSources` optionally holds the
 * base-commit contents of changed `mod.rs` files so edits that only add or remove plain `mod`
 * declarations can be narrowed instead of selecting every hub importer.
 */
export function selectTestBinaries(
	binaries: TestBinary[],
	sources: Map<string, string>,
	changed: string[],
	baseSources?: Map<string, string>,
): TestBinary[] {
	const changedSet = new Set(changed);
	const binaryRoots = new Set(binaries.map((b) => b.root));
	const knownFiles = new Set([...sources.keys(), ...changedSet]);
	const pathTargets = new Set<string>();
	const strippedCache = new Map<string, StrippedSource>();
	const modsCache = new Map<string, ModDecl[]>();

	const getStripped = (file: string): StrippedSource | null => {
		const cached = strippedCache.get(file);
		if (cached) return cached;
		const text = sources.get(file);
		if (text === undefined) return null;
		const stripped = stripRustComments(text);
		strippedCache.set(file, stripped);
		return stripped;
	};

	// Discover every file reached via `#[path = "..."]` first, because rustc gives those files
	// directory ownership (bare `mod child;` inside them resolves from `dirname(file)`).
	for (const file of sources.keys()) {
		const stripped = getStripped(file);
		if (!stripped) continue;
		for (const target of parsePathTargets(file, stripped)) {
			pathTargets.add(target);
		}
	}

	const hasKnownFile = (file: string) => knownFiles.has(file);

	const getMods = (file: string): ModDecl[] => {
		const cached = modsCache.get(file);
		if (cached) return cached;
		const stripped = getStripped(file);
		if (!stripped) return [];
		const isDirOwning =
			binaryRoots.has(file) ||
			file.endsWith("/main.rs") ||
			file.endsWith("/mod.rs") ||
			pathTargets.has(file);
		const decls = parseModDecls(file, stripped, isDirOwning, hasKnownFile);
		modsCache.set(file, decls);
		return decls;
	};

	const collectSubtree = (root: string, skip: string): Set<string> => {
		const visited = new Set<string>();
		const stack = [root];
		while (stack.length > 0) {
			const file = stack.pop();
			if (!file || file === skip || visited.has(file)) continue;
			visited.add(file);
			for (const decl of getMods(file)) {
				if (decl.target) stack.push(decl.target);
			}
		}
		return visited;
	};

	// Reverse module graph: child file -> every parent file/module name declaring it.
	const parents = new Map<string, { file: string; modName: string }[]>();
	for (const file of sources.keys()) {
		for (const decl of getMods(file)) {
			if (!decl.target) continue;
			const list = parents.get(decl.target) ?? [];
			list.push({ file, modName: decl.name });
			parents.set(decl.target, list);
		}
	}

	const hasInnerMacroUse = (file: string): boolean => {
		const stripped = getStripped(file);
		return stripped !== null && INNER_MACRO_USE.test(stripped.withoutStrings);
	};

	const effects = new Map<string, FileEffect>();
	const worklist: string[] = [];
	const enqueue = (file: string) => {
		if (!worklist.includes(file)) worklist.push(file);
	};

	const applyNarrowedHub = (
		hubFile: string,
		state: NarrowedEffect,
		prev: NarrowedEffect | undefined,
		fallbackExportsMacro: boolean,
	): void => {
		const analyzed = analyzeHub(
			hubFile,
			state,
			getStripped,
			getMods,
			collectSubtree,
		);
		if (!analyzed) {
			effects.set(hubFile, { all: true, exportsMacro: fallbackExportsMacro });
			enqueue(hubFile);
			return;
		}
		const grew = prev === undefined || !narrowedNamesEqual(prev, analyzed);
		state.modExports = analyzed.modExports;
		state.valueExports = analyzed.valueExports;
		state.globMods = analyzed.globMods;
		effects.set(hubFile, state);
		if (grew) enqueue(hubFile);
	};

	const newNarrowedEffect = (
		directMods: Set<string> = new Set(),
	): NarrowedEffect => ({
		all: false,
		directMods,
		narrowedMods: new Map(),
		modExports: new Set(),
		valueExports: new Set(),
		globMods: new Set(),
	});

	const directModsExportMacro = (
		hubFile: string,
		baseStripped: StrippedSource,
		directMods: Set<string>,
	): boolean => {
		const decls = [
			...getMods(hubFile),
			...parseModDecls(hubFile, baseStripped, true, hasKnownFile),
		];
		const roots = new Set<string>();
		for (const decl of decls) {
			if (decl.target && directMods.has(decl.name)) roots.add(decl.target);
		}
		for (const root of roots) {
			for (const subFile of collectSubtree(root, hubFile)) {
				const subStripped = getStripped(subFile);
				if (
					subStripped !== null &&
					MACRO_EXPORT_OR_INNER_USE.test(subStripped.withoutStrings)
				) {
					return true;
				}
			}
		}
		return false;
	};

	for (const file of changedSet) {
		const stripped = getStripped(file);
		const exportsMacro =
			stripped !== null &&
			MACRO_EXPORT_OR_INNER_USE.test(stripped.withoutStrings);
		const baseText = file.endsWith("/mod.rs")
			? baseSources?.get(file)
			: undefined;
		if (stripped !== null && baseText !== undefined) {
			const baseStripped = stripRustComments(baseText);
			const directMods = changedPlainModDecls(baseStripped, stripped);
			if (directMods !== null) {
				if (directModsExportMacro(file, baseStripped, directMods)) {
					effects.set(file, { all: true, exportsMacro: true });
					enqueue(file);
					continue;
				}
				applyNarrowedHub(
					file,
					newNarrowedEffect(directMods),
					undefined,
					exportsMacro,
				);
				continue;
			}
		}
		effects.set(file, { all: true, exportsMacro });
		enqueue(file);
	}

	while (worklist.length > 0) {
		const child = worklist.shift();
		if (!child) continue;
		const childEffect = effects.get(child);
		if (!childEffect) continue;
		const childExportsMacro = childEffect.all && childEffect.exportsMacro;

		for (const { file: parent, modName } of parents.get(child) ?? []) {
			const prev = effects.get(parent);
			if (prev?.all && (prev.exportsMacro || !childExportsMacro)) continue;

			// Narrowed hub effects only fold into enclosing hub `mod.rs` files. Non-hub parents
			// (such as binary roots and their helpers) are checked in `isAffected` against the
			// narrowed hub's exports across all of the binary's files outside the hub.
			if (
				!childEffect.all &&
				(!parent.endsWith("/mod.rs") || !sources.has(parent))
			) {
				continue;
			}

			const canNarrow =
				parent.endsWith("/mod.rs") &&
				(!changedSet.has(parent) || (prev !== undefined && !prev.all)) &&
				sources.has(parent) &&
				!childExportsMacro;
			if (!canNarrow) {
				effects.set(parent, {
					all: true,
					exportsMacro:
						Boolean(prev?.all && prev.exportsMacro) ||
						childExportsMacro ||
						hasInnerMacroUse(parent),
				});
				enqueue(parent);
				continue;
			}

			if (prev?.all) continue;
			const state: NarrowedEffect = prev ?? newNarrowedEffect();
			let stateChanged = prev === undefined;

			if (childEffect.all) {
				if (!state.directMods.has(modName)) {
					state.directMods.add(modName);
					state.narrowedMods.delete(modName);
					stateChanged = true;
				}
			} else if (!state.directMods.has(modName)) {
				const existing = state.narrowedMods.get(modName) ?? {
					modExports: new Set<string>(),
					valueExports: new Set<string>(),
					globMods: new Set<string>(),
				};
				const merged = mergeNarrowedNames(existing, childEffect);
				if (!state.narrowedMods.has(modName) || merged) {
					state.narrowedMods.set(modName, existing);
					stateChanged = true;
				}
			}

			if (!stateChanged) continue;
			applyNarrowedHub(parent, state, prev, hasInnerMacroUse(parent));
		}
	}

	const isAffected = (root: string): boolean => {
		const visited = new Set<string>();
		const hitHubs = new Map<string, Set<string>>();
		const stack = [root];
		while (stack.length > 0) {
			const file = stack.pop();
			if (!file || visited.has(file)) continue;
			visited.add(file);
			const effect = effects.get(file);
			if (effect?.all) return true;
			if (effect) continue;
			for (const decl of getMods(file)) {
				if (!decl.target) continue;
				const targetEffect = effects.get(decl.target);
				if (targetEffect?.all) return true;
				if (targetEffect) {
					const aliases = hitHubs.get(decl.target) ?? new Set<string>();
					aliases.add(decl.name);
					hitHubs.set(decl.target, aliases);
					continue;
				}
				stack.push(decl.target);
			}
		}

		// Narrowed hubs mounted beneath non-`/mod.rs` children of another narrowed hub did not
		// fold into the outer hub, and the DFS above stopped at the outer hub. Expand `hitHubs`
		// to a fixpoint so every such nested/cross-mounted narrowed hub is checked too.
		const hubQueue = [...hitHubs.keys()];
		const expandedHubs = new Set<string>(hubQueue);
		while (hubQueue.length > 0) {
			const hub = hubQueue.shift();
			if (!hub) continue;
			for (const sub of collectSubtree(hub, "")) {
				if (sub.endsWith("/mod.rs")) continue;
				for (const decl of getMods(sub)) {
					if (!decl.target) continue;
					const targetEffect = effects.get(decl.target);
					if (!targetEffect || targetEffect.all) continue;
					const aliases = hitHubs.get(decl.target) ?? new Set<string>();
					aliases.add(decl.name);
					hitHubs.set(decl.target, aliases);
					if (!expandedHubs.has(decl.target)) {
						expandedHubs.add(decl.target);
						hubQueue.push(decl.target);
					}
				}
			}
		}

		for (const [hub, aliases] of hitHubs) {
			const effect = effects.get(hub);
			if (!effect || effect.all) return true;
			const globTargets = new Set([...aliases, ...effect.globMods]);
			const filesToScan = new Set(visited);
			for (const otherHub of hitHubs.keys()) {
				if (otherHub === hub) continue;
				for (const sub of collectSubtree(otherHub, hub)) {
					filesToScan.add(sub);
				}
			}
			for (const file of filesToScan) {
				if (file === hub) continue;
				const stripped = getStripped(file);
				if (!stripped) continue;
				if (matchesEffect(stripped.withoutStrings, effect, globTargets)) {
					return true;
				}
			}
		}
		return false;
	};

	return binaries.filter((b) => isAffected(b.root));
}

// What a hub may hold, besides comments and attributes: `mod name;` and a `use` that is `pub` and
// has no glob.
const HUB_ITEM =
	/(?:pub(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_]\w*\s*;|pub(?:\([^)]*\))?\s+use\s[^;*]*;/y;
const ATTRIBUTE_START = /#!?\s*\[/y;

/** Where the attribute starting at `from` ends, or `null` if none starts there. */
function attributeEnd(code: string, from: number): number | null {
	ATTRIBUTE_START.lastIndex = from;
	if (!ATTRIBUTE_START.test(code)) return null;
	let end = ATTRIBUTE_START.lastIndex;
	for (let depth = 1; depth > 0 && end < code.length; end++) {
		if (code[end] === "[") depth++;
		else if (code[end] === "]") depth--;
	}
	return end;
}

/**
 * The first line of `source`, a `tests/common/mod.rs`, that a hub may not hold, or `null` if there
 * is none. A file that declares no submodules is not a hub, and may hold anything.
 */
export function hubViolation(
	source: string,
): { line: number; text: string } | null {
	const code = stripRustComments(source).withoutStrings;
	if (code.search(MOD_DECL) === -1) return null;
	let at = 0;
	while (at < code.length) {
		HUB_ITEM.lastIndex = at;
		if (/\s/.test(code.charAt(at))) {
			at++;
		} else if (HUB_ITEM.test(code)) {
			at = HUB_ITEM.lastIndex;
		} else {
			const end = attributeEnd(code, at);
			if (end === null) {
				const line = code.slice(0, at).split("\n").length;
				return { line, text: source.split("\n")[line - 1]?.trim() ?? "" };
			}
			at = end;
		}
	}
	return null;
}

/**
 * The module path of every file that a target compiles, found by following the `mod` declarations
 * from its root, whose own path is empty.
 */
function moduleTree(
	root: string,
	strip: (file: string) => StrippedSource,
	fileExists: (file: string) => boolean,
): Map<string, string> {
	const modules = new Map([[root, ""]]);
	const queue = [{ file: root, isDirOwning: true }];
	// The loop also visits what it appends.
	for (const { file, isDirOwning } of queue) {
		const parent = modules.get(file);
		for (const decl of parseModDecls(
			file,
			strip(file),
			isDirOwning,
			fileExists,
		)) {
			const child = decl.target;
			if (child === null || !fileExists(child) || modules.has(child)) continue;
			modules.set(child, parent ? `${parent}::${decl.name}` : decl.name);
			queue.push({
				file: child,
				isDirOwning: decl.hasPathAttr || child.endsWith("/mod.rs"),
			});
		}
	}
	return modules;
}

/**
 * The names of the inline modules in `code` that hold tests, and the code outside them. `code`
 * has no comments or string contents, so that every brace in it opens or closes a block.
 */
function inlineTestModules(code: string): { names: string[]; rest: string } {
	const names: string[] = [];
	const rest = code.split("");
	let end = 0;
	for (const match of code.matchAll(/\bmod\s+([A-Za-z_]\w*)\s*\{/g)) {
		// A module nested in the one before it is part of that one's path.
		if (match.index < end) continue;
		end = match.index + match[0].length;
		for (let depth = 1; depth > 0 && end < code.length; end++) {
			if (code[end] === "{") depth++;
			else if (code[end] === "}") depth--;
		}
		if (!TEST_ATTRIBUTE.test(code.slice(match.index, end))) continue;
		names.push(match[1] ?? "");
		blankRange(rest, match.index, end);
	}
	return { names, rest: rest.join("") };
}

/**
 * The unit tests to stress-run for the `changed` files: those of each src/ file that `osPaths`
 * covers and that has tests, in itself or in an out-of-line `#[cfg(test)]` module it declares.
 * They are picked by the module path each of `targets` compiles the file at, and a crate root's by
 * the test modules it holds.
 */
export function selectUnitTests(
	targets: SourceTarget[],
	osPaths: string[],
	changed: string[],
	readText: (file: string) => string = (file) => readFileSync(file, "utf8"),
	fileExists: (file: string) => boolean = existsSync,
): UnitTests[] {
	const strip = (file: string) => stripRustComments(readText(file));
	const trees = new Map<SourceTarget, Map<string, string>>();
	const treeOf = (target: SourceTarget): Map<string, string> => {
		const tree =
			trees.get(target) ?? moduleTree(target.root, strip, fileExists);
		trees.set(target, tree);
		return tree;
	};
	return changed.flatMap((file) => {
		const crateDir = /^(crates\/[^/]+\/)src\/.*\.rs$/.exec(file)?.[1];
		if (!crateDir || !fileExists(file)) return [];
		if (!osPaths.some((path) => isAtOrUnder(file, path))) return [];
		const ofCrate = targets.filter((t) => t.root.startsWith(crateDir));
		const isRoot = ofCrate.some((t) => t.root === file);
		const stripped = strip(file);
		const code = stripped.withoutStrings;
		const testModules = parseModDecls(
			file,
			stripped,
			isRoot || file.endsWith("/mod.rs"),
			fileExists,
		)
			.filter(
				(decl) =>
					decl.isCfgTest &&
					decl.target !== null &&
					fileExists(decl.target) &&
					TEST_ATTRIBUTE.test(strip(decl.target).withoutStrings),
			)
			.map((decl) => decl.name);
		if (!TEST_ATTRIBUTE.test(code) && testModules.length === 0) return [];

		return ofCrate.flatMap((target) => {
			const path = treeOf(target).get(file);
			if (path === undefined) return [];
			let modules = [path];
			if (path === "") {
				const inline = inlineTestModules(code);
				// A test outside every module has no path to pick it by.
				modules = TEST_ATTRIBUTE.test(inline.rest)
					? [""]
					: [...inline.names, ...testModules];
			}
			const { package: crate, name, kind } = target;
			return modules.map((module) => ({ package: crate, name, kind, module }));
		});
	});
}

// Binary names repeat across crates, so each is named with its package.
const binaryId = (binary: BinaryName): string =>
	`binary_id(${binary.package}::${binary.name})`;

const matchesBinary = (a: BinaryName, b: BinaryName): boolean =>
	a.package === b.package && a.name === b.name;

const unitTerm = (unit: UnitTests): string => {
	const terms = [`package(${unit.package})`, `kind(${unit.kind})`];
	// A package has one lib, but may have several bins.
	if (unit.kind === "bin") terms.push(`binary(${unit.name})`);
	if (unit.module) terms.push(`test(/^${unit.module}::/)`);
	return `(${terms.join(" & ")})`;
};

/**
 * The nextest filterset matching the tests of `binaries` and `unitTests` that are worth repeating,
 * or `null` when there are no unit tests and every selected binary is excluded as pure
 * single-threaded computation.
 */
export function stressFilterset(
	binaries: TestBinary[],
	pureTests: PureTest[] = PURE_TESTS,
	unitTests: UnitTests[] = [],
): string | null {
	const stressed = binaries.filter(
		(b) => !PURE_BINARIES.some((pure) => matchesBinary(b, pure)),
	);
	const terms = unitTests.map(unitTerm);
	if (stressed.length > 0) {
		const selected = stressed.map(binaryId);
		const leftOut = pureTests
			.filter((pure) => stressed.some((b) => matchesBinary(b, pure)))
			.map((pure) => ` - (${binaryId(pure)} & test(=${pure.test}))`);
		terms.unshift(`(${selected.join(" + ")})${leftOut.join("")}`);
	}
	return terms.length === 0 ? null : terms.join(" + ");
}

/** The iterations $STRESS_COUNT asks for. A bad value throws, or CI could pass without a stress run. */
export function stressCount(value: string | undefined): number {
	if (!value) return DEFAULT_ITERATIONS;
	if (!/^[1-9]\d*$/.test(value)) {
		throw new Error(`STRESS_COUNT must be a positive integer, not "${value}"`);
	}
	return Number(value);
}

function capture(...command: string[]): string {
	const { success, stdout } = Bun.spawnSync(command, { stderr: "inherit" });
	if (!success) throw new Error(`\`${command.join(" ")}\` failed`);
	return stdout.toString();
}

const captureLines = (...command: string[]): string[] =>
	capture(...command)
		.split("\n")
		.filter((line) => line !== "");

async function run(...command: string[]): Promise<void> {
	// Quoted where a shell would need it, so that the line can be pasted into one.
	const shown = command.map((arg) => (/[\s()&]/.test(arg) ? `'${arg}'` : arg));
	console.log(`$ ${shown.join(" ")}`);
	const exitCode = await runWithSurvivorCheck(command, {
		errorPrefix: "check-stress",
	});
	if (exitCode !== 0) process.exit(exitCode || 1);
}

function stressBase(): string | null {
	if (process.env.STRESS_ALL) return null;
	const mergeBase = Bun.spawnSync(["git", "merge-base", "HEAD", "origin/main"]);
	const base = process.env.STRESS_BASE || mergeBase.stdout.toString().trim();
	return base || null;
}

/** The files matching `pathspec` that differ from `base`, untracked ones included. */
function changedSources(pathspec: string, base: string | null): string[] {
	if (!base) return captureLines("git", "ls-files", "--", pathspec);
	return [
		// --no-renames lists a moved file's old path too, which may have been shared.
		...captureLines(
			"git",
			"diff",
			"--name-only",
			"--no-renames",
			base,
			"--",
			pathspec,
		),
		...captureLines(
			"git",
			"ls-files",
			"--others",
			"--exclude-standard",
			pathspec,
		),
	];
}

/** Loads base-commit contents for changed `mod.rs` files, omitting any absent at `base`. */
export function loadBaseModSources(
	base: string | null,
	changed: string[],
	cwd?: string,
): Map<string, string> {
	const baseSources = new Map<string, string>();
	if (!base) return baseSources;
	for (const file of new Set(changed)) {
		if (!file.endsWith("/mod.rs")) continue;
		const { success, stdout } = Bun.spawnSync(
			["git", "show", `${base}:${file}`],
			{ cwd, stderr: "ignore" },
		);
		if (success) baseSources.set(file, stdout.toString());
	}
	return baseSources;
}

/** The workspace's targets, as the test binaries and the targets that hold unit tests. */
function cargoTargets(): { tests: TestBinary[]; sources: SourceTarget[] } {
	const metadata: {
		workspace_root: string;
		packages: {
			name: string;
			targets: { name: string; kind: string[]; src_path: string }[];
		}[];
	} = JSON.parse(
		capture("cargo", "metadata", "--format-version=1", "--no-deps", "--locked"),
	);
	const tests: TestBinary[] = [];
	const sources: SourceTarget[] = [];
	for (const crate of metadata.packages) {
		for (const target of crate.targets) {
			const binary = {
				package: crate.name,
				name: target.name,
				root: relative(metadata.workspace_root, target.src_path),
			};
			if (target.kind.includes("test")) tests.push(binary);
			for (const kind of ["lib", "bin"] as const) {
				if (target.kind.includes(kind)) sources.push({ ...binary, kind });
			}
		}
	}
	return { tests, sources };
}

/**
 * Reads all existing `initialFiles` and transitively loads any `.rs` files named by `#[path]`
 * (such as `crates/stead-harness/examples/session_check.rs`, included by `tests/session_check.rs`),
 * as well as bare `mod` children of files loaded outside `initialFiles`.
 */
export function loadTestSources(
	initialFiles: string[],
	readText: (file: string) => string = (file) => readFileSync(file, "utf8"),
	fileExists: (file: string) => boolean = existsSync,
): Map<string, string> {
	const sources = new Map<string, string>();
	const initialSet = new Set(initialFiles);
	const pathTargets = new Set<string>();
	const queue: string[] = [];
	for (const file of initialFiles) {
		if (!fileExists(file) || sources.has(file)) continue;
		sources.set(file, readText(file));
		queue.push(file);
	}
	const enqueueTarget = (target: string, viaPathAttr: boolean) => {
		if (!target.endsWith(".rs") || !fileExists(target)) return;
		if (viaPathAttr) {
			const newlyPathTarget = !pathTargets.has(target);
			pathTargets.add(target);
			if (newlyPathTarget && sources.has(target) && !initialSet.has(target)) {
				queue.push(target);
				return;
			}
		}
		if (sources.has(target)) return;
		sources.set(target, readText(target));
		queue.push(target);
	};
	while (queue.length > 0) {
		const file = queue.pop();
		if (!file) continue;
		const text = sources.get(file);
		if (text === undefined) continue;
		const stripped = stripRustComments(text);
		if (initialSet.has(file)) {
			for (const target of parsePathTargets(file, stripped)) {
				enqueueTarget(target, true);
			}
			continue;
		}
		const isDirOwning =
			file.endsWith("/main.rs") ||
			file.endsWith("/mod.rs") ||
			pathTargets.has(file);
		for (const decl of parseModDecls(file, stripped, isDirOwning, fileExists)) {
			if (decl.target) enqueueTarget(decl.target, decl.hasPathAttr);
		}
	}
	return sources;
}

/** The binaries and unit tests that the changes since the base call for. */
function changedTests(): { binaries: TestBinary[]; unitTests: UnitTests[] } {
	const base = stressBase();
	const changedTestFiles = changedSources(TEST_SOURCES, base);
	const changedUnitFiles = changedSources(SRC_SOURCES, base);
	if (changedTestFiles.length === 0 && changedUnitFiles.length === 0) {
		return { binaries: [], unitTests: [] };
	}
	const targets = cargoTargets();
	const sources = loadTestSources(
		captureLines(
			"git",
			"ls-files",
			"--cached",
			"--others",
			"--exclude-standard",
			"--",
			TEST_SOURCES,
		),
	);
	const baseSources = loadBaseModSources(base, changedTestFiles);
	const osPaths = parseOsPaths(
		readFileSync(".github/workflows/ci.yml", "utf8"),
	);
	return {
		binaries: selectTestBinaries(
			targets.tests,
			sources,
			changedTestFiles,
			baseSources,
		),
		unitTests: selectUnitTests(targets.sources, osPaths, changedUnitFiles),
	};
}

async function main(): Promise<void> {
	process.chdir(join(import.meta.dir, ".."));
	const { binaries, unitTests } = changedTests();
	if (binaries.length === 0 && unitTests.length === 0) {
		console.log(
			"No tests to stress-run have changed; skipping the stress run.",
		);
		return;
	}
	const filterset = stressFilterset(binaries, PURE_TESTS, unitTests);
	if (filterset === null) {
		console.log(
			"Only pure integration test binaries changed; skipping the stress run.",
		);
		return;
	}
	// One command for all of them, so that they share the cores instead of each waiting for its own
	// slowest test. The whole workspace is built, as in check:test, so that no crate is compiled
	// again for another feature set, and `steady` and `stead-fake-harness` are beside `stead` for
	// the end-to-end tests.
	await run(
		"cargo",
		"nextest",
		"run",
		"--workspace",
		"--locked",
		"--filterset",
		filterset,
		`--stress-count=${stressCount(process.env.STRESS_COUNT)}`,
		// One failure already proves a race. The cap in .config/nextest.toml starts over in each
		// iteration, so without this a test that keeps failing runs all of them.
		"--fail-fast",
		// The selected tests can all be for another platform.
		"--no-tests=pass",
	);
}

/** Fails unless every hub in the working tree is pure. */
function checkHubs(): void {
	process.chdir(join(import.meta.dir, ".."));
	const hubs = captureLines(
		"git",
		"ls-files",
		"--cached",
		"--others",
		"--exclude-standard",
		"--",
		HUB_SOURCES,
	).filter((file) => existsSync(file));
	const errors = hubs.flatMap((file) => {
		const violation = hubViolation(readFileSync(file, "utf8"));
		return violation ? [`${file}:${violation.line}: ${violation.text}`] : [];
	});
	for (const error of errors) {
		console.error(`check-hubs: ${error}`);
	}
	if (errors.length > 0) {
		console.error(
			"check-hubs: a tests/common/mod.rs with submodules holds only attributes, `mod name;` and non-glob `pub use` re-exports. Move the item into a submodule (`pub mod <name>;`) and call it as `common::<name>::<item>`, so that check:stress narrows to the test binaries that use it. A new `pub use` line would make it run every binary that imports the hub.",
		);
		process.exit(1);
	}
	console.log("check-hubs: every tests/common/mod.rs hub is pure");
}

if (import.meta.main) {
	if (process.argv.includes("--check-hubs")) checkHubs();
	else await main();
}
