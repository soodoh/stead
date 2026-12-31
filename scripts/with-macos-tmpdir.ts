#!/usr/bin/env bun
// Runs a command on Linux with TMPDIR set to a 53-byte symlink (ending in `/`) pointing to a
// 61-byte directory (ending in `/`) when TMPDIR is unset or shorter. That matches macOS's
// sockaddr_un.sun_path budgets both as set and after symlink resolution (`/var -> /private/var`,
// which adds 8 bytes):
//   - As set:   Linux 107 - 53 = 54 vs macOS 103 - 49 = 54
//   - Resolved: Linux 107 - 61 = 46 vs macOS 103 - 57 = 46
// Leaves TMPDIR unchanged on non-Linux platforms or when it is already >= 53 bytes. Removes both
// the link and its target afterwards.
//
// Also marks the child environment with a unique `STEAD_NEXTEST_RUN_ID` in default mode. On Linux,
// after the command exits (or is stopped by a handled signal), scans `/proc/*/environ` for
// processes that still carry both that marker and `NEXTEST_TEST_NAME`, waits a short grace period,
// prints and SIGKILLs any survivors, and exits non-zero.
//
// With `--symlink`, instead creates a fresh directory and a symlink to it on Linux (matching
// macOS's `/var -> /private/var` indirection), skips the nextest marker and `/proc` survivor scan,
// removes both the link and its target afterwards, and leaves TMPDIR unchanged on non-Linux
// platforms.
// Usage: bun scripts/with-macos-tmpdir.ts [--symlink] [--] <command> [args...]
import { randomUUID } from "node:crypto";
import {
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	symlinkSync,
} from "node:fs";
import { constants as osConstants } from "node:os";
import { join, resolve } from "node:path";

const TARGET_TMPDIR_BYTES = 53;
const TARGET_REAL_TMPDIR_BYTES = 61;
// "/tmp/stead-macos-tmpdir-" (24) + mkdtempSync suffix (6) = 30 bytes.
const CONTAINER_PREFIX = "/tmp/stead-macos-tmpdir-";
// "/tmp/stead-macos-tmpdir-XXXXXX/" (31) + 21 + trailing "/" (1) = 53 bytes.
const LINK_NAME = "sun-path-budget-check";
// "/tmp/stead-macos-tmpdir-XXXXXX/" (31) + 29 + trailing "/" (1) = 61 bytes.
// Matches macOS's `/private` prefix adding 8 bytes (57 - 49 = 61 - 53 = 8).
const TARGET_NAME = "sun-path-budget-check-private";
const SYMLINK_DIR_PREFIX = "stead-symlink-tmpdir-";
const FORWARDED_SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"] as const;
const DEFAULT_ERROR_PREFIX = "with-macos-tmpdir";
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

export interface PreparedTmpdir {
	/** Value for `TMPDIR` (includes a trailing `/` in default mode, omits it in `--symlink` mode). */
	tmpdir: string;
	cleanupDir: string;
}

/**
 * Returns a fresh 53-byte `/tmp/.../` symlink pointing to a 61-byte directory (both counted with
 * a trailing `/`) on Linux when `TMPDIR` is unset or shorter than 53 bytes, or `undefined` to
 * leave `TMPDIR` unchanged.
 */
export const prepareTmpdir = (
	env: Record<string, string | undefined>,
	platform: NodeJS.Platform = process.platform,
): PreparedTmpdir | undefined => {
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
	const cleanupDir = mkdtempSync(CONTAINER_PREFIX);
	try {
		const targetDir = join(cleanupDir, TARGET_NAME);
		mkdirSync(targetDir, { mode: 0o700 });
		const realTarget = realpathSync(targetDir);
		const realByteLength = Buffer.byteLength(`${realTarget}/`, "utf8");
		if (realByteLength !== TARGET_REAL_TMPDIR_BYTES) {
			throw new Error(
				`expected ${TARGET_REAL_TMPDIR_BYTES}-byte resolved TMPDIR, created ${realByteLength}-byte path: ${realTarget}/`,
			);
		}
		const linkPath = join(cleanupDir, LINK_NAME);
		symlinkSync(realTarget, linkPath);
		const tmpdir = `${linkPath}/`;
		const byteLength = Buffer.byteLength(tmpdir, "utf8");
		if (byteLength !== TARGET_TMPDIR_BYTES) {
			throw new Error(
				`expected ${TARGET_TMPDIR_BYTES}-byte TMPDIR, created ${byteLength}-byte path: ${tmpdir}`,
			);
		}
		return { tmpdir, cleanupDir };
	} catch (error) {
		rmSync(cleanupDir, { recursive: true, force: true });
		throw error;
	}
};

