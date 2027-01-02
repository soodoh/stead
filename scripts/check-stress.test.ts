import { expect, test } from "bun:test";
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path/posix";
import {
	hubViolation,
	loadBaseModSources,
	loadTestSources,
	type SourceTarget,
	selectTestBinaries,
	selectUnitTests,
	stressCount,
	stressFilterset,
	type TestBinary,
} from "./check-stress.ts";

const binary = (crate: string, name: string, root = `${name}.rs`) => ({
	package: crate,
	name,
	root: `crates/${crate}/tests/${root}`,
});

const hold = binary("daemon", "hold");
const serve = binary("daemon", "serve");
const serverFixtures = binary(
	"protocol",
	"protocol_fixtures",
	"protocol_fixtures/main.rs",
);
const codec = binary("protocol", "codec");
const clientFixtures = binary(
	"client",
	"protocol_fixtures",
	"protocol_fixtures/main.rs",
);
const socket = binary("client", "unix_socket");
const binaries: TestBinary[] = [
	hold,
	serve,
	serverFixtures,
	codec,
	clientFixtures,
	socket,
];

const select = (changed: string[], sources: Record<string, string> = {}) =>
	selectTestBinaries(binaries, new Map(Object.entries(sources)), changed);

test("a changed test file selects its binary", () => {
	expect(select(["crates/daemon/tests/hold.rs"])).toEqual([hold]);
});

test("changes outside integration test sources select nothing", () => {
	expect(
		select([
			"Cargo.lock",
			"crates/daemon/src/lib.rs",
			"crates/protocol/tests/golden/thread_log/unknown_patch.json",
		]),
	).toEqual([]);
});

test("a deleted test file selects nothing", () => {
	expect(select(["crates/daemon/tests/removed.rs"])).toEqual([]);
});

test("a shared module selects only binaries that declare it", () => {
	const sources = {
		"crates/daemon/tests/common/mod.rs": "pub struct Home;\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
		"crates/daemon/tests/hold.rs": "// no common module\n",
	};
	expect(select(["crates/daemon/tests/common/mod.rs"], sources)).toEqual([
		serve,
	]);
	expect(select(["crates/daemon/tests/support/wire.rs"], sources)).toEqual([]);
});

test("a module of a directory binary selects only that binary", () => {
	const sources = {
		"crates/protocol/tests/protocol_fixtures/main.rs":
			"mod script;\nmod server;\n",
		"crates/protocol/tests/protocol_fixtures/server.rs": "",
	};
	expect(
		select(["crates/protocol/tests/protocol_fixtures/server.rs"], sources),
	).toEqual([serverFixtures]);
});

test("a file included by #[path] also selects the binaries including it", () => {
	const sources = {
		"crates/protocol/tests/protocol_fixtures/main.rs":
			"mod script;\nmod server;\n",
		"crates/client/tests/protocol_fixtures/main.rs":
			'#[path = "../../../protocol/tests/protocol_fixtures/script.rs"]\nmod script;\n',
	};
	expect(
		select(["crates/protocol/tests/protocol_fixtures/script.rs"], sources),
	).toEqual([serverFixtures, clientFixtures]);
});

test("transitive mod and #[path] edges select every consuming binary", () => {
	const sources = {
		"crates/daemon/tests/hold.rs": "mod helper;\n",
		"crates/daemon/tests/helper.rs": "mod nested;\n",
		"crates/daemon/tests/helper/nested.rs": "",
		"crates/daemon/tests/serve.rs":
			'#[path = "helper/nested.rs"]\n#[cfg(unix)]\nmod nested;\n',
	};
	expect(select(["crates/daemon/tests/helper/nested.rs"], sources)).toEqual([
		hold,
		serve,
	]);
});

test("a changed submodule of a hub selects only binaries that reference it", () => {
	const durability = binary("daemon", "durability");
	const daemonBins = [hold, serve, durability];
	const sources = {
		"crates/daemon/tests/common/mod.rs":
			"pub mod claude;\npub mod process;\npub struct Home;\n",
		"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
		"crates/daemon/tests/common/process.rs": "pub struct Scratch;\n",
		"crates/daemon/tests/hold.rs": "fn main() {}\n",
		"crates/daemon/tests/serve.rs":
			"mod common;\nuse common::process::Scratch;\n// doc mentions common::claude\n",
		"crates/daemon/tests/durability.rs":
			"mod common;\nuse common::claude::FakeClaude;\n",
	};
	expect(
		selectTestBinaries(daemonBins, new Map(Object.entries(sources)), [
			"crates/daemon/tests/common/claude.rs",
		]),
	).toEqual([durability]);
});

test("re-exported identifiers and sibling submodule references stay selected", () => {
	const cli = binary("cli", "cli");
	const connect = binary("cli", "connect");
	const browsing = binary("cli", "browsing");
	const outline = binary("cli", "outline");
	const config = binary("cli", "config");
	const cliBins = [cli, connect, browsing, outline, config];
	const sources = {
		"crates/cli/tests/common/mod.rs": [
			"//! Mentions [`fake_steady`] and [`FakeSteady`] only in docs.",
			"pub mod app_driver;",
			"pub mod fake_steady;",
			"pub mod open_thread;",
			"pub use fake_steady::{ENVIRONMENT_ID, FakeSteady};",
			"pub struct Scratch;",
		].join("\n"),
		"crates/cli/tests/common/fake_steady.rs":
			'pub const ENVIRONMENT_ID: &str = "x";\npub struct FakeSteady;\n',
		"crates/cli/tests/common/open_thread.rs":
			"use super::fake_steady::FakeSteady;\npub fn open(_: &FakeSteady) {}\n",
		"crates/cli/tests/common/app_driver.rs":
			"//! Uses [`FakeSteady`](super::FakeSteady) in docs only.\npub const SIZES: usize = 3;\n",
		"crates/cli/tests/cli.rs":
			"mod common;\nuse common::{FakeSteady, Scratch};\n",
		"crates/cli/tests/connect.rs":
			"mod common;\nuse common::{ENVIRONMENT_ID, Scratch};\n",
		"crates/cli/tests/browsing.rs":
			"mod common;\nuse common::open_thread::*;\n",
		"crates/cli/tests/outline.rs":
			"mod common;\nuse common::app_driver::SIZES;\n",
		"crates/cli/tests/config.rs": "fn standalone() {}\n",
	};
	expect(
		selectTestBinaries(cliBins, new Map(Object.entries(sources)), [
			"crates/cli/tests/common/fake_steady.rs",
		]),
	).toEqual([cli, connect, browsing]);
});

test("hub edits fall back to all hub importers when the hub calls into the submodule", () => {
	const sources = {
		"crates/daemon/tests/common/mod.rs":
			"pub mod claude;\npub use claude::FakeClaude;\npub fn make() -> FakeClaude { todo!() }\n",
		"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
		"crates/daemon/tests/hold.rs": "fn standalone() {}\n",
	};
	expect(select(["crates/daemon/tests/common/claude.rs"], sources)).toEqual([
		serve,
	]);
});

test("hub narrowing falls back on private use, glob re-export, or #[macro_export]", () => {
	const base = {
		"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
		"crates/daemon/tests/hold.rs": "fn standalone() {}\n",
	};
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			...base,
			"crates/daemon/tests/common/mod.rs":
				"pub mod claude;\nuse claude::FakeClaude;\n",
		}),
	).toEqual([serve]);
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			...base,
			"crates/daemon/tests/common/mod.rs":
				"pub mod claude;\npub use claude::*;\n",
		}),
	).toEqual([serve]);
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			...base,
			"crates/daemon/tests/common/mod.rs": "pub mod claude;\n",
			"crates/daemon/tests/common/claude.rs":
				"#[macro_export]\nmacro_rules! helper { () => {} }\n",
		}),
	).toEqual([serve]);
});

