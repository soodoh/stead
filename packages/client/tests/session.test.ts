import { describe, expect, spyOn, test } from "bun:test";
import { encodeFrame, type Frame, MAX_FRAME_LEN } from "../src/codec.ts";
import type {
	Build,
	ControlFrame,
	Item,
	RequestBody,
} from "../src/generated/protocol.ts";
import {
	ClientSession,
	isMutatingRequest,
	localClientConfig,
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

function expectCleanOpen(outputs: SessionOutput[]): void {
	expect(outputs).toEqual([
		{ kind: "connect" },
		{
			kind: "send",
			frame: control({
				type: "hello",
				protocol_major: PROTOCOL_MAJOR,
				build: BUILD,
				capabilities: [],
				client_kind: "web",
				auth: { type: "local" },
			}),
		},
		{
			kind: "event",
			event: { type: "connected", environment_id: ENV_ID },
		},
	]);
}

function openSession(session: ClientSession): SessionOutput[] {
	session.start();
	session.transportConnected();
	session.handleFrame(serverHello());
	session.handleFrame(control({ type: "welcome" }));
	return session.drainOutputs();
}

describe("ClientSession (sans-IO core)", () => {
	test("refuses a file that fits in no frame without sending it", () => {
		const session = new ClientSession({
			build: BUILD,
			clientKind: "web",
			auth: { type: "local" },
		});
		openSession(session);
		const bytes = "A".repeat(16 * 1024 * 1024);
		const request_id = session.request({
			type: "attachment_upload",
			name: "big.bin",
			bytes,
		});
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "response",
					request_id,
					error: {
						code: "attachment_too_large",
						message: expect.any(String),
					},
				},
			},
		]);
	});

	test("refuses oversized non-attachment requests without tracking or sending them", () => {
		const threadId = "01KCRT0000THREAD0000000001";
		const bodies: RequestBody[] = [
			// Exceeds MAX_FRAME_LEN raw.
			{
				type: "thread_send",
				thread_id: threadId,
				text: "a".repeat(MAX_FRAME_LEN),
			},
			// Under 16 MiB raw, over 16 MiB once JSON-escaped.
			{
				type: "thread_send",
				thread_id: threadId,
				text: "\x00".repeat(3 * 1024 * 1024),
			},
			{
				type: "settings_replace",
				base: "rev-1",
				text: "\n".repeat(9 * 1024 * 1024),
			},
			{
				type: "terminal_open",
				on_exit: "keep",
				ephemeral: true,
				input_file: { name: "big.bin", bytes: "A".repeat(MAX_FRAME_LEN) },
			},
		];

		for (const body of bodies) {
			// Connected: refused immediately, nothing sent now or after reconnect.
			const connected = new ClientSession(localClientConfig(BUILD, "web"));
			openSession(connected);
			const connectedId = connected.request(body);
			expect(connected.drainOutputs()).toEqual([
				{
					kind: "event",
					event: {
						type: "response",
						request_id: connectedId,
						error: {
							code: "request_too_large",
							message: expect.any(String),
						},
					},
				},
			]);
			connected.transportDisconnected(100);
			connected.drainOutputs();
			connected.tick(10_000);
			connected.drainOutputs();
			connected.transportConnected();
			connected.handleFrame(serverHello());
			connected.drainOutputs();
			connected.handleFrame(control({ type: "welcome" }));
			expect(connected.drainOutputs()).toEqual([
				{
					kind: "event",
					event: { type: "connected", environment_id: ENV_ID },
				},
			]);

			// Disconnected: refused immediately, nothing sent on connect.
			const disconnected = new ClientSession(localClientConfig(BUILD, "web"));
			const disconnectedId = disconnected.request(body);
			expect(disconnected.drainOutputs()).toEqual([
				{
					kind: "event",
					event: {
						type: "response",
						request_id: disconnectedId,
						error: {
							code: "request_too_large",
							message: expect.any(String),
						},
					},
				},
			]);
			expectCleanOpen(openSession(disconnected));
		}

		// Oversized attachment_upload while disconnected still returns attachment_too_large.
		const session = new ClientSession(localClientConfig(BUILD, "web"));
		const attachmentId = session.request({
			type: "attachment_upload",
			name: "big.bin",
			bytes: "A".repeat(MAX_FRAME_LEN),
		});
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "response",
					request_id: attachmentId,
					error: {
						code: "attachment_too_large",
						message: expect.any(String),
					},
				},
			},
		]);
		expectCleanOpen(openSession(session));
	});

	test("counts envelope and length-prefixed kind byte when enforcing frame limit", () => {
		const threadId = "01KCRT0000THREAD0000000001";
		const clientRequestId = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f";
		const baseFrame: ControlFrame = {
			type: "request",
			id: 1,
			client_request_id: clientRequestId,
			body: { type: "thread_send", thread_id: threadId, text: "" },
		};
		const baseLen =
			1 + new TextEncoder().encode(JSON.stringify(baseFrame)).byteLength;
		const maxTextLen = MAX_FRAME_LEN - baseLen;

		// Exact MAX_FRAME_LEN (including kind byte and client_request_id) fits and is sent.
		const fitting = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(fitting);
		const fittingId = fitting.request(
			{
				type: "thread_send",
				thread_id: threadId,
				text: "a".repeat(maxTextLen),
			},
			clientRequestId,
		);
		const sent = fitting.drainOutputs();
		expect(sent).toHaveLength(1);
		const sentOutput = sent[0];
		expect(sentOutput?.kind).toBe("send");
		if (sentOutput?.kind !== "send" || sentOutput.frame.kind !== "control") {
			throw new Error("expected a sent control frame");
		}
		expect(1 + (encodeFrame(sentOutput.frame) as string).length).toBe(
			MAX_FRAME_LEN,
		);
		fitting.handleFrame(
			control({
				type: "response",
				id: 1,
				result: { type: "thread_interrupt_requested" },
			}),
		);
		expect(fitting.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "response",
					request_id: fittingId,
					result: { type: "thread_interrupt_requested" },
				},
			},
		]);

		// One byte longer exceeds length-prefixed framing even though WebSocket would allow it.
		const tooLarge = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(tooLarge);
		const tooLargeId = tooLarge.request(
			{
				type: "thread_send",
				thread_id: threadId,
				text: "a".repeat(maxTextLen + 1),
			},
			clientRequestId,
		);
		expect(tooLarge.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "response",
					request_id: tooLargeId,
					error: {
						code: "request_too_large",
						message: expect.any(String),
					},
				},
			},
		]);

		// Queued while disconnected fitting id=1, then pushed over MAX_FRAME_LEN when 9
		// subscriptions bump its wire id to 10 (one extra digit).
		const reconnect = new ClientSession(localClientConfig(BUILD, "web"));
		for (let i = 0; i < 9; i++) {
			reconnect.subscribeEnvironmentIndex();
		}
		const queuedId = reconnect.request(
			{
				type: "thread_send",
				thread_id: threadId,
				text: "a".repeat(maxTextLen),
			},
			clientRequestId,
		);
		expect(reconnect.drainOutputs()).toEqual([]);
		reconnect.start();
		reconnect.transportConnected();
		reconnect.handleFrame(serverHello());
		reconnect.drainOutputs();
		reconnect.handleFrame(control({ type: "welcome" }));
		const outputs = reconnect.drainOutputs();
		expect(outputs.filter((output) => output.kind === "send")).toHaveLength(9);
		expect(
			outputs.filter(
				(output) =>
					output.kind === "event" &&
					output.event.type === "response" &&
					output.event.request_id === queuedId &&
					"error" in output.event &&
					output.event.error.code === "request_too_large",
			),
		).toHaveLength(1);

		// A borderline attachment_upload that fails the loose 1024-byte heuristic yet fits in
		// MAX_FRAME_LEN is still sent; one byte over MAX_FRAME_LEN returns attachment_too_large.
		const name = "a".repeat(200);
		const uploadBaseLen =
			1 +
			new TextEncoder().encode(
				JSON.stringify({
					type: "request",
					id: 1,
					body: { type: "attachment_upload", name, bytes: "" },
				} satisfies ControlFrame),
			).byteLength;
		const borderline = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(borderline);
		borderline.request({
			type: "attachment_upload",
			name,
			bytes: "A".repeat(MAX_FRAME_LEN - uploadBaseLen),
		});
		expect(borderline.drainOutputs().map((output) => output.kind)).toEqual([
			"send",
		]);

		const overUpload = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(overUpload);
		const overUploadId = overUpload.request({
			type: "attachment_upload",
			name,
			bytes: "A".repeat(MAX_FRAME_LEN - uploadBaseLen + 1),
		});
		expect(overUpload.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "response",
					request_id: overUploadId,
					error: { code: "attachment_too_large", message: expect.any(String) },
				},
			},
		]);

		// Non-base64 bytes strings containing escapable characters are still caught in TS.
		const escapedUpload = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(escapedUpload);
		const escapedUploadId = escapedUpload.request({
			type: "attachment_upload",
			name: "bad.bin",
			bytes: "\x00".repeat(3 * 1024 * 1024),
		});
		expect(escapedUpload.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "response",
					request_id: escapedUploadId,
					error: { code: "attachment_too_large", message: expect.any(String) },
				},
			},
		]);

		const escapedInputFile = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(escapedInputFile);
		const escapedInputFileId = escapedInputFile.request({
			type: "terminal_open",
			on_exit: "keep",
			ephemeral: true,
			input_file: { name: "bad.bin", bytes: "\x00".repeat(3 * 1024 * 1024) },
		});
		expect(escapedInputFile.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "response",
					request_id: escapedInputFileId,
					error: { code: "request_too_large", message: expect.any(String) },
				},
			},
		]);
	});

	test("skips JSON serialization when cheap bounds prove a request fits", () => {
		const threadId = "01KCRT0000THREAD0000000001";
		const session = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(session);
		const bodies: RequestBody[] = [
			{
				type: "thread_send",
				thread_id: threadId,
				text: "a".repeat(2 * 1024 * 1024),
			},
			{
				type: "settings_replace",
				base: "rev-1",
				text: "a".repeat(2 * 1024 * 1024),
			},
			{
				type: "terminal_open",
				on_exit: "keep",
				ephemeral: true,
				input_file: { name: "ok.bin", bytes: "A".repeat(10 * 1024 * 1024) },
			},
			{
				type: "attachment_upload",
				name: "ok.bin",
				bytes: "A".repeat(13 * 1024 * 1024),
			},
		];
		const spy = spyOn(JSON, "stringify");
		try {
			for (const body of bodies) {
				session.request(body);
			}
			expect(spy).not.toHaveBeenCalled();
		} finally {
			spy.mockRestore();
		}
		expect(session.drainOutputs()).toHaveLength(bodies.length);
	});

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
		expect(isMutatingRequest({ type: "thread_list" })).toBe(false);
		expect(
			isMutatingRequest({
				type: "thread_search",
				query: "cafe",
			}),
		).toBe(false);
		expect(
			isMutatingRequest({
				type: "file_search",
				cwd: "/code/stead",
				query: "fsrc",
			}),
		).toBe(false);
		expect(
			isMutatingRequest({
				type: "thread_diff",
				thread_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
				range: { type: "thread" },
			}),
		).toBe(false);
		expect(isMutatingRequest({ type: "project_list" })).toBe(false);
		expect(isMutatingRequest({ type: "harness_list" })).toBe(false);
		expect(isMutatingRequest({ type: "doctor" })).toBe(false);
		expect(isMutatingRequest({ type: "holders_list" })).toBe(false);
		expect(
			isMutatingRequest({
				type: "holder_kill",
				holder_id: "h",
				signal: "terminate",
			}),
		).toBe(true);
		expect(
			isMutatingRequest({ type: "project_resolve", cwd: "/code/stead" }),
		).toBe(false);
		expect(
			isMutatingRequest({
				type: "project_trust",
				project_id: "01KCRT0000PROJECT000000001",
			}),
		).toBe(false);
		expect(
			isMutatingRequest({
				type: "usage_report",
				start: "2026-03-08T05:00:00.000Z",
				end: "2026-03-09T04:00:00.000Z",
				bucket: "hour",
				time_zone: "America/New_York",
			}),
		).toBe(false);
		const project_id = "01KCRT0000PROJECT000000001";
		for (const body of [
			{ type: "project_add", path: "/code/stead" },
			{ type: "project_clone", source: "soodoh/stead" },
			{ type: "project_rename", project_id, title: "Stead" },
			{ type: "project_move", project_id, path: "/work/stead" },
			{ type: "project_remove", project_id, force: false },
			{ type: "project_delete", project_id, confirm: true },
			{ type: "project_set_trust", project_id, decision: "trusted" },
			{ type: "project_set_trust", project_id },
		] satisfies RequestBody[]) {
			expect(isMutatingRequest(body)).toBe(true);
		}
		const thread_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
		expect(isMutatingRequest({ type: "profile_sign_in", profile: "pi" })).toBe(
			true,
		);
		expect(isMutatingRequest({ type: "thread_create", cwd: "/" })).toBe(true);
		expect(
			isMutatingRequest({ type: "thread_send", thread_id, text: "Hello" }),
		).toBe(true);
		expect(isMutatingRequest({ type: "thread_interrupt", thread_id })).toBe(
			true,
		);
		const subagent_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
		for (const body of [
			{ type: "thread_set_options", thread_id, options: { model: "opus" } },
			{
				type: "thread_set_options",
				thread_id,
				options: { profile: "work" },
				on_background_work: "when_finished",
			},
			{ type: "thread_apply_profile_settings", thread_id },
			{ type: "thread_cancel_profile_switch", thread_id },
			{ type: "thread_fresh_session", thread_id },
			{
				type: "thread_fresh_session",
				thread_id,
				on_background_work: "keep",
			},
			{
				type: "thread_fork",
				thread_id,
				item_id: "01KCRT0000ITEM000000000003",
			},
			{
				type: "thread_rewind",
				thread_id,
				target_item_id: "01KCRT0000ITEM000000000003",
				mode: "conversation_only",
			},
			{
				type: "thread_rewind",
				thread_id,
				target_item_id: "01KCRT0000ITEM000000000003",
				mode: "files_too",
			},
			{
				type: "thread_rewind_before",
				thread_id,
				item_id: "01KCRT0000ITEM000000000003",
				mode: "conversation_only",
			},
			{ type: "thread_setup_retry", thread_id },
			{ type: "thread_setup_continue", thread_id },
			{ type: "thread_resume_now", thread_id },
			{ type: "thread_resume_at_reset", thread_id },
			{ type: "thread_mark_read", thread_id, seq: 7 },
			{
				type: "thread_link",
				thread_id,
				url: "https://github.com/soodoh/stead/pull/57",
			},
			{ type: "subagent_stop", thread_id, subagent_id },
			{ type: "subagent_background", thread_id, subagent_id },
			{ type: "subagent_steer", thread_id, subagent_id, text: "Hello" },
			{
				type: "approval_answer",
				thread_id,
				request_id: "req-1",
				option_id: "allow",
			},
			{
				type: "question_answer",
				thread_id,
				request_id: "req-2",
				answers: [],
			},
			{
				type: "question_dismiss",
				thread_id,
				request_id: "req-2",
			},
			{
				type: "background_work_stop",
				thread_id,
				work_id: "bg-1",
			},
			{ type: "thread_pin", thread_id },
			{ type: "thread_unpin", thread_id },
			{ type: "thread_archive", thread_id },
			{ type: "thread_unarchive", thread_id },
			{ type: "thread_delete", thread_id },
			{ type: "thread_delete", thread_id, remove_worktree: true },
			{ type: "thread_set_draft", thread_id, text: "draft" },
			{ type: "thread_set_draft", thread_id },
			{ type: "thread_rename", thread_id, title: "title" },
			{ type: "thread_rename", thread_id },
			{ type: "thread_regenerate_title", thread_id },
			{ type: "worktree_prune" },
			{ type: "worktree_prune", dry_run: true },
			{ type: "migration_run", t3_overlay: true },
		] satisfies RequestBody[]) {
			expect(isMutatingRequest(body)).toBe(true);
		}
		const terminal_id = "01KCRT0000TERM000000000001";
		for (const body of [
			{
				type: "terminal_open",
				project_id,
				thread_id,
				on_exit: "keep",
				ephemeral: false,
				placement: { type: "conversation_pane" },
			},
			{
				type: "terminal_open",
				on_exit: "close",
				ephemeral: true,
			},
			{ type: "terminal_close", terminal_id },
			{ type: "terminal_restart", terminal_id },
			{
				type: "open_items_layout_edit",
				project_id,
				thread_id,
				base_revision: 0,
				layout: {
					version: 1,
					revision: 0,
					conversation_pane: null,
					tabs: [],
				},
			},
		] satisfies RequestBody[]) {
			expect(isMutatingRequest(body)).toBe(true);
		}
		expect(
			isMutatingRequest({ type: "steady_restart", path: "/bin/steady" }),
		).toBe(true);
		expect(
			isMutatingRequest({ type: "test_increment" } as unknown as RequestBody),
		).toBe(true);
	});

	test("buffers chunked snapshots until end, folds live entries, ignores duplicates, and resumes from committed cursor on reconnect", () => {
		const THREAD_ID = "01KCRT0000THREAD0000000001";
		const EPOCH = "01KCRT0000EP0CH00000000001";
		const session = new ClientSession(
			{ build: BUILD, clientKind: "stead", auth: { type: "local" } },
			{ backoff: { initialMs: 10, maxMs: 10, jitter: 0 } },
		);

		// Queue both a request and a subscription before the connection opens:
		// on welcome, subscriptions must be sent before pending requests.
		const reqId = session.request({ type: "ping" });
		const subId = session.subscribeThreadLog(THREAD_ID);
		expect(reqId).toBe(1);
		expect(subId).toBe(1);
		expect(session.threadLog(subId)).toEqual({
			threadId: THREAD_ID,
			subscriptionId: subId,
			cursor: undefined,
			items: [],
			hasSnapshotBase: false,
			isTailWindow: false,
		});

		session.start();
		session.transportConnected();
		session.handleFrame(serverHello());
		session.drainOutputs();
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
					body: {
						type: "subscribe",
						subscription_id: 1,
						stream: { type: "thread_log", thread_id: THREAD_ID },
					},
				}),
			},
			{
				kind: "send",
				frame: control({
					type: "request",
					id: 2,
					body: { type: "ping" },
				}),
			},
		]);

		session.handleFrame(
			control({ type: "response", id: 1, result: { type: "subscribed" } }),
		);
		session.handleFrame(
			control({ type: "response", id: 2, result: { type: "pong" } }),
		);
		expect(session.drainOutputs()).toEqual([
			{ kind: "event", event: { type: "subscribed", subscription_id: 1 } },
			{
				kind: "event",
				event: { type: "response", request_id: 1, result: { type: "pong" } },
			},
		]);

		// First chunk arrives: must not commit or emit yet.
		session.handleFrame(
			control({
				type: "thread_log_snapshot_chunk",
				subscription_id: 1,
				items: [
					{
						id: "item-1",
						session_index: 0,
						origin: "live",
						type: "assistant_message",
						text: "Hel",
					},
				],
			}),
		);
		expect(session.drainOutputs()).toEqual([]);
		expect(session.threadLog(1)?.items).toEqual([]);
		expect(session.threadLog(1)?.cursor).toBeUndefined();

		// Snapshot end commits the buffered items and cursor.
		session.handleFrame(
			control({
				type: "thread_log_snapshot_end",
				subscription_id: 1,
				cursor: { epoch: EPOCH, seq: 1 },
			}),
		);
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "thread_log_snapshot",
					subscription_id: 1,
					cursor: { epoch: EPOCH, seq: 1 },
					items: [
						{
							id: "item-1",
							session_index: 0,
							origin: "live",
							type: "assistant_message",
							text: "Hel",
						},
					],
				},
			},
		]);

		// Duplicate entry at seq 1 is ignored.
		session.handleFrame(
			control({
				type: "thread_log_entry",
				subscription_id: 1,
				cursor: { epoch: EPOCH, seq: 1 },
				entry: {
					seq: 1,
					timestamp: "2026-12-18T09:30:01.000Z",
					body: {
						type: "patch",
						item_id: "item-1",
						patch: { type: "append_text", text: "DUP" },
					},
				},
			}),
		);
		expect(session.drainOutputs()).toEqual([]);

		// New entry at seq 2 folds in and advances committed cursor.
		session.handleFrame(
			control({
				type: "thread_log_entry",
				subscription_id: 1,
				cursor: { epoch: EPOCH, seq: 2 },
				entry: {
					seq: 2,
					timestamp: "2026-12-18T09:30:02.000Z",
					body: {
						type: "patch",
						item_id: "item-1",
						patch: { type: "append_text", text: "lo" },
					},
				},
			}),
		);
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "thread_log_entry",
					subscription_id: 1,
					cursor: { epoch: EPOCH, seq: 2 },
				},
			},
		]);
		expect(session.threadLog(1)).toEqual({
			threadId: THREAD_ID,
			subscriptionId: 1,
			cursor: { epoch: EPOCH, seq: 2 },
			items: [
				{
					id: "item-1",
					session_index: 0,
					origin: "live",
					type: "assistant_message",
					text: "Hello",
				},
			],
			hasSnapshotBase: true,
			isTailWindow: false,
		});

		// Partial snapshot chunk arrives, then connection drops before snapshot_end.
		session.handleFrame(
			control({
				type: "thread_log_snapshot_chunk",
				subscription_id: 1,
				items: [
					{
						id: "partial",
						session_index: 0,
						origin: "live",
						type: "turn_started",
					},
				],
			}),
		);
		session.transportDisconnected(100);
		session.drainOutputs();
		session.tick(110);
		session.drainOutputs();
		session.transportConnected();
		session.handleFrame(serverHello());
		session.drainOutputs();
		session.handleFrame(control({ type: "welcome" }));

		// Resubscribes from the committed cursor (seq 2) and discarded the partial snapshot.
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
					body: {
						type: "subscribe",
						subscription_id: 1,
						stream: {
							type: "thread_log",
							thread_id: THREAD_ID,
							cursor: { epoch: EPOCH, seq: 2 },
						},
					},
				}),
			},
		]);
		expect(session.threadLog(1)?.items).toEqual([
			{
				id: "item-1",
				session_index: 0,
				origin: "live",
				type: "assistant_message",
				text: "Hello",
			},
		]);
	});

	test("holds closing subscription ids until unsubscribe completes and releases them on disconnect", () => {
		const THREAD_ID = "01KCRT0000THREAD0000000001";
		const session = new ClientSession({
			build: BUILD,
			clientKind: "stead",
			auth: { type: "local" },
		});
		openSession(session);

		const sub1 = session.subscribeThreadLog(THREAD_ID);
		expect(sub1).toBe(1);
		session.drainOutputs();
		session.handleFrame(
			control({ type: "response", id: 1, result: { type: "subscribed" } }),
		);
		session.drainOutputs();

		// Unsubscribe sends request and forgets subscription immediately, but holds id 1 while in flight.
		session.unsubscribe(1);
		expect(session.threadLog(1)).toBeUndefined();
		expect(session.drainOutputs()).toEqual([
			{
				kind: "send",
				frame: control({
					type: "request",
					id: 2,
					body: { type: "unsubscribe", subscription_id: 1 },
				}),
			},
		]);

		// Subscribing while id 1 is closing picks id 2 instead of reusing 1.
		const sub2 = session.subscribeThreadLog(THREAD_ID);
		expect(sub2).toBe(2);
		session.drainOutputs();

		// Late frame for id 1 is ignored.
		session.handleFrame(
			control({
				type: "thread_log_snapshot_end",
				subscription_id: 1,
				cursor: { epoch: "01KCRT0000EP0CH00000000001", seq: 0 },
			}),
		);
		expect(session.drainOutputs()).toEqual([]);

		// Disconnect resolves any pending closing unsubscribe immediately.
		session.transportDisconnected(100);
		expect(session.drainOutputs()).toEqual([
			{ kind: "event", event: { type: "disconnected" } },
			{ kind: "event", event: { type: "unsubscribed", subscription_id: 1 } },
			{ kind: "schedule_tick", atMs: expect.any(Number) },
		]);

		// Unsubscribing while disconnected emits unsubscribed immediately.
		session.unsubscribe(2);
		expect(session.drainOutputs()).toEqual([
			{ kind: "event", event: { type: "unsubscribed", subscription_id: 2 } },
		]);
	});

	test("handles large snapshot chunks without overflowing the call stack", () => {
		const THREAD_ID = "01KCRT0000THREAD0000000001";
		const EPOCH = "01KCRT0000EP0CH00000000001";
		const session = new ClientSession({
			build: BUILD,
			clientKind: "stead",
			auth: { type: "local" },
		});
		openSession(session);

		const subId = session.subscribeThreadLog(THREAD_ID);
		session.drainOutputs();
		session.handleFrame(
			control({ type: "response", id: 1, result: { type: "subscribed" } }),
		);
		session.drainOutputs();

		// Over 65,536 items would overflow the JS call stack if spread into Array.prototype.push.
		const COUNT = 70_000;
		const items = Array.from({ length: COUNT }, (_, index) => ({
			id: `item-${index}`,
			session_index: 0,
			origin: "live" as const,
			type: "turn_started" as const,
		}));
		session.handleFrame(
			control({
				type: "thread_log_snapshot_chunk",
				subscription_id: subId,
				items,
			}),
		);
		session.handleFrame(
			control({
				type: "thread_log_snapshot_end",
				subscription_id: subId,
				cursor: { epoch: EPOCH, seq: COUNT },
			}),
		);

		const state = session.threadLog(subId);
		expect(state?.items.length).toBe(COUNT);
		expect(state?.cursor).toEqual({ epoch: EPOCH, seq: COUNT });
	});

	test("reconnectNow skips backoff only while waiting to reconnect", () => {
		const config = localClientConfig(BUILD, "web");
		const options = { backoff: { initialMs: 100, maxMs: 500, jitter: 0 } };

		// idle: no-op
		const session = new ClientSession(config, options);
		session.reconnectNow();
		expect(session.drainOutputs()).toEqual([]);

		// connecting: no-op
		session.start();
		session.drainOutputs();
		session.reconnectNow();
		expect(session.drainOutputs()).toEqual([]);

		// awaiting_server_hello: no-op
		session.transportConnected();
		session.reconnectNow();
		expect(session.drainOutputs()).toEqual([]);

		// awaiting_welcome: no-op
		session.handleFrame(serverHello());
		session.drainOutputs();
		session.reconnectNow();
		expect(session.drainOutputs()).toEqual([]);

		// open: no-op
		session.handleFrame(control({ type: "welcome" }));
		session.drainOutputs();
		session.reconnectNow();
		expect(session.drainOutputs()).toEqual([]);

		// waiting_to_reconnect: connects immediately, keeping backoff for the next failure
		session.transportDisconnected(1_000);
		expect(session.drainOutputs()).toEqual([
			{ kind: "event", event: { type: "disconnected" } },
			{ kind: "schedule_tick", atMs: 1_100 },
		]);
		session.reconnectNow();
		expect(session.nextTickAt()).toBeUndefined();
		expect(session.drainOutputs()).toEqual([{ kind: "connect" }]);

		session.transportConnectFailed(1_020);
		expect(session.drainOutputs()).toEqual([
			{ kind: "schedule_tick", atMs: 1_220 },
		]);

		// closed: no-op
		session.close();
		session.drainOutputs();
		session.reconnectNow();
		expect(session.drainOutputs()).toEqual([]);

		// rejected: no-op
		const rejected = new ClientSession(config, options);
		rejected.start();
		rejected.transportConnected();
		rejected.handleFrame(serverHello());
		rejected.handleFrame(
			control({ type: "rejected", reason: { type: "auth_failed" } }),
		);
		rejected.drainOutputs();
		rejected.reconnectNow();
		expect(rejected.drainOutputs()).toEqual([]);
	});
});

