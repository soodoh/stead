import { describe, expect, test } from "bun:test";
import {
	Client,
	type Clock,
	createInMemoryTransport,
	localClientConfig,
	PROTOCOL_MAJOR,
	type RequestBody,
} from "../src/index.ts";

const BUILD = {
	version: "0.1.0",
	git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be",
};

const ENV_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const NONCE =
	"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

const UUID_V7_PATTERN =
	/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

class ManualClock implements Clock {
	private currentMs = 1_700_000_000_000;
	private nextHandle = 1;
	private readonly timers = new Map<
		number,
		{ atMs: number; callback: () => void }
	>();

	now(): number {
		return this.currentMs;
	}

	setTimeout(callback: () => void, delayMs: number): number {
		const handle = this.nextHandle++;
		this.timers.set(handle, {
			atMs: this.currentMs + Math.max(0, delayMs),
			callback,
		});
		return handle;
	}

	clearTimeout(handle: unknown): void {
		if (typeof handle === "number") {
			this.timers.delete(handle);
		}
	}

	advanceBy(ms: number): void {
		const target = this.currentMs + ms;
		while (true) {
			let earliestHandle: number | undefined;
			let earliestAt = Number.POSITIVE_INFINITY;
			for (const [handle, timer] of this.timers) {
				if (timer.atMs <= target && timer.atMs < earliestAt) {
					earliestAt = timer.atMs;
					earliestHandle = handle;
				}
			}
			if (earliestHandle === undefined) {
				break;
			}
			const timer = this.timers.get(earliestHandle);
			this.timers.delete(earliestHandle);
			this.currentMs = earliestAt;
			timer?.callback();
		}
		this.currentMs = target;
	}
}

function acceptOrFail(transport: ReturnType<typeof createInMemoryTransport>) {
	const server = transport.accept();
	if (server === undefined) {
		throw new Error("expected an accepted in-memory connection");
	}
	return server;
}

function sendServerHello(server: { sendJson(frame: unknown): void }): void {
	server.sendJson({
		type: "server_hello",
		protocol_major: PROTOCOL_MAJOR,
		build: BUILD,
		environment_id: ENV_ID,
		capabilities: [],
		nonce: NONCE,
	});
}

describe("Client", () => {
	test("connects over a transport, sends requests, and yields events as an async iterable", async () => {
		const transport = createInMemoryTransport();
		const client = Client.connect({
			config: localClientConfig(BUILD, "stead"),
			dial: transport.dial,
		});

		const server = acceptOrFail(transport);
		sendServerHello(server);
		expect(JSON.parse(server.receive() as string)).toEqual({
			type: "hello",
			protocol_major: 0,
			build: BUILD,
			capabilities: [],
			client_kind: "stead",
			auth: { type: "local" },
		});

		server.sendJson({ type: "welcome" });
		const reqId = client.request({ type: "ping" });
		expect(reqId).toBe(1);
		expect(JSON.parse(server.receive() as string)).toEqual({
			type: "request",
			id: 1,
			body: { type: "ping" },
		});

		server.sendJson({ type: "response", id: 1, result: { type: "pong" } });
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
		const clock = new ManualClock();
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

		// Drop transport before server responds.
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

	test("sends protocol_error and reconnects when the server sends a malformed frame", async () => {
		const clock = new ManualClock();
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
});
