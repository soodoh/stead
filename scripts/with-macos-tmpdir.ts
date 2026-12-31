#!/usr/bin/env bun
// Runs a command on Linux with a 53-byte TMPDIR (ending in `/`) when TMPDIR is unset or shorter,
// matching macOS's 54-byte remaining sockaddr_un.sun_path budget (Linux 107 - 53 = 54 vs macOS
// 103 - 49 = 54). Leaves TMPDIR unchanged on non-Linux platforms or when it is already >= 53 bytes.
//
// Also marks the child environment with a unique `STEAD_NEXTEST_RUN_ID`. On Linux, after the
// command exits (or is stopped by a handled signal), scans `/proc/*/environ` for processes that
// still carry both that marker and `NEXTEST_TEST_NAME`, waits a short grace period, prints and
// SIGKILLs any survivors, and exits non-zero.
// Usage: bun scripts/with-macos-tmpdir.ts <command> [args...]
import { randomUUID } from "node:crypto";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { constants as osConstants } from "node:os";

const TARGET_TMPDIR_BYTES = 53;
// "/tmp/" (5) + 41 bytes + mkdtempSync suffix (6) + trailing "/" (1) = 53 bytes.
const DIR_PREFIX = "/tmp/stead-macos-tmpdir-sun-path-budget-check-";
const FORWARDED_SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"] as const;
export const MARKER_ENV_VAR = "STEAD_NEXTEST_RUN_ID";
const GRACE_PERIOD_MS = 500;
const GRACE_POLL_MS = 25;
const KILL_WAIT_MS = 2_000;
const KILL_POLL_MS = 10;

interface Survivor {
	pid: number;
	binaryId: string;
	testName: string;
	command: string;
}

export interface RunOptions {
	env?: Record<string, string | undefined>;
	platform?: NodeJS.Platform;
	errorPrefix?: string;
}

/**
 * Returns a fresh 53-byte `/tmp/.../` directory on Linux when `TMPDIR` is unset
 * or shorter than 53 bytes, or `undefined` to leave `TMPDIR` unchanged.
 */
export const prepareTmpdir = (
	env: Record<string, string | undefined>,
	platform: NodeJS.Platform = process.platform,
): string | undefined => {
	if (platform !== "linux") {
		return undefined;
	}
	const current = env.TMPDIR;
	if (
		current !== undefined &&
		Buffer.byteLength(current, "utf8") >= TARGET_TMPDIR_BYTES
	) {
		return undefined;
	}
	const createdDir = `${mkdtempSync(DIR_PREFIX)}/`;
	const byteLength = Buffer.byteLength(createdDir, "utf8");
	if (byteLength !== TARGET_TMPDIR_BYTES) {
		rmSync(createdDir, { recursive: true, force: true });
		throw new Error(
			`expected ${TARGET_TMPDIR_BYTES}-byte TMPDIR, created ${byteLength}-byte path: ${createdDir}`,
		);
	}
	return createdDir;
};

const signalExitCode = (signal: NodeJS.Signals | number): number => {
	const code =
		typeof signal === "number" ? signal : osConstants.signals[signal];
	return typeof code === "number" ? 128 + code : 1;
};

const parseEnviron = (raw: string): Map<string, string> => {
	const vars = new Map<string, string>();
	for (const entry of raw.split("\0")) {
		const eq = entry.indexOf("=");
		if (eq > 0) {
			vars.set(entry.slice(0, eq), entry.slice(eq + 1));
		}
	}
	return vars;
};

const readCommand = (pid: number): string => {
	for (const file of ["cmdline", "comm"]) {
		try {
			const text = readFileSync(`/proc/${pid}/${file}`, "utf8")
				.replaceAll("\0", " ")
				.trim();
			if (text.length > 0) return text;
		} catch {
			// Process exited or is unreadable.
		}
	}
	return "unknown";
};

const findSurvivors = (
	marker: string,
	platform: NodeJS.Platform,
): Survivor[] => {
	if (platform !== "linux") return [];
	let entries: string[];
	try {
		entries = readdirSync("/proc");
	} catch {
		return [];
	}
	const survivors: Survivor[] = [];
	for (const entry of entries) {
		if (!/^\d+$/.test(entry)) continue;
		const pid = Number(entry);
		if (pid === process.pid) continue;
		let raw: string;
		try {
			raw = readFileSync(`/proc/${pid}/environ`, "utf8");
		} catch {
			// Unreadable for other users' processes, or process exited.
			continue;
		}
		if (raw.length === 0) continue;
		const vars = parseEnviron(raw);
		if (vars.get(MARKER_ENV_VAR) !== marker) continue;
		const testName = vars.get("NEXTEST_TEST_NAME");
		if (testName === undefined || testName.length === 0) continue;
		const binaryId = vars.get("NEXTEST_BINARY_ID") || "unknown";
		survivors.push({ pid, binaryId, testName, command: readCommand(pid) });
	}
	return survivors;
};

