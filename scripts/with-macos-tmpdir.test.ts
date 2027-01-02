import { expect, test } from "bun:test";
import {
	existsSync,
	lstatSync,
	mkdtempSync,
	readFileSync,
	realpathSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
	MARKER_ENV_VAR,
	prepareSymlinkTmpdir,
	prepareTmpdir,
	runWithSurvivorCheck,
} from "./with-macos-tmpdir.ts";

const SCRIPT = join(import.meta.dir, "with-macos-tmpdir.ts");

const isAlive = (pid: number): boolean => {
	try {
		process.kill(pid, 0);
		return true;
	} catch (error) {
		return (error as NodeJS.ErrnoException).code !== "ESRCH";
	}
};

const waitForExit = async (
	pid: number,
	timeoutMs = 1_000,
): Promise<boolean> => {
	const deadline = performance.now() + timeoutMs;
	while (isAlive(pid) && performance.now() < deadline) {
		await Bun.sleep(10);
	}
	return !isAlive(pid);
};

const killQuietly = (pid: number): void => {
	try {
		process.kill(pid, "SIGKILL");
	} catch {
		// Already exited.
	}
};

const writeDetachedLeaker = (dir: string, filename = "leak.sh"): string => {
	const childScript = join(dir, `${filename}.child.sh`);
	writeFileSync(
		childScript,
		`#!/bin/sh
printf "%s" "$$" > "$1"
exec sleep 30
`,
		{ mode: 0o755 },
	);
	const midScript = join(dir, `${filename}.mid.sh`);
	writeFileSync(
		midScript,
		`#!/bin/sh
printf "%s" "$$" > "$1"
setsid "$2" "$3" </dev/null >/dev/null 2>&1 &
`,
		{ mode: 0o755 },
	);
	const script = join(dir, filename);
	// Start the detached sleep from an intermediate shell that exits immediately, so the sleep is
	// reparented to PID 1 or the nearest PR_SET_CHILD_SUBREAPER ancestor before the test exits.
	writeFileSync(
		script,
		`#!/bin/sh
pid_file="$1"
info_file="$2"
mid_pid_file="$pid_file.mid"
"${midScript}" "$mid_pid_file" "${childScript}" "$pid_file"
i=0
while { [ ! -s "$mid_pid_file" ] || [ ! -s "$pid_file" ]; } && [ "$i" -lt 200 ]; do
	sleep 0.01
	i=$((i + 1))
done
mid_pid=$(cat "$mid_pid_file")
pid=$(cat "$pid_file")
i=0
while [ "$i" -lt 200 ]; do
	ppid=$(awk '/^PPid:/ { print $2 }' "/proc/$pid/status" 2>/dev/null)
	sid=$(awk '{ sub(/.*\\) /, ""); print $4 }' "/proc/$pid/stat" 2>/dev/null)
	if [ -n "$ppid" ] && [ "$ppid" != "$$" ] && [ "$ppid" != "$mid_pid" ] && [ "$sid" = "$pid" ]; then
		printf "leaker_pid=%s\\nmid_pid=%s\\npid=%s\\nppid=%s\\nsid=%s\\n" "$$" "$mid_pid" "$pid" "$ppid" "$sid" > "$info_file"
		break
	fi
	sleep 0.01
	i=$((i + 1))
done
`,
		{ mode: 0o755 },
	);
	return script;
};

const expectRemoved = (path: string): void => {
	expect(() => lstatSync(path)).toThrow();
};

const expectDistinctPaths = (link: string, real: string): void => {
	expect(link.length).toBeGreaterThan(0);
	expect(real.length).toBeGreaterThan(0);
	expect(real).not.toBe(link);
};

const envWithoutTmpdir = (
	overrides: Record<string, string | undefined> = {},
): Record<string, string | undefined> => {
	const env: Record<string, string | undefined> = { ...process.env };
	delete env.TMPDIR;
	return { ...env, ...overrides };
};

const expectTmpdirShape = (link: string, real: string): void => {
	expect(link.startsWith("/tmp/")).toBe(true);
	expect(link.endsWith("/")).toBe(true);
	expect(Buffer.byteLength(link, "utf8")).toBe(53);
	expect(real.startsWith("/tmp/")).toBe(true);
	expect(real.endsWith("/")).toBe(true);
	expect(Buffer.byteLength(real, "utf8")).toBe(61);
	expect(real).not.toBe(link);
};

