#!/usr/bin/env bun
// Puts what Steady type-checks Workflows with into a release's `libexec/stead/` (ADR 0016): the
// pinned TypeScript's `tsc` with its `lib.*.d.ts` files, which it finds beside itself, and the types
// of the `stead` module. The `tsc` is the one for the machine that this runs on.
// Usage: bun scripts/dist-tsc.ts <libexec-dir> (or `mise run dist:tsc <libexec-dir>`)
import {
	copyFileSync,
	existsSync,
	mkdirSync,
	readdirSync,
	realpathSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";

const ROOT = resolve(import.meta.dir, "..");

/** The directory of the pinned `tsc`. TypeScript's own package only has a script that runs it. */
const tscDir = (): string => {
	const typescript = realpathSync(join(ROOT, "node_modules/typescript"));
	const name = `typescript-${process.platform}-${process.arch}`;
	const dir = join(dirname(typescript), "@typescript", name, "lib");
	if (!existsSync(join(dir, "tsc"))) {
		throw new Error(`there is no tsc in ${dir}; run \`bun install\``);
	}
	return dir;
};

export const stageTsc = (libexec: string): void => {
	mkdirSync(libexec, { recursive: true });
	const from = tscDir();
	const isPartOfTsc = (name: string) =>
		name === "tsc" || /^lib\..*ts$/.test(name);
	for (const name of readdirSync(from).filter(isPartOfTsc)) {
		copyFileSync(join(from, name), join(libexec, name));
	}
	const types = join(ROOT, "packages/workflow/src/stead.d.ts");
	copyFileSync(types, join(libexec, "stead.d.ts"));
};

if (import.meta.main) {
	const [libexec, ...rest] = process.argv.slice(2);
	if (libexec === undefined || rest.length > 0) {
		console.error("usage: bun scripts/dist-tsc.ts <libexec-dir>");
		process.exit(2);
	}
	stageTsc(libexec);
}
