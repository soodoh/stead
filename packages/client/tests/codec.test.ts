import { describe, expect, test } from "bun:test";
import {
	CodecError,
	decodeFrame,
	encodeFrame,
	type Frame,
	MAX_FRAME_LEN,
} from "../src/codec.ts";
import type {
	ControlFrame,
	NotificationObject,
} from "../src/generated/protocol.ts";

// Spelled out independently of MAX_FRAME_LEN so the test pins the spec's 16 MiB cap.
const MIB_16 = 16 * 1024 * 1024;

function protocolErrorFrame(reason: string): Frame {
	return { kind: "control", frame: { type: "protocol_error", reason } };
}

function streamFrame(streamId: number, bytes: Uint8Array): Frame {
	return { kind: "stream", streamId, bytes };
}

describe("wire codec", () => {
	test("encodes and decodes a JSON control frame as a text message", () => {
		const frame = protocolErrorFrame("bye");
		const encoded = encodeFrame(frame);
		expect(encoded).toBe('{"type":"protocol_error","reason":"bye"}');
		expect(decodeFrame(encoded)).toEqual(frame);
	});

	test("encodes and decodes a binary stream frame with a u32 big-endian stream id", () => {
		const payload = new Uint8Array([0x1b, 0x5b, 0x30, 0x6d, 0xff]);
		const frame = streamFrame(0x0102_0304, payload);
		const encoded = encodeFrame(frame);
		expect(encoded).toEqual(
			new Uint8Array([1, 2, 3, 4, 0x1b, 0x5b, 0x30, 0x6d, 0xff]),
		);
		expect(decodeFrame(encoded)).toEqual(frame);
	});

	test("handles empty stream payloads and max u32 stream ids", () => {
		const frame = streamFrame(0xffff_ffff, new Uint8Array());
		const encoded = encodeFrame(frame);
		expect(encoded).toEqual(new Uint8Array([0xff, 0xff, 0xff, 0xff]));
		expect(decodeFrame(encoded)).toEqual(frame);
	});

	test("round-trips a binary message of exactly 16 MiB", () => {
		expect(MAX_FRAME_LEN).toBe(MIB_16);
		const payload = new Uint8Array(MIB_16 - 4);
		payload.fill(0xab);
		const frame = streamFrame(1, payload);
		const encoded = encodeFrame(frame);
		expect(encoded).toBeInstanceOf(Uint8Array);
		expect((encoded as Uint8Array).byteLength).toBe(MIB_16);
		expect(decodeFrame(encoded)).toEqual(frame);
	});

	test("rejects encoding or decoding frames over 16 MiB", () => {
		const overStream = streamFrame(1, new Uint8Array(MIB_16 - 3));
		expect(() => encodeFrame(overStream)).toThrow(CodecError);
		try {
			encodeFrame(overStream);
		} catch (error) {
			expect(error).toBeInstanceOf(CodecError);
			const codecError = error as CodecError;
			expect(codecError.code).toBe("frame_too_large");
			expect(codecError.message).toBe(
				`frame of ${MIB_16 + 1} bytes is over the ${MIB_16}-byte (16 MiB) limit`,
			);
			expect(codecError.closingFrame()).toEqual({
				type: "protocol_error",
				reason: codecError.message,
			});
		}

		expect(() => decodeFrame(new Uint8Array(MIB_16 + 1))).toThrow(CodecError);
		expect(() => decodeFrame(" ".repeat(MIB_16 + 1))).toThrow(CodecError);
	});

	test("enforces the 16 MiB cap on UTF-8 byte length for multi-byte text frames", () => {
		// U+00E9 ("é") is 1 UTF-16 code unit but 2 UTF-8 bytes.
		// Build a valid JSON control frame whose UTF-16 length is well under 16 MiB
		// while its UTF-8 byte length is 16 MiB + 1.
		const prefix = '{"type":"protocol_error","reason":"';
		const suffix = '"}';
		const overhead = prefix.length + suffix.length; // 37 ASCII bytes
		// Need 16_777_216 + 1 - 37 = 16_777_180 UTF-8 bytes -> 8_388_590 "é" chars (8.39M UTF-16 code units).
		const repeated = "é".repeat((MIB_16 + 1 - overhead) / 2);
		const overText = `${prefix}${repeated}${suffix}`;
		expect(overText.length).toBeLessThan(MIB_16);
		expect(() => decodeFrame(overText)).toThrow(CodecError);
		expect(() => encodeFrame(protocolErrorFrame(repeated))).toThrow(CodecError);
	});

	test("rejects binary frames shorter than the 4-byte stream id", () => {
		try {
			decodeFrame(new Uint8Array([0, 0, 7]));
			expect.unreachable("should have thrown CodecError");
		} catch (error) {
			expect(error).toBeInstanceOf(CodecError);
			const codecError = error as CodecError;
			expect(codecError.code).toBe("missing_stream_id");
			expect(codecError.message).toBe(
				"stream frame of 3 bytes is too short for its 4-byte stream id",
			);
		}
	});

	test("decodes a notification_clicked, and refuses one without an object", () => {
		const frame: ControlFrame = {
			type: "notification_clicked",
			object: { type: "thread", thread_id: "t" },
			needs_you_id: "item",
		};
		expect(decodeFrame(JSON.stringify(frame))).toEqual({
			kind: "control",
			frame,
		});
		for (const broken of [
			{ type: "notification_clicked" },
			{ ...frame, object: "t" },
			{ ...frame, object: { thread_id: "t" } },
			{ ...frame, object: { type: "thread" } },
			{ ...frame, object: { type: "run", run_id: 1 } },
			{ ...frame, object: { type: "needs_you" } },
			{ ...frame, needs_you_id: 1 },
			{ ...frame, activation_token: {} },
		]) {
			expect(() => decodeFrame(JSON.stringify(broken))).toThrow(CodecError);
		}
	});

	test("decodes each kind of clicked object, and an unknown one as unsupported", () => {
		const decoded = (object: unknown) =>
			decodeFrame(JSON.stringify({ type: "notification_clicked", object }));
		const clicked = (object: NotificationObject) => ({
			kind: "control" as const,
			frame: { type: "notification_clicked" as const, object },
		});
		for (const object of [
			{ type: "thread", thread_id: "t" },
			{ type: "run", run_id: "r" },
			{ type: "needs_you", item_id: "settings_error" },
			{ type: "unsupported" },
		] satisfies NotificationObject[]) {
			expect(decoded(object)).toStrictEqual(clicked(object));
		}
		expect(decoded({ type: "project", project_id: "p1" })).toStrictEqual(
			clicked({ type: "unsupported" }),
		);
	});

	test("decodes a terminal_resync with the Terminal's size and snapshot length", () => {
		const frame: ControlFrame = {
			type: "terminal_resync",
			subscription_id: 9,
			size: { columns: 80, rows: 24 },
			snapshot_len: 2048,
		};
		expect(decodeFrame(JSON.stringify(frame))).toEqual({
			kind: "control",
			frame,
		});
	});

	test("decodes the frames of pairing and Device revocation", () => {
		const frames: ControlFrame[] = [
			{ type: "rejected", reason: { type: "device_revoked" } },
			{ type: "rejected", reason: { type: "pairing_code_invalid" } },
			{ type: "close", reason: "device_revoked" },
			{ type: "welcome" },
			{ type: "welcome", device_id: "01KCRT0000DEVC000000000001" },
		];
		for (const frame of frames) {
			expect(decodeFrame(JSON.stringify(frame))).toEqual({
				kind: "control",
				frame,
			});
		}
		expect(() => decodeFrame('{"type":"welcome","device_id":7}')).toThrow(
			CodecError,
		);
	});

	test("decodes close frames and maps unknown reasons to unsupported", () => {
		const stopped: ControlFrame = {
			type: "close",
			reason: "stopped_on_request",
		};
		expect(decodeFrame(JSON.stringify(stopped))).toEqual({
			kind: "control",
			frame: stopped,
		});
		expect(
			decodeFrame(JSON.stringify({ type: "close", reason: "maintenance" })),
		).toEqual({
			kind: "control",
			frame: { type: "close", reason: "unsupported" },
		});
		for (const broken of [{ type: "close" }, { type: "close", reason: 42 }]) {
			expect(() => decodeFrame(JSON.stringify(broken))).toThrow(CodecError);
		}
	});

	test("rejects a terminal_attached response without a size and a snapshot length", () => {
		for (const result of [
			{ type: "terminal_attached", snapshot_len: 1 },
			{ type: "terminal_attached", size: { columns: 0, rows: 24 } },
			{
				type: "terminal_attached",
				size: { columns: 80, rows: 24 },
				snapshot_len: -1,
			},
		]) {
			expect(() =>
				decodeFrame(JSON.stringify({ type: "response", id: 1, result })),
			).toThrow(CodecError);
		}
	});

	test("decodes the items of a thread_log_page response", () => {
		const page = (items: unknown, hasOlder: unknown) =>
			JSON.stringify({
				type: "response",
				id: 1,
				result: { type: "thread_log_page", items, has_older: hasOlder },
			});
		const common = {
			id: "a",
			session_index: 0,
			origin: "live" as const,
		};

		expect(
			decodeFrame(page([{ ...common, type: "recipe", n: 1 }], true)),
		).toEqual({
			kind: "control",
			frame: {
				type: "response",
				id: 1,
				result: {
					type: "thread_log_page",
					items: [
						{
							...common,
							type: "unknown",
							name: "recipe",
							raw: { type: "recipe", n: 1 },
						},
					],
					has_older: true,
				},
			},
		});
		for (const malformed of [
			page([{ ...common, type: "assistant_message" }], true),
			page("none", true),
			page([], "yes"),
		]) {
			expect(() => decodeFrame(malformed)).toThrow(CodecError);
		}
	});

	test("rejects malformed or unknown JSON control frames", () => {
		for (const input of [
			"not json",
			"null",
			"[]",
			"{}",
			'{"type":123}',
			'{"type":"nope"}',
			'{"type":"server_hello"}',
			'{"type":"rejected"}',
			'{"type":"rejected","reason":{"type":"build_mismatch"}}',
			'{"type":"response","id":1}',
			'{"type":"response","id":1,"result":{"type":"pong"},"error":{"code":"unknown_request","message":"both"}}',
			'{"type":"response","id":1,"error":{"code":"unknown_request"}}',
			'{"type":"response","id":1,"error":{"code":"background_work_running","message":"busy","details":"not_an_object"}}',
			'{"type":"response","id":1,"error":{"code":"background_work_running","message":"busy","details":{}}}',
			'{"type":"protocol_error"}',
			'{"type":"terminal_resync","subscription_id":1,"size":{"columns":80,"rows":24}}',
			'{"type":"terminal_resync","subscription_id":1,"size":{"columns":0,"rows":24},"snapshot_len":0}',
			'{"type":"terminal_resync","subscription_id":1,"size":{"columns":80,"rows":65536},"snapshot_len":0}',
		]) {
			try {
				decodeFrame(input);
				expect.unreachable(`expected ${input} to throw CodecError`);
			} catch (error) {
				expect(error).toBeInstanceOf(CodecError);
				expect((error as CodecError).code).toBe("invalid_control_frame");
			}
		}
	});

	const cursor = { epoch: "01KCRT0000EP0CH00000000001", seq: 4 };

	test("decodes the Environment index frames, whatever JSON a record holds", () => {
		const base = { subscription_id: 1 };
		const upsert = (value: unknown) => ({
			type: "upsert",
			record: { kind: "test_note", key: "n1", value },
		});
		for (const frame of [
			{
				type: "environment_index_snapshot_chunk",
				...base,
				records: [
					{ kind: "test_flag", key: "n1", value: null },
					{ kind: "test_note", key: "n1", value: { type: "draft", tags: [1] } },
				],
			},
			{ type: "environment_index_snapshot_end", ...base, cursor },
			{
				type: "environment_index_change",
				...base,
				cursor,
				change: upsert(false),
			},
			{
				type: "environment_index_change",
				...base,
				cursor,
				change: { type: "delete", kind: "test_note", key: "n1" },
			},
		]) {
			expect(decodeFrame(JSON.stringify(frame))).toEqual({
				kind: "control",
				frame,
			} as Frame);
		}
	});

	test("rejects malformed Environment index frames", () => {
		const change = { type: "environment_index_change", subscription_id: 1 };
		for (const frame of [
			{
				type: "environment_index_snapshot_chunk",
				subscription_id: 1,
				records: [{ kind: "test_note", key: "n1" }],
			},
			{ type: "environment_index_snapshot_end", subscription_id: 1 },
			{ ...change, cursor, change: { type: "delete", kind: "test_note" } },
			{ ...change, cursor, change: { type: "rename" } },
			{ ...change, change: { type: "delete", kind: "test_note", key: "n1" } },
		]) {
			expect(() => decodeFrame(JSON.stringify(frame))).toThrow(CodecError);
		}
	});

	test("rejects invalid stream ids when encoding", () => {
		for (const badId of [-1, 1.5, 0x1_0000_0000, Number.NaN]) {
			try {
				encodeFrame(streamFrame(badId, new Uint8Array()));
				expect.unreachable(`expected streamId ${badId} to throw CodecError`);
			} catch (error) {
				expect(error).toBeInstanceOf(CodecError);
				expect((error as CodecError).code).toBe("invalid_stream_id");
			}
		}
	});
});
