import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { CodecError, decodeFrame, encodeFrame } from "../src/codec.ts";
import { decodeEntry, decodeItem } from "../src/decode.ts";
import { fold, foldEntries, itemsFromSnapshot } from "../src/fold.ts";
import type {
	Attachment,
	Entry,
	EntryBody,
	InterruptReason,
	Item,
	ItemStatus,
	Origin,
	Patch,
	Resolution,
	Todo,
	TodoStatus,
	ToolAttachment,
	ToolKind,
	TurnOutcome,
} from "../src/generated/protocol.ts";

const GOLDEN_DIR = resolve(
	import.meta.dir,
	"../../../crates/stead-protocol/tests/golden/thread_log",
);

const TIMESTAMP = "2026-12-18T09:30:00.000Z";

type CommonKey =
	| "id"
	| "turn_id"
	| "scope"
	| "session_index"
	| "anchor"
	| "origin"
	| "rewound_by"
	| "resolution";

/** The kind-specific fields of each kind of item. */
type ItemKind = Item extends infer I
	? I extends Item
		? Omit<I, CommonKey>
		: never
	: never;

function makeItem(
	id: string,
	kind: ItemKind,
	common?: Partial<Pick<Item, Exclude<CommonKey, "id">>>,
): Item {
	return {
		id,
		session_index: common?.session_index ?? 0,
		origin: common?.origin ?? "live",
		...(common?.turn_id != null ? { turn_id: common.turn_id } : {}),
		...(common?.scope != null ? { scope: common.scope } : {}),
		...(common?.anchor != null ? { anchor: common.anchor } : {}),
		...(common?.rewound_by != null ? { rewound_by: common.rewound_by } : {}),
		...(common?.resolution != null ? { resolution: common.resolution } : {}),
		...kind,
	} as Item;
}

/** Every kind added in M2, once. */
const M2_KINDS: readonly ItemKind[] = [
	{
		type: "fork_origin",
		parent_thread_id: "parent",
		parent_item_id: "there",
	},
	{
		type: "approval_request",
		request_id: "req-1",
		call_id: "toolu_1",
		tool_name: "Bash",
		tool_kind: "command",
		input: { command: "cargo publish" },
		title: "cargo publish",
		can_always_allow: false,
	},
	{
		type: "question",
		request_id: "req-2",
		prompts: [
			{
				id: "1",
				header: "Database",
				text: "Which database?",
				choices: [
					{
						id: "sqlite",
						label: "SQLite",
						description: "In memory",
						preview: "`sqlite::memory:`",
					},
					{ id: "postgres", label: "Postgres" },
				],
				multi_select: true,
				free_text: false,
				required: true,
				default: { type: "choices", choices: ["sqlite"] },
				min_choices: 1,
				max_choices: 2,
			},
			{
				id: "2",
				text: "Which name?",
				choices: [],
				multi_select: false,
				free_text: true,
				required: false,
				default: { type: "text", text: "stead" },
			},
		],
		blocking: false,
	},
	{ type: "plan", text: "1. Fix it" },
	{ type: "todo_list", todos: [{ text: "Fix it", status: "pending" }] },
	{ type: "turn_diff", start_ref: "refs/start", end_ref: "refs/end" },
	{ type: "context_usage", used_tokens: 10, window_tokens: 100 },
	{
		type: "subagent_started",
		subagent_id: "reviewer",
		description: "Review the diff",
		harness_ids: ["toolu_2", "task-1"],
		model: "claude-haiku-5-5",
		prompt: "Check edge cases",
		status: "in_progress",
	},
	{
		type: "handoff",
		from_session_index: 0,
		to_session_index: 1,
		reason: "recovery",
		digest_tokens: 900,
	},
	{ type: "rewind", rewind_id: "rewind-1", target_item_id: "say" },
	{ type: "fresh_session" },
	{
		type: "profile_changed",
		from_profile: "claude",
		to_profile: "pi",
		switch: "handoff",
	},
	{ type: "external_catch_up" },
	{ type: "thread_link", thread_id: "child", relation: "delegated" },
	{ type: "notice", level: "info", text: "Harness 2.0 is untested" },
];

function assistant(text: string) {
	return { type: "assistant_message" as const, text };
}

function toolCall(output: string, status: ItemStatus) {
	return {
		type: "tool_call" as const,
		call_id: "toolu_1",
		tool_name: "Bash",
		tool_kind: "command" as const,
		input: { command: "cargo test" },
		title: "cargo test",
		output,
		status,
	};
}

function createBody(item: Item): EntryBody {
	return { type: "create", item };
}

function patchBody(itemId: string, patch: Patch): EntryBody {
	return { type: "patch", item_id: itemId, patch };
}

function foldBodies(bodies: EntryBody[]): Item[] {
	const entries: Entry[] = bodies.map((body, idx) => ({
		seq: idx + 1,
		timestamp: TIMESTAMP,
		body,
	}));
	return foldEntries([], entries);
}

