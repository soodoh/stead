#!/usr/bin/env bun
// Runs `cargo nextest run --locked` after building only the companion binaries that the selected
// crates' tests launch (never `xtask`).
// Usage: bun scripts/test.ts [--dry-run] [nextest-args...] (or `mise run test -- ...`)
import { runWithSurvivorCheck } from "./with-macos-tmpdir.ts";

const DAEMON_COMPANIONS = ["stead-daemon", "stead-fake-harness"];
const ALL_COMPANIONS = ["stead-cli", ...DAEMON_COMPANIONS];
// Nextest's non-help boolean short flags are `-v` and `-r`, so `-vp`, `-rp`, `-vrp`, etc. also
// take a package spec like `-p`.
const SHORT_PACKAGE_FLAG = /^-[vr]*p(.*)$/;
const PLAIN_PACKAGE_SPEC = /^([A-Za-z0-9_-]+)(?:[@:][A-Za-z0-9.+_-]+)?$/;

export interface TestPlan {
	dryRun: boolean;
	commands: string[][];
}

export const planTest = (args: string[]): TestPlan => {
	const packages: string[] = [];
	const nextestArgs: string[] = [];
	let workspace = false;
	let dryRun = false;
	let passthrough = false;
	const recordPackage = (spec: string): void => {
		const match = PLAIN_PACKAGE_SPEC.exec(spec);
		if (match?.[1] === undefined) {
			// Globs, URL/path pkgids, empty specs, and other forms fall back to all companions.
			workspace = true;
			return;
		}
		packages.push(match[1]);
	};
	for (let i = 0; i < args.length; i++) {
		const arg = args[i] ?? "";
		if (passthrough) {
			nextestArgs.push(arg);
			continue;
		}
		if (arg === "--") {
			passthrough = true;
			nextestArgs.push(arg);
			continue;
		}
		if (arg === "--dry-run") {
			dryRun = true;
			continue;
		}
		nextestArgs.push(arg);
		const short = SHORT_PACKAGE_FLAG.exec(arg);
		if (arg === "--workspace" || arg === "--all") {
			workspace = true;
		} else if (arg === "--package" || short?.[1] === "") {
			const pkg = args[i + 1];
			if (pkg !== undefined && pkg !== "--") {
				recordPackage(pkg);
				nextestArgs.push(pkg);
				i++;
			} else {
				workspace = true;
			}
		} else if (arg.startsWith("--package=")) {
			recordPackage(arg.slice("--package=".length));
		} else if (short !== null) {
			const rest = short[1] ?? "";
			recordPackage(rest.startsWith("=") ? rest.slice(1) : rest);
		}
	}
	const companions =
		workspace || packages.length === 0 || packages.includes("stead-cli")
			? ALL_COMPANIONS
			: packages.includes("stead-daemon")
				? DAEMON_COMPANIONS
				: [];
	const commands: string[][] = [];
	if (companions.length > 0) {
		commands.push([
			"cargo",
			"build",
			...companions.flatMap((pkg) => ["-p", pkg]),
			"--bins",
			"--locked",
		]);
	}
	commands.push(["cargo", "nextest", "run", "--locked", ...nextestArgs]);
	return { dryRun, commands };
};

const quoteArg = (arg: string): string =>
	/^[A-Za-z0-9_./:=+-]+$/.test(arg) ? arg : `'${arg.replaceAll("'", "'\\''")}'`;

if (import.meta.main) {
	const { dryRun, commands } = planTest(process.argv.slice(2));
	if (dryRun) {
		for (const command of commands) {
			console.log(command.map(quoteArg).join(" "));
		}
	} else {
		for (const command of commands) {
			let exitCode: number;
			if (command[0] === "cargo" && command[1] === "nextest") {
				exitCode = await runWithSurvivorCheck(command, {
					errorPrefix: "test",
				});
			} else {
				const result = Bun.spawnSync(command, {
					stdio: ["inherit", "inherit", "inherit"],
				});
				exitCode = result.success ? 0 : (result.exitCode ?? 1);
			}
			if (exitCode !== 0) {
				process.exit(exitCode);
			}
		}
	}
}
