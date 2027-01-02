#!/usr/bin/env bun
// `stead`'s TUI sends requests by itself, such as `view_activity` and `directory_suggest`, so a test
// that waits for any `ClientEvent::Response` can get the answer to one of those, and assert too early
// now and then. This fails on a closure or function in crates/stead-cli/tests whose whole body is
// `matches!(event, ClientEvent::Response { .. })`, and on one where that `matches!` follows `||`,
// which such an answer satisfies too. A wait that does mean any response says why in a
// `// bare-response-wait: <reason>` comment above it or at the end of its line.
// Usage: bun scripts/check-response-waits.ts [repo-root]
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { stripRustComments } from "./check-stress.ts";

const TESTS = "crates/stead-cli/tests/**/*.rs";

// From the end of a closure's parameters, or a predicate's return type, to the end of a body that
// is the bare `matches!` alone.
const BARE_WAIT =
	/(?:\|\s*(?:->\s*bool\s*)?\{?|->\s*bool\s*\{)\s*matches!\s*\(\s*[&*]*\w+\s*,\s*(?:stead_client::)?ClientEvent::Response\s*\{\s*\.\.\s*\}\s*,?\s*\)(?=\s*[}),;])/g;

const REASON = /\/\/[ \t]*bare-response-wait:[ \t]*\S/;

/** Whether the statement of `source` that holds `start` to `end` gives the reason for its wait. */
const hasReason = (
	source: string,
	code: string,
	start: number,
	end: number,
): boolean => {
	const before = code.slice(0, start);
	const boundary = Math.max(
		...[";", "{", "}"].map((c) => before.lastIndexOf(c)),
	);
	let from = boundary + 1;
	// A comment at the end of the line before belongs to what is on that line.
	const newline = source.indexOf("\n", from);
	if (boundary >= 0 && newline >= 0 && newline < start) from = newline;
	const lineEnd = source.indexOf("\n", end);
	return REASON.test(
		source.slice(from, lineEnd === -1 ? source.length : lineEnd),
	);
};

export const checkResponseWaits = ({
	files,
	read,
}: {
	files: string[];
	read: (file: string) => string;
}): string[] => {
	if (files.length === 0) return [`no file matches ${TESTS}`];
	return files.flatMap((file) => {
		const source = read(file);
		const code = stripRustComments(source).withoutStrings;
		return [...code.matchAll(BARE_WAIT)]
			.filter(
				(match) =>
					!hasReason(source, code, match.index, match.index + match[0].length),
			)
			.map((match) => {
				const line = code.slice(0, match.index).split("\n").length;
				return `${file}:${line}: a bare ClientEvent::Response wait can get the answer to a request that the TUI sends by itself, such as view_activity; use driver.wait_for_response(), or say why any response will do in a "// bare-response-wait: <reason>" comment`;
			});
	});
};

if (import.meta.main) {
	const root = resolve(process.argv[2] ?? join(import.meta.dir, ".."));
	const errors = checkResponseWaits({
		files: [...new Bun.Glob(TESTS).scanSync(root)].sort(),
		read: (file) => readFileSync(join(root, file), "utf8"),
	});
	for (const error of errors) {
		console.error(`check-response-waits: ${error}`);
	}
	if (errors.length > 0) {
		console.error(`check-response-waits: ${errors.length} problem(s) found`);
		process.exit(1);
	}
	console.log("check-response-waits: no bare ClientEvent::Response waits");
}
