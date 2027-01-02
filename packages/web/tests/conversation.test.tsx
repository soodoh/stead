import { afterEach, describe, expect, test } from "bun:test";
import type { IndexRecord, Item, Request } from "@stead/client";
import {
	act,
	FakeSteady,
	type FakeSteadyConnection,
	fireEvent,
	renderApp,
	TEST_ORIGIN,
	waitFor,
} from "./harness.tsx";

const ENV_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const THREAD_ID = "01KCRT0000THREAD0000000001";
const CONVERSATION_URL = `/e/${ENV_ID}/t/${THREAD_ID}`;

/** An item with the fields every kind has. */
function item(id: string, kind: ItemBody, extra?: Partial<Item>): Item {
	return {
		id,
		session_index: 0,
		origin: "live",
		...extra,
		...kind,
	} as Item;
}

type ItemBody = Record<string, unknown> & { type: Item["type"] };

function user(id: string, text: string): Item {
	return item(id, { type: "user_message", text, attachments: [] });
}

function assistant(id: string, text: string): Item {
	return item(id, { type: "assistant_message", text });
}

function threadRecord(value?: Record<string, unknown>): IndexRecord {
	return {
		kind: "thread",
		key: THREAD_ID,
		value: {
			cwd: "/src/stead",
			title: "Fix the flaky test",
			read_seq: 0,
			head_seq: 0,
			...value,
		} as IndexRecord["value"],
	};
}

interface OpenedConversation {
	readonly app: Awaited<ReturnType<typeof renderApp>>;
	readonly connection: FakeSteadyConnection;
	/** The subscription of the open Thread log. */
	readonly subscriptionId: number;
	readonly subscribe: Request;
	/** The request for every Thread, which says what started this one. */
	readonly threadList: Request;
}

/** Opens the app on a conversation, up to where Steady is about to send the Thread log. */
async function openConversation(options?: {
	url?: string;
	records?: readonly IndexRecord[];
}): Promise<OpenedConversation> {
	const steady = new FakeSteady({
		name: "docker-host",
		environmentId: ENV_ID,
		routes: [`wss://${new URL(TEST_ORIGIN).host}`],
	});
	const app = await renderApp({
		environments: [steady],
		url: options?.url ?? CONVERSATION_URL,
	});
	const { connection } = await steady.acceptAndSyncIndex(
		options?.records ?? [threadRecord()],
	);
	const subscribe = await connection.nextRequest();
	if (subscribe.body.type !== "subscribe") {
		throw new Error(`expected a subscribe, received ${subscribe.body.type}`);
	}
	const subscriptionId = subscribe.body.subscription_id;
	const threadList = await connection.nextRequest();
	await act(async () => {
		connection.respond(subscribe.id, { type: "subscribed" });
	});
	return {
		app,
		connection,
		subscriptionId,
		subscribe,
		threadList,
	};
}

describe("conversation", () => {
	test("subscribes to a tail window and renders streaming assistant text as Markdown", async () => {
		const { app, connection, subscribe, subscriptionId } =
			await openConversation();
		expect(subscribe.body).toMatchObject({
			type: "subscribe",
			stream: { type: "thread_log", thread_id: THREAD_ID, tail: 100 },
		});

		await connection.sendThreadSnapshot(subscriptionId, [
			user("item-1", "Why does it fail?"),
			assistant("item-2", "It is **"),
		]);
		await app.screen.findByText("Why does it fail?");

		await connection.sendThreadEntry(subscriptionId, 3, {
			type: "patch",
			item_id: "item-2",
			patch: {
				type: "append_text",
				text: "flaky**:\n\n| run | result |\n| - | - |\n| 1 | ~~pass~~ |",
			},
		});

		await waitFor(() => {
			expect(app.screen.getByText("flaky").tagName).toBe("STRONG");
		});
		expect(app.screen.getByRole("table")).toBeTruthy();
		expect(app.screen.getByText("pass").tagName).toBe("DEL");
	});
});