const expectCreatedTmpdir = (link: string): string => {
	const linkPath = link.slice(0, -1);
	expect(lstatSync(linkPath).isSymbolicLink()).toBe(true);
	const real = `${realpathSync(link)}/`;
	expectTmpdirShape(link, real);
	return real;
};

const expectTmpdirRemoved = (link: string, real: string): void => {
	expectRemoved(link.slice(0, -1));
	expectRemoved(real.slice(0, -1));
};

test("passes TMPDIR through unchanged on non-Linux platforms", () => {
	expect(prepareTmpdir({ TMPDIR: "/tmp" }, "darwin")).toBeUndefined();
	expect(prepareTmpdir({}, "darwin")).toBeUndefined();
	expect(prepareTmpdir({ TMPDIR: "/tmp" }, "win32")).toBeUndefined();
});

test("passes TMPDIR through unchanged on Linux when it is at least 53 bytes", () => {
	const exact53 = `/${"a".repeat(52)}`;
	expect(Buffer.byteLength(exact53, "utf8")).toBe(53);
	expect(prepareTmpdir({ TMPDIR: exact53 }, "linux")).toBeUndefined();
	const longer = `/${"a".repeat(60)}`;
	expect(prepareTmpdir({ TMPDIR: longer }, "linux")).toBeUndefined();
});

test.skipIf(process.platform !== "linux").each([
	["unset", {}],
	["empty", { TMPDIR: "" }],
	["short", { TMPDIR: "/tmp" }],
	["52 bytes", { TMPDIR: `/${"a".repeat(51)}` }],
])(
	"creates a fresh 53-byte /tmp symlink to a 61-byte directory on Linux when TMPDIR is %s",
	(_, env) => {
		const prepared = prepareTmpdir(env, "linux");
		expect(prepared).toBeDefined();
		if (prepared === undefined) return;
		let real = "";
		try {
			real = expectCreatedTmpdir(prepared.tmpdir);
			expect(existsSync(prepared.tmpdir)).toBe(true);
			expect(existsSync(real)).toBe(true);
		} finally {
			rmSync(prepared.cleanupDir, { recursive: true, force: true });
		}
		expectTmpdirRemoved(prepared.tmpdir, real);
	},
);

test("prepareSymlinkTmpdir returns undefined on non-Linux platforms", () => {
	expect(prepareSymlinkTmpdir({ TMPDIR: "/tmp" }, "darwin")).toBeUndefined();
	expect(prepareSymlinkTmpdir({}, "darwin")).toBeUndefined();
	expect(prepareSymlinkTmpdir({ TMPDIR: "/tmp" }, "win32")).toBeUndefined();
});

test.skipIf(process.platform !== "linux")(
	"prepareSymlinkTmpdir creates a symlink whose realpath differs from it even when TMPDIR is already long",
	() => {
		const longBase = mkdtempSync(
			join(tmpdir(), "stead-with-macos-tmpdir-symlink-existing-long-dir-"),
		);
		try {
			expect(Buffer.byteLength(`${longBase}/`, "utf8")).toBeGreaterThanOrEqual(
				53,
			);
			const prepared = prepareSymlinkTmpdir({ TMPDIR: longBase }, "linux");
			expect(prepared).toBeDefined();
			if (prepared === undefined) return;
			try {
				expect(lstatSync(prepared.tmpdir).isSymbolicLink()).toBe(true);
				const real = realpathSync(prepared.tmpdir);
				expect(real).not.toBe(prepared.tmpdir);
				expect(existsSync(real)).toBe(true);
				expect(prepared.cleanupDir.startsWith(longBase)).toBe(true);
			} finally {
				rmSync(prepared.cleanupDir, { recursive: true, force: true });
			}
			expectRemoved(prepared.tmpdir);
			expect(existsSync(prepared.cleanupDir)).toBe(false);
		} finally {
			rmSync(longBase, { recursive: true, force: true });
		}
	},
);

test("CLI exits 2 with usage when no command is given", () => {
	for (const args of [[], ["--"], ["--symlink"], ["--symlink", "--"]]) {
		const result = Bun.spawnSync([process.execPath, SCRIPT, ...args]);
		expect(result.exitCode).toBe(2);
		expect(result.stderr.toString()).toContain("usage:");
	}
});

