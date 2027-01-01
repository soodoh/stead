import {
	decodeEntry,
	decodeIndexChange,
	decodeIndexRecord,
	decodeItem,
	isNonNegativeSafeInt,
	isRecord,
	isU32,
	MAX_U32,
} from "./decode.ts";
import type {
	CloseReason,
	ControlFrame,
	Cursor,
	IndexRecord,
	Item,
	NotificationObject,
	TerminalSize,
} from "./generated/protocol.ts";

/** The largest wire message either direction may carry: 16 MiB. */
export const MAX_FRAME_LEN = 16 * 1024 * 1024;

const STREAM_ID_LEN = 4;

/**
 * The most bytes one stream frame the client sends may carry. As in `stead-protocol`, it leaves
 * room for the type byte of the length-prefixed framing, so the frame fits either framing.
 */
export const MAX_STREAM_BYTES = MAX_FRAME_LEN - 1 - STREAM_ID_LEN;

const MAX_U16 = 0xffff;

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

/**
 * Whether `text` takes more than `maxBytes` bytes as UTF-8, avoiding encoding when its
 * UTF-16 length alone proves it fits or exceeds the limit.
 */
export function textExceedsByteLen(text: string, maxBytes: number): boolean {
	// Every UTF-16 code unit encodes to between 1 and 3 UTF-8 bytes (a surrogate pair
	// is 2 code units -> 4 bytes = 2 bytes/code unit).
	if (text.length * 3 <= maxBytes) {
		return false;
	}
	if (text.length > maxBytes) {
		return true;
	}
	return textEncoder.encode(text).byteLength > maxBytes;
}

function checkTextLen(text: string): void {
	if (!textExceedsByteLen(text, MAX_FRAME_LEN)) {
		return;
	}
	checkByteLen(textEncoder.encode(text).byteLength);
}

function isTaggedObject(value: unknown): boolean {
	return isRecord(value) && typeof value.type === "string";
}

function isOptionalString(value: unknown): value is string | null | undefined {
	return value === undefined || value === null || typeof value === "string";
}

/** As in `stead-protocol`, a kind that this build doesn't know becomes `unsupported`. */
function decodeNotificationObject(
	value: unknown,
): NotificationObject | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	switch (value.type) {
		case "thread":
			return typeof value.thread_id === "string"
				? { type: "thread", thread_id: value.thread_id }
				: undefined;
		case "run":
			return typeof value.run_id === "string"
				? { type: "run", run_id: value.run_id }
				: undefined;
		case "needs_you":
			return typeof value.item_id === "string"
				? { type: "needs_you", item_id: value.item_id }
				: undefined;
		default:
			return { type: "unsupported" };
	}
}

