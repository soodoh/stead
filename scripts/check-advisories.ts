#!/usr/bin/env bun
// Runs `cargo deny check advisories` when the dependency graph or its policy changed, ignoring
// advisories that already fail identically on the base commit when only Cargo.lock changed.
//
// The base is $ADVISORIES_BASE when set (for a PR, CI passes the first parent of the merge
// commit it checks out), otherwise the merge base with origin/main. With no base to compare
// against, advisories always run unfiltered.
// Usage: bun scripts/check-advisories.ts [repo-root]
import { mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const isPlainObject = (value: unknown): value is Record<string, unknown> => {
	if (typeof value !== "object" || value === null || Array.isArray(value)) {
		return false;
	}
	const proto: unknown = Object.getPrototypeOf(value);
	return proto === Object.prototype || proto === null;
};

const isValidPin = (value: unknown): boolean =>
	typeof value === "string"
		? value.trim() !== ""
		: isPlainObject(value) && Object.keys(value).length > 0;

const deepEqual = (a: unknown, b: unknown): boolean => {
	if (Object.is(a, b)) return true;
	if (Array.isArray(a) && Array.isArray(b)) {
		return a.length === b.length && a.every((item, i) => deepEqual(item, b[i]));
	}
	if (isPlainObject(a) && isPlainObject(b)) {
		const keysA = Object.keys(a).sort();
		const keysB = Object.keys(b).sort();
		return (
			keysA.length === keysB.length &&
			keysA.every((key, i) => key === keysB[i] && deepEqual(a[key], b[key]))
		);
	}
	return false;
};

const readCargoDenyPin = (toml: string): unknown => {
	try {
		const parsed: unknown = Bun.TOML.parse(toml);
		if (!isPlainObject(parsed)) return undefined;
		const tools = parsed.tools;
		if (!isPlainObject(tools) || !Object.hasOwn(tools, "cargo-deny")) {
			return undefined;
		}
		const pin = tools["cargo-deny"];
		return isValidPin(pin) ? pin : undefined;
	} catch {
		return undefined;
	}
};

const hasCargoDenyPinChanged = (
	baseToml: string | null,
	headToml: string | null,
): boolean => {
	if (baseToml === null || headToml === null) return true;
	const basePin = readCargoDenyPin(baseToml);
	const headPin = readCargoDenyPin(headToml);
	if (basePin === undefined || headPin === undefined) return true;
	return !deepEqual(basePin, headPin);
};

const resolveBase = (root: string): string | undefined => {
	const envBase = process.env.ADVISORIES_BASE;
	if (envBase !== undefined && envBase !== "") return envBase;
	const result = Bun.spawnSync(["git", "merge-base", "HEAD", "origin/main"], {
		cwd: root,
	});
	if (result.exitCode !== 0) return undefined;
	const base = result.stdout.toString().trim();
	return base === "" ? undefined : base;
};

const isFileUnchanged = (root: string, base: string, file: string): boolean =>
	Bun.spawnSync(["git", "diff", "--quiet", base, "--", file], { cwd: root })
		.exitCode === 0;

const readBaseFile = (
	root: string,
	base: string,
	file: string,
): string | null => {
	const result = Bun.spawnSync(["git", "show", `${base}:${file}`], {
		cwd: root,
	});
	return result.exitCode === 0 ? result.stdout.toString() : null;
};

const readHeadFile = (root: string, file: string): string | null => {
	try {
		return readFileSync(join(root, file), "utf8");
	} catch {
		return null;
	}
};

export interface AdvisoryDiagnostic {
	key: string;
	code: string;
	advisoryId: string | null;
	crateName: string;
	crateVersion: string;
	message: string;
	notes: string[];
}

export type ParseResult =
	| { ok: true; diagnostics: AdvisoryDiagnostic[] }
	| { ok: false; reason: string };

const isNonEmptyString = (value: unknown): value is string =>
	typeof value === "string" && value !== "";

type DiagnosticParseResult =
	{ ok: true; diagnostic: AdvisoryDiagnostic } | { ok: false; reason: string };

const parseErrorDiagnostic = (
	fields: Record<string, unknown>,
): DiagnosticParseResult => {
	const code = fields.code;
	if (!isNonEmptyString(code)) {
		return { ok: false, reason: "error diagnostic is missing fields.code" };
	}
	const advisory = fields.advisory;
	let advisoryId: string | null = null;
	if (advisory !== undefined && advisory !== null) {
		if (!isPlainObject(advisory)) {
			return {
				ok: false,
				reason: "error diagnostic has non-object fields.advisory",
			};
		}
		if (advisory.id !== undefined && advisory.id !== null) {
			if (!isNonEmptyString(advisory.id)) {
				return {
					ok: false,
					reason: "error diagnostic has invalid fields.advisory.id",
				};
			}
			advisoryId = advisory.id;
		}
	}
	const graphs = fields.graphs;
	if (!Array.isArray(graphs) || graphs.length === 0) {
		return {
			ok: false,
			reason: "error diagnostic is missing fields.graphs[0]",
		};
	}
	const firstGraph: unknown = graphs[0];
	if (!isPlainObject(firstGraph) || !isPlainObject(firstGraph.Krate)) {
		return {
			ok: false,
			reason: "error diagnostic is missing fields.graphs[0].Krate",
		};
	}
	const crateName = firstGraph.Krate.name;
	const crateVersion = firstGraph.Krate.version;
	if (!isNonEmptyString(crateName) || !isNonEmptyString(crateVersion)) {
		return {
			ok: false,
			reason:
				"error diagnostic is missing fields.graphs[0].Krate.{name,version}",
		};
	}
	const message = typeof fields.message === "string" ? fields.message : "";
	const notes = Array.isArray(fields.notes)
		? fields.notes.filter((note): note is string => typeof note === "string")
		: [];
	return {
		ok: true,
		diagnostic: {
			key: JSON.stringify([code, advisoryId, crateName, crateVersion]),
			code,
			advisoryId,
			crateName,
			crateVersion,
			message,
			notes,
		},
	};
};

export const parseCargoDenyOutput = (stderr: string): ParseResult => {
	const diagnostics: AdvisoryDiagnostic[] = [];
	const summaryCounts: number[] = [];
	for (const line of stderr.split(/\r?\n/)) {
		if (line.trim() === "") continue;
		let record: unknown;
		try {
			record = JSON.parse(line);
		} catch {
			return {
				ok: false,
				reason: "cargo deny emitted non-JSON output on stderr",
			};
		}
		if (!isPlainObject(record)) {
			return { ok: false, reason: "cargo deny emitted a non-object JSON line" };
		}
		if (
			record.type === "log" &&
			isPlainObject(record.fields) &&
			record.fields.level === "ERROR"
		) {
			return {
				ok: false,
				reason: "cargo deny emitted an ERROR log line",
			};
		}
		if (record.type === "summary") {
			const advisories = isPlainObject(record.fields)
				? record.fields.advisories
				: undefined;
			const errors = isPlainObject(advisories) ? advisories.errors : undefined;
			if (
				typeof errors !== "number" ||
				!Number.isInteger(errors) ||
				errors < 0
			) {
				return {
					ok: false,
					reason:
						"cargo deny summary is missing integer fields.advisories.errors",
				};
			}
			summaryCounts.push(errors);
			continue;
		}
		if (record.type !== "diagnostic") continue;
		if (!isPlainObject(record.fields)) {
			return { ok: false, reason: "diagnostic is missing fields" };
		}
		if (record.fields.severity !== "error") continue;
		const parsed = parseErrorDiagnostic(record.fields);
		if (!parsed.ok) {
			return parsed;
		}
		diagnostics.push(parsed.diagnostic);
	}
	if (summaryCounts.length !== 1) {
		return {
			ok: false,
			reason: `expected 1 cargo deny summary line, got ${summaryCounts.length}`,
		};
	}
	const expectedErrors = summaryCounts[0];
	if (diagnostics.length === 0) {
		return { ok: false, reason: "cargo deny failed without error diagnostics" };
	}
	if (diagnostics.length !== expectedErrors) {
		return {
			ok: false,
			reason: `diagnostic count (${diagnostics.length}) does not match summary fields.advisories.errors (${expectedErrors})`,
		};
	}
	return { ok: true, diagnostics };
};

const reportFailure = (
	label: string,
	reason: string,
	stderr: string,
	stdout: string,
): void => {
	console.error(`check-advisories: ${label}: ${reason}`);
	if (stderr !== "") process.stderr.write(stderr);
	if (stdout !== "") process.stderr.write(stdout);
};

const formatDiagnostic = (diag: AdvisoryDiagnostic): string => {
	const id = diag.advisoryId === null ? "" : ` ${diag.advisoryId}`;
	const summary = `  [${diag.code}]${id} (${diag.crateName} ${diag.crateVersion})${diag.message === "" ? "" : `: ${diag.message}`}`;
	const notes = diag.notes.map((note) => `    ${note}`);
	return [summary, ...notes].join("\n");
};

const exportBaseTree = (
	root: string,
	base: string,
	tmpDir: string,
): { ok: true; repoDir: string } | { ok: false; error: string } => {
	const archivePath = join(tmpDir, "base.tar");
	const repoDir = join(tmpDir, "repo");
	mkdirSync(repoDir);
	const archive = Bun.spawnSync(
		["git", "archive", "--format=tar", `--output=${archivePath}`, base],
		{ cwd: root },
	);
	if (archive.exitCode !== 0) {
		return {
			ok: false,
			error: `git archive ${base} failed: ${archive.stderr.toString().trim()}`,
		};
	}
	const extract = Bun.spawnSync(["tar", "-xf", archivePath, "-C", repoDir]);
	if (extract.exitCode !== 0) {
		return {
			ok: false,
			error: `tar extract failed: ${extract.stderr.toString().trim()}`,
		};
	}
	return { ok: true, repoDir };
};

const runCargoDenyJson = (
	root: string,
	label: string,
	extraArgs: string[],
): AdvisoryDiagnostic[] | null => {
	const result = Bun.spawnSync(
		["cargo", "deny", ...extraArgs, "--format", "json", "check", "advisories"],
		{ cwd: root },
	);
	if (result.exitCode === null) {
		reportFailure(label, "failed to spawn cargo deny", "", "");
		return null;
	}
	if (result.exitCode === 0) {
		return [];
	}
	const stderr = result.stderr.toString();
	const stdout = result.stdout.toString();
	const parsed = parseCargoDenyOutput(stderr);
	if (!parsed.ok) {
		reportFailure(label, parsed.reason, stderr, stdout);
		return null;
	}
	return parsed.diagnostics;
};

const runBaseCompared = (root: string, base: string): number => {
	const headDiagnostics = runCargoDenyJson(root, "HEAD", []);
	if (headDiagnostics === null) return 1;
	if (headDiagnostics.length === 0) {
		console.log("No advisories.");
		return 0;
	}

	const tmpDir = mkdtempSync(join(tmpdir(), "check-advisories-"));
	let baseKeys: Set<string>;
	try {
		const exported = exportBaseTree(root, base, tmpDir);
		if (!exported.ok) {
			console.error(`check-advisories: ${exported.error}`);
			return 1;
		}
		const baseManifestPath = join(exported.repoDir, "Cargo.toml");
		const fetchResult = Bun.spawnSync(
			["cargo", "fetch", "--locked", "--manifest-path", baseManifestPath],
			{ cwd: root },
		);
		if (fetchResult.exitCode !== 0) {
			reportFailure(
				base,
				fetchResult.exitCode === null
					? "failed to spawn cargo fetch"
					: "cargo fetch --locked failed",
				fetchResult.stderr.toString(),
				fetchResult.stdout.toString(),
			);
			return 1;
		}
		const baseDiagnostics = runCargoDenyJson(root, base, [
			"--manifest-path",
			baseManifestPath,
			"--config",
			join(exported.repoDir, "deny.toml"),
			"--offline",
		]);
		if (baseDiagnostics === null) return 1;
		baseKeys = new Set(baseDiagnostics.map((d) => d.key));
	} finally {
		rmSync(tmpDir, { recursive: true, force: true });
	}

	const newDiagnostics = headDiagnostics.filter((d) => !baseKeys.has(d.key));
	if (newDiagnostics.length > 0) {
		console.error(
			`check-advisories: ${newDiagnostics.length} new advisory error(s) not failing on ${base}:`,
		);
		for (const diag of newDiagnostics) {
			console.error(formatDiagnostic(diag));
		}
		return 1;
	}
	const ids = [
		...new Set(headDiagnostics.map((d) => d.advisoryId ?? d.code)),
	].sort();
	console.error(
		`warning: ignoring pre-existing advisory error(s) also failing on ${base}: ${ids.join(", ")}`,
	);
	return 0;
};

const runUnfiltered = (root: string): number => {
	const result = Bun.spawnSync(["cargo", "deny", "check", "advisories"], {
		cwd: root,
		stdio: ["inherit", "inherit", "inherit"],
	});
	return result.exitCode ?? 1;
};

const runCheckAdvisories = (root: string): number => {
	const base = resolveBase(root);
	if (base === undefined) {
		return runUnfiltered(root);
	}
	const lockUnchanged = isFileUnchanged(root, base, "Cargo.lock");
	const denyUnchanged = isFileUnchanged(root, base, "deny.toml");
	const pinChanged = hasCargoDenyPinChanged(
		readBaseFile(root, base, "mise.toml"),
		readHeadFile(root, "mise.toml"),
	);
	if (!denyUnchanged || pinChanged) {
		return runUnfiltered(root);
	}
	if (lockUnchanged) {
		console.log(
			"Cargo.lock, deny.toml and the cargo-deny pin in mise.toml are unchanged; skipping advisories.",
		);
		return 0;
	}
	return runBaseCompared(root, base);
};

if (import.meta.main) {
	const root = resolve(process.argv[2] ?? join(import.meta.dir, ".."));
	process.exit(runCheckAdvisories(root));
}