test("a binary referencing a narrowed submodule from its own helper or via glob import stays selected", () => {
	const sources = {
		"crates/daemon/tests/common/mod.rs": "pub mod claude;\npub mod other;\n",
		"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
		"crates/daemon/tests/common/other.rs": "pub struct Other;\n",
		"crates/daemon/tests/hold.rs": "mod common;\nmod helper;\n",
		"crates/daemon/tests/helper.rs": "use crate::common::claude::FakeClaude;\n",
		"crates/daemon/tests/serve.rs": "mod common;\nuse common::*;\n",
	};
	expect(select(["crates/daemon/tests/common/claude.rs"], sources)).toEqual([
		hold,
		serve,
	]);
});

test("a hub method or std:: path sharing a submodule name does not trigger fallback", () => {
	const durability = binary("daemon", "durability");
	const daemonBins = [hold, serve, durability];
	const sources = {
		"crates/daemon/tests/common/mod.rs": [
			"pub mod claude;",
			"pub mod process;",
			"pub fn claude(&self) -> usize { std::process::id() as usize }",
		].join("\n"),
		"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
		"crates/daemon/tests/common/process.rs": "pub struct Scratch;\n",
		"crates/daemon/tests/hold.rs": "fn main() {}\n",
		"crates/daemon/tests/serve.rs":
			"mod common;\nuse std::process::Command;\nuse common::process::Scratch;\nfn go() { let _ = common::claude(); }\n",
		"crates/daemon/tests/durability.rs":
			"mod common;\nuse common::claude::FakeClaude;\n",
	};
	expect(
		selectTestBinaries(daemonBins, new Map(Object.entries(sources)), [
			"crates/daemon/tests/common/claude.rs",
		]),
	).toEqual([durability]);
	expect(
		selectTestBinaries(daemonBins, new Map(Object.entries(sources)), [
			"crates/daemon/tests/common/process.rs",
		]),
	).toEqual([serve]);
});

test("#[path] inside a non-root helper resolves relative to dirname(file) and grants directory ownership", () => {
	expect(
		select(["crates/daemon/tests/leaf.rs"], {
			"crates/daemon/tests/hold.rs": "mod helper;\n",
			"crates/daemon/tests/helper.rs": '#[path = "leaf.rs"]\nmod leaf;\n',
			"crates/daemon/tests/leaf.rs": "",
		}),
	).toEqual([hold]);
	expect(
		select(["crates/daemon/tests/other/child.rs"], {
			"crates/daemon/tests/hold.rs":
				'#[path = "other/entry.rs"]\nmod helper;\n',
			"crates/daemon/tests/other/entry.rs": "mod child;\n",
			"crates/daemon/tests/other/child.rs": "",
		}),
	).toEqual([hold]);
});

test("loadTestSources follows #[path] targets outside tests/ and their bare mod children", () => {
	const sessionCheck = binary("stead-harness", "session_check");
	const other = binary("stead-harness", "other");
	const files: Record<string, string> = {
		"crates/stead-harness/tests/session_check.rs":
			'#[path = "../examples/session_check.rs"]\nmod example;\n',
		"crates/stead-harness/examples/session_check.rs":
			'mod helper;\n#[path = "../tests/session_checks/mod.rs"]\nmod session_checks;\n',
		"crates/stead-harness/examples/helper.rs": "mod leaf;\n",
		"crates/stead-harness/examples/helper/leaf.rs": "pub fn leaf() {}\n",
		"crates/stead-harness/tests/session_checks/mod.rs": "pub fn check() {}\n",
		"crates/stead-harness/tests/other.rs": "fn main() {}\n",
	};
	const sources = loadTestSources(
		[
			"crates/stead-harness/tests/session_check.rs",
			"crates/stead-harness/tests/session_checks/mod.rs",
			"crates/stead-harness/tests/other.rs",
		],
		(file) => files[file] ?? "",
		(file) => file in files,
	);
	expect(sources.has("crates/stead-harness/examples/session_check.rs")).toBe(
		true,
	);
	expect(sources.has("crates/stead-harness/examples/helper.rs")).toBe(true);
	expect(sources.has("crates/stead-harness/examples/helper/leaf.rs")).toBe(
		true,
	);
	expect(
		selectTestBinaries([sessionCheck, other], sources, [
			"crates/stead-harness/tests/session_checks/mod.rs",
		]),
	).toEqual([sessionCheck]);
	expect(
		selectTestBinaries([sessionCheck, other], sources, [
			"crates/stead-harness/examples/helper/leaf.rs",
		]),
	).toEqual([sessionCheck]);
});

test("an edit to stead-daemon's common::diagnostics selects only the binaries that reference it", () => {
	const repo = join(import.meta.dir, "..");
	const tests = "crates/stead-daemon/tests";
	const files = [...new Bun.Glob(`${tests}/**/*.rs`).scanSync(repo)];
	const sources = loadTestSources(
		files,
		(file) => readFileSync(join(repo, file), "utf8"),
		(file) => existsSync(join(repo, file)),
	);
	// Each file directly in tests/ is a binary.
	const daemonBinaries = [...new Bun.Glob(`${tests}/*.rs`).scanSync(repo)]
		.sort()
		.map((root) => ({
			package: "stead-daemon",
			name: root.slice(tests.length + 1, -".rs".length),
			root,
		}));
	const selected = (module: string) =>
		selectTestBinaries(daemonBinaries, sources, [
			`${tests}/common/${module}`,
		]).map((b) => b.name);

	// The tests/diagnostics.rs binary counts as referencing it, through
	// `stead_protocol::diagnostics::`, which check:stress can't tell apart.
	const referencing = daemonBinaries
		.filter((b) => /\bdiagnostics::/.test(sources.get(b.root) ?? ""))
		.map((b) => b.name);
	const diagnostics = selected("diagnostics.rs");
	expect(diagnostics).toEqual(referencing);
	expect(diagnostics).toEqual(
		expect.arrayContaining([
			"catch_up",
			"fork_rewind",
			"handoff",
			"harnesses",
			"migration",
			"profiles",
			"terminals",
			"usage_limits",
			"worktrees",
		]),
	);
	expect(diagnostics.length).toBeLessThan(selected("mod.rs").length);
});

test("braced and aliased glob imports stay selected", () => {
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			"crates/daemon/tests/common/mod.rs": "pub mod claude;\n",
			"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
			"crates/daemon/tests/hold.rs": "mod common;\nuse common::{*, Scratch};\n",
			"crates/daemon/tests/serve.rs":
				"mod common;\nuse common as c;\nuse c::*;\n",
		}),
	).toEqual([hold, serve]);
});

test("a glob import of an unrelated sibling module does not select its binary", () => {
	expect(
		select(["crates/daemon/tests/common/changed.rs"], {
			"crates/daemon/tests/common/mod.rs": "pub mod changed;\npub mod other;\n",
			"crates/daemon/tests/common/changed.rs": "pub struct Changed;\n",
			"crates/daemon/tests/common/other.rs": "pub struct Other;\n",
			"crates/daemon/tests/serve.rs": "mod common;\nuse common::other::*;\n",
			"crates/daemon/tests/hold.rs": "mod common;\nuse common::changed::*;\n",
		}),
	).toEqual([hold]);
});

test("a sibling submodule glob-importing an unrelated sibling is not pulled in", () => {
	expect(
		select(["crates/daemon/tests/common/changed.rs"], {
			"crates/daemon/tests/common/mod.rs":
				"pub mod changed;\npub mod other;\npub mod user;\n",
			"crates/daemon/tests/common/changed.rs": "pub struct Changed;\n",
			"crates/daemon/tests/common/other.rs": "pub struct Other;\n",
			"crates/daemon/tests/common/user.rs": "use super::other::*;\n",
			"crates/daemon/tests/serve.rs": "mod common;\nuse common::user::x;\n",
			"crates/daemon/tests/hold.rs": "mod common;\nuse common::changed::*;\n",
		}),
	).toEqual([hold]);
});