describe("fold (worked examples)", () => {
	test("streamed text appends to an assistant message and reasoning", () => {
		const items = foldBodies([
			createBody(makeItem("think", { type: "reasoning", text: "" })),
			createBody(makeItem("say", assistant("I'll"))),
			patchBody("think", { type: "append_text", text: "The test" }),
			patchBody("say", { type: "append_text", text: " run" }),
			patchBody("think", { type: "append_text", text: " expects 3." }),
			patchBody("say", { type: "append_text", text: " the tests." }),
		]);

		expect(items).toEqual([
			makeItem("think", { type: "reasoning", text: "The test expects 3." }),
			makeItem("say", assistant("I'll run the tests.")),
		]);
	});

	test("a tool call streams output and changes status", () => {
		const items = foldBodies([
			createBody(makeItem("call", toolCall("", "pending"))),
			patchBody("call", { type: "set_status", status: "in_progress" }),
			patchBody("call", {
				type: "append_output",
				output: "running 3 tests\n",
			}),
			patchBody("call", {
				type: "append_output",
				output: "test result: ok\n",
			}),
			patchBody("call", { type: "set_status", status: "completed" }),
		]);

		expect(items).toEqual([
			makeItem(
				"call",
				toolCall("running 3 tests\ntest result: ok\n", "completed"),
			),
		]);
	});

	test("a tool call gains the files it returned", () => {
		const screenshot: ToolAttachment = {
			type: "content",
			content_ref: "blob-1",
			name: "image.png",
			media_type: "image/png",
			size: 348_160,
		};
		const leftOut: ToolAttachment = {
			type: "left_out",
			media_type: "image/png",
			size: 11_534_336,
		};
		const add = (...attachments: ToolAttachment[]): Patch => ({
			type: "add_attachments",
			attachments,
		});
		const items = foldBodies([
			createBody(makeItem("call", toolCall("", "in_progress"))),
			createBody(makeItem("say", assistant("Hi"))),
			patchBody("call", add()),
			patchBody("call", add(screenshot)),
			patchBody("call", add(leftOut)),
			patchBody("say", add(screenshot)),
		]);

		expect(items).toEqual([
			makeItem("call", {
				...toolCall("", "in_progress"),
				attachments: [screenshot, leftOut],
			}),
			makeItem("say", assistant("Hi")),
		]);
	});

	test("every M2 kind folds into an item", () => {
		const items = M2_KINDS.map((kind, at) => makeItem(`item-${at}`, kind));
		expect(foldBodies(items.map(createBody))).toEqual(items);
	});

	test("a plan, a todo list, and context usage are rewritten in place", () => {
		const items = foldBodies([
			createBody(makeItem("plan", { type: "plan", text: "1. Guess" })),
			createBody(makeItem("todo", { type: "todo_list", todos: [] })),
			createBody(
				makeItem("usage", {
					type: "context_usage",
					used_tokens: 10,
					window_tokens: 200,
				}),
			),
			patchBody("plan", { type: "set_plan", text: "1. Read the error" }),
			patchBody("todo", {
				type: "set_todos",
				todos: [{ text: "Fix it", status: "in_progress" }],
			}),
			patchBody("usage", {
				type: "set_context_usage",
				used_tokens: 150,
				window_tokens: 1000,
			}),
		]);

		expect(items).toEqual([
			makeItem("plan", { type: "plan", text: "1. Read the error" }),
			makeItem("todo", {
				type: "todo_list",
				todos: [{ text: "Fix it", status: "in_progress" }],
			}),
			makeItem("usage", {
				type: "context_usage",
				used_tokens: 150,
				window_tokens: 1000,
			}),
		]);
	});

	test("a Subagent's status changes on the item that started it", () => {
		const started = (status: ItemStatus) =>
			makeItem(
				"start",
				{
					type: "subagent_started",
					subagent_id: "reviewer",
					description: "Review the diff",
					harness_ids: ["toolu_1"],
					status,
				},
				{ scope: "lead" },
			);
		const items = foldBodies([
			createBody(started("in_progress")),
			patchBody("start", { type: "set_status", status: "stopped" }),
		]);

		expect(items).toEqual([started("stopped")]);
	});

	test("turn_started decodes with optional cause and context_usage with optional window_tokens", () => {
		expect(
			decodeItem({
				id: "t1",
				session_index: 0,
				origin: "live",
				type: "turn_started",
			}),
		).toEqual(makeItem("t1", { type: "turn_started" }));

		expect(
			decodeItem({
				id: "t2",
				session_index: 0,
				origin: "live",
				type: "turn_started",
				cause: { type: "message" },
			}),
		).toEqual(makeItem("t2", { type: "turn_started" }));

		expect(
			decodeItem({
				id: "t3",
				session_index: 0,
				origin: "live",
				type: "turn_started",
				cause: {
					type: "background_work",
					finished: [{ id: "bg-1", kind: "command", description: "npm test" }],
				},
			}),
		).toEqual(
			makeItem("t3", {
				type: "turn_started",
				cause: {
					type: "background_work",
					finished: [{ id: "bg-1", kind: "command", description: "npm test" }],
				},
			}),
		);

		const items = foldBodies([
			createBody(
				makeItem("usage", { type: "context_usage", used_tokens: 100 }),
			),
			patchBody("usage", {
				type: "set_context_usage",
				used_tokens: 250,
				window_tokens: 200_000,
			}),
			patchBody("usage", {
				type: "set_context_usage",
				used_tokens: 300,
			}),
		]);
		expect(items).toEqual([
			makeItem("usage", { type: "context_usage", used_tokens: 300 }),
		]);
	});

	test("a question keeps which Thread answered it", () => {
		const question = makeItem("ask", {
			type: "question",
			request_id: "r",
			prompts: [],
			blocking: true,
		});
		const resolution: Resolution = {
			answer: { type: "answered", answers: [] },
			thread_id: "parent",
		};
		const items = foldBodies([
			createBody(question),
			patchBody("ask", { type: "resolve", resolution }),
		]);

		expect(items).toEqual([{ ...question, resolution }]);
	});

	test("only a user message can be withdrawn", () => {
		const message = {
			type: "user_message" as const,
			text: "Stop that",
			attachments: [],
		};
		const items = foldBodies([
			createBody(makeItem("message", message)),
			createBody(makeItem("say", assistant("Done"))),
			patchBody("message", { type: "withdraw" }),
			patchBody("say", { type: "withdraw" }),
		]);

		expect(items).toEqual([
			makeItem("message", { ...message, withdrawn: true }),
			makeItem("say", assistant("Done")),
		]);
		expect(itemsFromSnapshot(items)).toEqual(items);
	});

	test("anchor, turn, resolution, and rewind patch any item", () => {
		const resolution: Resolution = {
			answer: { decision: "allow_once" },
			device_id: "phone",
		};
		const items = foldBodies([
			createBody(makeItem("turn", { type: "turn_started" })),
			patchBody("turn", { type: "set_anchor", anchor: "uuid-1" }),
			patchBody("turn", { type: "set_turn", turn_id: "turn-1" }),
			patchBody("turn", { type: "resolve", resolution }),
			patchBody("turn", { type: "mark_rewound", rewind_id: "rewind-1" }),
		]);

		expect(items).toEqual([
			makeItem(
				"turn",
				{ type: "turn_started" },
				{
					anchor: "uuid-1",
					turn_id: "turn-1",
					resolution,
					rewound_by: "rewind-1",
				},
			),
		]);
	});

	test("a patch for an item outside the items is ignored", () => {
		const items = foldBodies([
			createBody(makeItem("say", assistant("Hi"))),
			patchBody("older", { type: "append_text", text: "lost" }),
			patchBody("older", {
				type: "unknown",
				name: "check_step",
				raw: { type: "check_step" },
			}),
		]);

		expect(items).toEqual([makeItem("say", assistant("Hi"))]);
	});

	test("a patch that does not fit the item kind is ignored", () => {
		const items = foldBodies([
			createBody(makeItem("call", toolCall("out", "pending"))),
			createBody(makeItem("say", assistant("Hi"))),
			patchBody("call", { type: "append_text", text: "text" }),
			patchBody("say", { type: "append_output", output: "output" }),
			patchBody("say", { type: "set_status", status: "failed" }),
			patchBody("say", { type: "set_plan", text: "plan" }),
			patchBody("say", { type: "set_todos", todos: [] }),
			patchBody("say", {
				type: "set_context_usage",
				used_tokens: 1,
				window_tokens: 2,
			}),
		]);

		expect(items).toEqual([
			makeItem("call", toolCall("out", "pending")),
			makeItem("say", assistant("Hi")),
		]);
	});

	test("creating an existing item replaces it in place", () => {
		const items = foldBodies([
			createBody(makeItem("a", assistant("first"))),
			createBody(makeItem("b", assistant("second"))),
			createBody(makeItem("a", assistant("replaced"))),
		]);

		expect(items).toEqual([
			makeItem("a", assistant("replaced")),
			makeItem("b", assistant("second")),
		]);
	});

	test("an unknown patch becomes an unknown item after the others", () => {
		const recipe = makeItem(
			"recipe",
			{
				type: "unknown",
				name: "recipe",
				raw: { type: "recipe" },
			},
			{
				scope: "helper",
				session_index: 2,
				origin: "external",
				anchor: "uuid-1",
			},
		);

		const items = foldBodies([
			createBody(recipe),
			createBody(makeItem("say", assistant("Hi"))),
			patchBody("recipe", {
				type: "unknown",
				name: "check_step",
				raw: { type: "check_step", step: 0 },
			}),
		]);

		const placeholder = makeItem(
			"recipe#3",
			{
				type: "unknown",
				name: "check_step",
				raw: { type: "check_step", step: 0 },
			},
			{
				scope: "helper",
				session_index: 2,
				origin: "external",
			},
		);

		expect(items).toEqual([
			recipe,
			makeItem("say", assistant("Hi")),
			placeholder,
		]);
	});

	test("raw unknown item kinds and patches fold into unknown placeholders without error", () => {
		const rawCreateEntry = {
			seq: 1,
			timestamp: TIMESTAMP,
			turn_id: "turn-1",
			body: {
				type: "create",
				item: {
					id: "future-item",
					session_index: 1,
					origin: "live",
					type: "recipe",
					steps: ["Read", "Fix"],
				},
			},
		} as unknown as Entry;

		const rawPatchEntry = {
			seq: 2,
			timestamp: TIMESTAMP,
			turn_id: "turn-1",
			body: {
				type: "patch",
				item_id: "future-item",
				patch: {
					type: "check_step",
					step: 0,
				},
			},
		} as unknown as Entry;

		const items = foldEntries([], [rawCreateEntry, rawPatchEntry]);
		expect(items).toEqual([
			{
				id: "future-item",
				turn_id: "turn-1",
				session_index: 1,
				origin: "live",
				type: "unknown",
				name: "recipe",
				raw: { type: "recipe", steps: ["Read", "Fix"] },
			},
			{
				id: "future-item#2",
				turn_id: "turn-1",
				session_index: 1,
				origin: "live",
				type: "unknown",
				name: "check_step",
				raw: { type: "check_step", step: 0 },
			},
		]);
	});

	test("an item takes the turn_id of the entry that created it (or omits it when absent)", () => {
		const created = makeItem("say", assistant("Hi"), { turn_id: "ignored" });
		const createdNoTurn = makeItem("second", assistant("Bye"), {
			turn_id: "also-ignored",
		});

		const log: Entry[] = [
			{
				seq: 1,
				timestamp: TIMESTAMP,
				turn_id: "turn-1",
				body: createBody(created),
			},
			{
				seq: 2,
				timestamp: TIMESTAMP,
				turn_id: "turn-2",
				body: patchBody("say", {
					type: "unknown",
					name: "react",
					raw: { type: "react" },
				}),
			},
			{
				seq: 3,
				timestamp: TIMESTAMP,
				body: createBody(createdNoTurn),
			},
		];

		const items = foldEntries([], log);
		expect(items.map((it) => it.turn_id)).toEqual([
			"turn-1",
			"turn-2",
			undefined,
		]);
		expect(Object.hasOwn(items[2] as object, "turn_id")).toBe(false);
	});

	test("itemsFromSnapshot keeps the last item sharing an id at the first position", () => {
		const snapshot = itemsFromSnapshot([
			makeItem("a", assistant("first")),
			makeItem("b", assistant("second")),
			makeItem("a", assistant("replaced")),
		]);
		expect(snapshot).toEqual([
			makeItem("a", assistant("replaced")),
			makeItem("b", assistant("second")),
		]);
	});

	test("fold does not mutate previous item arrays or item objects", () => {
		const initial = fold([], {
			seq: 1,
			timestamp: TIMESTAMP,
			body: createBody(makeItem("say", assistant("Hello"))),
		});
		const afterPatch = fold(initial, {
			seq: 2,
			timestamp: TIMESTAMP,
			body: patchBody("say", { type: "append_text", text: ", world" }),
		});

		expect(initial).toEqual([makeItem("say", assistant("Hello"))]);
		expect(afterPatch).toEqual([makeItem("say", assistant("Hello, world"))]);
		expect(afterPatch).not.toBe(initial);
		expect(afterPatch[0]).not.toBe(initial[0]);
	});
});

