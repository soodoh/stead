import { describe, expect, test } from "bun:test";
import {
	Client,
	type IndexChange,
	type IndexRecord,
	localClientConfig,
	PROTOCOL_MAJOR,
} from "../src/index.ts";
import { ManualClock } from "./manual-clock.ts";
import {
	createInMemoryTransport,
	type InMemorySteadyEnd,
} from "./memory-transport.ts";

const BUILD = {
	version: "0.1.0",
	git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be",
};
const EPOCH = "01KCRT0000EP0CH00000000001";

// The client carries any kind: these stand in for the ones feature specs define.
const fixAuth: IndexRecord = {
	kind: "thread",
	key: "t1",
	value: { title: "Fix auth" },
};
const addDocs: IndexRecord = {
	kind: "thread",
	key: "t2",
	value: { title: "Add docs" },
};
const approval: IndexRecord = {
	kind: "needs_you",
	key: "n1",
	value: { title: "Run cargo test?" },
};

function connect() {
	const transport = createInMemoryTransport();
	const clock = new ManualClock();
	const client = Client.connect({
		config: localClientConfig(BUILD, "web"),
		dial: transport.dial,
		clock,
		backoff: { initialMs: 1, maxMs: 1, jitter: 0 },
	});
	/** Takes the client's next connection through the handshake. */
	const accept = (): InMemorySteadyEnd => {
		let steady = transport.accept();
		if (steady === undefined) {
			clock.fireNextTimer(); // The reconnect backoff.
			steady = transport.accept();
		}
		if (steady === undefined) {
			throw new Error("expected the client to connect");
		}
		steady.sendJson({
			type: "server_hello",
			protocol_major: PROTOCOL_MAJOR,
			build: BUILD,
			environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
			capabilities: [],
			nonce: "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
		});
		steady.receive();
		steady.sendJson({ type: "welcome" });
		return steady;
	};
	return { client, accept };
}

/** The `subscribe` request the client sent on a connection. */
function subscribeRequest(steady: InMemorySteadyEnd): {
	id: number;
	body: { subscription_id: number; stream: unknown };
} {
	return JSON.parse(steady.receive() as string);
}

function sendSnapshot(
	steady: InMemorySteadyEnd,
	seq: number,
	records: IndexRecord[],
	subscriptionId = 1,
): void {
	steady.sendJson({
		type: "environment_index_snapshot_chunk",
		subscription_id: subscriptionId,
		records,
	});
	steady.sendJson({
		type: "environment_index_snapshot_end",
		subscription_id: subscriptionId,
		cursor: { epoch: EPOCH, seq },
	});
}

function sendChange(
	steady: InMemorySteadyEnd,
	seq: number,
	change: IndexChange,
	subscriptionId = 1,
): void {
	steady.sendJson({
		type: "environment_index_change",
		subscription_id: subscriptionId,
		cursor: { epoch: EPOCH, seq },
		change,
	});
}

/** The values of one kind, as a UI would list them from the cache snapshot. */
function listed(client: Client, kind: string) {
	return Object.fromEntries(
		client.environmentIndex.getSnapshot().records.get(kind) ?? [],
	);
}

