import { afterAll, beforeAll, expect, test } from "bun:test";
import {
	cpSync,
	mkdtempSync,
	readFileSync,
	realpathSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { stageTsc } from "./dist-tsc.ts";

const ROOT = resolve(import.meta.dir, "..");

let scratch: string;
let libexec: string;

// Copying the pinned `tsc`, its `lib.*.d.ts` files and `stead.d.ts` can exceed Bun's 5s default hook timeout under I/O load.
beforeAll(() => {
	// macOS has a link to its temporary directory, and `tsc` names files relative to the real path.
	scratch = mkdtempSync(join(realpathSync(tmpdir()), "dist-tsc-"));
	libexec = join(scratch, "libexec/stead");
	stageTsc(libexec);
}, 30_000);

afterAll(() => rmSync(scratch, { recursive: true, force: true }));

const tsc = (...args: string[]): string => {
	// Without an environment, so that it can't find a Node or another TypeScript.
	const { stdout } = Bun.spawnSync([join(libexec, "tsc"), ...args], {
		cwd: scratch,
		env: {},
	});
	return stdout.toString().trim();
};

test("the staged tsc is the pinned one", () => {
	const manifest = join(ROOT, "node_modules/typescript/package.json");
	const { version } = JSON.parse(readFileSync(manifest, "utf8"));
	expect(tsc("--version")).toBe(`Version ${version}`);
});

test("it checks Workflows against the types that are staged beside it", () => {
	const workflows = join(scratch, "workflows");
	cpSync(join(ROOT, "packages/workflow/examples"), workflows, {
		recursive: true,
	});
	writeFileSync(join(workflows, "wrong.ts"), "export const n: number = '';\n");
	// Close to what Steady checks with: `compiler_options` in stead-daemon's workflows/editor.rs.
	const config = {
		compilerOptions: {
			lib: ["esnext"],
			target: "esnext",
			module: "preserve",
			types: [],
			strict: true,
			noEmit: true,
			allowImportingTsExtensions: true,
		},
		include: ["workflows", "libexec/stead/stead.d.ts"],
	};
	writeFileSync(join(scratch, "tsconfig.json"), JSON.stringify(config));
	expect(tsc("--pretty", "false", "--project", scratch)).toBe(
		"workflows/wrong.ts(1,14): error TS2322: Type 'string' is not assignable to type 'number'.",
	);
});