describe("ClientSession tail windows", () => {
	const THREAD_ID = "01KCRT0000THREAD0000000001";
	const EPOCH = "01KCRT0000EP0CH00000000001";

	function items(...ids: string[]): Item[] {
		return ids.map((id) => ({
			id,
			session_index: 0,
			origin: "live",
			type: "turn_started",
		}));
	}

	function snapshot(
		session: ClientSession,
		subscriptionId: number,
		...ids: string[]
	): void {
		session.handleFrame(
			control({
				type: "thread_log_snapshot_chunk",
				subscription_id: subscriptionId,
				items: items(...ids),
			}),
		);
		session.handleFrame(
			control({
				type: "thread_log_snapshot_end",
				subscription_id: subscriptionId,
				cursor: { epoch: EPOCH, seq: 9 },
			}),
		);
	}

	function answerPage(
		session: ClientSession,
		wireId: number,
		...ids: string[]
	): void {
		session.handleFrame(
			control({
				type: "response",
				id: wireId,
				result: {
					type: "thread_log_page",
					items: items(...ids),
					has_older: true,
				},
			}),
		);
	}

	/** An open session holding `c` and `d`. Its next request has the wire id 2. */
	function holdingATail(): { session: ClientSession; subscriptionId: number } {
		const session = new ClientSession({
			build: BUILD,
			clientKind: "stead",
			auth: { type: "local" },
		});
		openSession(session);
		const subscriptionId = session.subscribeThreadLogTail(THREAD_ID, 2);
		snapshot(session, subscriptionId, "c", "d");
		session.drainOutputs();
		return { session, subscriptionId };
	}

	function heldIds(session: ClientSession, subscriptionId: number) {
		return session.threadLog(subscriptionId)?.items.map((item) => item.id);
	}

	test("a page overtaken by a snapshot is dropped even when another is on its way", () => {
		const { session, subscriptionId } = holdingATail();
		session.loadOlder(subscriptionId, 1);
		snapshot(session, subscriptionId, "y", "z");
		session.loadOlder(subscriptionId, 1);
		session.drainOutputs();

		answerPage(session, 2, "b");
		expect(session.drainOutputs()).toEqual([]);
		expect(heldIds(session, subscriptionId)).toEqual(["y", "z"]);

		answerPage(session, 3, "x");
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "thread_log_page",
					subscription_id: subscriptionId,
					items: items("x"),
					has_older: true,
				},
			},
		]);
		expect(heldIds(session, subscriptionId)).toEqual(["x", "y", "z"]);
	});

	test("loads one page at a time, keeping the held items and cursor", () => {
		const { session, subscriptionId } = holdingATail();
		const before = session.threadLog(subscriptionId);
		session.loadOlder(subscriptionId, 1);
		session.loadOlder(subscriptionId, 1);
		expect(session.drainOutputs()).toHaveLength(1);

		answerPage(session, 2, "b");
		const after = session.threadLog(subscriptionId);
		expect(after?.cursor).toEqual({ epoch: EPOCH, seq: 9 });
		// Held items stay the same objects, so a view can skip re-rendering them.
		expect(after?.items[1]).toBe(before?.items[0] as Item);
		expect(after?.items[2]).toBe(before?.items[1] as Item);

		session.loadOlder(subscriptionId, 1);
		answerPage(session, 3, "a");
		expect(heldIds(session, subscriptionId)).toEqual(["a", "b", "c", "d"]);
	});

	test("moves an item created again from before the window back to its place", () => {
		const { session, subscriptionId } = holdingATail();
		session.handleFrame(
			control({
				type: "thread_log_entry",
				subscription_id: subscriptionId,
				cursor: { epoch: EPOCH, seq: 10 },
				entry: {
					seq: 10,
					timestamp: "2026-12-18T09:30:00.000Z",
					body: {
						type: "create",
						item: {
							id: "a",
							session_index: 0,
							origin: "live",
							type: "fresh_session",
						},
					},
				},
			}),
		);
		expect(heldIds(session, subscriptionId)).toEqual(["c", "d", "a"]);

		session.loadOlder(subscriptionId, 2);
		answerPage(session, 2, "a", "b");
		expect(heldIds(session, subscriptionId)).toEqual(["a", "b", "c", "d"]);
		// The held copy wins: it is at least as new as the page's.
		expect(session.threadLog(subscriptionId)?.items[0]?.type).toBe(
			"fresh_session",
		);
	});

	test("reports a refused page, which can be asked for again", () => {
		const { session, subscriptionId } = holdingATail();
		session.loadOlder(subscriptionId, 1);
		session.drainOutputs();
		const error = { code: "unknown_item", message: "why" } as const;
		session.handleFrame(control({ type: "response", id: 2, error }));
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: {
					type: "thread_log_page_failed",
					subscription_id: subscriptionId,
					error,
				},
			},
		]);

		session.loadOlder(subscriptionId, 1);
		answerPage(session, 3, "b");
		expect(heldIds(session, subscriptionId)).toEqual(["b", "c", "d"]);
	});

	test("has nothing to load before the first snapshot", () => {
		const session = new ClientSession({
			build: BUILD,
			clientKind: "stead",
			auth: { type: "local" },
		});
		const subscriptionId = session.subscribeThreadLogTail(THREAD_ID, 2);
		session.loadOlder(subscriptionId, 1);
		openSession(session);
		session.loadOlder(subscriptionId, 1);
		expect(session.drainOutputs()).toEqual([]);
	});

	test("sends a load asked for while disconnected after the resubscribe", () => {
		const { session, subscriptionId } = holdingATail();
		session.transportDisconnected(0);
		session.loadOlder(subscriptionId, 5);
		session.tick(session.nextTickAt() as number);
		session.drainOutputs();
		session.transportConnected();
		session.handleFrame(serverHello());
		session.drainOutputs();
		session.handleFrame(control({ type: "welcome" }));
		const sent = session
			.drainOutputs()
			.flatMap((output) =>
				output.kind === "send" && output.frame.kind === "control"
					? [output.frame.frame]
					: [],
			);
		expect(sent).toMatchObject([
			{ id: 1, body: { type: "subscribe", stream: { tail: 2 } } },
			{
				id: 2,
				body: { type: "thread_log_page", before: "c", limit: 5 },
			},
		]);
	});
});

