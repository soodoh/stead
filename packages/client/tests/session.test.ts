import { describe, expect, test } from "bun:test";
import type { Frame } from "../src/codec.ts";
import type {
	Build,
	ControlFrame,
	RequestBody,
} from "../src/generated/protocol.ts";
import {
	ClientSession,
	isMutatingRequest,
	PROTOCOL_MAJOR,
	type SessionOutput,
} from "../src/session.ts";

const BUILD: Build = {
	version: "0.1.0",
	git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be",
};

const ENV_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const NONCE =
	"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

function control(frame: ControlFrame): Frame {
	return { kind: "control", frame };
}

function serverHello(): Frame {
	return control({
		type: "server_hello",
		protocol_major: PROTOCOL_MAJOR,
		build: BUILD,
		environment_id: ENV_ID,
		capabilities: [],
		nonce: NONCE,
	});
}

function openSession(session: ClientSession): SessionOutput[] {
	session.start();
	session.transportConnected();
	session.handleFrame(serverHello());
	session.handleFrame(control({ type: "welcome" }));
	return session.drainOutputs();
}

describe("ClientSession (sans-IO core)", () => {
	test("runs handshake with caller-chosen client kind, auth, and sorted capabilities", () => {
		const session = new ClientSession({
			build: BUILD,
			capabilities: ["z_cap", "a_cap", "z_cap"],
			clientKind: "web",
			auth: { type: "local" },
		});

		session.start();
		expect(session.drainOutputs()).toEqual([{ kind: "connect" }]);

		session.transportConnected();
		expect(session.drainOutputs()).toEqual([]);

		session.handleFrame(serverHello());
		expect(session.drainOutputs()).toEqual([
			{
				kind: "send",
				frame: control({
					type: "hello",
					protocol_major: PROTOCOL_MAJOR,
					build: BUILD,
					capabilities: ["a_cap", "z_cap"],
					client_kind: "web",
					auth: { type: "local" },
				}),
			},
		]);

		session.handleFrame(control({ type: "welcome" }));
		expect(session.isOpen()).toBe(true);
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: { type: "connected", environment_id: ENV_ID },
			},
		]);
	});

	test("surfaces rejection as a client event, closes transport, and does not reconnect", () => {
		const session = new ClientSession({
			protocolMajor: 1,
			build: BUILD,
			clientKind: "stead",
			auth: { type: "local" },
		});

		session.start();
		session.transportConnected();
		session.handleFrame(serverHello());
		session.drainOutputs();

		session.handleFrame(
			control({ type: "rejected", reason: { type: "major_mismatch" } }),
		);
		expect(session.isRejected()).toBe(true);
		expect(session.isOpen()).toBe(false);
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: { type: "rejected", reason: { type: "major_mismatch" } },
			},
			{ kind: "close" },
		]);

		// Subsequent transport close must emit neither disconnected nor a reconnect timer.
		session.transportDisconnected(1000);
		expect(session.drainOutputs()).toEqual([]);
	});

	test("does not emit disconnected when transport closes before welcome, and schedules reconnect", () => {
		const session = new ClientSession(
			{ build: BUILD, clientKind: "stead", auth: { type: "local" } },
			{ backoff: { initialMs: 100, maxMs: 500, jitter: 0 } },
		);

		session.start();
		session.transportConnected();
		session.handleFrame(serverHello());
		session.drainOutputs();

		session.transportDisconnected(1_000);
		expect(session.drainOutputs()).toEqual([
			{ kind: "schedule_tick", atMs: 1_100 },
		]);

		session.tick(1_099);
		expect(session.drainOutputs()).toEqual([]);

		session.tick(1_100);
		expect(session.drainOutputs()).toEqual([{ kind: "connect" }]);
	});

	test("tracks requests, delivers result and error responses, and ignores unknown response ids", () => {
		const session = new ClientSession({
			build: BUILD,
			clientKind: "stead",
			auth: { type: "local" },
		});
		openSession(session);

		const req1 = session.request({ type: "ping" });
		const req2 = session.request(
			{ type: "ping" },
			"017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
		);
		expect(req1).toBe(1);
		expect(req2).toBe(2);
		expect(session.drainOutputs()).toEqual([
			{
				kind: "send",
				frame: control({ type: "request", id: 1, body: { type: "ping" } }),
			},
			{
				kind: "send",
				frame: control({
					type: "request",
					id: 2,
					client_request_id: "017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
					body: { type: "ping" },
				}),
			},
		]);

		// Unknown wire id is ignored.
		session.handleFrame(
			control({ type: "response", id: 99, result: { type: "pong" } }),
		);
		expect(session.drainOutputs()).toEqual([]);

		// Error response for req2, result response for req1.
		session.handleFrame(
			control({
				type: "response",
				id: 2,
				error: {
					code: "missing_client_request_id",
					message: "missing id",
				},
			}),
		);
		session.handleFrame(
			control({ type: "response", id: 1, result: { type: "pong" } }),
		);
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "response",
					request_id: 2,
					error: {
						code: "missing_client_request_id",
						message: "missing id",
					},
				},
			},
			{
				kind: "event",
				event: {
					type: "response",
					request_id: 1,
					result: { type: "pong" },
				},
			},
		]);
	});

	test("drops unsent frames on disconnect and re-sends unanswered requests after the next welcome", () => {
		const session = new ClientSession(
			{ build: BUILD, clientKind: "stead", auth: { type: "local" } },
			{ backoff: { initialMs: 50, maxMs: 50, jitter: 0 } },
		);
		openSession(session);

		// Request is queued, then connection drops BEFORE outputs are drained.
		const id = session.request(
			{ type: "ping" },
			"017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
		);
		expect(id).toBe(1);
		session.transportDisconnected(100);
		expect(session.drainOutputs()).toEqual([
			{ kind: "event", event: { type: "disconnected" } },
			{ kind: "schedule_tick", atMs: 150 },
		]);

		session.tick(150);
		expect(session.drainOutputs()).toEqual([{ kind: "connect" }]);
		session.transportConnected();
		session.handleFrame(serverHello());

		// Only hello is sent before welcome; the queued request waits.
		expect(session.drainOutputs()).toEqual([
			{
				kind: "send",
				frame: control({
					type: "hello",
					protocol_major: PROTOCOL_MAJOR,
					build: BUILD,
					capabilities: [],
					client_kind: "stead",
					auth: { type: "local" },
				}),
			},
		]);

		session.handleFrame(control({ type: "welcome" }));
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: { type: "connected", environment_id: ENV_ID },
			},
			{
				kind: "send",
				frame: control({
					type: "request",
					id: 1,
					client_request_id: "017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
					body: { type: "ping" },
				}),
			},
		]);
	});

	test("backs off exponentially with jitter up to maxMs and resets after welcome", () => {
		// Alternate random values between 0.0 (lower jitter bound) and 1.0 (upper bound).
		const draws = [0, 0.5, 1, 0.25, 0.75, 0];
		let drawIndex = 0;
		const session = new ClientSession(
			{ build: BUILD, clientKind: "stead", auth: { type: "local" } },
			{
				backoff: { initialMs: 100, maxMs: 500, jitter: 0.5 },
				random: () => draws[drawIndex++] ?? 0.5,
			},
		);

		session.start();
		session.drainOutputs();

		let now = 1_000;
		const scheduledDelays: number[] = [];
		for (let attempt = 0; attempt < 5; attempt++) {
			session.transportConnectFailed(now);
			const [output] = session.drainOutputs();
			expect(output?.kind).toBe("schedule_tick");
			const atMs = (output as { kind: "schedule_tick"; atMs: number }).atMs;
			scheduledDelays.push(atMs - now);
			now = atMs;
			session.tick(now);
			expect(session.drainOutputs()).toEqual([{ kind: "connect" }]);
		}

		// Base sequence: 100, 200, 400, 500, 500.
		// With jitter=0.5 -> [base*0.5, base]:
		// draws: 0 -> 50, 0.5 -> 150, 1 -> 400, 0.25 -> 313, 0.75 -> 438.
		expect(scheduledDelays).toEqual([50, 150, 400, 313, 438]);

		// Completing a handshake resets backoff to initialMs (100, draw 0 -> 50).
		session.transportConnected();
		session.handleFrame(serverHello());
		session.handleFrame(control({ type: "welcome" }));
		session.drainOutputs();

		session.transportDisconnected(now);
		const outputs = session.drainOutputs();
		expect(outputs).toEqual([
			{ kind: "event", event: { type: "disconnected" } },
			{ kind: "schedule_tick", atMs: now + 50 },
		]);
	});

	test("close stops reconnecting and closes an active transport", () => {
		const session = new ClientSession({
			build: BUILD,
			clientKind: "stead",
			auth: { type: "local" },
		});
		openSession(session);

		session.close();
		expect(session.isClosed()).toBe(true);
		expect(session.drainOutputs()).toEqual([{ kind: "close" }]);

		session.transportDisconnected(500);
		expect(session.drainOutputs()).toEqual([]);
	});

	test("classifies mutating vs non-mutating requests", () => {
		expect(isMutatingRequest({ type: "ping" })).toBe(false);
		expect(
			isMutatingRequest({
				type: "subscribe",
				subscription_id: 1,
				stream: { type: "thread_log", thread_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV" },
			}),
		).toBe(false);
		expect(isMutatingRequest({ type: "unsubscribe", subscription_id: 1 })).toBe(
			false,
		);
		expect(isMutatingRequest({ type: "unsupported" })).toBe(false);
		expect(
			isMutatingRequest({ type: "test_increment" } as unknown as RequestBody),
		).toBe(true);
	});
});