test("glob imports of the hub, a changed module, or a nested hub stay selected", () => {
	const imports = [
		"use common::*;",
		"use crate::common::*;",
		"use common::{*, Scratch};",
		"use common as c;\nuse c::*;",
		"use common::changed::*;",
	];
	for (const glob of imports) {
		expect(
			select(["crates/daemon/tests/common/changed.rs"], {
				"crates/daemon/tests/common/mod.rs": "pub mod changed;\n",
				"crates/daemon/tests/common/changed.rs": "pub struct Changed;\n",
				"crates/daemon/tests/serve.rs": `mod common;\n${glob}\n`,
				"crates/daemon/tests/hold.rs": "mod common;\n",
			}),
		).toEqual([serve]);
	}
	for (const glob of [
		"use common::nested_hub::*;",
		"use common::nested_hub as n;\nuse n::*;",
	]) {
		expect(
			select(["crates/daemon/tests/common/nested_hub/changed.rs"], {
				"crates/daemon/tests/common/mod.rs": "pub mod nested_hub;\n",
				"crates/daemon/tests/common/nested_hub/mod.rs": "pub mod changed;\n",
				"crates/daemon/tests/common/nested_hub/changed.rs":
					"pub struct Changed;\n",
				"crates/daemon/tests/serve.rs": `mod common;\n${glob}\n`,
				"crates/daemon/tests/hold.rs": "mod common;\n",
			}),
		).toEqual([serve]);
	}
});

test("qualified paths through hub aliases, nested sub-hubs, and helper mounts stay selected", () => {
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			"crates/daemon/tests/common/mod.rs": "pub mod claude;\n",
			"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
			"crates/daemon/tests/serve.rs":
				"mod common;\nuse common as c;\nfn f() { c::claude::FakeClaude::new(); }\n",
			"crates/daemon/tests/hold.rs":
				"mod helper;\nfn t() { helper::common::claude::FakeClaude::new(); }\n",
			"crates/daemon/tests/helper.rs":
				'#[path = "common/mod.rs"]\npub mod common;\n',
		}),
	).toEqual([hold, serve]);

	// Nested narrowed sub-hub called or glob-imported or self-aliased inside outer hub falls back.
	const nested = {
		"crates/daemon/tests/common/sub/mod.rs": "pub mod leaf;\n",
		"crates/daemon/tests/common/sub/leaf.rs": "pub fn run() {}\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
		"crates/daemon/tests/hold.rs": "fn main() {}\n",
	};
	expect(
		select(["crates/daemon/tests/common/sub/leaf.rs"], {
			...nested,
			"crates/daemon/tests/common/mod.rs":
				"pub mod sub;\npub fn helper() { sub::leaf::run(); }\n",
		}),
	).toEqual([serve]);
	expect(
		select(["crates/daemon/tests/common/sub/leaf.rs"], {
			...nested,
			"crates/daemon/tests/common/mod.rs":
				"pub mod sub;\nuse crate::common::sub::*;\n",
		}),
	).toEqual([serve]);
	expect(
		select(["crates/daemon/tests/common/sub/leaf.rs"], {
			...nested,
			"crates/daemon/tests/common/mod.rs":
				"pub mod sub;\npub use sub::{self as s};\npub fn h() { s::leaf::run(); }\n",
		}),
	).toEqual([serve]);
});

test("a sibling submodule with use super::* pulls in a changed sibling", () => {
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			"crates/daemon/tests/common/mod.rs": "pub mod claude;\npub mod other;\n",
			"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
			"crates/daemon/tests/common/other.rs": "use super::*;\n",
			"crates/daemon/tests/serve.rs": "mod common;\nuse common::other::x;\n",
			"crates/daemon/tests/hold.rs": "mod common;\n",
		}),
	).toEqual([serve]);
});

test("#[macro_use] on a hub submodule and inner #![macro_use] fall back to all hub importers", () => {
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			"crates/daemon/tests/common/mod.rs": "#[macro_use]\npub mod claude;\n",
			"crates/daemon/tests/common/claude.rs": "macro_rules! m { () => {} }\n",
			"crates/daemon/tests/serve.rs": "mod common;\n",
			"crates/daemon/tests/hold.rs": "fn main() {}\n",
		}),
	).toEqual([serve]);
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			"crates/daemon/tests/common/mod.rs": "pub mod claude;\n",
			"crates/daemon/tests/common/claude.rs":
				"#![macro_use]\nmacro_rules! m { () => {} }\n",
			"crates/daemon/tests/serve.rs": "mod common;\n",
			"crates/daemon/tests/hold.rs": "fn main() {}\n",
		}),
	).toEqual([serve]);
	// Unchanged intermediate non-hub file with inner `#![macro_use]`.
	expect(
		select(["crates/daemon/tests/common/claude/inner.rs"], {
			"crates/daemon/tests/common/mod.rs": "pub mod claude;\n",
			"crates/daemon/tests/common/claude.rs":
				"#![macro_use]\n#[macro_use]\nmod inner;\n",
			"crates/daemon/tests/common/claude/inner.rs":
				"macro_rules! m { () => {} }\n",
			"crates/daemon/tests/serve.rs": "mod common;\n",
			"crates/daemon/tests/hold.rs": "fn main() {}\n",
		}),
	).toEqual([serve]);
	// Unchanged intermediate sub-hub `mod.rs` with inner `#![macro_use]`.
	expect(
		select(["crates/daemon/tests/common/sub/inner.rs"], {
			"crates/daemon/tests/common/mod.rs": "pub mod sub;\n",
			"crates/daemon/tests/common/sub/mod.rs":
				"#![macro_use]\n#[macro_use]\npub mod inner;\n",
			"crates/daemon/tests/common/sub/inner.rs":
				"macro_rules! m { () => {} }\n",
			"crates/daemon/tests/serve.rs": "mod common;\n",
			"crates/daemon/tests/hold.rs": "fn main() {}\n",
		}),
	).toEqual([serve]);
});