/** `count` user messages, `item-<from>` onwards. */
function messages(from: number, count: number): Item[] {
	return Array.from({ length: count }, (_, at) => {
		const n = String(from + at).padStart(3, "0");
		return user(`item-${n}`, `Message ${n}`);
	});
}

const ROW = 50;
const SCREEN = 600;

const restores: Array<() => void> = [];
afterEach(() => {
	for (const restore of restores.splice(0)) {
		restore();
	}
});

/**
 * Gives the Thread log a layout, which happy-dom doesn't: rows `ROW` high on a screen `SCREEN`
 * high. Returns the scroller and the ids that were scrolled into view.
 */
function layOut(app: OpenedConversation["app"]) {
	const scroller = app.screen.getByTestId("thread-log");
	const rows = () => [...scroller.querySelectorAll("[data-item-id]")];
	const height = () => Math.max(SCREEN, rows().length * ROW);
	let top = 0;
	Object.defineProperties(scroller, {
		clientHeight: { get: () => SCREEN },
		scrollHeight: { get: height },
		scrollTop: {
			get: () => top,
			set: (value: number) => {
				top = Math.min(Math.max(value, 0), height() - SCREEN);
			},
		},
	});

	const scrolledTo: string[] = [];
	const prototype = HTMLElement.prototype;
	const saved = ["offsetTop", "scrollIntoView"].map(
		(name) => [name, Object.getOwnPropertyDescriptor(prototype, name)] as const,
	);
	Object.defineProperties(prototype, {
		offsetTop: {
			configurable: true,
			get(this: HTMLElement) {
				return rows().indexOf(this) * ROW;
			},
		},
		scrollIntoView: {
			configurable: true,
			value(this: HTMLElement) {
				scrolledTo.push(this.dataset.itemId ?? "");
				scroller.scrollTop = rows().indexOf(this) * ROW;
			},
		},
	});
	restores.push(() => {
		for (const [name, descriptor] of saved) {
			if (descriptor === undefined) {
				Reflect.deleteProperty(prototype, name);
			} else {
				Object.defineProperty(prototype, name, descriptor);
			}
		}
	});

	const scrollTo = (value: number) => {
		scroller.scrollTop = value;
		fireEvent.scroll(scroller);
	};
	const rowIds = () => rows().map((row) => row.getAttribute("data-item-id"));
	return { scroller, scrolledTo, scrollTo, rowIds };
}

/** Fails if the app has sent anything since the last frame the test read. */
async function expectNoRequest({ app, connection }: OpenedConversation) {
	const outcome = app.store.request(ENV_ID, { type: "ping" });
	const ping = await connection.nextRequest();
	expect(ping.body).toEqual({ type: "ping" });
	await act(async () => {
		connection.respond(ping.id, { type: "pong" });
		await outcome;
	});
}

/** Lets the read watermark's debounce pass. */
async function settleReadWatermark() {
	await act(() => new Promise((resolve) => setTimeout(resolve, 700)));
}

/** A Thread read far enough that nothing marks it. */
const READ = [threadRecord({ read_seq: 1_000 })];