test("CLI --symlink forwards --timeout=... verbatim to the wrapped command", () => {
	const result = Bun.spawnSync(
		[
			process.execPath,
			SCRIPT,
			"--symlink",
			"sh",
			"-c",
			'printf "%s\\0" "$@"',
			"_",
			"test",
			"--timeout=30000",
		],
		{ env: envWithoutTmpdir() },
	);
	expect(result.stderr.toString()).toBe("");
	expect(result.exitCode).toBe(0);
	expect(result.stdout.toString()).toBe("test\0--timeout=30000\0");
});

test.skipIf(process.platform !== "linux")(
	"CLI --symlink creates a symlink TMPDIR without the nextest marker and removes link and target on exit 0",
	() => {
		const env = envWithoutTmpdir();
		delete env[MARKER_ENV_VAR];
		const result = Bun.spawnSync(
			[
				process.execPath,
				SCRIPT,
				"--symlink",
				"sh",
				"-c",
				'test -L "$TMPDIR" && test -d "$TMPDIR" && touch "$TMPDIR/marker" && printf "%s\\n%s\\n" "$TMPDIR" "$(readlink -f "$TMPDIR")" && env',
			],
			{ env },
		);
		expect(result.stderr.toString()).toBe("");
		expect(result.exitCode).toBe(0);
		const [link = "", real = "", ...envLines] = result.stdout
			.toString()
			.split("\n");
		expectDistinctPaths(link, real);
		expect(envLines.some((line) => line.startsWith(`${MARKER_ENV_VAR}=`))).toBe(
			false,
		);
		expectRemoved(link);
		expectRemoved(real);
	},
);

test.skipIf(process.platform !== "linux")(
	"CLI --symlink preserves non-zero exit code and removes link and target on failure",
	() => {
		const result = Bun.spawnSync(
			[
				process.execPath,
				SCRIPT,
				"--symlink",
				"--",
				"sh",
				"-c",
				'touch "$TMPDIR/marker" && printf "%s\\n%s" "$TMPDIR" "$(readlink -f "$TMPDIR")" && exit 42',
			],
			{ env: envWithoutTmpdir() },
		);
		expect(result.exitCode).toBe(42);
		const [link = "", real = ""] = result.stdout.toString().split("\n");
		expectDistinctPaths(link, real);
		expectRemoved(link);
		expectRemoved(real);
	},
);

test.skipIf(process.platform !== "linux").each([
	["SIGINT", 130],
	["SIGTERM", 143],
	["SIGHUP", 129],
] as const)(
	"CLI --symlink forwards %s and removes link and target before exiting",
	async (signal, expectedExitCode) => {
		const proc = Bun.spawn(
			[
				process.execPath,
				SCRIPT,
				"--symlink",
				"sh",
				"-c",
				'printf "%s\\t%s\\n" "$TMPDIR" "$(readlink -f "$TMPDIR")"; exec sleep 30',
			],
			{
				env: envWithoutTmpdir(),
				stdout: "pipe",
				stderr: "inherit",
			},
		);
		let link = "";
		let real = "";
		try {
			const reader = proc.stdout.getReader();
			const decoder = new TextDecoder();
			let output = "";
			while (!output.includes("\n")) {
				const chunk = await reader.read();
				if (chunk.done) break;
				output += decoder.decode(chunk.value, { stream: true });
			}
			reader.releaseLock();
			[link = "", real = ""] = output.trim().split("\t");
			expectDistinctPaths(link, real);
			expect(lstatSync(link).isSymbolicLink()).toBe(true);
			expect(realpathSync(link)).toBe(real);
			expect(existsSync(real)).toBe(true);

			proc.kill(signal);
			const exitCode = await proc.exited;
			expect(exitCode).toBe(expectedExitCode);
			expectRemoved(link);
			expectRemoved(real);
		} finally {
			if (proc.exitCode === null) {
				try {
					proc.kill("SIGTERM");
				} catch {
					// Already exited.
				}
			}
		}
	},
);

