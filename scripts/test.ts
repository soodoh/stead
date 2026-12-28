#!/usr/bin/env bun
// Runs `cargo nextest run --locked` after building only the companion binaries that the selected
// crates' tests launch (never `xtask`).
// Usage: bun scripts/test.ts [--dry-run] [nextest-args...] (or `mise run test -- ...`)

const ALL_COMPANIONS = ["stead-cli", "stead-daemon", "stead-fake-harness"];
const DAEMON_COMPANIONS = ["stead-daemon", "stead-fake-harness"];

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
		if (arg === "--workspace" || arg === "--all") {
			workspace = true;
		} else if (arg === "-p" || arg === "--package") {
			const pkg = args[i + 1];
			if (pkg !== undefined && pkg !== "--") {
				packages.push(pkg);
				nextestArgs.push(pkg);
				i++;
			}
		} else if (arg.startsWith("-p=")) {
			packages.push(arg.slice(3));
		} else if (arg.startsWith("--package=")) {
			packages.push(arg.slice(10));
		} else if (arg.startsWith("-p") && arg.length > 2) {
			packages.push(arg.slice(2));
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
			const result = Bun.spawnSync(command, {
				stdio: ["inherit", "inherit", "inherit"],
			});
			if (!result.success) {
				process.exit(result.exitCode ?? 1);
			}
		}
	}
}