describe("Thread log wire decoding (golden compatibility)", () => {
	test("decodes every golden entry of a known kind or patch to itself", () => {
		const names = readdirSync(GOLDEN_DIR).filter((name) =>
			/^(create|patch)_.*\.json$/.test(name),
		);
		const kinds = new Set<string>();
		for (const name of names) {
			const entry = JSON.parse(readFileSync(resolve(GOLDEN_DIR, name), "utf8"));
			expect(decodeEntry(entry), name).toEqual(entry);
			kinds.add(entry.body.item?.type ?? entry.body.patch.type);
		}
		for (const kind of M2_KINDS) {
			expect(kinds).toContain(kind.type);
		}
	});

	// The snapshot has the item fields that only the fold sets, which no entry above has.
	test("decodes every item of the golden snapshot to itself", () => {
		const items: { id: string }[] = JSON.parse(
			readFileSync(resolve(GOLDEN_DIR, "snapshot_items.json"), "utf8"),
		);
		expect(items.length).toBeGreaterThan(0);
		for (const item of items) {
			expect(decodeItem(item), item.id).toEqual(item as Item);
		}
	});

	test("rejects an M2 kind when any of its fields is missing or malformed", () => {
		const common = { id: "a", session_index: 0, origin: "live" };
		// The fields a Harness may leave out, which `null` leaves out too.
		const optional = new Set([
			"call_id",
			"from_session_index",
			"model",
			"prompt",
			"reason",
			"options",
			"window_tokens",
		]);
		for (const kind of M2_KINDS) {
			expect(decodeItem({ ...common, ...kind })).toBeDefined();
			for (const field of Object.keys(kind)) {
				if (field === "type" || optional.has(field)) {
					continue;
				}
				const { [field]: _, ...rest } = kind as Record<string, unknown>;
				const label = `${kind.type}.${field}`;
				// A question blocks unless it says otherwise.
				if (field !== "blocking") {
					expect(decodeItem({ ...common, ...rest }), label).toBeUndefined();
				}
				// Any JSON at all is an input.
				if (field !== "input") {
					const malformed = { ...common, ...rest, [field]: { not: "it" } };
					expect(decodeItem(malformed), label).toBeUndefined();
				}
			}
		}
	});

	test("a question blocks unless it says otherwise", () => {
		const question = {
			id: "a",
			session_index: 0,
			origin: "live",
			type: "question",
			request_id: "r",
			prompts: [],
		};
		expect(decodeItem(question)).toMatchObject({ blocking: true });
		expect(decodeItem({ ...question, blocking: false })).toMatchObject({
			blocking: false,
		});
		expect(decodeItem({ ...question, blocking: "no" })).toBeUndefined();
	});

	test("subagent_started preserves optional prompt and rejects non-string prompt", () => {
		const started = {
			id: "a",
			session_index: 0,
			origin: "live",
			type: "subagent_started",
			subagent_id: "reviewer",
			description: "Review the diff",
			harness_ids: ["toolu_2"],
			status: "in_progress",
		};
		expect(decodeItem(started)).not.toHaveProperty("prompt");
		expect(decodeItem({ ...started, prompt: null })).not.toHaveProperty(
			"prompt",
		);
		expect(
			decodeItem({ ...started, prompt: "Check edge cases" }),
		).toMatchObject({ prompt: "Check edge cases" });
		expect(decodeItem({ ...started, prompt: 123 })).toBeUndefined();
	});

	test("a user message is the user's unless it names Stead as its sender", () => {
		const message = {
			id: "a",
			session_index: 0,
			origin: "live",
			type: "user_message",
			text: "Hi",
			attachments: [],
		};
		const from = (sender: unknown) => decodeItem({ ...message, sender });
		const reason = { type: "interrupted_turn" };

		expect(decodeItem(message)).not.toHaveProperty("sender");
		expect(from(null)).not.toHaveProperty("sender");
		expect(from({ type: "stead", reasons: [] })).toMatchObject({
			sender: { type: "stead", reasons: [] },
		});
		// Rust leaves out an empty list too.
		expect(
			from({ type: "stead", reasons: [{ ...reason, threads: [] }] }),
		).toMatchObject({ sender: { type: "stead", reasons: [reason] } });
		for (const malformed of [
			"stead",
			{ type: "somebody", reasons: [] },
			{ type: "stead" },
			{ type: "stead", reasons: ["interrupted_turn"] },
			{ type: "stead", reasons: [{ ...reason, threads: [1] }] },
		]) {
			expect(from(malformed), JSON.stringify(malformed)).toBeUndefined();
		}
	});

	test("a stored attachment has a size and dimensions that Rust would take", () => {
		const attachment = {
			type: "content",
			content_ref: "r1",
			name: "a.png",
			media_type: "image/png",
			size: 0,
		};
		const decode = (changed: object) =>
			decodeItem({
				id: "a",
				session_index: 0,
				origin: "live",
				type: "user_message",
				text: "Hi",
				attachments: [{ ...attachment, ...changed }],
			});
		const largest = { width: 0xffff_ffff, height: 0 };

		for (const valid of [
			{},
			{ size: Number.MAX_SAFE_INTEGER, dimensions: largest },
		]) {
			expect(decode(valid)).toMatchObject({
				attachments: [{ ...attachment, ...valid }],
			});
		}
		// Rust leaves out dimensions that it doesn't have.
		expect(decode({ dimensions: null })).toMatchObject({
			attachments: [attachment],
		});
		for (const bad of [
			-1,
			1.5,
			Number.NaN,
			Number.POSITIVE_INFINITY,
			"1",
			null,
		]) {
			expect(decode({ size: bad }), `size ${bad}`).toBeUndefined();
			for (const side of ["width", "height"]) {
				const dimensions = { ...largest, [side]: bad };
				expect(decode({ dimensions }), `${side} ${bad}`).toBeUndefined();
			}
		}
		expect(decode({ size: 2 ** 53 })).toBeUndefined();
		for (const side of ["width", "height"]) {
			const dimensions = { ...largest, [side]: 2 ** 32 };
			expect(decode({ dimensions }), side).toBeUndefined();
		}
	});

	test("rejects malformed values nested in questions, todos, and M2 patches", () => {
		const common = { id: "a", session_index: 0, origin: "live" };
		const prompt = {
			id: "1",
			text: "?",
			choices: [],
			multi_select: false,
			free_text: true,
			required: false,
		};
		const question = (value: unknown) =>
			decodeItem({
				...common,
				type: "question",
				request_id: "r",
				prompts: [value],
			});
		expect(question(prompt)).toBeDefined();
		expect(question({ ...prompt, header: 1 })).toBeUndefined();
		expect(question({ ...prompt, choices: [{}] })).toBeUndefined();
		const choice = { id: "a", label: "a" };
		expect(question({ ...prompt, choices: [choice] })).toBeDefined();
		for (const malformed of [
			{ id: undefined },
			{ free_text: undefined },
			{ required: undefined },
			{ default: "a" },
			{ default: { type: "text" } },
			{ default: { type: "choices", choices: [1] } },
			{ min_choices: -1 },
			{ max_choices: "2" },
			{ choices: [{ ...choice, id: 1 }] },
			{ choices: [{ ...choice, description: 1 }] },
			{ choices: [{ ...choice, preview: 1 }] },
		]) {
			expect(
				question({ ...prompt, ...malformed }),
				JSON.stringify(malformed),
			).toBeUndefined();
		}

		const entry = (patch: unknown) =>
			decodeEntry({
				seq: 1,
				timestamp: TIMESTAMP,
				body: { type: "patch", item_id: "a", patch },
			});
		for (const patch of [
			{ type: "set_plan" },
			{ type: "set_todos", todos: [{ text: "a", status: "failed" }] },
			{ type: "set_context_usage", used_tokens: -1, window_tokens: 1 },
			{ type: "set_context_usage", used_tokens: 1, window_tokens: -1 },
			{ type: "set_context_usage", used_tokens: 1, window_tokens: "bad" },
		]) {
			expect(entry(patch), JSON.stringify(patch)).toBeUndefined();
		}
	});

	test("decodes unknown_item_kind golden entry into an unknown Item placeholder", () => {
		const rawEntry = JSON.parse(
			readFileSync(resolve(GOLDEN_DIR, "unknown_item_kind.json"), "utf8"),
		);
		const expectedEntry = JSON.parse(
			readFileSync(
				resolve(GOLDEN_DIR, "unknown_item_kind.reencoded.json"),
				"utf8",
			),
		);

		const decoded = decodeFrame(
			JSON.stringify({
				type: "thread_log_entry",
				subscription_id: 1,
				cursor: { epoch: "01KCRT0000EP0CH00000000001", seq: 13 },
				entry: rawEntry,
			}),
		);
		expect(decoded).toEqual({
			kind: "control",
			frame: {
				type: "thread_log_entry",
				subscription_id: 1,
				cursor: { epoch: "01KCRT0000EP0CH00000000001", seq: 13 },
				entry: expectedEntry,
			},
		});
	});

	test("decodes unknown_patch golden entry into an unknown Patch placeholder", () => {
		const rawEntry = JSON.parse(
			readFileSync(resolve(GOLDEN_DIR, "unknown_patch.json"), "utf8"),
		);
		const expectedEntry = JSON.parse(
			readFileSync(resolve(GOLDEN_DIR, "unknown_patch.reencoded.json"), "utf8"),
		);

		const decoded = decodeFrame(
			JSON.stringify({
				type: "thread_log_entry",
				subscription_id: 1,
				cursor: { epoch: "01KCRT0000EP0CH00000000001", seq: 14 },
				entry: rawEntry,
			}),
		);
		expect(decoded).toEqual({
			kind: "control",
			frame: {
				type: "thread_log_entry",
				subscription_id: 1,
				cursor: { epoch: "01KCRT0000EP0CH00000000001", seq: 14 },
				entry: expectedEntry,
			},
		});
	});

	test("decodes unknown item kinds inside thread_log_snapshot_chunk frames", () => {
		const decoded = decodeFrame(
			JSON.stringify({
				type: "thread_log_snapshot_chunk",
				subscription_id: 1,
				items: [
					{
						id: "item-1",
						turn_id: "turn-1",
						session_index: 0,
						origin: "live",
						type: "future_widget",
						count: 42,
					},
				],
			}),
		);
		expect(decoded).toEqual({
			kind: "control",
			frame: {
				type: "thread_log_snapshot_chunk",
				subscription_id: 1,
				items: [
					{
						id: "item-1",
						turn_id: "turn-1",
						session_index: 0,
						origin: "live",
						type: "unknown",
						name: "future_widget",
						raw: { type: "future_widget", count: 42 },
					},
				],
			},
		});
	});

	test("rejects a known item kind or known patch with malformed fields", () => {
		const badItemFrame = JSON.stringify({
			type: "thread_log_entry",
			subscription_id: 1,
			cursor: { epoch: "01KCRT0000EP0CH00000000001", seq: 1 },
			entry: {
				seq: 1,
				timestamp: TIMESTAMP,
				body: {
					type: "create",
					item: {
						id: "a",
						session_index: 0,
						origin: "live",
						type: "reasoning",
						// missing required `text`
					},
				},
			},
		});
		expect(() => decodeFrame(badItemFrame)).toThrow(CodecError);

		const badPatchFrame = JSON.stringify({
			type: "thread_log_entry",
			subscription_id: 1,
			cursor: { epoch: "01KCRT0000EP0CH00000000001", seq: 2 },
			entry: {
				seq: 2,
				timestamp: TIMESTAMP,
				body: {
					type: "patch",
					item_id: "a",
					patch: {
						type: "set_status",
						status: "not_a_real_status",
					},
				},
			},
		});
		expect(() => decodeFrame(badPatchFrame)).toThrow(CodecError);
	});
});

