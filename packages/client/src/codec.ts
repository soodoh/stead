import type { ControlFrame } from "./generated/protocol.ts";

/** The largest wire message either direction may carry: 16 MiB. */
export const MAX_FRAME_LEN = 16 * 1024 * 1024;

const STREAM_ID_LEN = 4;
const MAX_U32 = 0xffff_ffff;

/** One encoded WebSocket message: text for JSON control frames, binary for streams. */
export type WireMessage = string | Uint8Array;

/** One decoded protocol frame. */
export type Frame =
	| { kind: "control"; frame: ControlFrame }
	| { kind: "stream"; streamId: number; bytes: Uint8Array };

export type CodecErrorCode =
	| "frame_too_large"
	| "missing_stream_id"
	| "invalid_control_frame"
	| "invalid_stream_id";

/** A frame broke the wire protocol; the connection closes with `closingFrame()`. */
export class CodecError extends Error {
	readonly code: CodecErrorCode;

	constructor(code: CodecErrorCode, message: string) {
		super(message);
		this.name = "CodecError";
		this.code = code;
	}

	/** The `protocol_error` control frame to send before closing the connection. */
	closingFrame(): ControlFrame {
		return { type: "protocol_error", reason: this.message };
	}
}

const CONTROL_FRAME_TYPES: Record<ControlFrame["type"], true> = {
	server_hello: true,
	hello: true,
	welcome: true,
	rejected: true,
	request: true,
	response: true,
	thread_log_snapshot_chunk: true,
	thread_log_snapshot_end: true,
	thread_log_entry: true,
	protocol_error: true,
};

const textEncoder = new TextEncoder();

function checkTextLen(text: string): void {
	// Every UTF-16 code unit encodes to between 1 and 3 UTF-8 bytes (a surrogate pair
	// is 2 code units -> 4 bytes = 2 bytes/code unit), so short strings need no encoding.
	if (text.length * 3 <= MAX_FRAME_LEN) {
		return;
	}
	const byteLength = textEncoder.encode(text).byteLength;
	if (byteLength > MAX_FRAME_LEN) {
		throw new CodecError(
			"frame_too_large",
			`frame of ${byteLength} bytes is over the ${MAX_FRAME_LEN}-byte (16 MiB) limit`,
		);
	}
}

function checkByteLen(byteLength: number): void {
	if (byteLength > MAX_FRAME_LEN) {
		throw new CodecError(
			"frame_too_large",
			`frame of ${byteLength} bytes is over the ${MAX_FRAME_LEN}-byte (16 MiB) limit`,
		);
	}
}

function isControlFrame(value: unknown): value is ControlFrame {
	if (typeof value !== "object" || value === null || Array.isArray(value)) {
		return false;
	}
	const type = (value as { type?: unknown }).type;
	return typeof type === "string" && Object.hasOwn(CONTROL_FRAME_TYPES, type);
}

/**
 * Encodes one protocol frame into a WebSocket wire message.
 * Throws `CodecError` when the frame exceeds `MAX_FRAME_LEN` or has an invalid stream id.
 */
export function encodeFrame(frame: Frame): WireMessage {
	if (frame.kind === "control") {
		const json = JSON.stringify(frame.frame);
		checkTextLen(json);
		return json;
	}
	if (
		!Number.isInteger(frame.streamId) ||
		frame.streamId < 0 ||
		frame.streamId > MAX_U32
	) {
		throw new CodecError(
			"invalid_stream_id",
			`stream id ${frame.streamId} must be a 32-bit unsigned integer`,
		);
	}
	const totalLen = STREAM_ID_LEN + frame.bytes.byteLength;
	checkByteLen(totalLen);
	const out = new Uint8Array(totalLen);
	new DataView(out.buffer, out.byteOffset, STREAM_ID_LEN).setUint32(
		0,
		frame.streamId,
		false,
	);
	out.set(frame.bytes, STREAM_ID_LEN);
	return out;
}

/**
 * Decodes one WebSocket wire message into a protocol frame.
 * Throws `CodecError` when the message exceeds `MAX_FRAME_LEN` or is malformed.
 */
export function decodeFrame(message: WireMessage): Frame {
	if (typeof message === "string") {
		checkTextLen(message);
		let parsed: unknown;
		try {
			parsed = JSON.parse(message);
		} catch (error) {
			const detail = error instanceof Error ? error.message : String(error);
			throw new CodecError(
				"invalid_control_frame",
				`invalid control frame: ${detail}`,
			);
		}
		if (!isControlFrame(parsed)) {
			throw new CodecError(
				"invalid_control_frame",
				"invalid control frame: missing or unknown `type` field",
			);
		}
		return { kind: "control", frame: parsed };
	}

	checkByteLen(message.byteLength);
	if (message.byteLength < STREAM_ID_LEN) {
		throw new CodecError(
			"missing_stream_id",
			`stream frame of ${message.byteLength} bytes is too short for its ${STREAM_ID_LEN}-byte stream id`,
		);
	}
	const streamId = new DataView(
		message.buffer,
		message.byteOffset,
		STREAM_ID_LEN,
	).getUint32(0, false);
	return {
		kind: "stream",
		streamId,
		bytes: message.slice(STREAM_ID_LEN),
	};
}