describe("ClientSession Terminal streams", () => {
	const TERMINAL_ID = "01KCRT0000TERM000000000001";
	const SIZE = { columns: 80, rows: 24 };

	function attach(snapshotLength: number) {
		const session = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(session);
		const view = session.attachTerminal(TERMINAL_ID, SIZE);
		session.handleFrame(
			control({
				type: "response",
				id: 1,
				result: {
					type: "terminal_attached",
					size: SIZE,
					snapshot_len: snapshotLength,
				},
			}),
		);
		return { session, view, outputs: session.drainOutputs() };
	}

	test("attaches at once when the snapshot is empty", () => {
		const { view, outputs } = attach(0);
		expect(outputs).toContainEqual({
			kind: "event",
			event: {
				type: "terminal_attached",
				subscription_id: view,
				size: SIZE,
				snapshot: new Uint8Array(0),
			},
		});
	});

	test("keeps a View's size to whole cells that Steady accepts", () => {
		const session = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(session);
		// What measuring a hidden or a huge element can give.
		const view = session.attachTerminal(TERMINAL_ID, {
			columns: 0,
			rows: Number.NaN,
		});
		session.resizeTerminal(view, { columns: 80.9, rows: 100_000 });

		const sizes = session.drainOutputs().map((output) => {
			if (output.kind !== "send" || output.frame.kind !== "control") {
				throw new Error(`not a control frame: ${output.kind}`);
			}
			const { frame } = output.frame;
			if (frame.type !== "request") {
				throw new Error(`not a request: ${frame.type}`);
			}
			if (frame.body.type === "terminal_resize") {
				return frame.body.size;
			}
			return frame.body.type === "subscribe" &&
				frame.body.stream.type === "terminal"
				? frame.body.stream.size
				: undefined;
		});
		expect(sizes).toEqual([
			{ columns: 1, rows: 1 },
			{ columns: 80, rows: 65_535 },
		]);
	});

	test("splits input that is over one frame's limit, and copies it", () => {
		const { session, view } = attach(0);
		const input = new Uint8Array(MAX_FRAME_LEN).fill(7);
		session.terminalInput(view, input);
		input.fill(0);

		const sent = session.drainOutputs().map((output) => {
			if (output.kind !== "send" || output.frame.kind !== "stream") {
				throw new Error(`not a stream frame: ${output.kind}`);
			}
			// Each one is within the 16 MiB cap.
			expect(encodeFrame(output.frame).length).toBeLessThanOrEqual(
				MAX_FRAME_LEN,
			);
			return output.frame;
		});
		expect(sent.map((frame) => [frame.streamId, frame.bytes.length])).toEqual([
			[view, MAX_FRAME_LEN - 5],
			[view, 5],
		]);
		expect(sent.every((frame) => frame.bytes.every((byte) => byte === 7))).toBe(
			true,
		);
	});

	test("drops binary frames for ids with no Terminal attached", () => {
		const { session, view } = attach(0);
		const log = session.subscribeThreadLog("01KCRT0000THREAD0000000001");
		session.drainOutputs();
		for (const streamId of [log, view + 10]) {
			session.handleFrame({
				kind: "stream",
				streamId,
				bytes: new Uint8Array([1]),
			});
		}
		expect(session.drainOutputs()).toEqual([]);
	});

	test("emits closed event on close frame without stopping reconnect", () => {
		const session = new ClientSession(localClientConfig(BUILD, "web"));
		openSession(session);
		session.handleFrame(
			control({ type: "close", reason: "stopped_on_request" }),
		);
		expect(session.drainOutputs()).toEqual([
			{
				kind: "event",
				event: { type: "closed", reason: "stopped_on_request" },
			},
		]);
		session.transportDisconnected(100);
		expect(session.drainOutputs()).toContainEqual({
			kind: "event",
			event: { type: "disconnected" },
		});
		expect(isMutatingRequest({ type: "steady_stop" })).toBe(true);
		expect(isMutatingRequest({ type: "model_list", profile: "claude" })).toBe(
			false,
		);
	});
});