test("a narrowed hub mounted under a non-mod.rs child of another narrowed hub stays selected", () => {
	// Nested sub-hub via bare `mod`.
	const nestedSubHub = {
		"crates/daemon/tests/support/mod.rs": "pub mod wire;\npub mod other;\n",
		"crates/daemon/tests/support/wire.rs": "pub struct Wire;\n",
		"crates/daemon/tests/support/other.rs":
			"pub mod sub;\npub fn run() { sub::leaf::go(); }\n",
		"crates/daemon/tests/support/other/sub/mod.rs": "pub mod leaf;\n",
		"crates/daemon/tests/support/other/sub/leaf.rs": "pub fn go() {}\n",
		"crates/daemon/tests/serve.rs":
			"mod support;\nfn t() { support::other::run(); }\n",
		"crates/daemon/tests/hold.rs": "fn main() {}\n",
	};
	expect(
		select(["crates/daemon/tests/support/other/sub/leaf.rs"], nestedSubHub),
	).toEqual([serve]);
	expect(
		select(
			[
				"crates/daemon/tests/support/wire.rs",
				"crates/daemon/tests/support/other/sub/leaf.rs",
			],
			nestedSubHub,
		),
	).toEqual([serve]);

	// Cross-hub via `#[path]` mounted only inside a non-`/mod.rs` child of the outer hub.
	const crossHubViaPath = {
		"crates/daemon/tests/support/mod.rs": "pub mod wire;\npub mod other;\n",
		"crates/daemon/tests/support/wire.rs": "pub struct Wire;\n",
		"crates/daemon/tests/support/other.rs":
			'#[path = "../common/mod.rs"]\nmod common;\npub fn run() { common::claude::FakeClaude::new(); }\n',
		"crates/daemon/tests/common/mod.rs": "pub mod claude;\n",
		"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
		"crates/daemon/tests/serve.rs":
			"mod support;\nfn t() { support::other::run(); }\n",
		"crates/daemon/tests/hold.rs": "fn main() {}\n",
	};
	expect(
		select(["crates/daemon/tests/common/claude.rs"], crossHubViaPath),
	).toEqual([serve]);
	expect(
		select(
			[
				"crates/daemon/tests/support/wire.rs",
				"crates/daemon/tests/common/claude.rs",
			],
			crossHubViaPath,
		),
	).toEqual([serve]);

	// Deeper nesting with a non-`/mod.rs` bridge under an intermediate `mod.rs`.
	const deepBridge = {
		"crates/daemon/tests/support/mod.rs": "pub mod wire;\npub mod mid;\n",
		"crates/daemon/tests/support/wire.rs": "pub struct Wire;\n",
		"crates/daemon/tests/support/mid/mod.rs": "pub mod other;\n",
		"crates/daemon/tests/support/mid/other.rs":
			"pub mod sub;\npub fn run() { sub::leaf::go(); }\n",
		"crates/daemon/tests/support/mid/other/sub/mod.rs": "pub mod leaf;\n",
		"crates/daemon/tests/support/mid/other/sub/leaf.rs": "pub fn go() {}\n",
		"crates/daemon/tests/serve.rs":
			"mod support;\nfn t() { support::mid::other::run(); }\n",
		"crates/daemon/tests/hold.rs": "fn main() {}\n",
	};
	expect(
		select(
			[
				"crates/daemon/tests/support/wire.rs",
				"crates/daemon/tests/support/mid/other/sub/leaf.rs",
			],
			deepBridge,
		),
	).toEqual([serve]);

	// When the non-`/mod.rs` bridge only re-declares `pub mod sub;`, an unrelated `mod support;`
	// binary still stays excluded while a caller of `support::other::sub::leaf` stays selected.
	const passthroughBridge = {
		"crates/daemon/tests/support/mod.rs": "pub mod wire;\npub mod other;\n",
		"crates/daemon/tests/support/wire.rs": "pub struct Wire;\n",
		"crates/daemon/tests/support/other.rs": "pub mod sub;\n",
		"crates/daemon/tests/support/other/sub/mod.rs": "pub mod leaf;\n",
		"crates/daemon/tests/support/other/sub/leaf.rs": "pub fn go() {}\n",
		"crates/daemon/tests/serve.rs":
			"mod support;\nfn t() { support::other::sub::leaf::go(); }\n",
		"crates/daemon/tests/hold.rs": "mod support;\n",
	};
	expect(
		select(
			[
				"crates/daemon/tests/support/wire.rs",
				"crates/daemon/tests/support/other/sub/leaf.rs",
			],
			passthroughBridge,
		),
	).toEqual([serve]);
});

test("a narrowed hub whose submodule references another narrowed hub stays selected", () => {
	const base = {
		"crates/daemon/tests/common/mod.rs": "pub mod claude;\n",
		"crates/daemon/tests/common/claude.rs": "pub struct FakeClaude;\n",
		"crates/daemon/tests/support/mod.rs": "pub mod wire;\npub mod other;\n",
		"crates/daemon/tests/support/wire.rs": "pub struct Wire;\n",
		"crates/daemon/tests/support/other.rs":
			"use crate::common::claude::FakeClaude;\npub struct Other;\n",
		"crates/daemon/tests/serve.rs":
			"mod common;\nmod support;\nuse support::other::Other;\n",
		"crates/daemon/tests/hold.rs": "mod common;\n",
	};
	expect(
		select(
			[
				"crates/daemon/tests/common/claude.rs",
				"crates/daemon/tests/support/wire.rs",
			],
			base,
		),
	).toEqual([serve]);
	expect(
		select(["crates/daemon/tests/common/claude.rs"], {
			...base,
			"crates/daemon/tests/support/mod.rs":
				"pub mod wire;\npub mod other;\nuse crate::common::claude::FakeClaude;\n",
			"crates/daemon/tests/support/other.rs": "pub struct Other;\n",
		}),
	).toEqual([serve]);
});

test("escaped quote char literals do not hide subsequent mod declarations", () => {
	expect(
		select(["crates/daemon/tests/common/mod.rs"], {
			"crates/daemon/tests/common/mod.rs": "pub struct Home;\n",
			"crates/daemon/tests/serve.rs":
				"fn q(c: char) -> bool { matches!(c, '\\'' | '\"') }\nmod common;\n",
			"crates/daemon/tests/hold.rs": "fn main() {}\n",
		}),
	).toEqual([serve]);
});

const COMMON_MOD = "crates/daemon/tests/common/mod.rs";
const selectWithBase = (
	bins: TestBinary[],
	sources: Record<string, string>,
	changed: string[],
	baseMod?: string,
) =>
	selectTestBinaries(
		bins,
		new Map(Object.entries(sources)),
		changed,
		baseMod === undefined ? undefined : new Map([[COMMON_MOD, baseMod]]),
	);

test("adding pub mod helper; alongside common/helper.rs narrows to helper users and glob importers", () => {
	const durability = binary("daemon", "durability");
	const daemonBins = [hold, serve, durability];
	const baseMod = "pub mod process;\npub struct Home;\n";
	const headMod = "pub mod helper;\npub mod process;\npub struct Home;\n";
	const sources = {
		[COMMON_MOD]: headMod,
		"crates/daemon/tests/common/helper.rs": "pub fn help() {}\n",
		"crates/daemon/tests/common/process.rs":
			"use super::helper;\npub struct Scratch;\n",
		"crates/daemon/tests/hold.rs":
			"mod common;\nuse common::process::Scratch;\n",
		"crates/daemon/tests/serve.rs": "mod common;\nuse common::*;\n",
		"crates/daemon/tests/durability.rs": "mod common;\n",
	};
	expect(
		selectWithBase(
			daemonBins,
			sources,
			[COMMON_MOD, "crates/daemon/tests/common/helper.rs"],
			baseMod,
		),
	).toEqual([hold, serve]);
});

test("removing pub mod old; from common/mod.rs narrows to old users and glob importers", () => {
	const durability = binary("daemon", "durability");
	const unused = binary("daemon", "unused");
	const daemonBins = [hold, serve, durability, unused];
	const baseMod = "pub mod old;\npub mod process;\npub struct Home;\n";
	const headMod = "pub mod process;\npub struct Home;\n";
	const sources = {
		[COMMON_MOD]: headMod,
		"crates/daemon/tests/common/process.rs": "pub struct Scratch;\n",
		"crates/daemon/tests/hold.rs": "mod common;\nuse common::old::Legacy;\n",
		"crates/daemon/tests/serve.rs": "mod common;\nuse common::*;\n",
		"crates/daemon/tests/durability.rs":
			"mod common;\nuse common::process::Scratch;\n",
		"crates/daemon/tests/unused.rs": "fn main() {}\n",
	};
	expect(selectWithBase(daemonBins, sources, [COMMON_MOD], baseMod)).toEqual([
		hold,
		serve,
	]);
	// When no binary references `old` or glob-imports `common::*`, nothing is selected.
	expect(
		selectWithBase([durability, unused], sources, [COMMON_MOD], baseMod),
	).toEqual([]);
});

