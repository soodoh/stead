#!/usr/bin/env bun
// CI tests a PR on macOS only when it touches a path in `os_paths` in .github/workflows/ci.yml, so a
// file left off that list merges without a macOS test. This checks the list both ways:
//   1. Every listed path is a file, or a directory that holds one.
//   2. Every .rs file under crates/ or xtask/ that matches an OS-dependency marker is listed, or is
//      under a listed directory, or is in EXEMPTIONS.
// The files are those in the working tree that git tracks or doesn't ignore, so that a new, deleted
// or moved file is checked before the change is staged.
// The markers can't see every dependency on the OS. List such a file by hand.
// Usage: bun scripts/check-os-paths.ts [repo-root]
import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";

const WORKFLOW = ".github/workflows/ci.yml";

/** Files that match a marker but behave the same on Linux and macOS, with the reason for each. */
export const EXEMPTIONS: Record<string, string> = {
	// Build scripts that run `git rev-parse` to stamp the build. Every job compiles them.
	"crates/stead-cli/build.rs": "runs git to embed the commit",
	"crates/stead-daemon/build.rs": "runs git to embed the commit",
	// Smoke tests that run their own binary with one flag and compare what it prints.
	"crates/stead-cli/tests/version.rs": "only reads `--version` output",
	"crates/stead-daemon/tests/version.rs": "only reads `--version` output",
	"crates/stead-fake-harness/tests/version.rs": "only reads `--version` output",
	// Runs `cargo metadata` for dependency checks, which behaves the same on Linux and macOS.
	"xtask/src/main.rs": "runs cargo metadata for check-deps",
};

type Marker = { name: string; pattern: RegExp; under?: string };

const MARKERS: Marker[] = [
	{ name: "E2e::", pattern: /\bE2e::/ },
	{ name: "Pty::", pattern: /\bPty::/ },
	// The daemon tests' Home starts a `steady`. Other crates' fixtures share the name but don't.
	{
		name: "Home::new()",
		pattern: /\bHome::new\(/,
		under: "crates/stead-daemon/",
	},
	{ name: "UnixStream/UnixListener", pattern: /\bUnix(Stream|Listener)\b/ },
	{ name: "libc::", pattern: /\blibc::/ },
	// Also the grouped imports `std::{os::unix::..}` and `std::os::{unix::..}`. A group can nest, so
	// it is searched up to the end of its statement.
	{ name: "std::os::unix", pattern: /\bos::(unix\b|\{[^;]*\bunix\b)/ },
	{ name: "cfg(target_os)", pattern: /\btarget_os\s*=/ },
	// Also the grouped import `process::{Child, Command}` and the glob `process::*`.
	{
		name: "std::process::Command",
		pattern: /\bprocess::(Command\b|\*|\{[^;]*\bCommand\b)/,
	},
];

/** The entries of the `os_paths` bash array in the workflow, without trailing slashes. */
export const parseOsPaths = (ciYml: string): string[] => {
	const array = /^[ \t]*os_paths=\($(.*?)^[ \t]*\)$/ms.exec(ciYml)?.[1];
	if (array === undefined) {
		throw new Error(`no os_paths=( ... ) array found in ${WORKFLOW}`);
	}
	return array
		.split("\n")
		.flatMap((line) => line.replace(/(^|\s)#.*/, "").split(/\s+/))
		.filter((word) => word !== "")
		.map((path) => path.replace(/\/+$/, ""));
};

export const isAtOrUnder = (file: string, path: string): boolean =>
	file === path || file.startsWith(`${path}/`);

const matchedMarkers = (file: string, source: string): string[] => {
	// A comment that only mentions a marker doesn't make the file depend on the OS.
	const code = source.replace(/^\s*\/\/.*$/gm, "");
	return MARKERS.filter(
		({ pattern, under }) =>
			(under === undefined || file.startsWith(under)) && pattern.test(code),
	).map(({ name }) => name);
};

export const checkOsPaths = ({
	ciYml,
	files,
	read,
	exemptions,
}: {
	ciYml: string;
	files: string[];
	read: (file: string) => string;
	exemptions: Record<string, string>;
}): string[] => {
	const osPaths = parseOsPaths(ciYml);
	const errors = osPaths
		.filter((path) => !files.some((file) => isAtOrUnder(file, path)))
		.map((path) => `${path} no longer exists; update os_paths in ${WORKFLOW}`);

	const exempted = new Set<string>();
	for (const file of files) {
		if (
			(!file.startsWith("crates/") && !file.startsWith("xtask/")) ||
			!file.endsWith(".rs")
		) {
			continue;
		}
		if (osPaths.some((path) => isAtOrUnder(file, path))) continue;
		const markers = matchedMarkers(file, read(file));
		if (markers.length === 0) continue;
		if (Object.hasOwn(exemptions, file)) {
			exempted.add(file);
			continue;
		}
		errors.push(
			`${file}: uses ${markers.join(", ")} but no entry of os_paths in ${WORKFLOW} covers it; add it there, or exempt it in scripts/check-os-paths.ts`,
		);
	}

	for (const file of Object.keys(exemptions)) {
		if (!exempted.has(file)) {
			errors.push(
				`${file} is exempt in scripts/check-os-paths.ts but needs no exemption: it is gone, listed in os_paths or has no marker. Remove it`,
			);
		}
	}
	return errors;
};

const listFiles = (root: string): string[] => {
	const git = Bun.spawnSync(
		["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
		{ cwd: root },
	);
	if (!git.success) {
		throw new Error(`git ls-files failed: ${git.stderr.toString()}`);
	}
	// `--cached` still lists a file that is deleted but whose deletion isn't staged.
	return git.stdout
		.toString()
		.split("\0")
		.filter((file) => file !== "" && existsSync(join(root, file)));
};

if (import.meta.main) {
	const root = resolve(process.argv[2] ?? join(import.meta.dir, ".."));
	const errors = checkOsPaths({
		ciYml: readFileSync(join(root, WORKFLOW), "utf8"),
		files: listFiles(root),
		read: (file) => readFileSync(join(root, file), "utf8"),
		exemptions: EXEMPTIONS,
	});
	for (const error of errors) {
		console.error(`check-os-paths: ${error}`);
	}
	if (errors.length > 0) {
		console.error(`check-os-paths: ${errors.length} problem(s) found`);
		process.exit(1);
	}
	console.log("check-os-paths: os_paths covers every OS-dependent file");
}