// Deterministic PRNG (Mulberry32) for property tests matching stead-protocol's Seam 2.
class Rng {
	private state: number;

	constructor(seed: number) {
		this.state = seed >>> 0;
	}

	nextU32(): number {
		this.state = (this.state + 0x6d2b_79f5) >>> 0;
		let t = Math.imul(this.state ^ (this.state >>> 15), 1 | this.state);
		t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
		return (t ^ (t >>> 14)) >>> 0;
	}

	int(minInclusive: number, maxExclusive: number): number {
		return minInclusive + (this.nextU32() % (maxExclusive - minInclusive));
	}

	bool(): boolean {
		return (this.nextU32() & 1) === 1;
	}

	pick<T>(values: readonly T[]): T {
		const chosen = values[this.int(0, values.length)];
		if (chosen === undefined) {
			throw new Error("cannot pick from empty array");
		}
		return chosen;
	}

	optional<T>(make: () => T): T | undefined {
		return this.bool() ? make() : undefined;
	}

	text(): string {
		const alphabet = "abcdef \n";
		const len = this.int(0, 7);
		let out = "";
		for (let i = 0; i < len; i++) {
			out += alphabet[this.int(0, alphabet.length)];
		}
		return out;
	}
}

const POOL_IDS = ["a", "b", "c", "d"] as const;
const ORIGINS: readonly Origin[] = ["live", "external", "migrated"];
const TOOL_KINDS: readonly ToolKind[] = [
	"command",
	"edit",
	"read",
	"search",
	"mcp",
	"other",
];
const STATUSES: readonly ItemStatus[] = [
	"pending",
	"in_progress",
	"completed",
	"failed",
	"stopped",
];
const TODO_STATUSES: readonly TodoStatus[] = [
	"pending",
	"in_progress",
	"completed",
];
const INTERRUPT_REASONS: readonly InterruptReason[] = [
	"user",
	"steady_restart",
	"holder_lost",
];