test("comment-insensitive plain mod edits still narrow while non-mod, attribute, and string edits fall back", () => {
	const durability = binary("daemon", "durability");
	const daemonBins = [hold, serve, durability];
	const shared = {
		"crates/daemon/tests/common/helper.rs": "pub fn help() {}\n",
		"crates/daemon/tests/hold.rs": "mod common;\nuse common::helper::help;\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
		"crates/daemon/tests/durability.rs": "fn standalone() {}\n",
	};
	const allImporters = [hold, serve];

	// Adding a doc comment alongside `pub mod helper;` still narrows.
	expect(
		selectWithBase(
			daemonBins,
			{
				...shared,
				[COMMON_MOD]: "//! Docs.\npub mod helper;\npub struct Home;\n",
			},
			[COMMON_MOD, "crates/daemon/tests/common/helper.rs"],
			"pub struct Home;\n",
		),
	).toEqual([hold]);

	const fallbackCases: Array<[string, string, string]> = [
		[
			"#[macro_use] on same line",
			"pub struct Home;\n",
			"#[macro_use] pub mod helper;\npub struct Home;\n",
		],
		[
			"#[path = ...] on separate line",
			"pub struct Home;\n",
			'#[path = "other.rs"]\npub mod helper;\npub struct Home;\n',
		],
		[
			"#[cfg(...)] attribute",
			"pub struct Home;\n",
			"#[cfg(unix)]\npub mod helper;\npub struct Home;\n",
		],
		[
			"attribute shifted onto added mod",
			"#[cfg(unix)]\npub mod other;\npub struct Home;\n",
			"#[cfg(unix)]\npub mod helper;\npub mod other;\npub struct Home;\n",
		],
		[
			"attribute shifted off removed mod",
			"#[cfg(unix)]\npub mod helper;\npub mod other;\npub struct Home;\n",
			"#[cfg(unix)]\npub mod other;\npub struct Home;\n",
		],
		[
			"added pub fn",
			"pub struct Home;\n",
			"pub mod helper;\npub struct Home;\npub fn extra() {}\n",
		],
		[
			"edited string literal",
			'pub const NAME: &str = "a";\n',
			'pub mod helper;\npub const NAME: &str = "b";\n',
		],
		[
			"multiline string literal containing mod line",
			'pub const S: &str = "\n";\n',
			'pub const S: &str = "\npub mod helper;\n";\n',
		],
		[
			"multiline string literal blank-line edit",
			'pub const S: &str = "a\nb";\n',
			'pub mod helper;\npub const S: &str = "a\n\nb";\n',
		],
		[
			"multiline string literal leading-whitespace edit",
			'pub const S: &str = "a\nb";\n',
			'pub mod helper;\npub const S: &str = "a\n  b";\n',
		],
		[
			"multiline raw string literal trailing-whitespace edit",
			'pub const S: &str = r#"\nline\n"#;\n',
			'pub mod helper;\npub const S: &str = r#"\nline \n"#;\n',
		],
		[
			"char literal whitespace edit",
			"pub const C: char = ' ';\n",
			"pub mod helper;\npub const C: char = '\\t';\n",
		],
		[
			"inline mod block",
			"pub struct Home;\n",
			"pub mod helper { pub fn help() {} }\npub struct Home;\n",
		],
		[
			"comment-only edit",
			"pub struct Home;\n",
			"//! New doc.\npub struct Home;\n",
		],
		[
			"inner #![macro_use]",
			"#![macro_use]\npub struct Home;\n",
			"#![macro_use]\npub mod helper;\npub struct Home;\n",
		],
	];

	for (const [label, baseMod, headMod] of fallbackCases) {
		const got = selectWithBase(
			daemonBins,
			{ ...shared, [COMMON_MOD]: headMod },
			[COMMON_MOD],
			baseMod,
		);
		expect([label, got]).toEqual([label, allImporters]);
	}

	// A co-changed helper exporting a macro also flips the narrowed hub back to all importers.
	expect(
		selectWithBase(
			daemonBins,
			{
				...shared,
				[COMMON_MOD]: "pub mod helper;\npub struct Home;\n",
				"crates/daemon/tests/common/helper.rs":
					"#[macro_export]\nmacro_rules! m { () => {} }\n",
			},
			[COMMON_MOD, "crates/daemon/tests/common/helper.rs"],
			"pub struct Home;\n",
		),
	).toEqual(allImporters);
});

test("reordering a plain mod across macros or within a gap stays conservative while inserting in place narrows", () => {
	const alpha = binary("daemon", "alpha");
	const other = binary("daemon", "other");
	const daemonBins = [hold, alpha, serve, other];
	const baseFiles = {
		"crates/daemon/tests/common/alpha.rs": "pub fn run() {}\n",
		"crates/daemon/tests/common/helper.rs": "pub fn help() {}\n",
		"crates/daemon/tests/common/macros.rs": "macro_rules! m { () => {} }\n",
		"crates/daemon/tests/hold.rs": "mod common;\nuse common::helper::help;\n",
		"crates/daemon/tests/alpha.rs": "mod common;\nuse common::alpha::run;\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
		"crates/daemon/tests/other.rs": "fn standalone() {}\n",
	};

	// Inserting `pub mod helper;` alphabetically between existing plain mods still narrows.
	expect(
		selectWithBase(
			daemonBins,
			{
				...baseFiles,
				[COMMON_MOD]: "pub mod alpha;\npub mod helper;\npub mod macros;\n",
			},
			[COMMON_MOD],
			"pub mod alpha;\npub mod macros;\n",
		),
	).toEqual([hold]);

	// Moving `pub mod alpha;` across `macro_rules!` alongside adding `pub mod helper;` keeps `alpha` selected.
	expect(
		selectWithBase(
			daemonBins,
			{
				...baseFiles,
				[COMMON_MOD]:
					"macro_rules! m { () => {} }\npub mod alpha;\npub mod helper;\n",
			},
			[COMMON_MOD],
			"pub mod alpha;\nmacro_rules! m { () => {} }\n",
		),
	).toEqual([hold, alpha]);

	// Moving `pub mod alpha;` across `#[macro_use] pub mod macros;` keeps `alpha` selected.
	expect(
		selectWithBase(
			daemonBins,
			{
				...baseFiles,
				[COMMON_MOD]:
					"#[macro_use] pub mod macros;\npub mod alpha;\npub mod helper;\n",
			},
			[COMMON_MOD],
			"pub mod alpha;\n#[macro_use] pub mod macros;\n",
		),
	).toEqual([hold, alpha]);

	// Reordering existing plain mods within the same gap falls back to all hub importers
	// (in case one exposes macros via `#![macro_use]`).
	expect(
		selectWithBase(
			daemonBins,
			{
				...baseFiles,
				[COMMON_MOD]: "pub mod macros;\npub mod alpha;\npub mod helper;\n",
			},
			[COMMON_MOD],
			"pub mod alpha;\npub mod macros;\n",
		),
	).toEqual([hold, alpha, serve]);
});

test("adding pub mod helper; for an unchanged macro-exporting subtree falls back to all hub importers", () => {
	const base = {
		"crates/daemon/tests/hold.rs": "mod common;\nuse common::helper::help;\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
	};

	// Unchanged direct child with `#[macro_export]`.
	expect(
		selectWithBase(
			[hold, serve],
			{
				...base,
				[COMMON_MOD]: "pub mod helper;\n",
				"crates/daemon/tests/common/helper.rs":
					"#[macro_export]\nmacro_rules! m { () => {} }\npub fn help() {}\n",
			},
			[COMMON_MOD],
			"",
		),
	).toEqual([hold, serve]);

	// Unchanged grandchild with `#![macro_use]`.
	expect(
		selectWithBase(
			[hold, serve],
			{
				...base,
				[COMMON_MOD]: "pub mod helper;\n",
				"crates/daemon/tests/common/helper.rs":
					"mod inner;\npub fn help() {}\n",
				"crates/daemon/tests/common/helper/inner.rs":
					"#![macro_use]\nmacro_rules! m { () => {} }\n",
			},
			[COMMON_MOD],
			"",
		),
	).toEqual([hold, serve]);

	// Unchanged macro-exporting child added to a nested hub flips the outer hub too.
	const subMod = "crates/daemon/tests/common/sub/mod.rs";
	expect(
		selectTestBinaries(
			[hold, serve],
			new Map(
				Object.entries({
					...base,
					[COMMON_MOD]: "pub mod sub;\n",
					[subMod]: "pub mod helper;\n",
					"crates/daemon/tests/common/sub/helper.rs":
						"#[macro_export]\nmacro_rules! m { () => {} }\n",
				}),
			),
			[subMod],
			new Map([[subMod, ""]]),
		),
	).toEqual([hold, serve]);

	// Removing `pub mod helper;` when the unchanged file still exists in `sources` with `#[macro_export]`.
	expect(
		selectWithBase(
			[hold, serve],
			{
				...base,
				[COMMON_MOD]: "",
				"crates/daemon/tests/common/helper.rs":
					"#[macro_export]\nmacro_rules! m { () => {} }\npub fn help() {}\n",
			},
			[COMMON_MOD],
			"pub mod helper;\n",
		),
	).toEqual([hold, serve]);
});

