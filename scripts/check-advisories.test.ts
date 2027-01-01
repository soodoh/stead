import { expect, test } from "bun:test";
import {
	chmodSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	realpathSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { parseCargoDenyOutput } from "./check-advisories.ts";

const SCRIPT = join(import.meta.dir, "check-advisories.ts");

const BASE_MISE_TOML = [
	"[tools]",
	'rust = "1.100.1"',
	'cargo-deny = "0.22.3"',
	"",
	"[tasks.check]",
	'description = "Old description"',
	'run = "echo ok"',
	"",
].join("\n");

interface StubCall {
	cwd: string;
	args: string[];
}

interface StubResponse {
	exitCode: number;
	stderr?: string;
	stdout?: string;
}

interface StubConfig {
	head?: StubResponse;
	fetch?: StubResponse;
	base?: StubResponse;
}

interface RepoRunResult {
	code: number;
	stdout: string;
	stderr: string;
	calls: StubCall[];
	realRoot: string;
}

const makeGitEnv = (
	root: string,
	binDir: string,
	extra?: Record<string, string>,
) => ({
	...Object.fromEntries(
		Object.entries(process.env).filter(([name]) => !name.startsWith("GIT_")),
	),
	GIT_CONFIG_GLOBAL: "/dev/null",
	GIT_CONFIG_NOSYSTEM: "1",
	GIT_AUTHOR_NAME: "Test",
	GIT_AUTHOR_EMAIL: "test@example.com",
	GIT_COMMITTER_NAME: "Test",
	GIT_COMMITTER_EMAIL: "test@example.com",
	XDG_CONFIG_HOME: root,
	PATH: `${binDir}:${process.env.PATH ?? ""}`,
	...extra,
});

const runInTempRepo = ({
	baseFiles = {},
	headFiles = {},
	stub = {},
	baseRef = "HEAD^1",
	setupOriginMain = false,
	failTar = false,
}: {
	baseFiles?: Record<string, string>;
	headFiles?: Record<string, string>;
	stub?: StubConfig;
	baseRef?: string | null;
	setupOriginMain?: boolean;
	failTar?: boolean;
}): RepoRunResult => {
	const root = mkdtempSync(join(tmpdir(), "check-advisories-test-"));
	const binDir = join(root, ".bin");
	const callLog = join(root, ".calls.jsonl");
	const stubConfigPath = join(root, ".stub.json");
	const env = makeGitEnv(
		root,
		binDir,
		baseRef === null ? undefined : { ADVISORIES_BASE: baseRef },
	);
	try {
		mkdirSync(binDir, { recursive: true });
		writeFileSync(stubConfigPath, JSON.stringify(stub));
		const stubPath = join(binDir, "cargo");
		writeFileSync(
			stubPath,
			`#!/usr/bin/env bun
import { appendFileSync, readFileSync } from "node:fs";
const args = process.argv.slice(2);
appendFileSync(${JSON.stringify(callLog)}, JSON.stringify({ cwd: process.cwd(), args }) + "\\n");
const cfg = JSON.parse(readFileSync(${JSON.stringify(stubConfigPath)}, "utf8"));
const resp = (
	args[0] === "fetch"
		? cfg.fetch
		: args.includes("--manifest-path")
			? cfg.base
			: cfg.head
) ?? { exitCode: 0, stdout: "", stderr: "" };
if (resp.stdout) process.stdout.write(resp.stdout);
if (resp.stderr) process.stderr.write(resp.stderr);
process.exit(resp.exitCode);
`,
		);
		chmodSync(stubPath, 0o755);
		if (failTar) {
			const tarStubPath = join(binDir, "tar");
			writeFileSync(
				tarStubPath,
				"#!/bin/sh\necho 'simulated tar failure' >&2\nexit 1\n",
			);
			chmodSync(tarStubPath, 0o755);
		}

		const runGit = (args: string[]) => {
			const res = Bun.spawnSync(["git", ...args], { cwd: root, env });
			if (res.exitCode !== 0) {
				throw new Error(
					`git ${args.join(" ")} failed: ${res.stderr.toString()}`,
				);
			}
		};
		const commitFiles = (
			files: Record<string, string>,
			message: string,
			allowEmpty = false,
		) => {
			for (const [file, content] of Object.entries(files)) {
				mkdirSync(dirname(join(root, file)), { recursive: true });
				writeFileSync(join(root, file), content);
			}
			runGit(["add", "--all"]);
			runGit([
				"commit",
				"--quiet",
				...(allowEmpty ? ["--allow-empty"] : []),
				"-m",
				message,
			]);
		};

		const initial: Record<string, string> = {
			"Cargo.toml": "[workspace]\nmembers = []\n",
			"Cargo.lock": "# lock v1\n",
			"deny.toml": "[advisories]\nignore = []\n",
			"mise.toml": BASE_MISE_TOML,
			...baseFiles,
		};
		runGit(["init", "--quiet"]);
		commitFiles(initial, "base");
		commitFiles(headFiles, "head", true);
		if (setupOriginMain) {
			runGit(["update-ref", "refs/remotes/origin/main", "HEAD^1"]);
		}

		const realRoot = realpathSync(root);
		const result = Bun.spawnSync([process.execPath, SCRIPT, root], { env });
		const calls = existsSync(callLog)
			? readFileSync(callLog, "utf8")
					.trim()
					.split("\n")
					.filter((line) => line !== "")
					.map((line) => JSON.parse(line) as StubCall)
			: [];
		return {
			code: result.exitCode ?? 1,
			stdout: result.stdout.toString(),
			stderr: result.stderr.toString(),
			calls,
			realRoot,
		};
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
};

test("skips advisories when only a mise.toml task description or unrelated tool changed", () => {
	const result = runInTempRepo({
		headFiles: {
			"mise.toml": BASE_MISE_TOML.replace(
				'rust = "1.100.1"',
				'rust = "1.100.2"',
			).replace("Old description", "New description"),
		},
	});
	expect(result.code).toBe(0);
	expect(result.calls).toEqual([]);
	expect(result.stdout).toContain("skipping advisories");
});

test("skips advisories when table-form cargo-deny pin is unchanged regardless of key order", () => {
	const result = runInTempRepo({
		baseFiles: {
			"mise.toml":
				'[tools]\ncargo-deny = { version = "0.22.3", foo = "bar" }\n',
		},
		headFiles: {
			"mise.toml":
				'[tools]\ncargo-deny = { foo = "bar", version = "0.22.3" }\n',
		},
	});
	expect(result.code).toBe(0);
	expect(result.calls).toEqual([]);
});

test.each([
	[
		"cargo-deny version changes",
		{
			"Cargo.lock": "# lock v2\n",
			"mise.toml": BASE_MISE_TOML.replace(
				'cargo-deny = "0.22.3"',
				'cargo-deny = "0.22.4"',
			),
		},
	],
	[
		"cargo-deny changes from string to table with same version",
		{
			"Cargo.lock": "# lock v2\n",
			"mise.toml": BASE_MISE_TOML.replace(
				'cargo-deny = "0.22.3"',
				'cargo-deny = { version = "0.22.3" }',
			),
		},
	],
	[
		"cargo-deny pin is missing on head",
		{
			"mise.toml": '[tools]\nrust = "1.100.1"\n',
		},
	],
	[
		"mise.toml is unparseable on head",
		{
			"mise.toml": "[tools\nbroken =",
		},
	],
	[
		"deny.toml changes",
		{
			"Cargo.lock": "# lock v2\n",
			"deny.toml": '[advisories]\nignore = ["RUSTSEC-0000-0001"]\n',
		},
	],
])("runs unfiltered cargo deny check advisories when %s", (_, headFiles) => {
	const result = runInTempRepo({
		headFiles,
		stub: {
			head: { exitCode: 1, stderr: "advisory failure on head\n" },
			base: { exitCode: 1, stderr: "advisory failure on base\n" },
		},
	});
	expect(result.code).toBe(1);
	expect(result.calls).toHaveLength(1);
	expect(result.calls[0]?.args).toEqual(["deny", "check", "advisories"]);
	expect(result.stderr).toContain("advisory failure on head");
});

test("runs unfiltered cargo deny check advisories when cargo-deny pin is missing or unparseable on base", () => {
	const missingBase = runInTempRepo({
		baseFiles: { "mise.toml": '[tools]\nrust = "1.100.1"\n' },
		stub: { head: { exitCode: 0 } },
	});
	expect(missingBase.code).toBe(0);
	expect(missingBase.calls.map((c) => c.args)).toEqual([
		["deny", "check", "advisories"],
	]);

	const brokenBase = runInTempRepo({
		baseFiles: { "mise.toml": "not = valid = toml" },
		stub: { head: { exitCode: 0 } },
	});
	expect(brokenBase.code).toBe(0);
	expect(brokenBase.calls.map((c) => c.args)).toEqual([
		["deny", "check", "advisories"],
	]);
});

const advisoryDiagnostic = ({
	code = "vulnerability",
	severity = "error",
	advisoryId = "RUSTSEC-2026-0752",
	crateName = "zbus",
	crateVersion = "6.11.1",
	message = "A deadlock can stop a D-Bus service from answering calls",
	notes = advisoryId === null ? [] : [`ID: ${advisoryId}`, "Solution: Upgrade"],
}: {
	code?: string;
	severity?: string;
	advisoryId?: string | null;
	crateName?: string;
	crateVersion?: string;
	message?: string;
	notes?: string[];
}): string =>
	JSON.stringify({
		type: "diagnostic",
		fields: {
			advisory:
				advisoryId === null
					? null
					: { id: advisoryId, package: crateName, title: message },
			code,
			graphs: [{ Krate: { name: crateName, version: crateVersion } }],
			message,
			notes,
			severity,
		},
	});

const advisorySummary = (errors: number, warnings = 0): string =>
	JSON.stringify({
		type: "summary",
		fields: {
			advisories: { errors, helps: 0, notes: 0, warnings },
		},
	});

test("runs unfiltered cargo deny check advisories when no base ref exists", () => {
	const result = runInTempRepo({
		baseRef: null,
		stub: { head: { exitCode: 0 } },
	});
	expect(result.code).toBe(0);
	expect(result.calls.map((c) => c.args)).toEqual([
		["deny", "check", "advisories"],
	]);
});

test("falls back to merge-base with origin/main when ADVISORIES_BASE is unset", () => {
	const result = runInTempRepo({
		baseRef: null,
		setupOriginMain: true,
		headFiles: {
			"mise.toml": BASE_MISE_TOML.replace("Old description", "New description"),
		},
	});
	expect(result.code).toBe(0);
	expect(result.calls).toEqual([]);
	expect(result.stdout).toContain("skipping advisories");
});

test("treats nested TOML Date and empty table in cargo-deny pin as changed", () => {
	const result = runInTempRepo({
		baseFiles: {
			"mise.toml":
				'[tools]\ncargo-deny = { version = "0.22.3", d = 2027-01-01 }\n',
		},
		headFiles: {
			"mise.toml": '[tools]\ncargo-deny = { version = "0.22.3", d = {} }\n',
		},
		stub: { head: { exitCode: 0 } },
	});
	expect(result.code).toBe(0);
	expect(result.calls.map((c) => c.args)).toEqual([
		["deny", "check", "advisories"],
	]);
});

test("fails closed when extracting the base archive fails", () => {
	const validHead = `${advisoryDiagnostic({})}\n${advisorySummary(1)}\n`;
	const result = runInTempRepo({
		headFiles: { "Cargo.lock": "# lock v2\n" },
		failTar: true,
		stub: { head: { exitCode: 1, stderr: validHead } },
	});
	expect(result.code).toBe(1);
	expect(result.calls).toHaveLength(1);
	expect(result.stderr).toContain("tar extract failed");
});

test("Cargo.lock-only change exits 0 on clean head without exporting base", () => {
	const result = runInTempRepo({
		headFiles: { "Cargo.lock": "# lock v2\n" },
		stub: {
			head: { exitCode: 0, stderr: `${advisorySummary(0)}\n` },
		},
	});
	expect(result.code).toBe(0);
	expect(result.calls).toHaveLength(1);
	expect(result.calls[0]?.args).toEqual([
		"deny",
		"--format",
		"json",
		"check",
		"advisories",
	]);
});

test("Cargo.lock-only change passes with warning when every head error matches base", () => {
	const diag = advisoryDiagnostic({});
	const warningDiag = advisoryDiagnostic({
		code: "unmaintained",
		severity: "warning",
		advisoryId: "RUSTSEC-2025-0001",
		crateName: "old-crate",
		crateVersion: "0.1.0",
	});
	const nullIdDiag = advisoryDiagnostic({
		code: "yanked",
		advisoryId: null,
		crateName: "gone-crate",
		crateVersion: "0.2.0",
		message: "crate has been yanked",
	});
	const stderr = `${diag}\n${nullIdDiag}\n${warningDiag}\n${advisorySummary(2, 1)}\n`;
	const result = runInTempRepo({
		headFiles: {
			"Cargo.lock": "# lock v2\n",
			"mise.toml": BASE_MISE_TOML.replace("Old description", "New description"),
		},
		stub: {
			head: { exitCode: 1, stderr },
			base: {
				exitCode: 1,
				stderr: `${diag}\n${nullIdDiag}\n${advisorySummary(2)}\n`,
			},
		},
	});
	expect(result.code).toBe(0);
	expect(result.stderr).toContain("RUSTSEC-2026-0752");
	expect(result.stderr).toContain("yanked");
	expect(result.calls).toHaveLength(3);
	expect(result.calls[0]?.args).toEqual([
		"deny",
		"--format",
		"json",
		"check",
		"advisories",
	]);
	const fetchCall = result.calls[1];
	const baseCall = result.calls[2];
	expect(fetchCall?.cwd).toBe(result.realRoot);
	expect(baseCall?.cwd).toBe(result.realRoot);
	const manifestIndex = baseCall?.args.indexOf("--manifest-path") ?? -1;
	const configIndex = baseCall?.args.indexOf("--config") ?? -1;
	const manifestPath = baseCall?.args[manifestIndex + 1] ?? "";
	const configPath = baseCall?.args[configIndex + 1] ?? "";
	expect(manifestPath.endsWith("/Cargo.toml")).toBe(true);
	expect(configPath.endsWith("/deny.toml")).toBe(true);
	expect(fetchCall?.args).toEqual([
		"fetch",
		"--locked",
		"--manifest-path",
		manifestPath,
	]);
	expect(baseCall?.args).toEqual([
		"deny",
		"--manifest-path",
		manifestPath,
		"--config",
		configPath,
		"--offline",
		"--format",
		"json",
		"check",
		"advisories",
	]);
	expect(existsSync(manifestPath)).toBe(false);
});

test("fails closed when cargo fetch for base fails", () => {
	const validHead = `${advisoryDiagnostic({})}\n${advisorySummary(1)}\n`;
	const result = runInTempRepo({
		headFiles: { "Cargo.lock": "# lock v2\n" },
		stub: {
			head: { exitCode: 1, stderr: validHead },
			fetch: { exitCode: 101, stderr: "failed to download crate foo 1.0.0\n" },
			base: { exitCode: 1, stderr: validHead },
		},
	});
	expect(result.code).toBe(1);
	expect(result.calls).toHaveLength(2);
	expect(result.calls[1]?.cwd).toBe(result.realRoot);
	const manifestPath = result.calls[1]?.args[3] ?? "";
	expect(manifestPath.endsWith("/Cargo.toml")).toBe(true);
	expect(result.calls[1]?.args).toEqual([
		"fetch",
		"--locked",
		"--manifest-path",
		manifestPath,
	]);
	expect(result.stderr).toContain("check-advisories: HEAD^1:");
	expect(result.stderr).toContain("cargo fetch --locked failed");
	expect(result.stderr).toContain("failed to download crate foo 1.0.0");
	expect(existsSync(manifestPath)).toBe(false);
});

test("Cargo.lock-only change fails when head adds a new advisory ID", () => {
	const baseDiag = advisoryDiagnostic({});
	const newDiag = advisoryDiagnostic({
		advisoryId: "RUSTSEC-2026-9999",
		crateName: "other",
		crateVersion: "1.2.3",
		message: "brand new issue",
	});
	const result = runInTempRepo({
		headFiles: { "Cargo.lock": "# lock v2\n" },
		stub: {
			head: {
				exitCode: 1,
				stderr: `${baseDiag}\n${newDiag}\n${advisorySummary(2)}\n`,
			},
			base: {
				exitCode: 1,
				stderr: `${baseDiag}\n${advisorySummary(1)}\n`,
			},
		},
	});
	expect(result.code).toBe(1);
	expect(result.stderr).toContain("RUSTSEC-2026-9999");
	expect(result.stderr).toContain("other 1.2.3");
	expect(result.stderr).toContain("brand new issue");
	expect(result.stderr).not.toContain("RUSTSEC-2026-0752");
});

test("Cargo.lock-only change fails when base exits 0 cleanly and head reports an advisory", () => {
	const headDiag = advisoryDiagnostic({ advisoryId: "RUSTSEC-2026-9999" });
	const result = runInTempRepo({
		headFiles: { "Cargo.lock": "# lock v2\n" },
		stub: {
			head: { exitCode: 1, stderr: `${headDiag}\n${advisorySummary(1)}\n` },
			base: { exitCode: 0, stderr: `${advisorySummary(0)}\n` },
		},
	});
	expect(result.code).toBe(1);
	expect(result.stderr).toContain("RUSTSEC-2026-9999");
});

test.each([
	[
		"vulnerable crate version changed",
		advisoryDiagnostic({ crateVersion: "6.11.2" }),
		advisoryDiagnostic({ crateVersion: "6.11.1" }),
	],
	[
		"diagnostic code changed",
		advisoryDiagnostic({ code: "unsound" }),
		advisoryDiagnostic({ code: "vulnerability" }),
	],
])("Cargo.lock-only change fails when %s", (_, headDiag, baseDiag) => {
	const result = runInTempRepo({
		headFiles: { "Cargo.lock": "# lock v2\n" },
		stub: {
			head: { exitCode: 1, stderr: `${headDiag}\n${advisorySummary(1)}\n` },
			base: { exitCode: 1, stderr: `${baseDiag}\n${advisorySummary(1)}\n` },
		},
	});
	expect(result.code).toBe(1);
	expect(result.stderr).toContain("RUSTSEC-2026-0752");
});

test.each([
	["empty stderr", ""],
	[
		"error log line only",
		`${JSON.stringify({ type: "log", fields: { level: "ERROR", message: "failed to parse config" } })}\n`,
	],
	["non-JSON output", "error: network unreachable\n"],
	[
		"summary count mismatch",
		`${advisoryDiagnostic({})}\n${advisorySummary(2)}\n`,
	],
	[
		"missing graphs[0].Krate",
		`${JSON.stringify({ type: "diagnostic", fields: { severity: "error", code: "vulnerability", advisory: { id: "RUSTSEC-2026-0752" }, graphs: [] } })}\n${advisorySummary(1)}\n`,
	],
])("fails closed on non-zero %s on HEAD and base", (_, badStderr) => {
	const headResult = runInTempRepo({
		headFiles: { "Cargo.lock": "# lock v2\n" },
		stub: {
			head: { exitCode: 1, stderr: badStderr },
		},
	});
	expect(headResult.code).toBe(1);
	expect(headResult.calls).toHaveLength(1);
	expect(headResult.stderr).toContain("check-advisories: HEAD:");

	const validHead = `${advisoryDiagnostic({})}\n${advisorySummary(1)}\n`;
	const baseResult = runInTempRepo({
		headFiles: { "Cargo.lock": "# lock v2\n" },
		stub: {
			head: { exitCode: 1, stderr: validHead },
			base: { exitCode: 1, stderr: badStderr },
		},
	});
	expect(baseResult.code).toBe(1);
	expect(baseResult.calls).toHaveLength(3);
	expect(baseResult.stderr).toContain("check-advisories: HEAD^1:");
});

test.each([
	[
		"ERROR log alongside valid diagnostics",
		`${JSON.stringify({ type: "log", fields: { level: "ERROR", message: "db fetch failed" } })}\n${advisoryDiagnostic({})}\n${advisorySummary(1)}\n`,
	],
	["missing summary", `${advisoryDiagnostic({})}\n`],
	[
		"duplicate summary",
		`${advisoryDiagnostic({})}\n${advisorySummary(1)}\n${advisorySummary(1)}\n`,
	],
	["zero error diagnostics with errors: 0", `${advisorySummary(0)}\n`],
	[
		"non-object advisory",
		`${JSON.stringify({ type: "diagnostic", fields: { severity: "error", code: "vulnerability", advisory: "bad", graphs: [{ Krate: { name: "zbus", version: "6.11.1" } }] } })}\n${advisorySummary(1)}\n`,
	],
	[
		"empty advisory.id",
		`${JSON.stringify({ type: "diagnostic", fields: { severity: "error", code: "vulnerability", advisory: { id: "" }, graphs: [{ Krate: { name: "zbus", version: "6.11.1" } }] } })}\n${advisorySummary(1)}\n`,
	],
	[
		"non-integer summary errors",
		`${advisoryDiagnostic({})}\n${JSON.stringify({ type: "summary", fields: { advisories: { errors: "1" } } })}\n`,
	],
])("parseCargoDenyOutput rejects %s", (_, stderr) => {
	expect(parseCargoDenyOutput(stderr).ok).toBe(false);
});