function genResolution(rng: Rng): Resolution {
	const deviceId = rng.optional(() => rng.text());
	const threadId = rng.optional(() => rng.text());
	return {
		answer: rng.text(),
		...(deviceId !== undefined ? { device_id: deviceId } : {}),
		...(threadId !== undefined ? { thread_id: threadId } : {}),
	};
}

function genTodos(rng: Rng): Todo[] {
	return Array.from({ length: rng.int(0, 3) }, () => ({
		text: rng.text(),
		status: rng.pick(TODO_STATUSES),
	}));
}

function genToolAttachments(rng: Rng): ToolAttachment[] {
	return Array.from({ length: rng.int(0, 3) }, () =>
		rng.bool()
			? { type: "left_out", media_type: "image/png", size: rng.int(0, 99) }
			: {
					type: "content",
					content_ref: rng.text(),
					name: rng.text(),
					media_type: "image/png",
					size: rng.int(0, 99),
				},
	);
}

function genItem(rng: Rng): Item {
	const common = {
		turn_id: rng.optional(() => rng.text()),
		scope: rng.optional(() => rng.text()),
		session_index: rng.int(0, 3),
		anchor: rng.optional(() => rng.text()),
		origin: rng.pick(ORIGINS),
		rewound_by: rng.optional(() => rng.text()),
		resolution: rng.optional(() => genResolution(rng)),
	};
	const id = rng.pick(POOL_IDS);
	const kindChoice = rng.int(0, 12);
	switch (kindChoice) {
		case 0:
			return makeItem(id, { type: "turn_started" }, common);
		case 1: {
			const outcomeChoice = rng.int(0, 3);
			const outcome: TurnOutcome =
				outcomeChoice === 0
					? { type: "completed" }
					: outcomeChoice === 1
						? { type: "failed" }
						: { type: "interrupted", reason: rng.pick(INTERRUPT_REASONS) };
			return makeItem(id, { type: "turn_finished", outcome }, common);
		}
		case 2: {
			const count = rng.int(0, 3);
			const attachments: Attachment[] = [];
			for (let i = 0; i < count; i++) {
				attachments.push(
					rng.bool()
						? { type: "path", path: rng.text() }
						: {
								type: "content",
								content_ref: rng.text(),
								name: rng.text(),
								media_type: "image/png",
								size: rng.int(0, 99),
								...(rng.bool()
									? { dimensions: { width: rng.int(1, 9), height: 2 } }
									: {}),
							},
				);
			}
			return makeItem(
				id,
				{ type: "user_message", text: rng.text(), attachments },
				common,
			);
		}
		case 3:
			return makeItem(
				id,
				{ type: "assistant_message", text: rng.text() },
				common,
			);
		case 4:
			return makeItem(id, { type: "reasoning", text: rng.text() }, common);
		case 5: {
			const command = rng.text();
			const attachments = genToolAttachments(rng);
			return makeItem(
				id,
				{
					type: "tool_call",
					call_id: "call",
					tool_name: "Bash",
					tool_kind: rng.pick(TOOL_KINDS),
					input: { command },
					title: command,
					output: rng.text(),
					...(attachments.length > 0 ? { attachments } : {}),
					status: rng.pick(STATUSES),
				},
				common,
			);
		}
		case 6:
		case 7:
			return makeItem(id, rng.pick(M2_KINDS), common);
		case 8:
			return makeItem(id, { type: "plan", text: rng.text() }, common);
		case 9:
			return makeItem(id, { type: "todo_list", todos: genTodos(rng) }, common);
		case 10: {
			const windowTokens = rng.optional(() => rng.nextU32());
			return makeItem(
				id,
				{
					type: "context_usage",
					used_tokens: rng.nextU32(),
					...(windowTokens !== undefined
						? { window_tokens: windowTokens }
						: {}),
				},
				common,
			);
		}
		default: {
			const name = rng.pick(["recipe", "riddle"] as const);
			const n = rng.int(-1000, 1000);
			return makeItem(
				id,
				{ type: "unknown", name, raw: { type: name, n } },
				common,
			);
		}
	}
}