test("adding pub mod x; falls back to all hub importers when mod.rs references x", () => {
	const sources = {
		[COMMON_MOD]: "pub mod x;\npub fn call() { x::run(); }\n",
		"crates/daemon/tests/common/x.rs": "pub fn run() {}\n",
		"crates/daemon/tests/hold.rs": "mod common;\nuse common::x::run;\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
	};
	expect(
		selectWithBase(
			[hold, serve],
			sources,
			[COMMON_MOD],
			"pub fn call() { x::run(); }\n",
		),
	).toEqual([hold, serve]);
});

test("missing base content for mod.rs falls back to all hub importers", () => {
	const sources = {
		[COMMON_MOD]: "pub mod helper;\n",
		"crates/daemon/tests/common/helper.rs": "pub fn help() {}\n",
		"crates/daemon/tests/hold.rs": "mod common;\nuse common::helper::help;\n",
		"crates/daemon/tests/serve.rs": "mod common;\n",
	};
	// Omitted baseSources (e.g. STRESS_ALL=1).
	expect(selectWithBase([hold, serve], sources, [COMMON_MOD])).toEqual([
		hold,
		serve,
	]);
	// Empty baseSources (e.g. brand-new mod.rs absent at base).
	expect(
		selectTestBinaries(
			[hold, serve],
			new Map(Object.entries(sources)),
			[COMMON_MOD],
			new Map(),
		),
	).toEqual([hold, serve]);
});

test("loadBaseModSources loads existing mod.rs files at base and omits missing ones or when base is null", () => {
	const repo = mkdtempSync(join(tmpdir(), "check-stress-base-"));
	const git = (...args: string[]) => {
		const { success, stderr } = Bun.spawnSync(
			[
				"git",
				"-c",
				"user.name=t",
				"-c",
				"user.email=t@t",
				"-c",
				"commit.gpgsign=false",
				...args,
			],
			{ cwd: repo },
		);
		if (!success) throw new Error(stderr.toString());
	};
	const write = (file: string, text: string) => {
		mkdirSync(join(repo, dirname(file)), { recursive: true });
		writeFileSync(join(repo, file), text);
	};
	try {
		git("init", "--quiet");
		write("crates/daemon/tests/common/mod.rs", "pub mod old;\n");
		write("crates/daemon/tests/hold.rs", "mod common;\n");
		git("add", "--all");
		git("commit", "--quiet", "--message=base");
		const base = Bun.spawnSync(["git", "rev-parse", "HEAD"], { cwd: repo })
			.stdout.toString()
			.trim();
		write("crates/daemon/tests/common/mod.rs", "pub mod old;\npub mod new;\n");
		write("crates/daemon/tests/brand_new/mod.rs", "pub fn hi() {}\n");

		const changed = [
			"crates/daemon/tests/common/mod.rs",
			"crates/daemon/tests/brand_new/mod.rs",
			"crates/daemon/tests/hold.rs",
		];
		expect(loadBaseModSources(base, changed, repo)).toEqual(
			new Map([["crates/daemon/tests/common/mod.rs", "pub mod old;\n"]]),
		);
		expect(loadBaseModSources(null, changed, repo)).toEqual(new Map());
	} finally {
		rmSync(repo, { recursive: true, force: true });
	}
});

test("the filterset names each binary with its crate", () => {
	expect(stressFilterset([serverFixtures, clientFixtures, hold])).toBe(
		"(binary_id(protocol::protocol_fixtures) + binary_id(client::protocol_fixtures) + binary_id(daemon::hold))",
	);
});

test("the filterset leaves a pure test out of the binary listed for it", () => {
	const replay = binary("harness", "replay");
	const pure = [
		{ package: "harness", name: "replay", test: "every_cut_resumes" },
		{ package: "daemon", name: "serve", test: "parses" },
	];
	expect(stressFilterset([hold, replay], pure)).toBe(
		"(binary_id(daemon::hold) + binary_id(harness::replay))" +
			" - (binary_id(harness::replay) & test(=every_cut_resumes))",
	);
});

test("the filterset excludes pure binaries and returns null when none remain", () => {
	const pureBinary = binary("stead-protocol", "codec");
	const pureReplay = binary("stead-harness", "claude_replay");
	const serverBackpressure = binary("stead-protocol", "server_backpressure");
	const serverTerminals = binary("stead-protocol", "server_terminals");
	const driver = binary("stead-harness", "driver");
	const claude = binary("stead-harness", "claude");

	expect(stressFilterset([pureBinary, pureReplay, claude])).toBeNull();
	expect(
		stressFilterset([
			pureBinary,
			serverBackpressure,
			serverTerminals,
			driver,
			claude,
		]),
	).toBe(
		"(binary_id(stead-protocol::server_backpressure) + binary_id(stead-protocol::server_terminals) + binary_id(stead-harness::driver))",
	);
	expect(
		stressFilterset(
			[hold, pureBinary],
			[{ package: "stead-protocol", name: "codec", test: "roundtrip" }],
		),
	).toBe("(binary_id(daemon::hold))");
});

test("the filterset excludes the opencode reader and the other single-threaded binaries", () => {
	const pure = [
		binary("stead-harness", "opencode"),
		binary("stead-cli", "keymap"),
		binary("stead-cli", "schema_form"),
		binary("stead-protocol", "project_frames"),
		binary("stead-harness", "acp_catalogue"),
		binary("stead-vt", "client"),
		binary("stead-vt", "emulator"),
		binary("stead-vt", "vt_fixtures"),
	];
	// The readers binary shares opencode's fixtures and is still worth repeating.
	const readers = binary("stead-harness", "readers");

	for (const excluded of pure) {
		expect(stressFilterset([excluded])).toBeNull();
	}
	expect(stressFilterset(pure)).toBeNull();
	expect(stressFilterset([...pure, readers])).toBe(
		"(binary_id(stead-harness::readers))",
	);
});

test("the filterset excludes deterministic agy binaries, claude_background, and claude_orders", () => {
	const pure = [
		binary("stead-harness", "agy"),
		binary("stead-harness", "agy_orders"),
		binary("stead-harness", "agy_replay"),
		binary("stead-harness", "claude_background"),
		binary("stead-harness", "claude_orders"),
	];
	const nonPure = [
		binary("stead-harness", "agy_reader"),
		binary("stead-harness", "readers"),
		binary("stead-harness", "driver"),
	];

	for (const excluded of pure) {
		expect(stressFilterset([excluded])).toBeNull();
	}
	expect(stressFilterset(pure)).toBeNull();
	expect(stressFilterset([...pure, ...nonPure])).toBe(
		"(binary_id(stead-harness::agy_reader) + binary_id(stead-harness::readers) + binary_id(stead-harness::driver))",
	);
});

test("the filterset excludes deterministic stead-engine binaries and keeps load", () => {
	const pure = [
		binary("stead-engine", "lifecycle"),
		binary("stead-engine", "replay"),
		binary("stead-engine", "schedules"),
		binary("stead-engine", "schema"),
		binary("stead-engine", "triggers"),
		binary("stead-engine", "waits"),
	];
	const load = binary("stead-engine", "load");

	for (const excluded of pure) {
		expect(stressFilterset([excluded])).toBeNull();
	}
	expect(stressFilterset(pure)).toBeNull();
	expect(stressFilterset([load])).toBe("(binary_id(stead-engine::load))");
	expect(stressFilterset([...pure, load])).toBe(
		"(binary_id(stead-engine::load))",
	);
});