describe("older items", () => {
	test("scrolling up requests and prepends older pages, keeping the place", async () => {
		const opened = await openConversation({ records: READ });
		const { app, connection, subscriptionId } = opened;
		const { scroller, scrollTo, rowIds } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, messages(101, 100));
		await app.screen.findByText("Message 200");
		// It opens at the latest items.
		expect(scroller.scrollTop).toBe(100 * ROW - SCREEN);
		await expectNoRequest(opened);

		scrollTo(0);
		const first = await connection.nextRequest();
		expect(first.body).toEqual({
			type: "thread_log_page",
			subscription_id: subscriptionId,
			before: "item-101",
			limit: 100,
		});
		expect(app.screen.getByText("Loading older items…")).toBeTruthy();
		// Only one page is on its way at a time.
		scrollTo(0);
		await expectNoRequest(opened);

		await act(async () => {
			connection.respond(first.id, {
				type: "thread_log_page",
				items: messages(51, 50),
				has_older: true,
			});
		});
		expect(rowIds()).toHaveLength(150);
		expect(rowIds()[0]).toBe("item-051");
		// The item that was at the top still is.
		expect(scroller.scrollTop).toBe(50 * ROW);
		expect(app.screen.queryByText("Loading older items…")).toBeNull();

		scrollTo(0);
		const second = await connection.nextRequest();
		expect(second.body).toMatchObject({ before: "item-051" });
		await act(async () => {
			connection.respond(second.id, {
				type: "thread_log_page",
				items: messages(1, 50),
				has_older: false,
			});
		});
		expect(rowIds()).toHaveLength(200);
		scrollTo(0);
		await expectNoRequest(opened);
	});

	test("a snapshot smaller than the window has nothing older", async () => {
		const opened = await openConversation({ records: READ });
		const { app, connection, subscriptionId } = opened;
		const { scrollTo } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, messages(1, 3));
		await app.screen.findByText("Message 003");
		scrollTo(0);
		await expectNoRequest(opened);
	});

	test("asks for more when what it holds doesn't fill the screen", async () => {
		const opened = await openConversation({ records: READ });
		const { app, connection, subscriptionId } = opened;
		layOut(app);

		// A whole window of which only two items have a row.
		const turns = Array.from({ length: 98 }, (_, at) =>
			item(`turn-${at}`, { type: "turn_started" }),
		);
		await connection.sendThreadSnapshot(subscriptionId, [
			...turns,
			...messages(1, 2),
		]);

		const page = await connection.nextRequest();
		expect(page.body).toMatchObject({
			type: "thread_log_page",
			before: "turn-0",
		});
	});

	test("shows why a page failed and tries again when asked", async () => {
		const opened = await openConversation({ records: READ });
		const { app, connection, subscriptionId } = opened;
		const { scrollTo } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, messages(101, 100));
		await app.screen.findByText("Message 200");
		scrollTo(0);
		const failed = await connection.nextRequest();
		await act(async () => {
			connection.respondError(failed.id, {
				code: "unknown_item",
				message: "disk is full",
			});
		});
		await app.screen.findByText("Couldn't load older items: disk is full");
		scrollTo(0);
		await expectNoRequest(opened);

		fireEvent.click(app.screen.getByRole("button", { name: "Try again" }));
		const again = await connection.nextRequest();
		expect(again.body).toMatchObject({
			type: "thread_log_page",
			before: "item-101",
		});
	});
});

describe("?item=", () => {
	test("scrolls to that item", async () => {
		const opened = await openConversation({
			url: `${CONVERSATION_URL}?item=item-150`,
			records: READ,
		});
		const { app, connection, subscriptionId } = opened;
		const { scroller, scrolledTo } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, messages(101, 100));
		await app.screen.findByText("Message 200");

		expect(scrolledTo).toEqual(["item-150"]);
		expect(scroller.scrollTop).toBe(49 * ROW);
		await expectNoRequest(opened);
	});

	test("pages back until it holds an item that is older than the window", async () => {
		const opened = await openConversation({
			url: `${CONVERSATION_URL}?item=item-050`,
			records: READ,
		});
		const { app, connection, subscriptionId } = opened;
		const { scrolledTo } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, messages(101, 100));
		const page = await connection.nextRequest();
		expect(page.body).toMatchObject({ before: "item-101" });
		expect(scrolledTo).toEqual([]);
		await act(async () => {
			connection.respond(page.id, {
				type: "thread_log_page",
				items: messages(1, 100),
				has_older: false,
			});
		});

		expect(scrolledTo).toEqual(["item-050"]);
	});

	test("still goes to the item after a page on the way to it failed", async () => {
		const opened = await openConversation({
			url: `${CONVERSATION_URL}?item=item-050`,
		});
		const { app, connection, subscriptionId } = opened;
		const { scrolledTo, scroller } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, messages(101, 100));
		const page = await connection.nextRequest();
		await act(async () => {
			connection.respondError(page.id, {
				code: "unknown_item",
				message: "not now",
			});
		});
		// It stays where the failure shows, and the head was never read.
		expect(scroller.scrollTop).toBe(0);
		await settleReadWatermark();
		await expectNoRequest(opened);

		fireEvent.click(app.screen.getByRole("button", { name: "Try again" }));
		const again = await connection.nextRequest();
		await act(async () => {
			connection.respond(again.id, {
				type: "thread_log_page",
				items: messages(1, 100),
				has_older: false,
			});
		});
		expect(scrolledTo).toEqual(["item-050"]);
	});

	test("opens at the latest items when the log has no such item", async () => {
		const opened = await openConversation({
			url: `${CONVERSATION_URL}?item=gone`,
			records: READ,
		});
		const { app, connection, subscriptionId } = opened;
		const { scroller, scrolledTo } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, messages(1, 30));
		await app.screen.findByText("Message 030");

		expect(scrolledTo).toEqual([]);
		expect(scroller.scrollTop).toBe(30 * ROW - SCREEN);
	});

	test("scrolls to the Subagent whose item it names", async () => {
		const opened = await openConversation({
			url: `${CONVERSATION_URL}?item=inner`,
			records: READ,
		});
		const { app, connection, subscriptionId } = opened;
		const { scrolledTo } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, [
			user("item-1", "Review it"),
			item("start", {
				type: "subagent_started",
				subagent_id: "sub-1",
				description: "review",
				harness_ids: [],
				status: "completed",
			}),
			{ ...assistant("inner", "Looks fine"), scope: "sub-1" },
		]);
		await app.screen.findByText("Review it");

		expect(scrolledTo).toEqual(["start"]);
		expect(app.screen.queryByText("Looks fine")).toBeNull();
	});
});

