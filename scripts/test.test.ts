import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { planTest } from "./test.ts";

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

test("no package flags builds all companion binaries except xtask", () => {
	expect(planTest([])).toEqual({
		dryRun: false,
		commands: [allBuild, ["cargo", "nextest", "run", "--locked"]],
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
			daemonBuild,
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
			allBuild,
			["cargo", "nextest", "run", "--locked", "-p", "stead-cli"],
		],
	});
});

test.each([
	["--package stead-daemon", ["--package", "stead-daemon"], [daemonBuild]],
	["-p=stead-daemon", ["-p=stead-daemon"], [daemonBuild]],
	["--package=stead-daemon", ["--package=stead-daemon"], [daemonBuild]],
	["-pstead-daemon", ["-pstead-daemon"], [daemonBuild]],
	["--package stead-cli", ["--package", "stead-cli"], [allBuild]],
	["-p stead-cli@0.0.0", ["-p", "stead-cli@0.0.0"], [allBuild]],
	["-p stead-daemon@0.0.0", ["-p", "stead-daemon@0.0.0"], [daemonBuild]],
	["-p stead-cli:0.0.0", ["-p", "stead-cli:0.0.0"], [allBuild]],
	["-p stead-daemon:0.0.0", ["-p", "stead-daemon:0.0.0"], [daemonBuild]],
	["-p stead-harness:0.0.0", ["-p", "stead-harness:0.0.0"], []],
	[
		"-p stead-daemon@0.0.0-alpha.1+build.2",
		["-p", "stead-daemon@0.0.0-alpha.1+build.2"],
		[daemonBuild],
	],
	[
		"--package=stead-daemon:0.0.0",
		["--package=stead-daemon:0.0.0"],
		[daemonBuild],
	],
	["glob stead-*", ["-p", "stead-*"], [allBuild]],
	["glob stead-c?i", ["-p", "stead-c?i"], [allBuild]],
	["glob stead-[cd]*", ["-p", "stead-[cd]*"], [allBuild]],
	["file URL pkgid", ["-p", "file:///repo/crates/stead-cli"], [allBuild]],
	[
		"file URL pkgid with version fragment",
		["-p", "file:///repo/crates/stead-cli#0.0.0"],
		[allBuild],
	],
	[
		"path+file pkgid with version fragment",
		["-p", "path+file:///repo/crates/stead-cli#0.0.0"],
		[allBuild],
	],
	[
		"path+file pkgid with name@version fragment",
		["-p", "path+file:///repo/crates/stead-cli#stead-cli@0.0.0"],
		[allBuild],
	],
	["incomplete pkgid stead-harness:", ["-p", "stead-harness:"], [allBuild]],
	["incomplete pkgid stead-harness@", ["-p", "stead-harness@"], [allBuild]],
	[
		"-p stead-harness -vp stead-cli",
		["-p", "stead-harness", "-vp", "stead-cli"],
		[allBuild],
	],
	[
		"-p stead-harness -rp stead-daemon",
		["-p", "stead-harness", "-rp", "stead-daemon"],
		[daemonBuild],
	],
	[
		"-p stead-harness -vrp stead-cli",
		["-p", "stead-harness", "-vrp", "stead-cli"],
		[allBuild],
	],
	[
		"-p stead-harness -rvp stead-daemon",
		["-p", "stead-harness", "-rvp", "stead-daemon"],
		[daemonBuild],
	],
	[
		"-p stead-harness -vpstead-cli",
		["-p", "stead-harness", "-vpstead-cli"],
		[allBuild],
	],
	[
		"-p stead-harness -vp=stead-cli",
		["-p", "stead-harness", "-vp=stead-cli"],
		[allBuild],
	],
	[
		"-p stead-harness -rpstead-daemon",
		["-p", "stead-harness", "-rpstead-daemon"],
		[daemonBuild],
	],
	[
		"-p stead-harness -rp=stead-daemon",
		["-p", "stead-harness", "-rp=stead-daemon"],
		[daemonBuild],
	],
	["-vp=stead-harness", ["-vp=stead-harness"], []],
	["-rp stead-harness", ["-rp", "stead-harness"], []],
	["bare -p=", ["-p="], [allBuild]],
	["bare --package=", ["--package="], [allBuild]],
	[
		"-p stead-harness with bare -p=",
		["-p", "stead-harness", "-p="],
		[allBuild],
	],
	[
		"-p stead-harness with bare --package=",
		["-p", "stead-harness", "--package="],
		[allBuild],
	],
	[
		"-p stead-harness with bare -vp=",
		["-p", "stead-harness", "-vp="],
		[allBuild],
	],
	[
		"-p stead-harness with dangling -p",
		["-p", "stead-harness", "-p"],
		[allBuild],
	],
	[
		"-p stead-harness with -vp before --",
		["-p", "stead-harness", "-vp", "--", "--nocapture"],
		[allBuild],
	],
	[
		"-vp stead-cli after -- is ignored",
		["-p", "stead-harness", "--", "-vp", "stead-cli"],
		[],
	],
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

test.skipIf(process.platform !== "linux")(
	"CLI fails, prints test details, and kills a detached survivor left by nextest",
	async () => {
		const dir = mkdtempSync(join(tmpdir(), "stead-test-script-survivor-"));
		const pidFile = join(dir, "pid");
		const fakeCargo = join(dir, "cargo");
		writeFileSync(
			fakeCargo,
			`#!/bin/sh
if [ "$1" = "nextest" ]; then
	setsid sh -c 'printf "%s" "$$" > "$1"; exec sleep 30' _ "${pidFile}" </dev/null >/dev/null 2>&1 &
	i=0
	while [ ! -s "${pidFile}" ] && [ "$i" -lt 200 ]; do
		sleep 0.01
		i=$((i + 1))
	done
fi
exit 0
`,
			{ mode: 0o755 },
		);
		let leakedPid: number | undefined;
		try {
			const script = join(import.meta.dir, "test.ts");
			const result = Bun.spawnSync(
				[process.execPath, script, "-p", "stead-harness"],
				{
					env: {
						...process.env,
						PATH: `${dir}:${process.env.PATH ?? ""}`,
						NEXTEST_BINARY_ID: "stead-harness::fake",
						NEXTEST_TEST_NAME: "fake_nextest_leak",
					},
				},
			);
			leakedPid = Number(readFileSync(pidFile, "utf8").trim());
			expect(leakedPid).toBeGreaterThan(0);
			expect(result.exitCode).not.toBe(0);
			const stderr = result.stderr.toString();
			expect(stderr).toContain(String(leakedPid));
			expect(stderr).toContain("stead-harness::fake");
			expect(stderr).toContain("fake_nextest_leak");
			const isAlive = (pid: number): boolean => {
				try {
					process.kill(pid, 0);
					return true;
				} catch (error) {
					return (error as NodeJS.ErrnoException).code !== "ESRCH";
				}
			};
			const deadline = performance.now() + 1_000;
			while (isAlive(leakedPid) && performance.now() < deadline) {
				await Bun.sleep(10);
			}
			expect(isAlive(leakedPid)).toBe(false);
		} finally {
			if (leakedPid !== undefined && leakedPid > 0) {
				try {
					process.kill(leakedPid, "SIGKILL");
				} catch {
					// Already exited.
				}
			}
			rmSync(dir, { recursive: true, force: true });
		}
	},
);
