#!/usr/bin/env bun
// Runs a command on Linux with a 53-byte TMPDIR (ending in `/`) when TMPDIR is unset or shorter,
// matching macOS's 54-byte remaining sockaddr_un.sun_path budget (Linux 107 - 53 = 54 vs macOS
// 103 - 49 = 54). Leaves TMPDIR unchanged on non-Linux platforms or when it is already >= 53 bytes.
// Usage: bun scripts/with-macos-tmpdir.ts <command> [args...]
import { mkdtempSync, rmSync } from "node:fs";
import { constants as osConstants } from "node:os";

const TARGET_TMPDIR_BYTES = 53;
// "/tmp/" (5) + 41 bytes + mkdtempSync suffix (6) + trailing "/" (1) = 53 bytes.
const DIR_PREFIX = "/tmp/stead-macos-tmpdir-sun-path-budget-check-";
const FORWARDED_SIGNALS = ["SIGINT", "SIGTERM", "SIGHUP"] as const;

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
			process.exitCode = signalExitCode(receivedSignal);
		} else {
			child = Bun.spawn(command, {
				env,
				stdio: ["inherit", "inherit", "inherit"],
			});
			const exitCode = await child.exited;
			if (receivedSignal !== undefined) {
				process.exitCode = signalExitCode(receivedSignal);
			} else if (child.signalCode !== null) {
				process.exitCode = signalExitCode(child.signalCode);
			} else {
				process.exitCode = exitCode;
			}
		}
	} catch (error) {
		console.error(
			`with-macos-tmpdir: ${error instanceof Error ? error.message : error}`,
		);
		process.exitCode = 1;
	} finally {
		for (const { signal, handler } of handlers) {
			process.off(signal, handler);
		}
		if (createdDir !== undefined) {
			rmSync(createdDir, { recursive: true, force: true });
		}
	}
}