describe("read watermark", () => {
	test("is set to the head once, however fast the head moves", async () => {
		const opened = await openConversation();
		const { connection, subscriptionId } = opened;

		await connection.sendThreadSnapshot(subscriptionId, [
			user("item-1", "Go"),
			assistant("item-2", "a"),
		]);
		for (const seq of [3, 4, 5]) {
			await connection.sendThreadEntry(subscriptionId, seq, {
				type: "patch",
				item_id: "item-2",
				patch: { type: "append_text", text: "b" },
			});
		}
		await settleReadWatermark();

		const mark = await connection.nextRequest();
		expect(mark.body).toEqual({
			type: "thread_mark_read",
			thread_id: THREAD_ID,
			seq: 5,
		});
		expect(mark.client_request_id).toBeDefined();
		await act(async () => {
			connection.respond(mark.id, { type: "thread_marked_read" });
		});
		await settleReadWatermark();
		await expectNoRequest(opened);
	});

	test("waits for the head to be on screen", async () => {
		const opened = await openConversation();
		const { app, connection, subscriptionId } = opened;
		const { scrollTo } = layOut(app);

		await connection.sendThreadSnapshot(subscriptionId, messages(1, 30));
		await app.screen.findByText("Message 030");
		scrollTo(0);
		await settleReadWatermark();
		await expectNoRequest(opened);

		scrollTo(30 * ROW);
		await settleReadWatermark();
		expect((await connection.nextRequest()).body).toMatchObject({
			type: "thread_mark_read",
			seq: 30,
		});
	});

	test("waits for the page to be visible", async () => {
		const opened = await openConversation();
		const { app, connection, subscriptionId } = opened;
		let visibility = "hidden";
		Object.defineProperty(document, "visibilityState", {
			configurable: true,
			get: () => visibility,
		});

		await connection.sendThreadSnapshot(subscriptionId, messages(1, 2));
		await app.screen.findByText("Message 002");
		await settleReadWatermark();
		await expectNoRequest(opened);

		visibility = "visible";
		act(() => {
			document.dispatchEvent(new Event("visibilitychange"));
		});
		await settleReadWatermark();
		expect((await connection.nextRequest()).body).toMatchObject({
			type: "thread_mark_read",
			seq: 2,
		});
	});

	test("is left alone when another Device has read as far", async () => {
		const opened = await openConversation({
			records: [threadRecord({ read_seq: 2 })],
		});
		const { app, connection, subscriptionId } = opened;

		await connection.sendThreadSnapshot(subscriptionId, messages(1, 2));
		await app.screen.findByText("Message 002");
		await settleReadWatermark();
		await expectNoRequest(opened);
	});
});

