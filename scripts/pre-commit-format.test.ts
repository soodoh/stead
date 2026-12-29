import {
	afterEach,
	beforeEach,
	expect,
	setDefaultTimeout,
	test,
} from "bun:test";
import {
	copyFileSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	realpathSync,
	rmSync,
	symlinkSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// Each test runs `git commit` with the hooks installed, in a repository of its own: lefthook
// stashes, and a worktree of this one would share its stash.
setDefaultTimeout(60_000);

const root = join(import.meta.dir, "..");
let repo = "";

// Without the caller's git, lefthook and global git settings.
const env = (): Record<string, string | undefined> => ({
	...Object.fromEntries(
		Object.entries(process.env).filter(
			([name]) => !name.startsWith("GIT_") && !name.startsWith("LEFTHOOK"),
		),
	),
	GIT_CONFIG_GLOBAL: "/dev/null",
	GIT_CONFIG_NOSYSTEM: "1",
	MISE_TRUSTED_CONFIG_PATHS: repo,
});

const run = (...command: string[]): { code: number; output: string } => {
	const result = Bun.spawnSync(command, { cwd: repo, env: env() });
	return {
		code: result.exitCode ?? 1,
		output: result.stdout.toString() + result.stderr.toString(),
	};
};

const git = (...args: string[]): string => {
	const { code, output } = run("git", ...args);
	if (code !== 0) throw new Error(`git ${args.join(" ")}: ${output}`);
	return output;
};

const write = (file: string, text: string) =>
	writeFileSync(join(repo, file), text);
const read = (file: string): string => readFileSync(join(repo, file), "utf8");
const staged = (file: string): string => git("show", `:${file}`);
const committed = (file: string): string => git("show", `HEAD:${file}`);
const commit = () => run("git", "commit", "-m", "test: probe");
// Gives lefthook the `HEAD` it needs to hide unstaged changes.
const commitBase = () =>
	git("commit", "--quiet", "--no-verify", "-m", "test: base");

beforeEach(() => {
	repo = realpathSync(mkdtempSync(join(tmpdir(), "stead-pre-commit-")));
	mkdirSync(join(repo, "scripts"));
	for (const file of [
		".gitignore",
		"biome.json",
		"commitlint.config.ts",
		"lefthook.yml",
		"mise.lock",
		"mise.toml",
		"rustfmt.toml",
		"scripts/pre-commit-format.ts",
	]) {
		copyFileSync(join(root, file), join(repo, file));
	}
	symlinkSync(join(root, "node_modules"), join(repo, "node_modules"));
	git("init", "--quiet");
	git("config", "user.name", "Test");
	git("config", "user.email", "test@example.invalid");
	const installed = run(process.execPath, "x", "lefthook", "install");
	if (installed.code !== 0) throw new Error(installed.output);
});

afterEach(() => {
	rmSync(repo, { recursive: true, force: true });
});

const probes = [
	{
		file: "probe.ts",
		lines: ["export const a = 1;", "export const b = 2;"],
		badly: "export const c   =   3;",
		formatted: "export const c = 3;",
		unstaged: "export const unstaged = 0;",
		broken: "export const = ;",
	},
	{
		file: "probe.rs",
		lines: ["pub const A: u8 = 1;", "pub const B: u8 = 2;"],
		badly:
			"pub fn c(x: Option<u8>) -> bool { if let Some(v) = x && v > 0 { true } else { false } }",
		formatted: [
			"pub fn c(x: Option<u8>) -> bool {",
			"    if let Some(v) = x",
			"        && v > 0",
			"    {",
			"        true",
			"    } else {",
			"        false",
			"    }",
			"}",
		].join("\n"),
		unstaged: "pub const UNSTAGED: u8 = 0;",
		broken: "pub const = ;",
	},
];

const text = (...lines: string[]): string => `${lines.join("\n")}\n`;

for (const { file, lines, badly, formatted, unstaged, broken } of probes) {
	const [first = "", second = ""] = lines;

	test(`${file}: a fully staged file is committed formatted`, () => {
		write(file, text(first, second, badly));
		git("add", file);

		expect(commit()).toMatchObject({ code: 0 });
		expect(committed(file)).toBe(text(first, second, formatted));
		expect(read(file)).toBe(text(first, second, formatted));
	});

	test(`${file}: a formatting error blocks the commit`, () => {
		write(file, text(first, broken));
		git("add", file);

		expect(commit().code).not.toBe(0);
		expect(read(file)).toBe(text(first, broken));
		expect(run("git", "rev-parse", "HEAD").code).not.toBe(0);
	});

	test(`${file}: a partly staged file that needs formatting is refused and left alone`, () => {
		write(file, text(first, second));
		git("add", file);
		commitBase();
		const index = text(first, "", "", "", second);
		const worktree = text(first, "", "", "", second, unstaged);
		write(file, index);
		git("add", file);
		write(file, worktree);

		const result = commit();

		expect(result.code).not.toBe(0);
		expect(result.output).toContain(`unstaged changes: ${file}`);
		expect(staged(file)).toBe(index);
		expect(read(file)).toBe(worktree);
		expect(committed(file)).toBe(text(first, second));
	});

	test(`${file}: a formatted partly staged file is committed without its unstaged change`, () => {
		write(file, text(first, second));
		git("add", file);
		commitBase();
		write(file, text(first, second, formatted));
		git("add", file);
		write(file, text(first, unstaged, second, formatted));

		expect(commit()).toMatchObject({ code: 0 });
		expect(committed(file)).toBe(text(first, second, formatted));
		expect(read(file)).toBe(text(first, unstaged, second, formatted));
	});
}

test("a refused commit rewrites and stages no other file either", () => {
	const fullyStaged = "export const c   =   3;\n";
	write("partly.rs", "pub const A: u8 = 1;\n");
	git("add", "partly.rs");
	commitBase();
	write("full.ts", fullyStaged);
	write("partly.rs", "pub const A  :  u8 = 1;\n");
	git("add", "full.ts", "partly.rs");
	write("partly.rs", "pub const A  :  u8 = 1;\npub const B: u8 = 2;\n");

	expect(commit().code).not.toBe(0);
	expect(staged("full.ts")).toBe(fullyStaged);
	expect(read("full.ts")).toBe(fullyStaged);
});

// The hook would otherwise leave its own formatting unstaged, and refuse those files next time.
test("a blocked commit leaves no formatting of its own unstaged", () => {
	write("full.ts", "export const c   =   3;\n");
	write("broken.rs", "pub const = ;\n");
	git("add", "full.ts", "broken.rs");
	expect(commit().code).not.toBe(0);

	write("broken.rs", "pub const A: u8 = 1;\n");
	git("add", "broken.rs");

	expect(commit()).toMatchObject({ code: 0 });
	expect(committed("full.ts")).toBe("export const c = 3;\n");
});

test("`lefthook run` from a subdirectory sees the current unstaged changes", () => {
	write("partly.rs", "pub const A: u8 = 1;\n");
	git("add", "partly.rs");
	commitBase();
	// Leaves behind a list without `partly.rs`.
	expect(run(process.execPath, "x", "lefthook", "run", "pre-commit").code).toBe(
		0,
	);
	const worktree = "pub const B  :  u8 = 2;\npub const C: u8 = 3;\n";
	write("partly.rs", "pub const B  :  u8 = 2;\n");
	git("add", "partly.rs");
	write("partly.rs", worktree);

	const result = Bun.spawnSync(
		[process.execPath, "x", "lefthook", "run", "pre-commit"],
		{ cwd: join(repo, "scripts"), env: env() },
	);

	expect(result.exitCode).not.toBe(0);
	expect(staged("partly.rs")).toBe("pub const B  :  u8 = 2;\n");
	expect(read("partly.rs")).toBe(worktree);
});
