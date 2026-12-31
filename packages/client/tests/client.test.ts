import { describe, expect, test } from "bun:test";
import {
	Client,
	type ClientAuth,
	DEAD_AFTER_MS,
	type DeviceSigner,
	InMemoryDeviceKeyStore,
	localClientConfig,
	PROTOCOL_MAJOR,
	type RequestBody,
} from "../src/index.ts";
import { verifies } from "./ed25519.ts";
import { ManualClock } from "./manual-clock.ts";
import { createInMemoryTransport } from "./memory-transport.ts";

const BUILD = {
	version: "0.1.0",
	git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be",
};

const ENV_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const THREAD_ID = "01KCRT0000THREAD0000000001";
const EPOCH = "01KCRT0000EP0CH00000000001";
const NONCE =
	"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

const UUID_V7_PATTERN =
	/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

function acceptOrFail(transport: ReturnType<typeof createInMemoryTransport>) {
	const steady = transport.accept();
	if (steady === undefined) {
		throw new Error("expected an accepted in-memory connection");
	}
	return steady;
}

function sendServerHello(steady: { sendJson(frame: unknown): void }): void {
	steady.sendJson({
		type: "server_hello",
		protocol_major: PROTOCOL_MAJOR,
		build: BUILD,
		environment_id: ENV_ID,
		capabilities: [],
		nonce: NONCE,
	});
}

function threadLogEntry(subscriptionId: number, seq: number, text: string) {
	return {
		type: "thread_log_entry",
		subscription_id: subscriptionId,
		cursor: { epoch: EPOCH, seq },
		entry: {
			seq,
			timestamp: "2026-12-18T09:30:00.000Z",
			body: {
				type: "patch",
				item_id: "m1",
				patch: { type: "append_text", text },
			},
		},
	};
}

function sendSnapshot(
	steady: { sendJson(frame: unknown): void },
	subscriptionId: number,
	seq: number,
	text: string,
): void {
	steady.sendJson({
		type: "thread_log_snapshot_chunk",
		subscription_id: subscriptionId,
		items: [
			{
				id: "m1",
				session_index: 0,
				origin: "live",
				type: "assistant_message",
				text,
			},
		],
	});
	steady.sendJson({
		type: "thread_log_snapshot_end",
		subscription_id: subscriptionId,
		cursor: { epoch: EPOCH, seq },
	});
}

function connectOpen() {
	const transport = createInMemoryTransport();
	const client = Client.connect({
		config: localClientConfig(BUILD, "web"),
		dial: transport.dial,
	});
	const steady = acceptOrFail(transport);
	sendServerHello(steady);
	steady.sendJson({ type: "welcome" });
	return { client, steady };
}

