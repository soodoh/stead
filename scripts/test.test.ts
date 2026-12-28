import { expect, test } from "bun:test";
import { join } from "node:path";
import { planTest } from "./test.ts";

test("no package flags builds all companion binaries except xtask", () => {
	expect(planTest([])).toEqual({
		dryRun: false,
		commands: [
			[
				"cargo",
				"build",
				"-p",
				"stead-cli",
				"-p",
				"stead-daemon",
				"-p",
				"stead-fake-harness",
				"--bins",
				"--locked",
			],
			["cargo", "nextest", "run", "--locked"],
		],
	});
});

test("selecting only a crate outside stead-cli and stead-daemon skips companion builds", () => {
	expect(planTest(["-p", "stead-harness"])).toEqual({
		dryRun: false,
		commands: [["cargo", "nextest", "run", "--locked", "-p", "stead-harness"]],
	});
});

test("selecting stead-daemon builds only stead-daemon and stead-fake-harness bins", () => {
	expect(planTest(["-p", "stead-daemon", "--test", "version"])).toEqual({
		dryRun: false,
		commands: [
			[
				"cargo",
				"build",
				"-p",
				"stead-daemon",
				"-p",
				"stead-fake-harness",
				"--bins",
				"--locked",
			],
			[
				"cargo",
				"nextest",
				"run",
				"--locked",
				"-p",
				"stead-daemon",
				"--test",
				"version",
			],
		],
	});
});

test("selecting stead-cli builds all companion binaries except xtask", () => {
	expect(planTest(["-p", "stead-cli"])).toEqual({
		dryRun: false,
		commands: [
			[
				"cargo",
				"build",
				"-p",
				"stead-cli",
				"-p",
				"stead-daemon",
				"-p",
				"stead-fake-harness",
				"--bins",
				"--locked",
			],
			["cargo", "nextest", "run", "--locked", "-p", "stead-cli"],
		],
	});
});

const allBuild = [
	"cargo",
	"build",
	"-p",
	"stead-cli",
	"-p",
	"stead-daemon",
	"-p",
	"stead-fake-harness",
	"--bins",
	"--locked",
];
const daemonBuild = [
	"cargo",
	"build",
	"-p",
	"stead-daemon",
	"-p",
	"stead-fake-harness",
	"--bins",
	"--locked",
];

test.each([
	["--package stead-daemon", ["--package", "stead-daemon"], [daemonBuild]],
	["-p=stead-daemon", ["-p=stead-daemon"], [daemonBuild]],
	["--package=stead-daemon", ["--package=stead-daemon"], [daemonBuild]],
	["-pstead-daemon", ["-pstead-daemon"], [daemonBuild]],
	["--package stead-cli", ["--package", "stead-cli"], [allBuild]],
	["-p=stead-harness", ["-p=stead-harness"], []],
	["--package=stead-protocol", ["--package=stead-protocol"], []],
	[
		"multiple -p with stead-harness and stead-daemon",
		["-p", "stead-harness", "-p", "stead-daemon"],
		[daemonBuild],
	],
	[
		"multiple -p with stead-daemon and stead-cli",
		["-p", "stead-daemon", "-p", "stead-cli"],
		[allBuild],
	],
	[
		"multiple -p outside stead-cli and stead-daemon",
		["-p", "stead-harness", "--package=stead-protocol"],
		[],
	],
	["-p stead-harness with -P profile", ["-p", "stead-harness", "-P", "ci"], []],
	[
		"-p stead-harness with --workspace",
		["-p", "stead-harness", "--workspace"],
		[allBuild],
	],
	["-p stead-daemon with --all", ["-p", "stead-daemon", "--all"], [allBuild]],
])("parses %s", (_, args, builds) => {
	expect(planTest(args)).toEqual({
		dryRun: false,
		commands: [...builds, ["cargo", "nextest", "run", "--locked", ...args]],
	});
});

test("stops scanning package flags and --dry-run at --", () => {
	const args = [
		"-p",
		"stead-harness",
		"--",
		"-p",
		"stead-cli",
		"--workspace",
		"--all",
		"--dry-run",
	];
	expect(planTest(args)).toEqual({
		dryRun: false,
		commands: [["cargo", "nextest", "run", "--locked", ...args]],
	});
});

test("strips --dry-run before -- and preserves pass-through args", () => {
	expect(
		planTest(["--dry-run", "-p", "stead-daemon", "--", "--nocapture"]),
	).toEqual({
		dryRun: true,
		commands: [
			daemonBuild,
			[
				"cargo",
				"nextest",
				"run",
				"--locked",
				"-p",
				"stead-daemon",
				"--",
				"--nocapture",
			],
		],
	});
});

test("dangling -p before -- does not consume -- and falls back to all companions", () => {
	const args = ["-p", "--", "--nocapture"];
	expect(planTest(args)).toEqual({
		dryRun: false,
		commands: [allBuild, ["cargo", "nextest", "run", "--locked", ...args]],
	});
});

test("filterset without -p builds all companions", () => {
	const args = ["-E", "package(stead-cli)"];
	expect(planTest(args)).toEqual({
		dryRun: false,
		commands: [allBuild, ["cargo", "nextest", "run", "--locked", ...args]],
	});
});

test("CLI --dry-run prints the planned commands without running cargo", () => {
	const script = join(import.meta.dir, "test.ts");
	const run = (args: string[]) => {
		const result = Bun.spawnSync([
			process.execPath,
			script,
			"--dry-run",
			...args,
		]);
		expect(result.exitCode).toBe(0);
		return result.stdout.toString().trim().split("\n");
	};
	expect(run(["-p", "stead-harness"])).toEqual([
		"cargo nextest run --locked -p stead-harness",
	]);
	expect(run(["-p", "stead-daemon"])).toEqual([
		"cargo build -p stead-daemon -p stead-fake-harness --bins --locked",
		"cargo nextest run --locked -p stead-daemon",
	]);
	expect(run(["-p", "stead-cli"])).toEqual([
		"cargo build -p stead-cli -p stead-daemon -p stead-fake-harness --bins --locked",
		"cargo nextest run --locked -p stead-cli",
	]);
	expect(run([])).toEqual([
		"cargo build -p stead-cli -p stead-daemon -p stead-fake-harness --bins --locked",
		"cargo nextest run --locked",
	]);
});