describe("header", () => {
	/** What the header says after `label`. */
	function field(app: OpenedConversation["app"], label: string) {
		return app.screen.getByText(label, { selector: "dt" }).nextElementSibling
			?.textContent;
	}

	test("shows every field", async () => {
		const opened = await openConversation({
			records: [
				threadRecord({ project_id: "project-1" }),
				{
					kind: "project",
					key: "project-1",
					value: { id: "project-1", path: "/src/stead", title: null },
				},
				{
					kind: "git_status",
					key: THREAD_ID,
					value: {
						branch: "fix/flaky",
						dirty_count: 0,
						pull_request: { number: 41, state: "open" },
					},
				},
			],
		});
		const { app, connection, subscriptionId, threadList } = opened;

		expect(threadList.body).toEqual({ type: "thread_list" });
		await act(async () => {
			connection.respond(threadList.id, {
				type: "thread_list",
				threads: [
					{
						id: THREAD_ID,
						cwd: "/src/stead",
						state: "idle",
						profile: "claude",
						access_level: "supervised",
						plan_mode: false,
						parent: { type: "step", run_id: "run-7", step: "review" },
					},
				],
			});
		});
		await connection.sendThreadSnapshot(subscriptionId, [
			item("usage", {
				type: "context_usage",
				used_tokens: 45_200,
				window_tokens: 200_000,
			}),
			{
				...item("inner-usage", {
					type: "context_usage",
					used_tokens: 999,
					window_tokens: 1_000,
				}),
				scope: "sub-1",
			},
		]);

		expect(
			app.screen.getByRole("heading", {
				level: 1,
				name: "Fix the flaky test",
			}),
		).toBeTruthy();
		expect(field(app, "Environment")).toBe("docker-host");
		expect(field(app, "Project")).toBe("stead");
		expect(field(app, "Branch")).toBe("fix/flaky");
		expect(field(app, "PR")).toBe("#41 open");
		expect(field(app, "Run")).toBe("run-7 · step review");
		expect(field(app, "Context")).toBe("45.2K / 200K");
		expect(
			app.screen.getByRole("meter", { name: "Context window used" }),
		).toBeTruthy();
	});

	test("follows the index and the log, and leaves out what a Thread hasn't", async () => {
		const opened = await openConversation({
			records: [threadRecord({ title: undefined })],
		});
		const { app, connection, subscriptionId } = opened;

		expect(
			app.screen.getByRole("heading", { level: 1, name: "Untitled Thread" }),
		).toBeTruthy();
		for (const label of ["Project", "Branch", "PR", "Run", "Context"]) {
			expect(app.screen.queryByText(label, { selector: "dt" })).toBeNull();
		}

		await connection.sendThreadSnapshot(subscriptionId, [
			item("usage", { type: "context_usage", used_tokens: 900 }),
		]);
		await connection.sendThreadEntry(subscriptionId, 2, {
			type: "patch",
			item_id: "usage",
			patch: { type: "set_context_usage", used_tokens: 1_500 },
		});
		connection.sendIndexChange(
			1,
			{ type: "upsert", record: threadRecord({ title: "Renamed" }) },
			{ epoch: "01KCRT0000EP0CH00000000001", seq: 2 },
		);

		await app.screen.findByRole("heading", { level: 1, name: "Renamed" });
		expect(field(app, "Context")).toBe("1.5K tokens");
	});
});