function genPatch(rng: Rng): Patch {
	switch (rng.int(0, 13)) {
		case 13:
			return { type: "add_attachments", attachments: genToolAttachments(rng) };
		case 12:
			return { type: "withdraw" };
		case 0:
			return { type: "append_text", text: rng.text() };
		case 1:
			return { type: "append_output", output: rng.text() };
		case 2:
			return { type: "set_status", status: rng.pick(STATUSES) };
		case 3:
			return { type: "set_anchor", anchor: rng.text() };
		case 4:
			return { type: "resolve", resolution: genResolution(rng) };
		case 5:
			return { type: "mark_rewound", rewind_id: rng.text() };
		case 6:
			return { type: "set_turn", turn_id: rng.text() };
		case 7:
			return { type: "set_plan", text: rng.text() };
		case 8:
			return { type: "set_todos", todos: genTodos(rng) };
		case 9: {
			const windowTokens = rng.optional(() => rng.nextU32());
			return {
				type: "set_context_usage",
				used_tokens: rng.nextU32(),
				...(windowTokens !== undefined ? { window_tokens: windowTokens } : {}),
			};
		}
		default: {
			const n = rng.int(-1000, 1000);
			return {
				type: "unknown",
				name: "check_step",
				raw: { type: "check_step", n },
			};
		}
	}
}

