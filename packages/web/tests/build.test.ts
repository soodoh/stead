import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { buildWeb } from "../build.ts";

/** In the Rust grammar of the highlighter, and nowhere else in the app. */
const GRAMMAR_TEXT = "macro_rules";

/** A chunk that another one imports before it runs, as opposed to with `import()`. */
const STATIC_IMPORT = /(?:\bfrom|\bimport)\s*["']([^"']+\.js)["']/g;

describe("web build", () => {
	let outdir: string;

	beforeAll(async () => {
		outdir = mkdtempSync(join(tmpdir(), "stead-web-"));
		await buildWeb(outdir);
	});

	afterAll(() => {
		rmSync(outdir, { recursive: true, force: true });
	});

	test("leaves code highlighting out of what the page loads first", () => {
		const assets = join(outdir, "assets");
		const read = (name: string) => readFileSync(join(assets, name), "utf8");
		const html = readFileSync(join(outdir, "index.html"), "utf8");

		const initial = new Set(
			[...html.matchAll(/["']\/assets\/([^"']+\.js)["']/g)].map(
				(match) => match[1] as string,
			),
		);
		expect(initial.size).toBeGreaterThan(0);
		// A Set grows as it is walked, so this reaches the imports of imports.
		for (const name of initial) {
			for (const match of read(name).matchAll(STATIC_IMPORT)) {
				initial.add(basename(match[1] as string));
			}
		}

		const holding = readdirSync(assets).filter(
			(name) => name.endsWith(".js") && read(name).includes(GRAMMAR_TEXT),
		);
		expect(holding.length).toBeGreaterThan(0);
		expect(holding.filter((name) => initial.has(name))).toEqual([]);
	});
});