describe("item kinds", () => {
	test("shows each kind, folding reasoning", async () => {
		const opened = await openConversation({ records: READ });
		const { app, connection, subscriptionId } = opened;

		await connection.sendThreadSnapshot(subscriptionId, [
			item("started", { type: "turn_started" }),
			item("ask", {
				type: "user_message",
				text: "Look at these",
				attachments: [
					{ type: "path", path: "/src/stead/notes.md" },
					{
						type: "content",
						content_ref: "abc",
						name: "screen.png",
						media_type: "image/png",
						size: 10,
					},
				],
			}),
			item("thought", { type: "reasoning", text: "Perhaps a *race*" }),
			item("info", { type: "notice", level: "info", text: "Compacted" }),
			item("warn", { type: "notice", level: "warning", text: "Slow disk" }),
			item("error", { type: "notice", level: "error", text: "It crashed" }),
			item("new", { type: "unknown", name: "hologram", raw: {} }),
			item("call", {
				type: "tool_call",
				call_id: "c1",
				tool_name: "Bash",
				tool_kind: "command",
				input: {},
				title: "cargo test",
				output: "",
				status: "completed",
			}),
		]);
		await app.screen.findByText("Look at these");

		const rows = [
			...app.screen.getByRole("list", { name: "Conversation items" }).children,
		].map((row) => row.textContent);
		expect(rows).toEqual([
			"Look at thesenotes.mdscreen.png",
			"Reasoning",
			"Info: Compacted",
			"Warning: Slow disk",
			"Error: It crashed",
			"Unsupported item: hologram",
			"Tool call",
		]);

		const reasoning = app.screen.getByRole("button", { name: "Reasoning" });
		expect(reasoning.getAttribute("aria-expanded")).toBe("false");
		expect(app.screen.queryByText("race")).toBeNull();
		fireEvent.click(reasoning);
		expect(app.screen.getByText("race").tagName).toBe("EM");
	});

	test("keeps links within a message in the page, and opens others apart", async () => {
		const opened = await openConversation({ records: READ });
		const { app, connection, subscriptionId } = opened;

		await connection.sendThreadSnapshot(subscriptionId, [
			assistant(
				"item-1",
				"See the note[^1] and [the docs](https://example.test).\n\n[^1]: Here.",
			),
		]);

		const docs = await app.screen.findByRole("link", { name: "the docs" });
		expect(docs.getAttribute("target")).toBe("_blank");
		expect(
			app.screen.getByRole("link", { name: "1" }).getAttribute("target"),
		).toBeNull();
	});

	test("highlights a code block once the grammars have loaded", async () => {
		const opened = await openConversation({ records: READ });
		const { app, connection, subscriptionId } = opened;

		await connection.sendThreadSnapshot(subscriptionId, [
			assistant("item-1", "```rust\nfn main() {}\n```"),
		]);

		const keyword = await app.screen.findByText("fn", {
			selector: ".hljs-keyword",
		});
		expect(keyword.closest("pre")?.textContent).toBe("fn main() {}");
	});
});

describe("subscription", () => {
	test("ends when the conversation is left", async () => {
		const opened = await openConversation({ records: READ });
		const { app, connection, subscriptionId } = opened;

		fireEvent.click(app.screen.getByRole("button", { name: /threads/i }));

		expect((await connection.nextRequest()).body).toEqual({
			type: "unsubscribe",
			subscription_id: subscriptionId,
		});
	});

	test("says so, rather than loading, when there is no way to ask", async () => {
		const steady = new FakeSteady({
			name: "docker-host",
			environmentId: ENV_ID,
			routes: [],
		});
		const app = await renderApp({
			environments: [steady],
			url: CONVERSATION_URL,
		});

		await app.screen.findByText("Not connected to docker-host.");
		expect(app.screen.queryByText("Loading…")).toBeNull();
	});

	test("says why when Steady refuses it", async () => {
		const steady = new FakeSteady({
			name: "docker-host",
			environmentId: ENV_ID,
		});
		const app = await renderApp({
			environments: [steady],
			url: CONVERSATION_URL,
		});
		const { connection } = await steady.acceptAndSyncIndex([]);
		const subscribe = await connection.nextRequest();
		await act(async () => {
			connection.respondError(subscribe.id, {
				code: "unknown_thread",
				message: "unknown Thread",
			});
		});

		await app.screen.findByText("Couldn't open this Thread: unknown Thread");
	});
});
