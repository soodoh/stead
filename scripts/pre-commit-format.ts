// Formats the staged files for the `pre-commit` hook.
//
// lefthook hides unstaged changes while the jobs run, then puts them back by line number, so
// rewriting a partly staged file can move them to other lines without a warning. A partly staged
// file is therefore only checked: if it needs formatting, the commit is refused. A job can't see
// which files those are, so the hook's `setup` records them (`--record`) before lefthook hides them.

import { readFileSync, rmSync, writeFileSync } from "node:fs";

const git = (...args: string[]): string => {
	const result = Bun.spawnSync(["git", ...args], { stderr: "inherit" });
	if (!result.success) throw new Error(`git ${args.join(" ")} failed`);
	return result.stdout.toString();
};

const biome = (files: string[], ...flags: string[]): boolean =>
	files.length === 0 ||
	Bun.spawnSync(
		[
			process.execPath,
			"x",
			"--bun",
			"biome",
			"check",
			...flags,
			"--error-on-warnings",
			"--no-errors-on-unmatched",
			"--files-ignore-unknown=true",
			...files,
		],
		{ stdio: ["inherit", "inherit", "inherit"] },
	).success;

// The file as rustfmt would write it, or undefined if rustfmt fails. The file goes through stdin:
// given a path, rustfmt also rewrites the modules it declares. `mise exec` picks the toolchain
// pinned in mise.toml, also where mise isn't activated.
const rustfmt = (source: Buffer): Buffer | undefined => {
	const result = Bun.spawnSync(
		["mise", "exec", "--", "rustfmt", "--edition", "2024"],
		{ stdin: source, stderr: "inherit" },
	);
	return result.success ? result.stdout : undefined;
};

const isRust = (file: string): boolean => file.endsWith(".rs");

const failsCheck = (file: string): boolean => {
	if (!isRust(file)) return !biome([file]);
	const source = readFileSync(file);
	return !rustfmt(source)?.equals(source);
};

const format = (files: string[]): boolean => {
	let ok = biome(files, "--write");
	for (const file of files.filter(isRust)) {
		const source = readFileSync(file);
		const formatted = rustfmt(source);
		if (formatted === undefined) {
			console.error(`rustfmt failed on ${file}`);
			ok = false;
		} else if (!formatted.equals(source)) {
			writeFileSync(file, formatted);
		}
	}
	return ok;
};

const args = process.argv.slice(2);
const unstagedList = git(
	"rev-parse",
	"--git-path",
	"stead-unstaged-files",
).trimEnd();

if (args[0] === "--record") {
	// Removed first, so that a failure leaves no earlier commit's list behind.
	rmSync(unstagedList, { force: true });
	writeFileSync(unstagedList, git("diff", "--name-only", "-z"));
} else {
	const unstaged = new Set(readFileSync(unstagedList, "utf8").split("\0"));
	// These are checked first, so that a refused commit leaves every file as it was.
	const refused = args.filter((file) => unstaged.has(file) && failsCheck(file));
	if (refused.length > 0) {
		console.error(
			[
				`Cannot format files that also have unstaged changes: ${refused.join(", ")}`,
				"The hook could move those changes to other lines, so it changed nothing.",
				"Format each file (`bunx biome check --write <file>`, or `cargo fmt`) or fix the errors above,",
				"stage what you want to commit, then commit again.",
			].join("\n"),
		);
		process.exit(1);
	}
	const fullyStaged = args.filter((file) => !unstaged.has(file));
	if (fullyStaged.length > 0) {
		const ok = format(fullyStaged);
		// Staged also when a formatter failed: formatting left unstaged would get these files
		// refused at the next commit.
		git("update-index", "--", ...fullyStaged);
		if (!ok) process.exit(1);
	}
}
