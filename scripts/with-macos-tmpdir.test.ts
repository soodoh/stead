import { expect, test } from "bun:test";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { prepareTmpdir } from "./with-macos-tmpdir.ts";

const SCRIPT = join(import.meta.dir, "with-macos-tmpdir.ts");

const envWithoutTmpdir = (
	overrides: Record<string, string | undefined> = {},
): Record<string, string | undefined> => {
	const env: Record<string, string | undefined> = { ...process.env };
	delete env.TMPDIR;
	return { ...env, ...overrides };
};

test("passes TMPDIR through unchanged on non-Linux platforms", () => {
	expect(prepareTmpdir({ TMPDIR: "/tmp" }, "darwin")).toEqual({
		tmpdir: "/tmp",
		createdDir: undefined,
	});
	expect(prepareTmpdir({}, "darwin")).toEqual({
		tmpdir: undefined,
		createdDir: undefined,
	});
	expect(prepareTmpdir({ TMPDIR: "/tmp" }, "win32")).toEqual({
		tmpdir: "/tmp",
		createdDir: undefined,
	});
});

test("passes TMPDIR through unchanged on Linux when it is at least 53 bytes", () => {
	const exact53 = `/${"a".repeat(52)}`;
	expect(Buffer.byteLength(exact53, "utf8")).toBe(53);
	expect(prepareTmpdir({ TMPDIR: exact53 }, "linux")).toEqual({
		tmpdir: exact53,
		createdDir: undefined,
	});
	const longer = `/${"a".repeat(60)}`;
	expect(prepareTmpdir({ TMPDIR: longer }, "linux")).toEqual({
		tmpdir: longer,
		createdDir: undefined,
	});
});

test.each([
	["unset", {}],
	["empty", { TMPDIR: "" }],
	["short", { TMPDIR: "/tmp" }],
	["52 bytes", { TMPDIR: `/${"a".repeat(51)}` }],
])(
	"creates a fresh 53-byte /tmp directory on Linux when TMPDIR is %s",
	(_, env) => {
		const result = prepareTmpdir(env, "linux");
		try {
			expect(result.createdDir).toBeDefined();
			expect(result.tmpdir).toBe(result.createdDir);
			const dir = result.createdDir ?? "";
			expect(dir.startsWith("/tmp/")).toBe(true);
			expect(dir.endsWith("/")).toBe(true);
			expect(Buffer.byteLength(dir, "utf8")).toBe(53);
			expect(existsSync(dir)).toBe(true);
		} finally {
			if (result.createdDir !== undefined) {
				rmSync(result.createdDir, { recursive: true, force: true });
			}
		}
	},
);

test("CLI exits 2 with usage when no command is given", () => {
	const result = Bun.spawnSync([process.execPath, SCRIPT]);
	expect(result.exitCode).toBe(2);
	expect(result.stderr.toString()).toContain("usage:");
});

test.skipIf(process.platform !== "linux")(
	"CLI creates a 53-byte TMPDIR for the child and removes it on exit 0",
	() => {
		const result = Bun.spawnSync(
			[
				process.execPath,
				SCRIPT,
				"sh",
				"-c",
				'printf "%s" "$TMPDIR" && test -d "$TMPDIR" && touch "$TMPDIR/marker"',
			],
			{ env: envWithoutTmpdir() },
		);
		expect(result.exitCode).toBe(0);
		const createdDir = result.stdout.toString();
		expect(createdDir.startsWith("/tmp/")).toBe(true);
		expect(createdDir.endsWith("/")).toBe(true);
		expect(Buffer.byteLength(createdDir, "utf8")).toBe(53);
		expect(existsSync(createdDir)).toBe(false);
	},
);

test.skipIf(process.platform !== "linux")(
	"CLI preserves non-zero exit code and removes TMPDIR on failure",
	() => {
		const result = Bun.spawnSync(
			[
				process.execPath,
				SCRIPT,
				"sh",
				"-c",
				'printf "%s" "$TMPDIR" && touch "$TMPDIR/marker" && exit 42',
			],
			{ env: envWithoutTmpdir() },
		);
		expect(result.exitCode).toBe(42);
		const createdDir = result.stdout.toString();
		expect(Buffer.byteLength(createdDir, "utf8")).toBe(53);
		expect(existsSync(createdDir)).toBe(false);
	},
);

test.skipIf(process.platform !== "linux")(
	"CLI forwards SIGTERM and removes TMPDIR before exiting",
	async () => {
		const proc = Bun.spawn(
			[
				process.execPath,
				SCRIPT,
				"sh",
				"-c",
				'printf "%s\\n" "$TMPDIR"; exec sleep 30',
			],
			{
				env: envWithoutTmpdir(),
				stdout: "pipe",
				stderr: "inherit",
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
		const createdDir = output.trim();
		expect(Buffer.byteLength(createdDir, "utf8")).toBe(53);
		expect(existsSync(createdDir)).toBe(true);

		proc.kill("SIGTERM");
		const exitCode = await proc.exited;
		expect(exitCode).toBe(143);
		expect(existsSync(createdDir)).toBe(false);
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
	"CLI limits Rust std::env::temp_dir() Unix socket paths to 54 relative bytes on Linux",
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
    println!("{}", base.display());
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
			const createdDir = run.stdout.toString().trim();
			expect(Buffer.byteLength(createdDir, "utf8")).toBe(53);
			expect(existsSync(createdDir)).toBe(false);
		} finally {
			rmSync(buildDir, { recursive: true, force: true });
		}
	},
);