test("the iteration count defaults to 20 and never falls back from a bad value", () => {
	expect(stressCount(undefined)).toBe(20);
	expect(stressCount("5")).toBe(5);
	for (const bad of ["0", "-1", "5x", "1.5"]) {
		expect(() => stressCount(bad)).toThrow("STRESS_COUNT");
	}
});

const target = (
	crate: string,
	kind: "lib" | "bin",
	root: string,
	name = crate,
): SourceTarget => ({
	package: crate,
	kind,
	name,
	root: `crates/${crate}/${root}`,
});

const daemonLib = target("daemon", "lib", "src/lib.rs");
const holderLib = target("holder", "lib", "src/lib.rs");
const clientLib = target("client", "lib", "src/lib.rs");
const steady = target("daemon", "bin", "src/main.rs", "steady");
const sizeEcho = target("fake", "bin", "src/bin/size-echo.rs", "size-echo");
const targets = [daemonLib, steady, holderLib, clientLib, sizeEcho];

const inlineTests =
	"fn run() {}\n#[cfg(test)]\nmod tests {\n\t#[test]\n\tfn runs() {}\n}\n";

// The crate roots, whose `mod` declarations give each file its module path.
const crateRoots: Record<string, string> = {
	"crates/daemon/src/lib.rs":
		"mod mcp;\nmod projects;\nmod pure;\nmod plain;\n",
	"crates/daemon/src/mcp.rs": "pub mod shim;\n",
	"crates/holder/src/lib.rs": "mod state;\n",
};

const unitTests = (
	files: Record<string, string>,
	osPaths = ["crates/daemon", "crates/holder", "crates/client", "crates/fake"],
	changed = Object.keys(files),
) => {
	const all: Record<string, string> = { ...crateRoots, ...files };
	return selectUnitTests(
		targets,
		osPaths,
		changed,
		(file) => all[file] ?? "",
		(file) => file in all,
	);
};

const lib = (crate: string, module: string) => ({
	package: crate,
	kind: "lib" as const,
	name: crate,
	module,
});

test("a changed src file with tests selects them by its module path", () => {
	expect(
		unitTests({
			"crates/daemon/src/mcp/shim.rs": inlineTests,
			"crates/daemon/src/projects/mod.rs":
				'#[tokio::test(flavor = "multi_thread")]\nasync fn runs() {}\n',
		}),
	).toEqual([lib("daemon", "mcp::shim"), lib("daemon", "projects")]);
});

test("an out-of-line test module is selected from its own file and from its declaration", () => {
	const files = {
		"crates/holder/src/state.rs": "#[cfg(test)]\nmod tests;\n",
		"crates/holder/src/state/tests.rs": "#[test]\nfn runs() {}\n",
	};
	expect(unitTests(files, undefined, ["crates/holder/src/state.rs"])).toEqual([
		lib("holder", "state"),
	]);
	expect(
		unitTests(files, undefined, ["crates/holder/src/state/tests.rs"]),
	).toEqual([lib("holder", "state::tests")]);
});

test("a crate root selects its own test modules, not the whole target", () => {
	expect(unitTests({ "crates/client/src/lib.rs": inlineTests })).toEqual([
		lib("client", "tests"),
	]);
	expect(unitTests({ "crates/daemon/src/main.rs": inlineTests })).toEqual([
		{ package: "daemon", kind: "bin", name: "steady", module: "tests" },
	]);
	expect(
		unitTests({ "crates/fake/src/bin/size-echo.rs": inlineTests }),
	).toEqual([
		{ package: "fake", kind: "bin", name: "size-echo", module: "tests" },
	]);
});

test("a crate root with a test outside any module selects its whole target", () => {
	expect(
		unitTests({
			"crates/client/src/lib.rs": `#[test]\nfn loose() {}\n${inlineTests}`,
		}),
	).toEqual([lib("client", "")]);
});

test("a module is filtered by the path it is declared at, not its file's", () => {
	const files = {
		"crates/holder/src/lib.rs": "mod pty;\n",
		"crates/holder/src/pty.rs": '#[path = "pty_cases.rs"]\nmod cases;\n',
		"crates/holder/src/pty_cases.rs": inlineTests,
	};
	expect(
		unitTests(files, undefined, ["crates/holder/src/pty_cases.rs"]),
	).toEqual([lib("holder", "pty::cases")]);
});

test("a module that only main.rs declares is in the bin", () => {
	const files = {
		"crates/daemon/src/main.rs": "mod cli;\n",
		"crates/daemon/src/cli.rs": inlineTests,
	};
	expect(unitTests(files, undefined, ["crates/daemon/src/cli.rs"])).toEqual([
		{ package: "daemon", kind: "bin", name: "steady", module: "cli" },
	]);
});

test("src files outside os_paths or without tests select nothing", () => {
	expect(
		unitTests({ "crates/daemon/src/pure.rs": inlineTests }, [
			"crates/daemon/src/mcp",
		]),
	).toEqual([]);
	expect(
		unitTests({
			"crates/daemon/src/plain.rs":
				'// #[test]\n/*\n#[test]\n*/\nconst FIXTURE: &str = "\n#[test]\n";\n',
			"crates/daemon/tests/hold.rs": inlineTests,
		}),
	).toEqual([]);
	// A test-only helper module holds no tests, so declaring it selects nothing.
	expect(
		unitTests(
			{
				"crates/holder/src/lib.rs":
					'#[cfg(test)]\n#[path = "../tests/support/mod.rs"]\nmod support;\n',
				"crates/holder/tests/support/mod.rs": "pub fn scratch() {}\n",
			},
			undefined,
			["crates/holder/src/lib.rs"],
		),
	).toEqual([]);
	expect(unitTests({}, undefined, ["crates/daemon/src/removed.rs"])).toEqual(
		[],
	);
});

test("the filterset adds each src module to its crate's lib or bin target", () => {
	const shim = lib("daemon", "mcp::shim");
	const units = [
		shim,
		{ package: "daemon", kind: "bin" as const, name: "steady", module: "" },
	];
	expect(stressFilterset([hold], [], units)).toBe(
		"(binary_id(daemon::hold))" +
			" + (package(daemon) & kind(lib) & test(/^mcp::shim::/))" +
			" + (package(daemon) & kind(bin) & binary(steady))",
	);
	// Pure integration binaries leave the unit tests to run.
	expect(stressFilterset([binary("stead-protocol", "codec")], [], [shim])).toBe(
		"(package(daemon) & kind(lib) & test(/^mcp::shim::/))",
	);
});

/** The script of the scope job's `stress` step, as the runner would get it. */
const stressStep = (): string => {
	const ciYml = readFileSync(
		join(import.meta.dir, "../.github/workflows/ci.yml"),
		"utf8",
	);
	const { jobs } = Bun.YAML.parse(ciYml) as {
		jobs: { scope: { steps: { id?: string; run?: string }[] } };
	};
	const script = jobs.scope.steps.find((step) => step.id === "stress")?.run;
	if (!script) throw new Error("no stress step in ci.yml");
	return script;
};

/** Whether the step asks for the stress jobs on a PR that edits `changed` files of `files`. */
const ciStresses = (
	files: Record<string, string>,
	changed: string[],
	event = "pull_request",
): boolean => {
	const repo = mkdtempSync(join(tmpdir(), "check-stress-"));
	const git = (...args: string[]) => {
		const { success, stderr } = Bun.spawnSync(
			[
				"git",
				"-c",
				"user.name=t",
				"-c",
				"user.email=t@t",
				"-c",
				"commit.gpgsign=false",
				...args,
			],
			{ cwd: repo },
		);
		if (!success) throw new Error(stderr.toString());
	};
	const write = (file: string, text: string) => {
		mkdirSync(join(repo, dirname(file)), { recursive: true });
		writeFileSync(join(repo, file), text);
	};
	try {
		git("init", "--quiet");
		for (const [file, text] of Object.entries(files)) write(file, text);
		git("add", "--all");
		git("commit", "--quiet", "--message=base");
		for (const file of changed) write(file, `${files[file] ?? ""}// edited\n`);
		git("commit", "--quiet", "--all", "--message=change");
		const output = join(repo, "output");
		// GitHub runs a step with `bash -e`.
		const { success, stderr } = Bun.spawnSync(
			["bash", "-e", "-c", stressStep()],
			{
				cwd: repo,
				env: {
					...process.env,
					EVENT: event,
					OS_PATHS: "crates/daemon crates/holder/src crates/notifier",
					GITHUB_OUTPUT: output,
				},
			},
		);
		if (!success) throw new Error(stderr.toString());
		return readFileSync(output, "utf8") === "stress=true\n";
	} finally {
		rmSync(repo, { recursive: true, force: true });
	}
};