describe("Client", () => {
	test("connects over a transport, sends requests, and yields events as an async iterable", async () => {
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "stead"),
			dial: transport.dial,
		});

		const steady = acceptOrFail(transport);
		sendServerHello(steady);
		expect(JSON.parse(steady.receive() as string)).toEqual({
			type: "hello",
			protocol_major: 0,
			build: BUILD,
			capabilities: [],
			client_kind: "stead",
			auth: { type: "local" },
		});

		steady.sendJson({ type: "welcome" });
		const reqId = client.request({ type: "ping" });
		expect(reqId).toBe(1);
		expect(JSON.parse(steady.receive() as string)).toEqual({
			type: "request",
			id: 1,
			body: { type: "ping" },
		});

		steady.sendJson({ type: "response", id: 1, result: { type: "pong" } });
		client.close();

		const received = [];
		for await (const event of client.events) {
			received.push(event);
		}
		expect(received).toEqual([
			{ type: "connected", environment_id: ENV_ID },
			{ type: "response", request_id: 1, result: { type: "pong" } },
		]);
	});

	test("assigns a UUIDv7 client_request_id to mutating requests and re-sends it unchanged after reconnect", async () => {
		const clock = new ManualClock(1_000);
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "stead"),
			dial: transport.dial,
			clock,
			backoff: { initialMs: 50, maxMs: 500, jitter: 0 },
		});

		const conn1 = acceptOrFail(transport);
		sendServerHello(conn1);
		conn1.receive(); // hello
		conn1.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		const reqId = client.request({
			type: "test_increment",
		} as unknown as RequestBody);
		expect(reqId).toBe(1);

		const firstSent = JSON.parse(conn1.receive() as string) as {
			type: string;
			id: number;
			client_request_id: string;
			body: { type: string };
		};
		expect(firstSent.type).toBe("request");
		expect(firstSent.id).toBe(1);
		expect(firstSent.client_request_id).toMatch(UUID_V7_PATTERN);
		expect(firstSent.body).toEqual({ type: "test_increment" });

		// Drop transport before Steady responds.
		conn1.close();
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});

		// Advance clock past backoff to trigger reconnect.
		clock.advanceBy(50);
		const conn2 = acceptOrFail(transport);
		sendServerHello(conn2);
		conn2.receive(); // hello
		conn2.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		// Re-sent with the exact same client_request_id.
		const resent = JSON.parse(conn2.receive() as string);
		expect(resent).toEqual(firstSent);

		client.close();
	});

	test("reschedules instead of stalling when a reconnect timer wakes up early", async () => {
		const clock = new ManualClock(1_000);
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "stead"),
			dial: transport.dial,
			clock,
			backoff: { initialMs: 50, maxMs: 500, jitter: 0 },
		});

		const conn1 = acceptOrFail(transport);
		sendServerHello(conn1);
		conn1.receive();
		conn1.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		conn1.close();
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});

		// Timer wakes up 5 ms early: must not connect yet, and must reschedule.
		expect(clock.fireNextTimerEarly(5)).toBe(true);
		expect(transport.accept()).toBeUndefined();

		// Firing the rescheduled timer at the actual deadline reconnects.
		expect(clock.fireNextTimer()).toBe(true);
		expect(transport.accept()).toBeDefined();
		client.close();
	});

	test("sends protocol_error and reconnects when Steady sends a malformed frame", async () => {
		const clock = new ManualClock(1_000);
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "stead"),
			dial: transport.dial,
			clock,
			backoff: { initialMs: 25, maxMs: 25, jitter: 0 },
		});

		const conn1 = acceptOrFail(transport);
		sendServerHello(conn1);
		conn1.receive(); // hello
		conn1.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		// Malformed binary frame (< 4 bytes for stream id).
		conn1.send(new Uint8Array([1, 2]));
		const closing = JSON.parse(conn1.receive() as string);
		expect(closing).toEqual({
			type: "protocol_error",
			reason: "stream frame of 2 bytes is too short for its 4-byte stream id",
		});
		expect(conn1.isClosed()).toBe(true);
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});

		clock.advanceBy(25);
		expect(transport.accept()).toBeDefined();
		client.close();
	});

	test("reconnects automatically with the default system clock after a transport drop", async () => {
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "stead"),
			dial: transport.dial,
			backoff: { initialMs: 5, maxMs: 10, jitter: 0 },
		});

		const conn1 = await transport.nextConnection();
		sendServerHello(conn1);
		await conn1.nextMessage();
		conn1.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		conn1.close();
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});

		const conn2 = await transport.nextConnection();
		expect(conn2).toBeDefined();
		client.close();
	});

	test("keeps its in-memory ThreadLogCache synced across chunked snapshots, live entries, unknown kinds, reconnects, and unsubscribe", async () => {
		const clock = new ManualClock(1_000);
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "web"),
			dial: transport.dial,
			clock,
			backoff: { initialMs: 50, maxMs: 50, jitter: 0 },
		});

		const store = client.threadLogs.thread(THREAD_ID);
		const { subscribe, getSnapshot } = store;
		const snapshots: Array<ReturnType<typeof getSnapshot>> = [];
		const unsubStore = subscribe(() => {
			snapshots.push(getSnapshot());
		});

		// Before subscribing, snapshot is undefined and stable.
		expect(getSnapshot()).toBeUndefined();

		const conn1 = acceptOrFail(transport);
		sendServerHello(conn1);
		conn1.receive(); // hello
		conn1.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		const subId = client.subscribeThreadLog(THREAD_ID);
		expect(subId).toBe(1);
		expect(JSON.parse(conn1.receive() as string)).toEqual({
			type: "request",
			id: 1,
			body: {
				type: "subscribe",
				subscription_id: 1,
				stream: { type: "thread_log", thread_id: THREAD_ID },
			},
		});
		const afterSub = getSnapshot();
		expect(afterSub).toEqual({
			threadId: THREAD_ID,
			subscriptionId: 1,
			cursor: undefined,
			items: [],
			hasSnapshotBase: false,
			isTailWindow: false,
		});
		expect(getSnapshot()).toBe(afterSub);

		conn1.sendJson({ type: "response", id: 1, result: { type: "subscribed" } });
		expect((await client.events.next()).value).toEqual({
			type: "subscribed",
			subscription_id: 1,
		});
		// `subscribed` does not mutate items/cursor, so snapshot reference stays identical.
		expect(getSnapshot()).toBe(afterSub);

		// Chunked snapshot including an unknown item kind: chunks do not notify until snapshot_end.
		conn1.sendJson({
			type: "thread_log_snapshot_chunk",
			subscription_id: 1,
			items: [
				{
					id: "m1",
					session_index: 0,
					origin: "live",
					type: "assistant_message",
					text: "Hel",
				},
			],
		});
		expect(getSnapshot()).toBe(afterSub);
		conn1.sendJson({
			type: "thread_log_snapshot_chunk",
			subscription_id: 1,
			items: [
				{
					id: "future1",
					session_index: 0,
					origin: "live",
					type: "recipe",
					steps: ["Step 1"],
				},
			],
		});
		expect(getSnapshot()).toBe(afterSub);
		conn1.sendJson({
			type: "thread_log_snapshot_end",
			subscription_id: 1,
			cursor: { epoch: EPOCH, seq: 2 },
		});
		const snapEvent = (await client.events.next()).value;
		expect(snapEvent?.type).toBe("thread_log_snapshot");

		const afterSnapshot = getSnapshot();
		expect(afterSnapshot).not.toBe(afterSub);
		expect(getSnapshot()).toBe(afterSnapshot);
		expect(afterSnapshot).toEqual({
			threadId: THREAD_ID,
			subscriptionId: 1,
			cursor: { epoch: EPOCH, seq: 2 },
			items: [
				{
					id: "m1",
					session_index: 0,
					origin: "live",
					type: "assistant_message",
					text: "Hel",
				},
				{
					id: "future1",
					session_index: 0,
					origin: "live",
					type: "unknown",
					name: "recipe",
					raw: { type: "recipe", steps: ["Step 1"] },
				},
			],
			hasSnapshotBase: true,
			isTailWindow: false,
		});

		// Drop transport: cache retains items while disconnected, then resumes from committed cursor.
		conn1.close();
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});
		expect(getSnapshot()).toBe(afterSnapshot);

		clock.advanceBy(50);
		const conn2 = acceptOrFail(transport);
		sendServerHello(conn2);
		conn2.receive(); // hello
		conn2.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});
		expect(JSON.parse(conn2.receive() as string)).toEqual({
			type: "request",
			id: 1,
			body: {
				type: "subscribe",
				subscription_id: 1,
				stream: {
					type: "thread_log",
					thread_id: THREAD_ID,
					cursor: { epoch: EPOCH, seq: 2 },
				},
			},
		});
		conn2.sendJson({ type: "response", id: 1, result: { type: "subscribed" } });
		expect((await client.events.next()).value).toEqual({
			type: "subscribed",
			subscription_id: 1,
		});

		// Live entry with append_text and another with an unknown patch.
		conn2.sendJson({
			type: "thread_log_entry",
			subscription_id: 1,
			cursor: { epoch: EPOCH, seq: 3 },
			entry: {
				seq: 3,
				timestamp: "2026-12-18T09:30:03.000Z",
				body: {
					type: "patch",
					item_id: "m1",
					patch: { type: "append_text", text: "lo" },
				},
			},
		});
		expect((await client.events.next()).value).toEqual({
			type: "thread_log_entry",
			subscription_id: 1,
			cursor: { epoch: EPOCH, seq: 3 },
		});
		const afterEntry = getSnapshot();
		expect(afterEntry?.items[0]).toEqual({
			id: "m1",
			session_index: 0,
			origin: "live",
			type: "assistant_message",
			text: "Hello",
		});
		expect(client.threadLog(1)).toBe(afterEntry);

		// Unsubscribe clears the thread from the cache and notifies subscribers.
		client.unsubscribe(1);
		expect(getSnapshot()).toBeUndefined();
		expect(client.threadLog(1)).toBeUndefined();
		expect(snapshots.length).toBe(4); // subscribe, snapshot, entry, unsubscribe

		unsubStore();
		client.close();

		// No persistence across launches: a fresh Client starts with an empty cache.
		const fresh = Client.connect({
			config: localClientConfig(BUILD, "web"),
			dial: transport.dial,
		});
		expect(fresh.threadLogs.getThread(THREAD_ID)).toBeUndefined();
		expect(fresh.threadLogs.getSnapshot().threads.size).toBe(0);
		fresh.close();
	});

	test("caches only the tail window and prepends the older items it pages in", () => {
		const { client, steady } = connectOpen();
		const store = client.threadLogs.thread(THREAD_ID);
		const subscriptionId = client.subscribeThreadLogTail(THREAD_ID, 1);
		sendSnapshot(steady, subscriptionId, 5, "Hi");
		expect(store.getSnapshot()?.items.map((item) => item.id)).toEqual(["m1"]);

		let changes = 0;
		store.subscribe(() => {
			changes++;
		});
		client.loadOlder(subscriptionId, 10);
		steady.sendJson({
			type: "response",
			id: 2,
			result: {
				type: "thread_log_page",
				items: [
					{
						id: "t1",
						session_index: 0,
						origin: "live",
						type: "turn_started",
					},
				],
				has_older: false,
			},
		});

		expect(changes).toBe(1);
		expect(store.getSnapshot()?.items.map((item) => item.id)).toEqual([
			"t1",
			"m1",
		]);
		expect(store.getSnapshot()?.cursor).toEqual({ epoch: EPOCH, seq: 5 });
		client.close();
	});

	test("a cursor-resumed second subscription does not replace a synced Thread log", () => {
		const { client, steady } = connectOpen();
		const store = client.threadLogs.thread(THREAD_ID);

		const first = client.subscribeThreadLog(THREAD_ID);
		sendSnapshot(steady, first, 5, "Hel");
		const synced = store.getSnapshot();

		const second = client.subscribeThreadLog(THREAD_ID, {
			epoch: EPOCH,
			seq: 5,
		});
		expect(store.getSnapshot()).toBe(synced);

		steady.sendJson(threadLogEntry(first, 6, "lo"));
		steady.sendJson(threadLogEntry(second, 6, "lo"));
		expect(store.getSnapshot()).toBe(client.threadLog(first));
		expect(store.getSnapshot()?.items).toMatchObject([{ text: "Hello" }]);
		client.close();
	});

	test("the Thread log never steps back while two subscriptions catch up in turn", () => {
		const { client, steady } = connectOpen();
		const store = client.threadLogs.thread(THREAD_ID);
		const first = client.subscribeThreadLog(THREAD_ID);
		const second = client.subscribeThreadLog(THREAD_ID);
		sendSnapshot(steady, first, 5, "a");
		sendSnapshot(steady, second, 5, "a");

		const seen: Array<number | undefined> = [];
		store.subscribe(() => {
			seen.push(store.getSnapshot()?.cursor?.seq);
		});
		steady.sendJson(threadLogEntry(first, 6, "b"));
		steady.sendJson(threadLogEntry(first, 7, "c"));
		steady.sendJson(threadLogEntry(second, 6, "b"));
		steady.sendJson(threadLogEntry(second, 7, "c"));

		expect(seen).toEqual([6, 7]);
		client.close();
	});

	test("a stale unsubscribed event does not evict a subscription that reused its id", () => {
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "web"),
			dial: transport.dial,
		});
		const first = client.subscribeThreadLog(THREAD_ID);

		let reused: number | undefined;
		const unsub = client.threadLogs.subscribe(() => {
			unsub();
			reused = client.subscribeThreadLog(THREAD_ID);
		});
		client.unsubscribe(first);

		expect(reused).toBe(first);
		expect(client.threadLog(first)).toBeDefined();
		client.close();
	});

	test("closes the connection over a Terminal's binary frame of over 16 MiB", () => {
		const { client, steady } = connectOpen();
		const view = client.attachTerminal("01KCRT0000TERM000000000001", {
			columns: 80,
			rows: 24,
		});
		steady.receive(); // hello
		steady.receive(); // subscribe
		const frame = new Uint8Array(16 * 1024 * 1024 + 1);
		new DataView(frame.buffer).setUint32(0, view);
		steady.send(frame);

		expect(JSON.parse(steady.receive() as string)).toMatchObject({
			type: "protocol_error",
		});
		expect(steady.isClosed()).toBe(true);
		client.close();
	});

	test("reconnectNow reconnects immediately when disconnected, resumes without duplicates, and does nothing while connected", async () => {
		const clock = new ManualClock(1_000);
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "web"),
			dial: transport.dial,
			clock,
			backoff: { initialMs: 5_000, maxMs: 5_000, jitter: 0 },
		});

		const conn1 = acceptOrFail(transport);
		sendServerHello(conn1);
		conn1.receive(); // hello
		conn1.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		// While connected and healthy, reconnectNow does nothing.
		client.reconnectNow();
		expect(conn1.isClosed()).toBe(false);
		expect(transport.accept()).toBeUndefined();
		expect(conn1.receive()).toBeUndefined();

		const subId = client.subscribeThreadLog(THREAD_ID);
		conn1.receive(); // subscribe
		sendSnapshot(conn1, subId, 2, "Hel");
		expect((await client.events.next()).value?.type).toBe(
			"thread_log_snapshot",
		);

		client.request({
			type: "test_increment",
		} as unknown as RequestBody);
		const firstReq = JSON.parse(conn1.receive() as string) as {
			type: string;
			id: number;
			client_request_id: string;
			body: { type: string };
		};
		expect(firstReq.client_request_id).toMatch(UUID_V7_PATTERN);

		// Drop connection and verify reconnectNow skips the 5 s backoff wait.
		conn1.close();
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});
		expect(transport.accept()).toBeUndefined();

		client.reconnectNow();
		const conn2 = acceptOrFail(transport);
		sendServerHello(conn2);
		conn2.receive(); // hello
		conn2.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		expect(JSON.parse(conn2.receive() as string)).toEqual({
			type: "request",
			id: 1,
			body: {
				type: "subscribe",
				subscription_id: subId,
				stream: {
					type: "thread_log",
					thread_id: THREAD_ID,
					cursor: { epoch: EPOCH, seq: 2 },
				},
			},
		});
		expect(JSON.parse(conn2.receive() as string)).toEqual({
			...firstReq,
			id: 2,
		});

		// Replayed entry at committed cursor is ignored; only the new entry folds in.
		conn2.sendJson(threadLogEntry(subId, 2, "DUP"));
		conn2.sendJson(threadLogEntry(subId, 3, "lo"));
		expect((await client.events.next()).value).toEqual({
			type: "thread_log_entry",
			subscription_id: subId,
			cursor: { epoch: EPOCH, seq: 3 },
		});
		expect(client.threadLog(subId)?.items).toMatchObject([{ text: "Hello" }]);

		// Old backoff deadline does not trigger a stray dial.
		clock.advanceBy(5_000);
		expect(transport.accept()).toBeUndefined();

		client.close();
	});

	test("reconnectNow drops and redials a socket silent past DEAD_AFTER_MS before its keepalive fires", async () => {
		let nowMs = 1_000;
		const clock = {
			now: () => nowMs,
			setTimeout: () => () => {},
		};
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "web"),
			dial: transport.dial,
			clock,
			backoff: { initialMs: 5_000, maxMs: 5_000, jitter: 0 },
		});

		const conn1 = acceptOrFail(transport);
		sendServerHello(conn1);
		conn1.receive(); // hello
		conn1.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		// Simulate a suspended page whose clock jumped past DEAD_AFTER_MS without firing timers.
		nowMs += DEAD_AFTER_MS;
		client.reconnectNow();
		expect(conn1.isClosed()).toBe(true);
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});
		expect(transport.accept()).toBeDefined();

		client.close();
	});

	test("reconnectNow keeps a silent socket whose upload is still draining past DEAD_AFTER_MS", async () => {
		let nowMs = 1_000;
		let buffered = 8_000_000;
		const clock = {
			now: () => nowMs,
			setTimeout: () => () => {},
		};
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "web"),
			dial: (callbacks) => {
				const connection = transport.dial(callbacks);
				return {
					send: (message) => connection.send(message),
					close: () => connection.close(),
					get bufferedAmount() {
						return buffered;
					},
				};
			},
			clock,
			backoff: { initialMs: 5_000, maxMs: 5_000, jitter: 0 },
		});

		const conn1 = acceptOrFail(transport);
		sendServerHello(conn1);
		conn1.receive(); // hello
		conn1.sendJson({ type: "welcome" });
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		// Record the initial bufferedAmount via a send.
		client.request({ type: "ping" });

		// Clock jumped past DEAD_AFTER_MS, but bytes are still draining out.
		buffered = 4_000_000;
		nowMs += DEAD_AFTER_MS;
		client.reconnectNow();
		expect(conn1.isClosed()).toBe(false);
		expect(transport.accept()).toBeUndefined();

		client.close();
	});
});