test.skipIf(process.platform !== "linux")(
	"CLI creates a 53-byte symlink TMPDIR resolving to a 61-byte target with the nextest marker and removes both on exit 0",
	() => {
		const env = envWithoutTmpdir();
		delete env[MARKER_ENV_VAR];
		const result = Bun.spawnSync(
			[
				process.execPath,
				SCRIPT,
				"sh",
				"-c",
				`test -L "\${TMPDIR%/}" && test -d "$TMPDIR" && printenv ${MARKER_ENV_VAR} >/dev/null && touch "$TMPDIR/marker" && printf "%s\\n%s/" "$TMPDIR" "$(readlink -f "$TMPDIR")"`,
			],
			{ env },
		);
		expect(result.stderr.toString()).toBe("");
		expect(result.exitCode).toBe(0);
		const [link = "", real = ""] = result.stdout.toString().split("\n");
		expectTmpdirShape(link, real);
		expectTmpdirRemoved(link, real);
	},
);

test.skipIf(process.platform !== "linux")(
	"CLI preserves non-zero exit code and removes link and target on failure",
	() => {
		const result = Bun.spawnSync(
			[
				process.execPath,
				SCRIPT,
				"sh",
				"-c",
				`test -L "\${TMPDIR%/}" && touch "$TMPDIR/marker" && printf "%s\\n%s/" "$TMPDIR" "$(readlink -f "$TMPDIR")" && exit 42`,
			],
			{ env: envWithoutTmpdir() },
		);
		expect(result.exitCode).toBe(42);
		const [link = "", real = ""] = result.stdout.toString().split("\n");
		expectTmpdirShape(link, real);
		expectTmpdirRemoved(link, real);
	},
);

test.skipIf(process.platform !== "linux").each([
	["SIGINT", 130],
	["SIGTERM", 143],
	["SIGHUP", 129],
] as const)(
	"CLI forwards %s and removes link and target before exiting",
	async (signal, expectedExitCode) => {
		const proc = Bun.spawn(
			[
				process.execPath,
				SCRIPT,
				"sh",
				"-c",
				'printf "%s\\t%s/\\n" "$TMPDIR" "$(readlink -f "$TMPDIR")"; exec sleep 30',
			],
			{
				env: envWithoutTmpdir(),
				stdout: "pipe",
				stderr: "inherit",
			},
		);
		try {
			const reader = proc.stdout.getReader();
			const decoder = new TextDecoder();
			let output = "";
			while (!output.includes("\n")) {
				const chunk = await reader.read();
				if (chunk.done) break;
				output += decoder.decode(chunk.value, { stream: true });
			}
			reader.releaseLock();
			const [link = "", real = ""] = output.trim().split("\t");
			expect(expectCreatedTmpdir(link)).toBe(real);
			expect(existsSync(real)).toBe(true);

			proc.kill(signal);
			const exitCode = await proc.exited;
			expect(exitCode).toBe(expectedExitCode);
			expectTmpdirRemoved(link, real);
		} finally {
			if (proc.exitCode === null) {
				try {
					proc.kill("SIGTERM");
				} catch {
					// Already exited.
				}
			}
		}
	},
);

