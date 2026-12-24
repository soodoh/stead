import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { Tab, ThreadLayout } from "../src/generated/protocol.ts";

const GOLDEN_FILE = resolve(
	import.meta.dir,
	"../../../crates/stead-protocol/tests/golden/layout/unknown_tabs.json",
);

test("a Tab of an unknown kind keeps its JSON when a client moves it", () => {
	const golden = readFileSync(GOLDEN_FILE, "utf8");
	const layout: ThreadLayout = JSON.parse(golden);
	const [browser, ...others] = layout.tabs;
	if (browser === undefined) {
		throw new Error("the golden layout has no Tabs");
	}
	const moved: ThreadLayout = { ...layout, tabs: [...others, browser] };

	// Written out as a `Tab`, so `bun run typecheck` checks that the type takes any JSON.
	const expected: Tab = {
		id: "tab_01",
		kind: "browser",
		name: 7,
		root: { pane: "trm_01" },
		tabs: [{ scroll: 0.1, url: "http://localhost:3000/" }, null],
		zoom: 1,
	};
	expect(JSON.parse(JSON.stringify(moved)).tabs.at(-1)).toEqual(expected);
});