describe("Client with a Device key", () => {
	const DEVICE_ID = "01KCRT0000DEVC000000000001";

	/** A signer whose signatures the test hands out itself, in place of a slow key store. */
	function heldSigner() {
		const asked: Array<PromiseWithResolvers<string>> = [];
		const signer: DeviceSigner = {
			publicKey: "ab".repeat(32),
			sign() {
				const answer = Promise.withResolvers<string>();
				asked.push(answer);
				return answer.promise;
			},
		};
		return { signer, asked };
	}

	function connectWith(auth: ClientAuth, pinnedEnvironmentId?: string) {
		const transport = createInMemoryTransport();
		const clock = new ManualClock();
		const client = Client.connect({
			config: { build: BUILD, clientKind: "web", auth, pinnedEnvironmentId },
			dial: transport.dial,
			clock,
			backoff: { initialMs: 50, maxMs: 50, jitter: 0 },
		});
		return { client, clock, transport };
	}

	test("pairs as a web client with a key from its store, and the server can check the proof", async () => {
		const signer = await new InMemoryDeviceKeyStore().loadOrGenerate();
		const { client, transport } = connectWith(
			{ type: "pair", code: "7K3M9QXZ", deviceName: "iPhone · Safari", signer },
			ENV_ID,
		);
		const steady = acceptOrFail(transport);
		sendServerHello(steady);

		const hello = JSON.parse((await steady.nextMessage()) as string);
		expect(hello).toMatchObject({
			type: "hello",
			client_kind: "web",
			auth: {
				type: "pair",
				code: "7K3M9QXZ",
				device_name: "iPhone · Safari",
				public_key: signer.publicKey,
			},
		});
		const signed = `stead-pair-auth-v1\n${ENV_ID}\n${NONCE}\n7K3M9QXZ\n${signer.publicKey}\niPhone · Safari`;
		expect(
			await verifies(
				hello.auth.public_key,
				hello.auth.signature,
				new TextEncoder().encode(signed),
			),
		).toBe(true);
		client.close();
	});

	test("ignores a signature that arrives after its connection dropped", async () => {
		const { signer, asked } = heldSigner();
		const { client, clock, transport } = connectWith({
			type: "device",
			deviceId: DEVICE_ID,
			signer,
		});
		const first = acceptOrFail(transport);
		sendServerHello(first);
		first.close();
		clock.advanceBy(50);
		const second = acceptOrFail(transport);
		sendServerHello(second);

		asked[0]?.resolve("01".repeat(64));
		asked[1]?.resolve("02".repeat(64));
		expect(JSON.parse((await second.nextMessage()) as string).auth).toEqual({
			type: "device",
			device_id: DEVICE_ID,
			signature: "02".repeat(64),
		});
		client.close();
	});

	test("stops and says why when the key can't sign", async () => {
		const { signer, asked } = heldSigner();
		const { client, clock, transport } = connectWith({
			type: "device",
			deviceId: DEVICE_ID,
			signer,
		});
		const steady = acceptOrFail(transport);
		sendServerHello(steady);
		asked[0]?.reject(new Error("the key is gone"));

		expect((await client.events.next()).value).toEqual({
			type: "unreachable",
			reason: "the Device key can't sign: the key is gone",
		});
		expect(steady.isClosed()).toBe(true);
		client.reconnectNow();
		clock.advanceBy(60_000);
		expect(transport.accept()).toBeUndefined();
	});

	test("ignores a failure to sign for a connection that has dropped", async () => {
		const { signer, asked } = heldSigner();
		const { client, clock, transport } = connectWith({
			type: "device",
			deviceId: DEVICE_ID,
			signer,
		});
		const first = acceptOrFail(transport);
		sendServerHello(first);
		first.close();
		clock.advanceBy(50);
		const second = acceptOrFail(transport);
		sendServerHello(second);

		asked[0]?.reject(new Error("too late to matter"));
		asked[1]?.resolve("02".repeat(64));
		expect(JSON.parse((await second.nextMessage()) as string).type).toBe(
			"hello",
		);
		expect(client.events.tryNext()).toBeUndefined();
		client.close();
	});

	test("closes without a word to an Environment it isn't pinned to, and stops", async () => {
		const { signer, asked } = heldSigner();
		const { client, clock, transport } = connectWith(
			{ type: "pair", code: "7K3M9QXZ", deviceName: "work-mac", signer },
			"01KCRT0000ENVB000000000002",
		);
		const steady = acceptOrFail(transport);
		sendServerHello(steady);

		expect((await client.events.next()).value).toEqual({
			type: "unreachable",
			reason: `reached Environment ${ENV_ID}, expected 01KCRT0000ENVB000000000002`,
		});
		expect(asked).toEqual([]);
		expect(steady.receive()).toBeUndefined();
		expect(steady.isClosed()).toBe(true);
		client.reconnectNow();
		clock.advanceBy(60_000);
		expect(transport.accept()).toBeUndefined();
	});

	test("closes while it waits for a signature", async () => {
		const { signer, asked } = heldSigner();
		const { client, transport } = connectWith({
			type: "device",
			deviceId: DEVICE_ID,
			signer,
		});
		const steady = acceptOrFail(transport);
		sendServerHello(steady);
		client.close();
		expect(steady.isClosed()).toBe(true);
		asked[0]?.resolve("01".repeat(64));
		expect((await client.events.next()).done).toBe(true);
	});
});