test("CLI passes an already-long TMPDIR through unchanged without removing it", () => {
	const dir = mkdtempSync(
		join(tmpdir(), "stead-with-macos-tmpdir-existing-long-dir-"),
	);
	const longDir = `${dir}/`;
	try {
		expect(Buffer.byteLength(longDir, "utf8")).toBeGreaterThanOrEqual(53);
		const result = Bun.spawnSync(
			[process.execPath, SCRIPT, "sh", "-c", 'printf "%s" "$TMPDIR"'],
			{ env: envWithoutTmpdir({ TMPDIR: longDir }) },
		);
		expect(result.exitCode).toBe(0);
		expect(result.stdout.toString()).toBe(longDir);
		expect(existsSync(longDir)).toBe(true);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test.skipIf(process.platform !== "linux")(
	"CLI limits Rust std::env::temp_dir() Unix socket paths to 54 relative bytes (46 canonical) on Linux",
	() => {
		const buildDir = mkdtempSync(join(tmpdir(), "stead-sun-path-probe-"));
		try {
			const source = join(buildDir, "probe.rs");
			const binary = join(buildDir, "probe");
			writeFileSync(
				source,
				`use std::io::ErrorKind;
use std::os::unix::net::UnixListener;

fn main() {
    let base = std::env::temp_dir();
    let ok_path = base.join("a".repeat(54));
    let _listener = UnixListener::bind(&ok_path).expect("54-byte relative path should bind");
    std::fs::remove_file(&ok_path).expect("remove 54-byte socket");

    let too_long = base.join("a".repeat(55));
    let err = UnixListener::bind(&too_long).expect_err("55-byte relative path should fail");
    assert_eq!(err.kind(), ErrorKind::InvalidInput, "unexpected error: {err:?}");

    let canonical = base.canonicalize().expect("canonicalize temp_dir");
    let ok_canonical = canonical.join("a".repeat(46));
    let _canonical_listener =
        UnixListener::bind(&ok_canonical).expect("46-byte canonical relative path should bind");
    std::fs::remove_file(&ok_canonical).expect("remove 46-byte canonical socket");

    let too_long_canonical = canonical.join("a".repeat(47));
    let err_canonical = UnixListener::bind(&too_long_canonical)
        .expect_err("47-byte canonical relative path should fail");
    assert_eq!(
        err_canonical.kind(),
        ErrorKind::InvalidInput,
        "unexpected error: {err_canonical:?}"
    );

    println!("{}", base.display());
    println!("{}/", canonical.display());
}
`,
			);
			const compile = Bun.spawnSync(["rustc", source, "-o", binary], {
				stdio: ["ignore", "pipe", "pipe"],
			});
			expect(compile.stderr.toString()).toBe("");
			expect(compile.exitCode).toBe(0);

			const run = Bun.spawnSync([process.execPath, SCRIPT, binary], {
				env: envWithoutTmpdir({ TMPDIR: "/tmp" }),
			});
			expect(run.stderr.toString()).toBe("");
			expect(run.exitCode).toBe(0);
			const [link = "", real = ""] = run.stdout.toString().trim().split("\n");
			expectTmpdirShape(link, real);
			expectTmpdirRemoved(link, real);
		} finally {
			rmSync(buildDir, { recursive: true, force: true });
		}
	},
	// Compiling the Rust probe with rustc can exceed Bun's default 5s timeout under CPU contention.
	30_000,
);

test.skipIf(process.platform !== "linux")(
	"CLI fails, prints test details, and kills a detached setsid survivor",
	async () => {
		const dir = mkdtempSync(join(tmpdir(), "stead-survivor-test-"));
		const pidFile = join(dir, "pid");
		const infoFile = join(dir, "info");
		const leaker = writeDetachedLeaker(dir);
		let leakedPid: number | undefined;
		try {
			const result = Bun.spawnSync(
				[process.execPath, SCRIPT, leaker, pidFile, infoFile],
				{
					env: envWithoutTmpdir({
						NEXTEST_BINARY_ID: "stead-daemon::worktrees",
						NEXTEST_TEST_NAME: "leaves_detached_sleep",
					}),
				},
			);
			leakedPid = Number(readFileSync(pidFile, "utf8").trim());
			expect(leakedPid).toBeGreaterThan(0);
			const info = Object.fromEntries(
				readFileSync(infoFile, "utf8")
					.trim()
					.split("\n")
					.map((line) => line.split("=") as [string, string]),
			);
			expect(Number(info.ppid)).toBeGreaterThan(0);
			expect(info.ppid).not.toBe(info.leaker_pid);
			expect(info.ppid).not.toBe(info.mid_pid);
			expect(info.sid).toBe(String(leakedPid));
			expect(result.exitCode).not.toBe(0);
			const stderr = result.stderr.toString();
			expect(stderr).toContain(String(leakedPid));
			expect(stderr).toContain("sleep 30");
			expect(stderr).toContain("stead-daemon::worktrees");
			expect(stderr).toContain("leaves_detached_sleep");
			expect(await waitForExit(leakedPid)).toBe(true);
		} finally {
			if (leakedPid !== undefined && leakedPid > 0) {
				killQuietly(leakedPid);
			}
			rmSync(dir, { recursive: true, force: true });
		}
	},
);

test.skipIf(process.platform !== "linux")(
	"CLI keeps exit code and ignores processes without the marker, from another run, or without NEXTEST_TEST_NAME",
	() => {
		const dir = mkdtempSync(join(tmpdir(), "stead-survivor-ignore-"));
		const daemonPidFile = join(dir, "daemon-pid");
		const daemonPpidFile = join(dir, "daemon-ppid");
		const leaker = writeDetachedLeaker(dir);
		const noMarker = Bun.spawn(["sleep", "30"], {
			env: envWithoutTmpdir({
				NEXTEST_TEST_NAME: "unrelated_no_marker",
			}),
			stdio: ["ignore", "ignore", "ignore"],
		});
		const otherRun = Bun.spawn(["sleep", "30"], {
			env: envWithoutTmpdir({
				[MARKER_ENV_VAR]: "other-run-marker",
				NEXTEST_TEST_NAME: "unrelated_other_run",
			}),
			stdio: ["ignore", "ignore", "ignore"],
		});
		let daemonPid: number | undefined;
		try {
			const cleanResult = Bun.spawnSync(
				[
					process.execPath,
					SCRIPT,
					"env",
					"-u",
					"NEXTEST_TEST_NAME",
					leaker,
					daemonPidFile,
					daemonPpidFile,
				],
				{
					env: envWithoutTmpdir({
						NEXTEST_BINARY_ID: "stead-daemon::worktrees",
						NEXTEST_TEST_NAME: "should_be_unset_for_daemon",
					}),
				},
			);
			daemonPid = Number(readFileSync(daemonPidFile, "utf8").trim());
			expect(daemonPid).toBeGreaterThan(0);
			expect(cleanResult.exitCode).toBe(0);
			expect(cleanResult.stderr.toString()).toBe("");
			expect(isAlive(noMarker.pid)).toBe(true);
			expect(isAlive(otherRun.pid)).toBe(true);
			expect(isAlive(daemonPid)).toBe(true);

			const emptyResult = Bun.spawnSync(
				[process.execPath, SCRIPT, "sh", "-c", "exit 0"],
				{
					env: envWithoutTmpdir({
						NEXTEST_TEST_NAME: "clean_zero",
					}),
				},
			);
			expect(emptyResult.exitCode).toBe(0);
			expect(emptyResult.stderr.toString()).toBe("");

			const failingResult = Bun.spawnSync(
				[process.execPath, SCRIPT, "sh", "-c", "exit 37"],
				{
					env: envWithoutTmpdir({
						NEXTEST_TEST_NAME: "clean_nonzero",
					}),
				},
			);
			expect(failingResult.exitCode).toBe(37);
			expect(failingResult.stderr.toString()).toBe("");
			expect(isAlive(noMarker.pid)).toBe(true);
			expect(isAlive(otherRun.pid)).toBe(true);
			expect(isAlive(daemonPid)).toBe(true);
		} finally {
			killQuietly(noMarker.pid);
			killQuietly(otherRun.pid);
			if (daemonPid !== undefined && daemonPid > 0) {
				killQuietly(daemonPid);
			}
			rmSync(dir, { recursive: true, force: true });
		}
	},
);

test.skipIf(process.platform !== "linux")(
	"CLI allows a detached process that exits within the grace period",
	() => {
		const result = Bun.spawnSync(
			[
				process.execPath,
				SCRIPT,
				"sh",
				"-c",
				"setsid sleep 0.1 </dev/null >/dev/null 2>&1 &",
			],
			{
				env: envWithoutTmpdir({
					NEXTEST_BINARY_ID: "stead-daemon::worktrees",
					NEXTEST_TEST_NAME: "exits_during_grace",
				}),
			},
		);
		expect(result.exitCode).toBe(0);
		expect(result.stderr.toString()).toBe("");
	},
);

test.skipIf(process.platform !== "linux")(
	"CLI preserves a non-zero exit code while still printing and killing survivors",
	async () => {
		const dir = mkdtempSync(join(tmpdir(), "stead-survivor-nonzero-"));
		const pidFile = join(dir, "pid");
		const infoFile = join(dir, "info");
		const leaker = writeDetachedLeaker(dir);
		let leakedPid: number | undefined;
		try {
			const result = Bun.spawnSync(
				[
					process.execPath,
					SCRIPT,
					"sh",
					"-c",
					'"$1" "$2" "$3" && exit 42',
					"_",
					leaker,
					pidFile,
					infoFile,
				],
				{
					env: envWithoutTmpdir({
						NEXTEST_BINARY_ID: "stead-daemon::worktrees",
						NEXTEST_TEST_NAME: "fails_and_leaks",
					}),
				},
			);
			leakedPid = Number(readFileSync(pidFile, "utf8").trim());
			expect(result.exitCode).toBe(42);
			const stderr = result.stderr.toString();
			expect(stderr).toContain(String(leakedPid));
			expect(stderr).toContain("fails_and_leaks");
			expect(await waitForExit(leakedPid)).toBe(true);
		} finally {
			if (leakedPid !== undefined && leakedPid > 0) {
				killQuietly(leakedPid);
			}
			rmSync(dir, { recursive: true, force: true });
		}
	},
);

test.skipIf(process.platform !== "linux").each([
	["SIGINT", 130],
	["SIGTERM", 143],
	["SIGHUP", 129],
] as const)(
	"CLI cleans up a detached survivor when stopped by %s",
	async (signal, expectedExitCode) => {
		const dir = mkdtempSync(join(tmpdir(), `stead-survivor-${signal}-`));
		const pidFile = join(dir, "pid");
		const infoFile = join(dir, "info");
		const leaker = writeDetachedLeaker(dir);
		let leakedPid: number | undefined;
		let proc: Bun.Subprocess<"ignore", "pipe", "pipe"> | undefined;
		try {
			proc = Bun.spawn(
				[
					process.execPath,
					SCRIPT,
					"sh",
					"-c",
					'"$1" "$2" "$3" && printf "ready\\n" && exec sleep 30',
					"_",
					leaker,
					pidFile,
					infoFile,
				],
				{
					env: envWithoutTmpdir({
						NEXTEST_BINARY_ID: "stead-daemon::worktrees",
						NEXTEST_TEST_NAME: `killed_by_${signal}`,
					}),
					stdout: "pipe",
					stderr: "pipe",
				},
			);
			const reader = proc.stdout.getReader();
			const decoder = new TextDecoder();
			let output = "";
			while (!output.includes("\n")) {
				const chunk = await reader.read();
				if (chunk.done) break;
				output += decoder.decode(chunk.value, { stream: true });
			}
			reader.releaseLock();
			expect(output.trim()).toBe("ready");
			leakedPid = Number(readFileSync(pidFile, "utf8").trim());
			expect(isAlive(leakedPid)).toBe(true);

			proc.kill(signal);
			const exitCode = await proc.exited;
			const stderr = await new Response(proc.stderr).text();
			expect(exitCode).toBe(expectedExitCode);
			expect(stderr).toContain(String(leakedPid));
			expect(stderr).toContain(`killed_by_${signal}`);
			expect(await waitForExit(leakedPid)).toBe(true);
		} finally {
			if (proc !== undefined && proc.exitCode === null) {
				try {
					proc.kill("SIGTERM");
				} catch {
					// Already exited.
				}
			}
			if (leakedPid !== undefined && leakedPid > 0) {
				killQuietly(leakedPid);
			}
			rmSync(dir, { recursive: true, force: true });
		}
	},
);

test.skipIf(process.platform !== "linux")(
	"runWithSurvivorCheck skips the /proc scan and keeps exit code on non-Linux platforms",
	async () => {
		const dir = mkdtempSync(join(tmpdir(), "stead-survivor-darwin-"));
		const pidFile = join(dir, "pid");
		const ppidFile = join(dir, "ppid");
		const leaker = writeDetachedLeaker(dir);
		let leakedPid: number | undefined;
		try {
			const exitCode = await runWithSurvivorCheck([leaker, pidFile, ppidFile], {
				platform: "darwin",
				env: envWithoutTmpdir({
					NEXTEST_BINARY_ID: "stead-daemon::worktrees",
					NEXTEST_TEST_NAME: "ignored_on_darwin",
				}),
			});
			leakedPid = Number(readFileSync(pidFile, "utf8").trim());
			expect(exitCode).toBe(0);
			expect(isAlive(leakedPid)).toBe(true);
		} finally {
			if (leakedPid !== undefined && leakedPid > 0) {
				killQuietly(leakedPid);
			}
			rmSync(dir, { recursive: true, force: true });
		}
	},
);