describe("Environment index cache", () => {
	test("lists Threads and Needs you records from its snapshot", () => {
		const { client, accept } = connect();
		const steady = accept();
		const { subscribe, getSnapshot } = client.environmentIndex;
		let notified = 0;
		subscribe(() => notified++);
		const empty = getSnapshot();

		client.subscribeEnvironmentIndex();
		expect(getSnapshot()).toBe(empty);
		expect(empty.cursor).toBeUndefined();

		sendSnapshot(steady, 3, [approval, fixAuth, addDocs]);
		expect(notified).toBe(1);
		expect(getSnapshot()).toBe(getSnapshot());
		expect(getSnapshot().cursor).toEqual({ epoch: EPOCH, seq: 3 });
		expect(listed(client, "thread")).toEqual({
			t1: { title: "Fix auth" },
			t2: { title: "Add docs" },
		});
		expect(listed(client, "needs_you")).toEqual({
			n1: { title: "Run cargo test?" },
		});

		const before = getSnapshot();
		sendChange(steady, 4, { type: "delete", kind: "needs_you", key: "n1" });
		expect(notified).toBe(2);
		expect(listed(client, "needs_you")).toEqual({});
		// Another kind keeps its map, and the old snapshot keeps what it held.
		expect(getSnapshot().records.get("thread")).toBe(
			before.records.get("thread"),
		);
		expect(before.records.get("needs_you")?.size).toBe(1);
		client.close();
	});

	test("matches Steady after resuming from its cursor", () => {
		const { client, accept } = connect();
		const first = accept();
		client.subscribeEnvironmentIndex();
		sendSnapshot(first, 3, [approval, fixAuth, addDocs]);
		first.close();
		expect(listed(client, "thread")).toHaveProperty("t2");

		const second = accept();
		expect(subscribeRequest(second).body.stream).toEqual({
			type: "environment_index",
			cursor: { epoch: EPOCH, seq: 3 },
		});
		const rename: IndexChange = {
			type: "upsert",
			record: { kind: "thread", key: "t1", value: { title: "Fix login" } },
		};
		sendChange(second, 4, rename);
		sendChange(second, 5, { type: "delete", kind: "thread", key: "t2" });
		// A change the cache already holds, sent again, changes nothing.
		const resumed = client.environmentIndex.getSnapshot();
		sendChange(second, 4, rename);

		expect(client.environmentIndex.getSnapshot()).toBe(resumed);
		expect(listed(client, "thread")).toEqual({ t1: { title: "Fix login" } });
		expect(listed(client, "needs_you")).toEqual({
			n1: { title: "Run cargo test?" },
		});
		client.close();
	});

	test("drops what a fallback snapshot no longer holds", () => {
		const { client, accept } = connect();
		const first = accept();
		client.subscribeEnvironmentIndex();
		sendSnapshot(first, 3, [approval, fixAuth, addDocs]);
		first.close();

		const second = accept();
		sendSnapshot(second, 9, [addDocs]);

		expect(client.environmentIndex.getSnapshot().cursor?.seq).toBe(9);
		expect([...client.environmentIndex.getSnapshot().records.keys()]).toEqual([
			"thread",
		]);
		expect(listed(client, "thread")).toEqual({ t2: { title: "Add docs" } });
		client.close();
	});

	test("keeps to one of two subscriptions while it lasts, and empties once both end", () => {
		const { client, accept } = connect();
		const steady = accept();
		const first = client.subscribeEnvironmentIndex();
		sendSnapshot(steady, 3, [fixAuth]);
		const second = client.subscribeEnvironmentIndex();
		sendSnapshot(steady, 4, [fixAuth, addDocs], second);
		sendChange(steady, 4, { type: "upsert", record: addDocs }, first);
		const caughtUp = client.environmentIndex.getSnapshot();
		sendChange(steady, 5, { type: "upsert", record: approval }, second);
		expect(client.environmentIndex.getSnapshot()).toBe(caughtUp);

		client.unsubscribe(first);
		expect(client.environmentIndex.getSnapshot().cursor?.seq).toBe(5);
		client.unsubscribe(second);
		expect(client.environmentIndex.getSnapshot().cursor).toBeUndefined();
		expect(client.environmentIndex.getSnapshot().records.size).toBe(0);
		client.close();
	});

	test("falls back to the subscription that is furthest along", () => {
		const { client, accept } = connect();
		const steady = accept();
		const shown = client.subscribeEnvironmentIndex();
		sendSnapshot(steady, 5, [addDocs], shown);
		const behind = client.subscribeEnvironmentIndex();
		sendSnapshot(steady, 3, [fixAuth, addDocs], behind);
		const current = client.subscribeEnvironmentIndex();
		sendSnapshot(steady, 5, [addDocs], current);

		client.unsubscribe(shown);

		expect(client.environmentIndex.getSnapshot().cursor?.seq).toBe(5);
		expect(listed(client, "thread")).toEqual({ t2: { title: "Add docs" } });
		client.close();
	});

	test("empties when Steady refuses to resume the subscription", () => {
		const { client, accept } = connect();
		const first = accept();
		client.subscribeEnvironmentIndex();
		sendSnapshot(first, 3, [fixAuth]);
		first.close();

		const steady = accept();
		const { id } = subscribeRequest(steady);
		steady.sendJson({
			type: "response",
			id,
			error: { code: "unknown_stream", message: "no Environment index" },
		});

		expect(client.environmentIndex.getSnapshot().cursor).toBeUndefined();
		expect(client.environmentIndex.getSnapshot().records.size).toBe(0);
		client.close();
	});
});
