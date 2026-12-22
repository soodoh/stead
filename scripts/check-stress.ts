// Stress-runs the integration test binaries whose sources changed since the base commit, so
// that a racy test fails before it merges instead of passing its one CI run.
//
// The base is $STRESS_BASE when set (CI passes the PR's base commit), otherwise the merge
// base with origin/main. With no base to compare against, every binary is stress-run.
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, relative } from "node:path/posix";

const ITERATIONS = 20;

export interface TestBinary {
	package: string;
	name: string;
	/** The crate root's path, relative to the repository root. */
	root: string;
}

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

function capture(...command: string[]): string {
	const { success, stdout } = Bun.spawnSync(command, { stderr: "inherit" });
	if (!success) throw new Error(`\`${command.join(" ")}\` failed`);
	return stdout.toString();
}

const lines = (...command: string[]): string[] =>
	capture(...command)
		.split("\n")
		.filter((line) => line !== "");

function run(...command: string[]): void {
	console.log(`$ ${command.join(" ")}`);
	const { exitCode } = Bun.spawnSync(command, {
		stdio: ["inherit", "inherit", "inherit"],
	});
	if (exitCode !== 0) process.exit(exitCode || 1);
}

/** The `.rs` files under a crate's `tests/` that differ from the base, untracked ones included. */
function changedTestSources(): string[] {
	const pathspec = ":(glob)crates/*/tests/**/*.rs";
	const mergeBase = Bun.spawnSync(["git", "merge-base", "HEAD", "origin/main"]);
	const base = process.env.STRESS_BASE || mergeBase.stdout.toString().trim();
	if (!base) return lines("git", "ls-files", "--", pathspec);
	return [
		// --no-renames lists a moved file's old path too, which may have been shared.
		...lines(
			"git",
			"diff",
			"--name-only",
			"--no-renames",
			base,
			"--",
			pathspec,
		),
		...lines("git", "ls-files", "--others", "--exclude-standard", pathspec),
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

function main(): void {
	process.chdir(join(import.meta.dir, ".."));
	const changed = changedTestSources();
	const sources = new Map(
		(changed.length > 0
			? lines("git", "ls-files", "--cached", "--others", "--exclude-standard")
			: []
		)
			.filter((file) => /^crates\/[^/]+\/tests\/.*\.rs$/.test(file))
			// A file deleted but not staged is still listed.
			.filter((file) => existsSync(file))
			.map((file) => [file, readFileSync(file, "utf8")]),
	);
	const selected =
		changed.length > 0
			? selectTestBinaries(testBinaries(), sources, changed)
			: [];
	if (selected.length === 0) {
		console.log(
			"No integration test sources changed; skipping the stress run.",
		);
		return;
	}
	// The end-to-end tests run `steady` and `stead-fake-harness` from beside `stead`.
	run("cargo", "build", "--workspace", "--bins", "--locked");
	for (const binary of selected) {
		run(
			"cargo",
			"nextest",
			"run",
			"-p",
			binary.package,
			"--test",
			binary.name,
			"--locked",
			`--stress-count=${ITERATIONS}`,
			// A binary can be empty on one platform.
			"--no-tests=pass",
		);
	}
}

if (import.meta.main) main();
