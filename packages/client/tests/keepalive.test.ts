import { describe, expect, test } from "bun:test";
import {
	Client,
	type ClientEvent,
	DEAD_AFTER_MS,
	localClientConfig,
	PING_AFTER_MS,
	PROTOCOL_MAJOR,
	type TransportDialer,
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

const ENV_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const THREAD_ID = "01KCRT0000THREAD0000000001";
const TERMINAL_ID = "01KCRT0000TERM000000000001";
const EPOCH = "01KCRT0000EP0CH00000000001";
const BACKOFF_MS = 50;

function connect(wrap: (dial: TransportDialer) => TransportDialer = (d) => d) {
	const clock = new ManualClock(1_000);
	const transport = createInMemoryTransport();
	const client = Client.connect({
		config: localClientConfig(BUILD, "web"),
		dial: wrap(transport.dial),
		clock,
		backoff: { initialMs: BACKOFF_MS, maxMs: BACKOFF_MS, jitter: 0 },
	});
	const accept = (): InMemorySteadyEnd => {
		const steady = transport.accept();
		if (steady === undefined) {
			throw new Error("expected the client to have connected");
		}
		return steady;
	};
	return { clock, client, transport, accept };
}

function serverHello(steady: InMemorySteadyEnd): void {
	steady.sendJson({
		type: "server_hello",
		protocol_major: PROTOCOL_MAJOR,
		build: BUILD,
		environment_id: ENV_ID,
		capabilities: [],
		nonce: "00".repeat(32),
	});
}

function shakeHands(steady: InMemorySteadyEnd): void {
	serverHello(steady);
	steady.receive(); // hello
	steady.sendJson({ type: "welcome" });
}

function sent(steady: InMemorySteadyEnd): unknown[] {
	const frames: unknown[] = [];
	for (let raw = steady.receive(); raw !== undefined; raw = steady.receive()) {
		frames.push(typeof raw === "string" ? JSON.parse(raw) : raw);
	}
	return frames;
}

function events(client: Client): ClientEvent[] {
	const seen: ClientEvent[] = [];
	for (let e = client.events.tryNext(); e; e = client.events.tryNext()) {
		seen.push(e);
	}
	return seen;
}

function ping(id: number) {
	return { type: "request", id, body: { type: "ping" } };
}

function pong(steady: InMemorySteadyEnd, id: number): void {
	steady.sendJson({ type: "response", id, result: { type: "pong" } });
}

const CONNECTED: ClientEvent = { type: "connected", environment_id: ENV_ID };

describe("Client keepalive", () => {
	test("an idle client pings again and again, and the app hears nothing of it", () => {
		const { clock, client, accept } = connect();
		const steady = accept();
		shakeHands(steady);

		clock.advanceBy(PING_AFTER_MS - 1);
		expect(sent(steady)).toEqual([]);
		clock.advanceBy(1);
		expect(sent(steady)).toEqual([ping(1)]);
		pong(steady, 1);
		for (let id = 2; id <= 6; id++) {
			clock.advanceBy(PING_AFTER_MS);
			expect(sent(steady)).toEqual([ping(id)]);
			pong(steady, id);
		}

		expect(steady.isClosed()).toBe(false);
		expect(events(client)).toEqual([CONNECTED]);
		client.close();
	});

	test("a client that only receives pings too, and one that sends does not", () => {
		const { clock, client, accept } = connect();
		const steady = accept();
		shakeHands(steady);

		clock.advanceBy(PING_AFTER_MS - 1);
		pong(steady, 1000); // An answer to nothing, which only keeps the client busy.
		clock.advanceBy(1);
		expect(sent(steady)).toEqual([ping(1)]);

		clock.advanceBy(PING_AFTER_MS - 1);
		client.request({ type: "thread_list" });
		expect(sent(steady)).toHaveLength(1);
		clock.advanceBy(PING_AFTER_MS - 1);
		expect(sent(steady)).toEqual([]);
		clock.advanceBy(1);
		expect(sent(steady)).toEqual([ping(3)]);
		client.close();
	});

	test("a missed keepalive reconnects and resumes every subscription", () => {
		const { clock, client, transport, accept } = connect();
		const first = accept();
		shakeHands(first);
		const log = client.subscribeThreadLog(THREAD_ID);
		client.subscribeEnvironmentIndex();
		const view = client.attachTerminal(TERMINAL_ID, { columns: 80, rows: 24 });
		first.sendJson({
			type: "thread_log_snapshot_end",
			subscription_id: log,
			cursor: { epoch: EPOCH, seq: 4 },
		});
		client.resizeTerminal(view, { columns: 100, rows: 30 });
		sent(first);
		events(client);

		clock.advanceBy(DEAD_AFTER_MS - 1);
		expect(first.isClosed()).toBe(false);
		// The pings went unanswered, and no `ping` is sent again on the next connection.
		expect(sent(first)).toHaveLength(2);
		clock.advanceBy(1);
		expect(first.isClosed()).toBe(true);
		expect(events(client)).toEqual([{ type: "disconnected" }]);
		expect(transport.accept()).toBeUndefined();

		clock.advanceBy(BACKOFF_MS);
		const second = accept();
		shakeHands(second);
		expect(events(client)).toEqual([CONNECTED]);
		expect(sent(second)).toEqual([
			{
				type: "request",
				id: 1,
				body: {
					type: "subscribe",
					subscription_id: 1,
					stream: {
						type: "thread_log",
						thread_id: THREAD_ID,
						cursor: { epoch: EPOCH, seq: 4 },
					},
				},
			},
			{
				type: "request",
				id: 2,
				body: {
					type: "subscribe",
					subscription_id: 2,
					stream: { type: "environment_index" },
				},
			},
			{
				type: "request",
				id: 3,
				body: {
					type: "subscribe",
					subscription_id: 3,
					stream: {
						type: "terminal",
						terminal_id: TERMINAL_ID,
						size: { columns: 100, rows: 30 },
					},
				},
			},
		]);
		client.close();
	});

	test("anything that arrives keeps the connection, a part of a snapshot included", () => {
		const { clock, client, accept } = connect();
		const steady = accept();
		shakeHands(steady);
		client.attachTerminal(TERMINAL_ID, { columns: 80, rows: 24 });
		steady.sendJson({
			type: "response",
			id: 1,
			result: {
				type: "terminal_attached",
				size: { columns: 80, rows: 24 },
				snapshot_len: 9,
			},
		});

		for (let part = 0; part < 3; part++) {
			clock.advanceBy(DEAD_AFTER_MS - 1);
			steady.send(new Uint8Array([0, 0, 0, 1, part]));
		}

		expect(steady.isClosed()).toBe(false);
		client.close();
	});

	test("a connection that brings nothing during the handshake is dropped", () => {
		const { clock, client, accept } = connect();
		const mute = accept();
		clock.advanceBy(DEAD_AFTER_MS);
		expect(mute.isClosed()).toBe(true);

		clock.advanceBy(BACKOFF_MS);
		const greeted = accept();
		clock.advanceBy(DEAD_AFTER_MS - 1);
		serverHello(greeted);
		clock.advanceBy(DEAD_AFTER_MS - 1);
		expect(greeted.isClosed()).toBe(false);
		clock.advanceBy(1);
		expect(greeted.isClosed()).toBe(true);
		// It never opened, so there is nothing to report.
		expect(events(client)).toEqual([]);
		client.close();
	});

	test("a connection that is slow to open still has the whole time for its handshake", () => {
		let open = () => {};
		const { clock, client, accept } = connect((dial) => (callbacks) => {
			open = callbacks.onOpen;
			return dial({ ...callbacks, onOpen() {} });
		});
		const steady = accept();
		clock.advanceBy(DEAD_AFTER_MS - 1);
		open();
		clock.advanceBy(DEAD_AFTER_MS - 1);
		expect(steady.isClosed()).toBe(false);
		clock.advanceBy(1);
		expect(steady.isClosed()).toBe(true);
		client.close();
	});

	test("a dial that never opens is given up", () => {
		let dials = 0;
		let closes = 0;
		const { clock, client } = connect(() => () => {
			dials++;
			return {
				send() {},
				close() {
					closes++;
				},
			};
		});

		clock.advanceBy(DEAD_AFTER_MS);
		expect([dials, closes]).toEqual([1, 1]);
		clock.advanceBy(BACKOFF_MS);
		expect(dials).toBe(2);
		client.close();
		expect(closes).toBe(2);
		expect(clock.fireNextTimer()).toBe(false);
	});

	test("a long frame that is still going out keeps the connection", () => {
		let buffered = 0;
		const { clock, client, accept } = connect((dial) => (callbacks) => {
			const connection = dial(callbacks);
			return {
				send: (message) => connection.send(message),
				close: () => connection.close(),
				get bufferedAmount() {
					return buffered;
				},
			};
		});
		const steady = accept();
		shakeHands(steady);
		const view = client.attachTerminal(TERMINAL_ID, { columns: 80, rows: 24 });
		buffered = 8_000_000;
		client.terminalInput(view, new Uint8Array([1]));

		// The transport takes some of it in every interval.
		for (let tick = 0; tick < 8; tick++) {
			buffered -= 500_000;
			clock.advanceBy(PING_AFTER_MS);
		}
		expect(steady.isClosed()).toBe(false);

		// Then nothing more goes out, and the pings only add to what waits.
		buffered += 100;
		clock.advanceBy(DEAD_AFTER_MS);
		expect(steady.isClosed()).toBe(true);
		client.close();
	});
});