/**
 * Returns a fresh directory and a symlink to it on Linux (matching macOS's `/var -> /private/var`
 * indirection), or `undefined` on non-Linux platforms to leave `TMPDIR` unchanged.
 */
export const prepareSymlinkTmpdir = (
	env: Record<string, string | undefined>,
	platform: NodeJS.Platform = process.platform,
): PreparedTmpdir | undefined => {
	if (platform !== "linux") {
		return undefined;
	}
	const base = resolve(
		env.TMPDIR !== undefined && env.TMPDIR.length > 0 ? env.TMPDIR : "/tmp",
	);
	const cleanupDir = mkdtempSync(join(base, SYMLINK_DIR_PREFIX));
	try {
		const targetDir = join(cleanupDir, "target");
		mkdirSync(targetDir, { mode: 0o700 });
		const linkPath = join(cleanupDir, "link");
		symlinkSync(realpathSync(targetDir), linkPath);
		return { tmpdir: linkPath, cleanupDir };
	} catch (error) {
		rmSync(cleanupDir, { recursive: true, force: true });
		throw error;
	}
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

const spawnForwarded = async (
	command: string[],
	options: {
		env: Record<string, string | undefined>;
		errorPrefix: string;
		afterExitShouldFail?: () => Promise<boolean>;
	},
): Promise<number> => {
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
			env: options.env,
			stdio: ["inherit", "inherit", "inherit"],
		});
		const exitCode = await child.exited;
		const failedCleanup = (await options.afterExitShouldFail?.()) ?? false;
		if (receivedSignal !== undefined) {
			return signalExitCode(receivedSignal);
		}
		if (child.signalCode !== null) {
			return signalExitCode(child.signalCode);
		}
		return exitCode === 0 && failedCleanup ? 1 : exitCode;
	} catch (error) {
		console.error(
			`${options.errorPrefix}: ${error instanceof Error ? error.message : error}`,
		);
		return 1;
	} finally {
		for (const { signal, handler } of handlers) {
			process.off(signal, handler);
		}
	}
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
	const errorPrefix = options.errorPrefix ?? DEFAULT_ERROR_PREFIX;
	const marker = randomUUID();
	const env = {
		...(options.env ?? process.env),
		[MARKER_ENV_VAR]: marker,
	};
	return spawnForwarded(command, {
		env,
		errorPrefix,
		afterExitShouldFail: () => cleanupSurvivors(marker, platform),
	});
};

if (import.meta.main) {
	const rawArgs = process.argv.slice(2);
	let symlink = false;
	let commandStart = 0;
	if (rawArgs[commandStart] === "--symlink") {
		symlink = true;
		commandStart++;
	}
	if (rawArgs[commandStart] === "--") {
		commandStart++;
	}
	const command = rawArgs.slice(commandStart);
	if (command.length === 0) {
		console.error(
			"usage: bun scripts/with-macos-tmpdir.ts [--symlink] [--] <command> [args...]",
		);
		process.exit(2);
	}
	const tmpdirSetup = symlink
		? prepareSymlinkTmpdir(process.env)
		: prepareTmpdir(process.env);
	const env =
		tmpdirSetup === undefined
			? process.env
			: { ...process.env, TMPDIR: tmpdirSetup.tmpdir };
	try {
		process.exitCode = symlink
			? await spawnForwarded(command, {
					env,
					errorPrefix: DEFAULT_ERROR_PREFIX,
				})
			: await runWithSurvivorCheck(command, { env });
	} finally {
		if (tmpdirSetup !== undefined) {
			rmSync(tmpdirSetup.cleanupDir, { recursive: true, force: true });
		}
	}
}