const killProcess = (pid: number): string => {
	try {
		process.kill(pid, "SIGKILL");
		return "sent";
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code === "ESRCH") {
			return "already exited";
		}
		return `failed: ${error instanceof Error ? error.message : error}`;
	}
};

const cleanupSurvivors = async (
	marker: string,
	platform: NodeJS.Platform,
): Promise<boolean> => {
	if (platform !== "linux") return false;
	let survivors = findSurvivors(marker, platform);
	if (survivors.length === 0) return false;
	const deadline = performance.now() + GRACE_PERIOD_MS;
	while (survivors.length > 0 && performance.now() < deadline) {
		const remaining = deadline - performance.now();
		await Bun.sleep(Math.min(GRACE_POLL_MS, Math.max(0, remaining)));
		survivors = findSurvivors(marker, platform);
	}
	if (survivors.length === 0) return false;

	const reported = new Set<number>();
	let foundAny = false;
	const killDeadline = performance.now() + KILL_WAIT_MS;
	while (survivors.length > 0) {
		for (const survivor of survivors) {
			if (reported.has(survivor.pid)) continue;
			reported.add(survivor.pid);
			const killResult = killProcess(survivor.pid);
			if (!foundAny) {
				console.error(
					`test processes outlived the run (${MARKER_ENV_VAR}=${marker}):`,
				);
				foundAny = true;
			}
			console.error(
				`  pid ${survivor.pid}: binary=${survivor.binaryId} test=${survivor.testName} command=${JSON.stringify(survivor.command)}; SIGKILL ${killResult}`,
			);
		}
		const remaining = killDeadline - performance.now();
		if (remaining <= 0) {
			console.error(
				`test processes still present after ${KILL_WAIT_MS} ms (${MARKER_ENV_VAR}=${marker}): ${survivors.map((s) => s.pid).join(", ")}`,
			);
			break;
		}
		// Keep polling until every signaled survivor exits and catch children forked before SIGKILL.
		await Bun.sleep(Math.min(KILL_POLL_MS, remaining));
		survivors = findSurvivors(marker, platform);
	}
	return foundAny;
};

/**
 * Spawns `command` with a unique `STEAD_NEXTEST_RUN_ID` marker, forwards SIGINT/SIGTERM/SIGHUP,
 * and on Linux cleans up and fails on any process carrying both that marker and
 * `NEXTEST_TEST_NAME` that outlives the command and a short grace period.
 */
export const runWithSurvivorCheck = async (
	command: string[],
	options: RunOptions = {},
): Promise<number> => {
	const platform = options.platform ?? process.platform;
	const errorPrefix = options.errorPrefix ?? "with-macos-tmpdir";
	const marker = randomUUID();
	const env = {
		...(options.env ?? process.env),
		[MARKER_ENV_VAR]: marker,
	};
	let receivedSignal: NodeJS.Signals | undefined;
	let child: Bun.Subprocess | undefined;
	const handlers = FORWARDED_SIGNALS.map((signal) => {
		const handler = () => {
			receivedSignal = signal;
			try {
				child?.kill(signal);
			} catch {
				// Child already exited.
			}
		};
		process.on(signal, handler);
		return { signal, handler };
	});
	try {
		if (receivedSignal !== undefined) {
			return signalExitCode(receivedSignal);
		}
		child = Bun.spawn(command, {
			env,
			stdio: ["inherit", "inherit", "inherit"],
		});
		const exitCode = await child.exited;
		const hadSurvivors = await cleanupSurvivors(marker, platform);
		if (receivedSignal !== undefined) {
			return signalExitCode(receivedSignal);
		}
		if (child.signalCode !== null) {
			return signalExitCode(child.signalCode);
		}
		return exitCode === 0 && hadSurvivors ? 1 : exitCode;
	} catch (error) {
		console.error(
			`${errorPrefix}: ${error instanceof Error ? error.message : error}`,
		);
		return 1;
	} finally {
		for (const { signal, handler } of handlers) {
			process.off(signal, handler);
		}
	}
};

if (import.meta.main) {
	const rawArgs = process.argv.slice(2);
	const command = rawArgs[0] === "--" ? rawArgs.slice(1) : rawArgs;
	if (command.length === 0) {
		console.error(
			"usage: bun scripts/with-macos-tmpdir.ts <command> [args...]",
		);
		process.exit(2);
	}
	const createdDir = prepareTmpdir(process.env);
	const env =
		createdDir === undefined
			? process.env
			: { ...process.env, TMPDIR: createdDir };
	try {
		process.exitCode = await runWithSurvivorCheck(command, { env });
	} finally {
		if (createdDir !== undefined) {
			rmSync(createdDir, { recursive: true, force: true });
		}
	}
}