function decodeCloseReason(value: unknown): CloseReason | undefined {
	if (typeof value !== "string") {
		return undefined;
	}
	switch (value) {
		case "stopped_on_request":
		case "device_revoked":
			return value;
		default:
			return "unsupported";
	}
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

function isCursor(value: unknown): value is Cursor {
	return (
		isRecord(value) &&
		typeof value.epoch === "string" &&
		isNonNegativeSafeInt(value.seq)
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
		case "device_revoked":
		case "pairing_code_invalid":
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
		typeof value.message === "string" &&
		(value.details === undefined ||
			value.details === null ||
			isTaggedObject(value.details))
	);
}

function isCellCount(value: unknown): value is number {
	return isU32(value) && value >= 1 && value <= MAX_U16;
}

function isTerminalSize(value: unknown): value is TerminalSize {
	return (
		isRecord(value) && isCellCount(value.columns) && isCellCount(value.rows)
	);
}

function decodeItems(value: unknown): Item[] | undefined {
	if (!Array.isArray(value)) {
		return undefined;
	}
	const items: Item[] = [];
	for (const rawItem of value) {
		const decoded = decodeItem(rawItem);
		if (decoded === undefined) {
			return undefined;
		}
		items.push(decoded);
	}
	return items;
}

const CONTROL_FRAME_DECODERS: Record<
	ControlFrame["type"],
	(frame: Record<string, unknown>) => ControlFrame | undefined
> = {
	server_hello: (frame) =>
		typeof frame.protocol_major === "number" &&
		isBuild(frame.build) &&
		typeof frame.environment_id === "string" &&
		isStringArray(frame.capabilities) &&
		typeof frame.nonce === "string"
			? (frame as ControlFrame)
			: undefined,
	hello: (frame) =>
		typeof frame.protocol_major === "number" &&
		isBuild(frame.build) &&
		isStringArray(frame.capabilities) &&
		typeof frame.client_kind === "string" &&
		isTaggedObject(frame.auth)
			? (frame as ControlFrame)
			: undefined,
	welcome: (frame) =>
		isOptionalString(frame.device_id) ? (frame as ControlFrame) : undefined,
	rejected: (frame) =>
		isRejectReason(frame.reason) ? (frame as ControlFrame) : undefined,
	request: (frame) =>
		typeof frame.id === "number" &&
		(frame.client_request_id === undefined ||
			frame.client_request_id === null ||
			typeof frame.client_request_id === "string") &&
		isTaggedObject(frame.body)
			? (frame as ControlFrame)
			: undefined,
	response: (frame) => {
		if (typeof frame.id !== "number") {
			return undefined;
		}
		const hasResult = Object.hasOwn(frame, "result");
		const hasError = Object.hasOwn(frame, "error");
		if (hasResult === hasError) {
			return undefined;
		}
		if (isRecord(frame.result) && frame.result.type === "thread_log_page") {
			const items = decodeItems(frame.result.items);
			const hasOlder = frame.result.has_older;
			return items !== undefined && typeof hasOlder === "boolean"
				? {
						type: "response",
						id: frame.id,
						result: { type: "thread_log_page", items, has_older: hasOlder },
					}
				: undefined;
		}
		if (isRecord(frame.result) && frame.result.type === "terminal_attached") {
			const { size, snapshot_len } = frame.result;
			return isTerminalSize(size) && isNonNegativeSafeInt(snapshot_len)
				? {
						type: "response",
						id: frame.id,
						result: { type: "terminal_attached", size, snapshot_len },
					}
				: undefined;
		}
		const valid = hasResult
			? isTaggedObject(frame.result)
			: isRequestError(frame.error);
		return valid ? (frame as ControlFrame) : undefined;
	},
	thread_log_snapshot_chunk: (frame) => {
		const items = decodeItems(frame.items);
		return isU32(frame.subscription_id) && items !== undefined
			? {
					type: "thread_log_snapshot_chunk",
					subscription_id: frame.subscription_id,
					items,
				}
			: undefined;
	},
	thread_log_snapshot_end: (frame) =>
		isU32(frame.subscription_id) && isCursor(frame.cursor)
			? {
					type: "thread_log_snapshot_end",
					subscription_id: frame.subscription_id,
					cursor: { epoch: frame.cursor.epoch, seq: frame.cursor.seq },
				}
			: undefined,
	thread_log_entry: (frame) => {
		if (!isU32(frame.subscription_id) || !isCursor(frame.cursor)) {
			return undefined;
		}
		const entry = decodeEntry(frame.entry);
		if (entry === undefined) {
			return undefined;
		}
		return {
			type: "thread_log_entry",
			subscription_id: frame.subscription_id,
			cursor: { epoch: frame.cursor.epoch, seq: frame.cursor.seq },
			entry,
		};
	},
	environment_index_snapshot_chunk: (frame) => {
		if (!isU32(frame.subscription_id) || !Array.isArray(frame.records)) {
			return undefined;
		}
		const records: IndexRecord[] = [];
		for (const rawRecord of frame.records) {
			const decoded = decodeIndexRecord(rawRecord);
			if (decoded === undefined) {
				return undefined;
			}
			records.push(decoded);
		}
		return {
			type: "environment_index_snapshot_chunk",
			subscription_id: frame.subscription_id,
			records,
		};
	},
	environment_index_snapshot_end: (frame) =>
		isU32(frame.subscription_id) && isCursor(frame.cursor)
			? {
					type: "environment_index_snapshot_end",
					subscription_id: frame.subscription_id,
					cursor: { epoch: frame.cursor.epoch, seq: frame.cursor.seq },
				}
			: undefined,
	environment_index_change: (frame) => {
		if (!isU32(frame.subscription_id) || !isCursor(frame.cursor)) {
			return undefined;
		}
		const change = decodeIndexChange(frame.change);
		if (change === undefined) {
			return undefined;
		}
		return {
			type: "environment_index_change",
			subscription_id: frame.subscription_id,
			cursor: { epoch: frame.cursor.epoch, seq: frame.cursor.seq },
			change,
		};
	},
	terminal_resync: (frame) =>
		isU32(frame.subscription_id) &&
		isTerminalSize(frame.size) &&
		isNonNegativeSafeInt(frame.snapshot_len)
			? {
					type: "terminal_resync",
					subscription_id: frame.subscription_id,
					size: { columns: frame.size.columns, rows: frame.size.rows },
					snapshot_len: frame.snapshot_len,
				}
			: undefined,
	notification_clicked: (frame) => {
		const { needs_you_id, activation_token } = frame;
		const object = decodeNotificationObject(frame.object);
		if (
			object === undefined ||
			!isOptionalString(needs_you_id) ||
			!isOptionalString(activation_token)
		) {
			return undefined;
		}
		return {
			type: "notification_clicked",
			object,
			...(typeof needs_you_id === "string" && { needs_you_id }),
			...(typeof activation_token === "string" && { activation_token }),
		};
	},
	close: (frame) => {
		const reason = decodeCloseReason(frame.reason);
		return reason !== undefined ? { type: "close", reason } : undefined;
	},
	protocol_error: (frame) =>
		typeof frame.reason === "string" ? (frame as ControlFrame) : undefined,
};

function decodeControlFrame(value: unknown): ControlFrame | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	if (!Object.hasOwn(CONTROL_FRAME_DECODERS, value.type)) {
		return undefined;
	}
	const decoder = CONTROL_FRAME_DECODERS[value.type as ControlFrame["type"]];
	return decoder(value);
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
		const decoded = decodeControlFrame(parsed);
		if (decoded === undefined) {
			throw new CodecError(
				"invalid_control_frame",
				"invalid control frame: malformed or unknown control frame shape",
			);
		}
		return { kind: "control", frame: decoded };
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
