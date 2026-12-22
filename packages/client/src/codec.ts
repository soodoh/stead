import { decodeEntry, decodeItem } from "./fold.ts";
import type { ControlFrame, Item } from "./generated/protocol.ts";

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

/** Machine-readable reason a wire frame failed codec validation. */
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

const textEncoder = new TextEncoder();

function checkByteLen(byteLength: number): void {
	if (byteLength > MAX_FRAME_LEN) {
		throw new CodecError(
			"frame_too_large",
			`frame of ${byteLength} bytes is over the ${MAX_FRAME_LEN}-byte (16 MiB) limit`,
		);
	}
}

function checkTextLen(text: string): void {
	// Every UTF-16 code unit encodes to between 1 and 3 UTF-8 bytes (a surrogate pair
	// is 2 code units -> 4 bytes = 2 bytes/code unit), so short strings need no encoding.
	if (text.length * 3 <= MAX_FRAME_LEN) {
		return;
	}
	checkByteLen(textEncoder.encode(text).byteLength);
}

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isTaggedObject(value: unknown): boolean {
	return isRecord(value) && typeof value.type === "string";
}

function isStringArray(value: unknown): boolean {
	return (
		Array.isArray(value) && value.every((entry) => typeof entry === "string")
	);
}

function isBuild(value: unknown): boolean {
	return (
		isRecord(value) &&
		typeof value.version === "string" &&
		typeof value.git_sha === "string"
	);
}

function isU32(value: unknown): value is number {
	return (
		typeof value === "number" &&
		Number.isInteger(value) &&
		value >= 0 &&
		value <= MAX_U32
	);
}

function isCursor(value: unknown): boolean {
	return (
		isRecord(value) &&
		typeof value.epoch === "string" &&
		typeof value.seq === "number" &&
		Number.isSafeInteger(value.seq) &&
		value.seq >= 0
	);
}

function isUpgrade(value: unknown): boolean {
	return value === "client" || value === "server" || value === "either";
}

function isRejectReason(value: unknown): boolean {
	if (!isTaggedObject(value)) {
		return false;
	}
	const record = value as Record<string, unknown>;
	switch (record.type) {
		case "major_mismatch":
		case "auth_failed":
		case "local_auth_not_allowed":
			return true;
		case "build_mismatch":
			return isBuild(record.server_build) && isUpgrade(record.upgrade);
		default:
			return false;
	}
}

function isRequestError(value: unknown): boolean {
	return (
		isRecord(value) &&
		typeof value.code === "string" &&
		typeof value.message === "string"
	);
}

const CONTROL_FRAME_VALIDATORS: Record<
	ControlFrame["type"],
	(frame: Record<string, unknown>) => boolean
> = {
	server_hello: (frame) =>
		typeof frame.protocol_major === "number" &&
		isBuild(frame.build) &&
		typeof frame.environment_id === "string" &&
		isStringArray(frame.capabilities) &&
		typeof frame.nonce === "string",
	hello: (frame) =>
		typeof frame.protocol_major === "number" &&
		isBuild(frame.build) &&
		isStringArray(frame.capabilities) &&
		typeof frame.client_kind === "string" &&
		isTaggedObject(frame.auth),
	welcome: () => true,
	rejected: (frame) => isRejectReason(frame.reason),
	request: (frame) =>
		typeof frame.id === "number" &&
		(frame.client_request_id === undefined ||
			frame.client_request_id === null ||
			typeof frame.client_request_id === "string") &&
		isTaggedObject(frame.body),
	response: (frame) => {
		if (typeof frame.id !== "number") {
			return false;
		}
		const hasResult = Object.hasOwn(frame, "result");
		const hasError = Object.hasOwn(frame, "error");
		if (hasResult === hasError) {
			return false;
		}
		return hasResult
			? isTaggedObject(frame.result)
			: isRequestError(frame.error);
	},
	thread_log_snapshot_chunk: (frame) => {
		if (!isU32(frame.subscription_id) || !Array.isArray(frame.items)) {
			return false;
		}
		const decodedItems: Item[] = [];
		for (const rawItem of frame.items) {
			const decoded = decodeItem(rawItem);
			if (decoded === undefined) {
				return false;
			}
			decodedItems.push(decoded);
		}
		frame.items = decodedItems;
		return true;
	},
	thread_log_snapshot_end: (frame) =>
		isU32(frame.subscription_id) && isCursor(frame.cursor),
	thread_log_entry: (frame) => {
		if (!isU32(frame.subscription_id) || !isCursor(frame.cursor)) {
			return false;
		}
		const decoded = decodeEntry(frame.entry);
		if (decoded === undefined) {
			return false;
		}
		frame.entry = decoded;
		return true;
	},
	protocol_error: (frame) => typeof frame.reason === "string",
};

function isControlFrame(value: unknown): value is ControlFrame {
	if (!isRecord(value) || typeof value.type !== "string") {
		return false;
	}
	if (!Object.hasOwn(CONTROL_FRAME_VALIDATORS, value.type)) {
		return false;
	}
	const validator =
		CONTROL_FRAME_VALIDATORS[value.type as ControlFrame["type"]];
	return validator(value);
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
				"invalid control frame: malformed or unknown control frame shape",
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
