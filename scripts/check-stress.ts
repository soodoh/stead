// Stress-runs the integration test binaries whose sources changed since the base commit, so
// that a racy test fails before it merges instead of passing its one CI run.
//
// The base is $STRESS_BASE when set (for a PR, CI passes the first parent of the merge commit
// it checks out), otherwise the merge base with origin/main. With no base to compare against,
// every binary is stress-run.
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, relative } from "node:path/posix";

const ITERATIONS = 20;
const TEST_SOURCES = ":(glob)crates/*/tests/**/*.rs";

export interface TestBinary {
	package: string;
	name: string;
	/** The crate root's path, relative to the repository root. */
	root: string;
}

/** A binary's package and name, which together are unique in the workspace. */
type BinaryName = Pick<TestBinary, "package" | "name">;

/** A test that the stress run leaves out, named with the binary it is in. */
export type PureTest = BinaryName & { test: string };

// Tests that are pure computation, so that running one again can't end differently: no threads,
// processes, sockets, files that change, or clock. Each still runs once in check:test and once in
// check:test-musl. These replay transcripts through an in-memory adapter, cutting at every record,
// and grow slower with each fixture.
const PURE_TESTS: PureTest[] = ["acp_replay", "claude_replay", "pi_replay"].map(
	(name) => ({
		package: "stead-harness",
		name,
		test: "every_record_boundary_resumes_to_the_same_output",
	}),
);

const PATH_ATTRIBUTE = /#\[path\s*=\s*"([^"]+)"\]/g;

/**
 * The binaries built from `file`. A file directly in `tests/` is its own binary's root, a file
 * beside a `main.rs` belongs to that binary, and any other file (`common/`, `support/`) is
 * shared by all of the crate's binaries.
 */
function binariesBuiltFrom(binaries: TestBinary[], file: string): TestBinary[] {
	const match = /^(.*?(?:^|\/)tests\/)(.+\.rs)$/.exec(file);
	if (!match) return [];
	const [, testsDir = "", path = ""] = match;
	if (!path.includes("/")) return binaries.filter((b) => b.root === file);
	const owners = binaries.filter(
		(b) =>
			b.root.endsWith("/main.rs") && file.startsWith(`${dirname(b.root)}/`),
	);
	if (owners.length > 0) return owners;
	return binaries.filter((b) => b.root.startsWith(testsDir));
}

/**
 * The binaries to stress-run for the `changed` files. `sources` holds the text of the test
 * sources, to follow `#[path]` includes across crates.
 */
export function selectTestBinaries(
	binaries: TestBinary[],
	sources: Map<string, string>,
	changed: string[],
): TestBinary[] {
	const affected = new Set(changed);
	for (const [file, text] of sources) {
		for (const [, included = ""] of text.matchAll(PATH_ATTRIBUTE)) {
			if (affected.has(join(dirname(file), included))) affected.add(file);
		}
	}
	const selected = new Set(
		[...affected].flatMap((file) => binariesBuiltFrom(binaries, file)),
	);
	return binaries.filter((b) => selected.has(b));
}

// Binary names repeat across crates, so each is named with its package.
const binaryId = (binary: BinaryName): string =>
	`binary_id(${binary.package}::${binary.name})`;

/** The nextest filterset matching the tests of `binaries` that are worth repeating. */
export function stressFilterset(
	binaries: TestBinary[],
	pureTests: PureTest[] = PURE_TESTS,
): string {
	const selected = binaries.map(binaryId);
	const leftOut = pureTests
		.filter((pure) =>
			binaries.some((b) => b.package === pure.package && b.name === pure.name),
		)
		.map((pure) => ` - (${binaryId(pure)} & test(=${pure.test}))`);
	return `(${selected.join(" + ")})${leftOut.join("")}`;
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

function run(...command: string[]): void {
	// Quoted where a shell would need it, so that the line can be pasted into one.
	const shown = command.map((arg) => (/[\s()&]/.test(arg) ? `'${arg}'` : arg));
	console.log(`$ ${shown.join(" ")}`);
	const { exitCode } = Bun.spawnSync(command, {
		stdio: ["inherit", "inherit", "inherit"],
	});
	if (exitCode !== 0) process.exit(exitCode || 1);
}

/** The `.rs` files under a crate's `tests/` that differ from the base, untracked ones included. */
function changedTestSources(): string[] {
	const mergeBase = Bun.spawnSync(["git", "merge-base", "HEAD", "origin/main"]);
	const base = process.env.STRESS_BASE || mergeBase.stdout.toString().trim();
	if (!base) return captureLines("git", "ls-files", "--", TEST_SOURCES);
	return [
		// --no-renames lists a moved file's old path too, which may have been shared.
		...captureLines(
			"git",
			"diff",
			"--name-only",
			"--no-renames",
			base,
			"--",
			TEST_SOURCES,
		),
		...captureLines(
			"git",
			"ls-files",
			"--others",
			"--exclude-standard",
			TEST_SOURCES,
		),
	];
}

function testBinaries(): TestBinary[] {
	const metadata: {
		workspace_root: string;
		packages: {
			name: string;
			targets: { name: string; kind: string[]; src_path: string }[];
		}[];
	} = JSON.parse(
		capture("cargo", "metadata", "--format-version=1", "--no-deps", "--locked"),
	);
	return metadata.packages.flatMap((crate) =>
		crate.targets
			.filter((target) => target.kind.includes("test"))
			.map((target) => ({
				package: crate.name,
				name: target.name,
				root: relative(metadata.workspace_root, target.src_path),
			})),
	);
}

/** The binaries the changes since the base call for. */
function changedTestBinaries(): TestBinary[] {
	const changed = changedTestSources();
	if (changed.length === 0) return [];
	const sources = new Map(
		captureLines(
			"git",
			"ls-files",
			"--cached",
			"--others",
			"--exclude-standard",
			"--",
			TEST_SOURCES,
		)
			// A file deleted but not staged is still listed.
			.filter((file) => existsSync(file))
			.map((file) => [file, readFileSync(file, "utf8")]),
	);
	return selectTestBinaries(testBinaries(), sources, changed);
}

function main(): void {
	process.chdir(join(import.meta.dir, ".."));
	const selected = changedTestBinaries();
	if (selected.length === 0) {
		console.log(
			"No integration test sources changed; skipping the stress run.",
		);
		return;
	}
	// One command for all of them, so that they share the cores instead of each waiting for its own
	// slowest test. The whole workspace is built, as in check:test, so that no crate is compiled
	// again for another feature set, and `steady` and `stead-fake-harness` are beside `stead` for
	// the end-to-end tests.
	run(
		"cargo",
		"nextest",
		"run",
		"--workspace",
		"--locked",
		"--filterset",
		stressFilterset(selected),
		`--stress-count=${ITERATIONS}`,
		// One failure already proves a race. The cap in .config/nextest.toml starts over in each
		// iteration, so without this a test that keeps failing runs all of them.
		"--fail-fast",
		// The selected binaries can all be empty on one platform.
		"--no-tests=pass",
	);
}

if (import.meta.main) main();
