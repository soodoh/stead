import { expect, test } from "bun:test";
import {
	mkdirSync,
	mkdtempSync,
	renameSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { checkOsPaths, EXEMPTIONS, parseOsPaths } from "./check-os-paths.ts";

const workflow = (...lines: string[]): string =>
	[
		"jobs:",
		"  scope:",
		"    steps:",
		"      - run: |",
		"          # Processes and sockets.",
		"          os_paths=(",
		...lines.map((line) => `            ${line}`),
		"          )",
		'          for path in "$' + '{os_paths[@]}"; do',
		"          done",
		"",
	].join("\n");

/** Runs the check on a repository that holds `sources`, with `listed` as its `os_paths`. */
const check = ({
	listed = [],
	sources = {},
	exemptions = {},
}: {
	listed?: string[];
	sources?: Record<string, string>;
	exemptions?: Record<string, string>;
}): string[] =>
	checkOsPaths({
		ciYml: workflow(...listed),
		files: Object.keys(sources),
		read: (path) => sources[path] ?? "",
		exemptions,
	});

test("os_paths is one entry per word, without comments and blank lines", () => {
	const ciYml = workflow(
		"# A comment (with parentheses)",
		".github/workflows/ci.yml",
		"",
		"crates/stead-vt # native code",
		"crates/stead-holder/",
	);
	expect(parseOsPaths(ciYml)).toEqual([
		".github/workflows/ci.yml",
		"crates/stead-vt",
		"crates/stead-holder",
	]);
});

test("a workflow without os_paths fails", () => {
	expect(() => parseOsPaths("jobs: {}\n")).toThrow("os_paths");
});

test.each([
	["E2e::", 'let e2e = E2e::new("cycle");'],
	["Pty::", "let pty = Pty::spawn(command);"],
	["UnixStream/UnixListener", "let stream = UnixStream::connect(path)?;"],
	["UnixStream/UnixListener", "use tokio::net::UnixListener;"],
	["libc::", "unsafe { libc::kill(pid, 0) };"],
	["std::os::unix", "use std::os::unix::fs::PermissionsExt;"],
	["std::os::unix", "use std::{fs, os::unix::fs::symlink};"],
	["std::os::unix", "use std::os::{fd::AsFd, unix::fs::symlink};"],
	["std::os::unix", "use std::os::{fd::{AsFd, OwnedFd}, unix::fs::symlink};"],
	["std::os::unix", "use std::{os::{fd::{AsFd}, unix::process::CommandExt}};"],
	["std::os::unix", "use std::os::{fd::AsFd, unix};"],
	["cfg(target_os)", '#[cfg(target_os = "macos")]'],
	["cfg(target_os)", 'if cfg!(any(unix, target_os = "linux")) {}'],
	["std::process::Command", "use std::process::Command;"],
	["std::process::Command", "use std::process::{Child, Command, Stdio};"],
	[
		"std::process::Command",
		"use std::{\n    process::{\n        Command,\n    },\n};",
	],
	["std::process::Command", 'std::process::Command::new("git");'],
	["std::process::Command", "use std::process::{self::{id}, Command};"],
	["std::process::Command", "use std::process::*;"],
])("an unlisted file using %s fails: %s", (marker, source) => {
	const errors = check({ sources: { "crates/a/tests/io.rs": source } });
	expect(errors).toHaveLength(1);
	expect(errors[0]).toStartWith("crates/a/tests/io.rs: uses ");
	expect(errors[0]).toContain(marker);
});

test("Home::new() marks a daemon file only", () => {
	const source = "let home = Home::new();";
	expect(
		check({ sources: { "crates/stead-daemon/tests/threads.rs": source } }),
	).toEqual([expect.stringContaining("Home::new()")]);
	expect(
		check({
			sources: {
				"crates/stead-harness/tests/read.rs": source,
				"crates/stead-daemon/tests/t3_store.rs": "let home = T3Home::new();",
			},
		}),
	).toEqual([]);
});

test("a file without markers passes", () => {
	const source = [
		"//! Unlike `std::os::unix`, this is portable.",
		"    // UnixStream is not used here.",
		"use std::process::{self, ExitCode};",
		"let command = Command::new(id, body);",
	].join("\n");
	expect(check({ sources: { "crates/a/src/lib.rs": source } })).toEqual([]);
});

test("only Rust files under crates/ and xtask/ need listing", () => {
	expect(
		check({
			sources: {
				"other/src/main.rs": "use std::process::Command;",
				"crates/a/README.md": "libc::kill",
				"xtask/README.md": "libc::kill",
			},
		}),
	).toEqual([]);
});

test("Rust files under xtask/ follow the same listing and exemption rules", () => {
	const sources = {
		"xtask/src/record.rs": "use std::process::Command;",
		"xtask/src/main.rs": "use std::process::Command;",
	};
	expect(check({ sources })).toEqual([
		expect.stringContaining("xtask/src/record.rs: uses std::process::Command"),
		expect.stringContaining("xtask/src/main.rs: uses std::process::Command"),
	]);
	expect(
		check({
			listed: ["xtask/src/record.rs"],
			sources,
			exemptions: { "xtask/src/main.rs": "runs cargo metadata" },
		}),
	).toEqual([]);
});

test("an exact entry or a directory above covers a file", () => {
	const sources = {
		"crates/a/src/connect.rs": "libc::kill",
		"crates/a/src/connect/ssh.rs": "libc::kill",
	};
	expect(
		check({
			listed: ["crates/a/src/connect.rs", "crates/a/src/connect"],
			sources,
		}),
	).toEqual([]);
	expect(check({ listed: ["crates/a/src/connect"], sources })).toEqual([
		expect.stringContaining("crates/a/src/connect.rs: uses libc::"),
	]);
});

test("a failure names every marker the file matches", () => {
	const errors = check({
		sources: { "crates/a/tests/io.rs": "Pty::spawn(); libc::getpid();" },
	});
	expect(errors).toEqual([expect.stringContaining("uses Pty::, libc:: ")]);
});

test("a listed path that no file is at or under fails", () => {
	const errors = check({
		listed: ["crates/a/src/gone.rs", "crates/a/src/li"],
		sources: { "crates/a/src/lib.rs": "" },
	});
	expect(errors).toEqual([
		expect.stringContaining("crates/a/src/gone.rs no longer exists"),
		expect.stringContaining("crates/a/src/li no longer exists"),
	]);
});

test("an exempted file passes", () => {
	expect(
		check({
			sources: { "crates/a/build.rs": "use std::process::Command;" },
			exemptions: { "crates/a/build.rs": "runs git" },
		}),
	).toEqual([]);
});

test.each([
	["is gone", {}, []],
	["has no marker", { "crates/a/build.rs": "fn main() {}" }, []],
	[
		"is listed",
		{ "crates/a/build.rs": "use std::process::Command;" },
		["crates/a/build.rs"],
	],
])("an exemption for a file that %s fails", (_, sources, listed) => {
	const errors = check({
		listed,
		sources,
		exemptions: { "crates/a/build.rs": "runs git" },
	});
	expect(errors).toEqual([
		expect.stringContaining("crates/a/build.rs is exempt"),
	]);
});

/**
 * Runs the script on a new git repository that holds `files`, with `listed` as its `os_paths`.
 * Nothing is staged, unless `change` is given: then everything is staged before `change` edits the
 * working tree.
 */
const runOnRepository = ({
	listed = [],
	files,
	change,
}: {
	listed?: string[];
	files: Record<string, string>;
	change?: (root: string) => void;
}): { code: number; stderr: string } => {
	const root = mkdtempSync(join(tmpdir(), "check-os-paths-"));
	// Without the caller's git settings, which could point git at another repository or ignore files.
	// Git reads $XDG_CONFIG_HOME/git/ignore even with no global config.
	const env = {
		...Object.fromEntries(
			Object.entries(process.env).filter(([name]) => !name.startsWith("GIT_")),
		),
		GIT_CONFIG_GLOBAL: "/dev/null",
		GIT_CONFIG_NOSYSTEM: "1",
		XDG_CONFIG_HOME: root,
	};
	try {
		const git = Bun.spawnSync(["git", "init", "--quiet"], { cwd: root, env });
		expect(git.exitCode).toBe(0);
		// The script fails on an exemption that no file needs.
		const all: Record<string, string> = {
			".github/workflows/ci.yml": workflow(...listed),
			...files,
		};
		for (const file of Object.keys(EXEMPTIONS)) {
			all[file] = "use std::process::Command;";
		}
		for (const [file, text] of Object.entries(all)) {
			mkdirSync(dirname(join(root, file)), { recursive: true });
			writeFileSync(join(root, file), text);
		}
		if (change) {
			const add = Bun.spawnSync(["git", "add", "--all"], { cwd: root, env });
			expect(add.exitCode).toBe(0);
			change(root);
		}
		const script = join(import.meta.dir, "check-os-paths.ts");
		const result = Bun.spawnSync([process.execPath, script, root], { env });
		return { code: result.exitCode ?? 1, stderr: result.stderr.toString() };
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
};

test("an untracked file that uses a marker and isn't listed fails", () => {
	const { code, stderr } = runOnRepository({
		files: { "crates/a/tests/new.rs": "use std::process::Command;" },
	});
	expect(stderr).toContain("crates/a/tests/new.rs: uses std::process::Command");
	expect(code).toBe(1);
});

test("an untracked file that is listed passes", () => {
	const result = runOnRepository({
		listed: ["crates/a/tests/new.rs"],
		files: { "crates/a/tests/new.rs": "use std::process::Command;" },
	});
	expect(result).toEqual({ code: 0, stderr: "" });
});

test("a file that .gitignore excludes is not checked", () => {
	const result = runOnRepository({
		files: {
			".gitignore": "target/\n",
			"crates/a/target/generated.rs": "use std::process::Command;",
		},
	});
	expect(result).toEqual({ code: 0, stderr: "" });
});

test("a listed file deleted without staging fails", () => {
	const { code, stderr } = runOnRepository({
		listed: ["crates/a/tests/io.rs"],
		files: { "crates/a/tests/io.rs": "" },
		change: (root) => rmSync(join(root, "crates/a/tests/io.rs")),
	});
	expect(stderr).toContain(
		"crates/a/tests/io.rs no longer exists; update os_paths in .github/workflows/ci.yml",
	);
	expect(code).toBe(1);
});

test("a listed file moved without staging fails", () => {
	const { code, stderr } = runOnRepository({
		listed: ["crates/a/tests/io.rs"],
		files: { "crates/a/tests/io.rs": "" },
		change: (root) =>
			renameSync(
				join(root, "crates/a/tests/io.rs"),
				join(root, "crates/a/tests/moved.rs"),
			),
	});
	expect(stderr).toContain("crates/a/tests/io.rs no longer exists");
	expect(code).toBe(1);
});

test("a listed directory whose files are all deleted without staging fails", () => {
	const { code, stderr } = runOnRepository({
		listed: ["crates/a/tests"],
		files: { "crates/a/tests/io.rs": "", "crates/a/tests/pty.rs": "" },
		change: (root) => {
			rmSync(join(root, "crates/a/tests/io.rs"));
			rmSync(join(root, "crates/a/tests/pty.rs"));
		},
	});
	expect(stderr).toContain("crates/a/tests no longer exists");
	expect(code).toBe(1);
});

test("a listed directory that still holds a file passes", () => {
	const result = runOnRepository({
		listed: ["crates/a/tests"],
		files: { "crates/a/tests/io.rs": "", "crates/a/tests/pty.rs": "" },
		change: (root) => rmSync(join(root, "crates/a/tests/io.rs")),
	});
	expect(result).toEqual({ code: 0, stderr: "" });
});
