import { expect, test } from "bun:test";
import { checkResponseWaits } from "./check-response-waits.ts";

const FILE = "crates/stead-cli/tests/pages.rs";

/** Runs the check on one test file that holds `lines`. */
const check = (...lines: string[]): string[] =>
	checkResponseWaits({
		files: [FILE],
		read: () => lines.join("\n"),
	});

const reported = (line: number) =>
	expect.stringMatching(
		new RegExp(`^${FILE}:${line}: .*driver\\.wait_for_response\\(\\)`),
	);

test("a bare wait on one line is reported with its file and line", () => {
	expect(
		check(
			"fn a() {",
			"    driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));",
			"}",
		),
	).toEqual([reported(2)]);
});

test("a bare wait split over several lines is reported where it starts", () => {
	expect(
		check(
			"fn a() {",
			"    driver.wait_for(|event| {",
			"        matches!(",
			"            event,",
			"            ClientEvent::Response { .. }",
			"        )",
			"    });",
			"    driver.wait_for(",
			"        |e: &ClientEvent| matches!(e, ClientEvent::Response { .. },),",
			"    );",
			"}",
		),
	).toEqual([reported(2), reported(9)]);
});

test("a bare predicate that a wait can be given by name is reported", () => {
	expect(
		check(
			"fn is_response(event: &ClientEvent) -> bool {",
			"    matches!(event, ClientEvent::Response { .. })",
			"}",
			"fn a() {",
			"    let is_answer = |event: &ClientEvent| matches!(event, ClientEvent::Response { .. });",
			"}",
		),
	).toEqual([reported(1), reported(5)]);
});

test("a bare matches! after || is reported, as a view response satisfies that wait too", () => {
	expect(
		check(
			"driver.wait_for(|e| is_index(e) || matches!(e, ClientEvent::Response { .. }));",
		),
	).toEqual([reported(1)]);
});

test("a wait that matches a specific outcome is accepted", () => {
	expect(
		check(
			"driver.wait_for(|event| {",
			"    matches!(",
			"        event,",
			"        ClientEvent::Response {",
			"            outcome: Outcome::Error(_),",
			"            ..",
			"        }",
			"    )",
			"});",
		),
	).toEqual([]);
});

test("a wait with another condition is accepted", () => {
	expect(
		check(
			"driver.wait_for(|event| {",
			"    matches!(event, ClientEvent::Response { .. }) && !is_view_response(event)",
			"});",
		),
	).toEqual([]);
});

test.each([
	[
		"above the wait",
		[
			"fn a() {",
			"    // bare-response-wait: the view response is the one awaited.",
			"    driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));",
			"}",
		],
	],
	[
		"above a wait that is split",
		[
			"fn a() {",
			"    // bare-response-wait: the loop looks at the screen again,",
			"    // so any response will do.",
			"    driver.wait_for(",
			"        |event| matches!(event, ClientEvent::Response { .. }),",
			"    );",
			"}",
		],
	],
	[
		"after the wait, on its line",
		[
			"driver.wait_for(|e| matches!(e, ClientEvent::Response { .. })); // bare-response-wait: any",
		],
	],
])("a bare wait with the reason comment %s is accepted", (_, lines) => {
	expect(check(...lines)).toEqual([]);
});

test.each([
	["without a reason", ["// bare-response-wait:", "x();"]],
	["of another statement", ["x(); // bare-response-wait: for x"]],
	[
		"further up",
		["// bare-response-wait: for x", "driver.key(KeyCode::Enter);"],
	],
])("a reason comment %s does not excuse a bare wait", (_, before) => {
	expect(
		check(
			...before,
			"driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));",
		),
	).toEqual([reported(before.length + 1)]);
});

test("a wait that is only in a comment or a string is accepted", () => {
	expect(
		check(
			"// driver.wait_for(|event| matches!(event, ClientEvent::Response { .. }));",
			'let text = "|event| matches!(event, ClientEvent::Response { .. })";',
		),
	).toEqual([]);
});

test("finding no test files is reported, so that a move can't switch the check off", () => {
	expect(checkResponseWaits({ files: [], read: () => "" })).toEqual([
		expect.stringContaining("no file matches crates/stead-cli/tests/**/*.rs"),
	]);
});