function genLog(rng: Rng): Entry[] {
	const len = rng.int(0, 40);
	const log: Entry[] = [];
	for (let i = 0; i < len; i++) {
		const turnId = rng.optional(() => rng.text());
		const body: EntryBody = rng.bool()
			? { type: "create", item: genItem(rng) }
			: { type: "patch", item_id: rng.pick(POOL_IDS), patch: genPatch(rng) };
		log.push({
			seq: i + 1,
			timestamp: TIMESTAMP,
			...(turnId !== undefined ? { turn_id: turnId } : {}),
			body,
		});
	}
	return log;
}

describe("fold properties (#92 seam 2)", () => {
	test("applying entries one at a time or via a snapshot at any split gives the same items", () => {
		const rng = new Rng(0x5eed_0335);
		const CASES = 300;

		for (let c = 0; c < CASES; c++) {
			const log = genLog(rng);
			const split = rng.int(0, log.length + 1);

			const oneAtATime = log.reduce<Item[]>(
				(items, entry) => fold(items, entry),
				[],
			);

			const before = log
				.slice(0, split)
				.reduce<Item[]>((items, entry) => fold(items, entry), []);

			// Round-trip the snapshot over the wire as a snapshot chunk, matching Steady -> client.
			const wireSnapshot = encodeFrame({
				kind: "control",
				frame: {
					type: "thread_log_snapshot_chunk",
					subscription_id: 1,
					items: before,
				},
			});
			const decodedSnapshot = decodeFrame(wireSnapshot);
			expect(decodedSnapshot.kind).toBe("control");
			if (
				decodedSnapshot.kind !== "control" ||
				decodedSnapshot.frame.type !== "thread_log_snapshot_chunk"
			) {
				throw new Error("unexpected decoded frame");
			}
			const snapshot = itemsFromSnapshot(decodedSnapshot.frame.items);

			const resumed = log
				.slice(split)
				.reduce<Item[]>((items, entry) => fold(items, entry), snapshot);

			expect(
				resumed,
				`case ${c} (len=${log.length}, split=${split}) diverged`,
			).toEqual(oneAtATime);
		}
	});

	test("every generated entry survives wire encodeFrame/decodeFrame unchanged", () => {
		const rng = new Rng(0x5eed_cafe);
		const CASES = 100;

		for (let c = 0; c < CASES; c++) {
			const log = genLog(rng);
			for (const entry of log) {
				const frame = {
					kind: "control" as const,
					frame: {
						type: "thread_log_entry" as const,
						subscription_id: 1,
						cursor: {
							epoch: "01KCRT0000EP0CH00000000001",
							seq: entry.seq,
						},
						entry,
					},
				};
				const wire = encodeFrame(frame);
				const decoded = decodeFrame(wire);
				expect(decoded).toEqual(frame);
			}
		}
	});
});

describe("__proto__ keys in JSON values", () => {
	const json = '{"__proto__":{"a":1}}';

	test("survive decoding a tool call input and an unknown item", () => {
		const common = { id: "i1", session_index: 0, origin: "live" };
		const call = decodeItem({
			...common,
			type: "tool_call",
			call_id: "c1",
			tool_name: "t",
			tool_kind: "command",
			title: "t",
			output: "",
			status: "pending",
			input: JSON.parse(json),
		});
		expect(JSON.stringify(call)).toContain(`"input":${json}`);

		const unknown = decodeItem(
			JSON.parse(
				'{"id":"i1","session_index":0,"origin":"live","type":"recipe","__proto__":{"a":1}}',
			),
		);
		expect(JSON.stringify(unknown)).toContain('"__proto__":{"a":1}');
	});

	test("survive folding an item built directly with an unrecognized shape", () => {
		const item = JSON.parse(
			'{"id":"i1","session_index":0,"origin":"live","type":"recipe","__proto__":{"a":1}}',
		) as Item;
		expect(JSON.stringify(itemsFromSnapshot([item]))).toContain(
			'"__proto__":{"a":1}',
		);
	});
});