const ciFiles = {
	"crates/daemon/src/mcp/shim.rs": inlineTests,
	"crates/daemon/src/plain.rs": "// #[test]\npub fn run() {}\n",
	"crates/daemon/tests/hold.rs": "fn main() {}\n",
	"crates/notifier/src/lib.rs": "    #[tokio::test(start_paused = true)]\n",
	"crates/holder/src/lib.rs":
		'mod state;\n#[cfg(test)]\n#[path = "../tests/support/mod.rs"]\nmod support;\n',
	"crates/holder/tests/support/mod.rs": "pub fn scratch() {}\n",
	"crates/holder/src/state.rs": "#[cfg(test)]\nmod tests;\n",
	"crates/holder/src/state/tests.rs": "#[test]\nfn runs() {}\n",
	"crates/holder/src/pty.rs":
		'#[cfg(test)]\n#[path = "pty_cases.rs"]\nmod tests;\n',
	"crates/holder/src/pty_cases.rs": "#[test]\nfn runs() {}\n",
	"crates/holder/src/pipe.rs":
		"#[cfg(all(test, unix))]\n// Real pipes; Unix only.\n#[allow(unused)]\nmod cases;\n",
	"crates/holder/src/pipe/cases.rs": "#[test]\nfn runs() {}\n",
	"crates/holder/src/client.rs":
		'#[cfg(feature = "test-support")]\nmod fixtures;\n',
	"crates/holder/src/client/fixtures.rs": "#[test]\nfn runs() {}\n",
	"crates/daemon/src/bin/tool/run.rs": "#[cfg(test)]\nmod tests;\n",
	"crates/daemon/src/bin/tool/run/tests.rs": "#[test]\nfn runs() {}\n",
	"crates/pure/src/lib.rs": inlineTests,
};

test("ci.yml runs the stress jobs for an os_paths src file with tests", () => {
	for (const file of [
		"crates/daemon/src/mcp/shim.rs",
		"crates/notifier/src/lib.rs",
		"crates/holder/src/state.rs",
		"crates/holder/src/state/tests.rs",
		"crates/holder/src/pty.rs",
		"crates/holder/src/pipe.rs",
		"crates/daemon/src/bin/tool/run.rs",
		"crates/daemon/tests/hold.rs",
	]) {
		expect([file, ciStresses(ciFiles, [file])]).toEqual([file, true]);
	}
});

test("ci.yml skips the stress jobs for other changes", () => {
	for (const file of [
		"crates/daemon/src/plain.rs",
		"crates/holder/src/lib.rs",
		"crates/holder/src/client.rs",
		"crates/pure/src/lib.rs",
	]) {
		expect([file, ciStresses(ciFiles, [file])]).toEqual([file, false]);
	}
	expect(ciStresses(ciFiles, ["crates/daemon/src/mcp/shim.rs"], "push")).toBe(
		false,
	);
});

test("a hub of mod declarations and explicit pub use re-exports is pure", () => {
	const hub = [
		"//! Mentions `fn helper() {}` and `pub use view::*;` only in docs.",
		"#![allow(dead_code, unused_imports)]",
		"/* pub struct Commented; */",
		"pub mod view;",
		'#[path = "shared/wait.rs"]',
		"mod wait;",
		"pub(crate) mod scratch;",
		"",
		"pub use view::is_view_response;",
		'#[cfg(feature = "a]b")]',
		"pub use wait::{",
		"    PATIENCE, // *",
		"    wait_for,",
		"};",
		"pub(crate) use scratch::Scratch;",
	].join("\n");
	expect(hubViolation(hub)).toBeNull();
});

test("a hub may not define items or re-export a glob", () => {
	const added = [
		"pub fn helper() {}",
		"pub const LIMIT: usize = 3;",
		"static NEXT: u32 = 0;",
		"struct Scratch;",
		"pub enum Mode { On }",
		"impl Scratch {}",
		"pub trait Seam {}",
		"type Seq = u64;",
		"macro_rules! helper { () => {} }",
		"mod inline { pub fn helper() {} }",
		"use view::is_view_response;",
		"pub use view::*;",
		"pub use view::{self, inner::*};",
		"#[cfg(unix)]\npub fn helper() {}",
	];
	for (const item of added) {
		const violation = hubViolation(
			`pub mod view;\n\n${item}\npub use view::is_view_response;\n`,
		);
		const lines = item.split("\n");
		expect(violation).toEqual({
			line: 2 + lines.length,
			text: lines.at(-1) ?? "",
		});
	}
});

test("a common/mod.rs that declares no submodules is not a hub", () => {
	expect(hubViolation("pub fn load() {}\nuse std::fs;\n")).toBeNull();
});

test("a changed submodule of a pure hub selects only the binaries that reference it", () => {
	const views = binary("cli", "views");
	const waits = binary("cli", "waits");
	const opens = binary("cli", "opens");
	const sources = {
		"crates/cli/tests/common/mod.rs": [
			"pub mod open;",
			"pub mod view;",
			"pub mod wait;",
			"pub use view::is_view_response;",
			"pub use wait::{PATIENCE, wait_for};",
		].join("\n"),
		"crates/cli/tests/common/open.rs":
			"pub fn open() { super::is_view_response(); }\n",
		"crates/cli/tests/common/view.rs": "pub fn is_view_response() {}\n",
		"crates/cli/tests/common/wait.rs":
			"pub const PATIENCE: u32 = 1;\npub fn wait_for() {}\n",
		"crates/cli/tests/views.rs":
			"mod common;\nuse common::view::is_view_response;\n",
		"crates/cli/tests/waits.rs": "mod common;\nuse common::wait_for;\n",
		"crates/cli/tests/opens.rs": "mod common;\nuse common::open::open;\n",
	};
	expect(
		selectTestBinaries(
			[views, waits, opens],
			new Map(Object.entries(sources)),
			["crates/cli/tests/common/view.rs"],
		),
	).toEqual([views, opens]);
});

test.each([
	["stead-cli", "view.rs", "is_view_response"],
	["stead-daemon", "ambient.rs", "in_ambient_harness_env"],
])(
	"an edit to %s's common/%s leaves out binaries that don't reach it",
	(crate, module, helper) => {
		const repo = join(import.meta.dir, "..");
		const tests = `crates/${crate}/tests`;
		const files = [...new Bun.Glob(`${tests}/**/*.rs`).scanSync(repo)];
		const sources = loadTestSources(
			files,
			(file) => readFileSync(join(repo, file), "utf8"),
			(file) => existsSync(join(repo, file)),
		);
		const crateBinaries = [...new Bun.Glob(`${tests}/*.rs`).scanSync(repo)]
			.sort()
			.map((root) => ({
				package: crate,
				name: root.slice(tests.length + 1, -".rs".length),
				root,
			}));
		const selected = (file: string) =>
			selectTestBinaries(crateBinaries, sources, [
				`${tests}/common/${file}`,
			]).map((b) => b.name);

		const naming = crateBinaries
			.filter((b) => sources.get(b.root)?.includes(helper))
			.map((b) => b.name);
		expect(selected(module)).toEqual(expect.arrayContaining(naming));
		expect(selected(module).length).toBeGreaterThan(0);
		expect(selected(module).length).toBeLessThan(selected("mod.rs").length);
	},
);
