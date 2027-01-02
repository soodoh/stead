import {
	type Frame,
	MAX_FRAME_LEN,
	MAX_STREAM_BYTES,
	textExceedsByteLen,
} from "./codec.ts";
import {
	type DeviceSigner,
	deviceAuthChallenge,
	pairAuthChallenge,
} from "./device-key.ts";
import {
	applyIndexChange,
	type IndexRecords,
	indexRecordsFromSnapshot,
	listIndexRecords,
} from "./environment-index.ts";
import { fold, itemsFromSnapshot, prependPage } from "./fold.ts";
import type {
	Auth,
	Build,
	ClientKind,
	CloseReason,
	ControlFrame,
	Cursor,
	DeviceName,
	Ed25519Signature,
	EnvironmentIndexChange,
	EnvironmentIndexSnapshotChunk,
	EnvironmentIndexSnapshotEnd,
	Hello,
	IndexChange,
	IndexRecord,
	Item,
	Nonce,
	NotificationClicked,
	PairingCode,
	RejectReason,
	RequestBody,
	RequestError,
	Response,
	ResponseBody,
	ServerHello,
	Stream,
	TerminalId,
	TerminalResync,
	TerminalSize,
	ThreadId,
	ThreadLogEntry,
	ThreadLogSnapshotChunk,
	ThreadLogSnapshotEnd,
	Ulid,
	UuidV7,
} from "./generated/protocol.ts";

/** The protocol major this build speaks. Stays 0 until the v1 release. */
export const PROTOCOL_MAJOR = 0;

/** Keepalive: how long the client sends nothing on an open connection before it pings. */
export const PING_AFTER_MS = 15_000;

/** Keepalive: how long the client receives nothing before it takes a connection for dead. */
export const DEAD_AFTER_MS = 45_000;

/** The most columns or rows a Terminal or a View of one can have. */
const MAX_CELLS = 0xffff;

/** How a client proves who it is in every `hello` frame. */
export type ClientAuth =
	/** For a transport that has already checked the user. It isn't allowed over `/ws`. */
	| { type: "local" }
	/** A paired Device, which signs each connection's fresh challenge. */
	| {
			type: "device";
			/** The Device's id, assigned when it paired with this Environment. */
			deviceId: Ulid;
			signer: DeviceSigner;
	  }
	/**
	 * A new Device that pairs with a one-time code. Once it has, the session authenticates as
	 * that Device on every later connection.
	 *
	 * If the connection drops after Steady has used up the code but before its `welcome`
	 * arrives, the next one is refused with `pairing_code_invalid`, and the user needs a new
	 * code.
	 */
	| {
			type: "pair";
			code: PairingCode;
			/** What to call the new Device. */
			deviceName: DeviceName;
			/** Holds the key that the new Device registers. */
			signer: DeviceSigner;
	  };

/** What the client says about itself in every `hello` frame. */
export interface ClientConfig {
	/** Protocol major this client speaks (defaults to `PROTOCOL_MAJOR`). */
	protocolMajor?: number;
	/** The client's build. */
	build: Build;
	/** Capability flags advertised in `hello` (sorted and deduplicated). */
	capabilities?: readonly string[];
	/** What kind of client this is. */
	clientKind: ClientKind;
	/** How the client authenticates. */
	auth: ClientAuth;
	/**
	 * The only Environment to talk to, such as a pairing link's. When another one answers, the
	 * client sends it nothing, not even the pairing code, and stops with an `unreachable` event.
	 */
	pinnedEnvironmentId?: Ulid;
}

/** A convenience config for a local client speaking `PROTOCOL_MAJOR` with `local` auth. */
export function localClientConfig(
	build: Build,
	clientKind: ClientKind,
): ClientConfig {
	return {
		protocolMajor: PROTOCOL_MAJOR,
		build,
		capabilities: [],
		clientKind,
		auth: { type: "local" },
	};
}

/**
 * The session's id for a request, stable across reconnects.
 * Every `response` `ClientEvent` carries it as `request_id`.
 */
export type RequestId = number;

/**
 * The client's u32 id for a subscription, unique among its subscriptions on a connection.
 */
export type SubscriptionId = number;

/** Folded state of one Thread log subscription at its last committed cursor. */
export interface ThreadLogState {
	readonly threadId: ThreadId;
	readonly subscriptionId: SubscriptionId;
	readonly cursor: Cursor | undefined;
	readonly items: readonly Item[];
	/**
	 * Whether `items` are built on a snapshot, and so hold everything in the Thread log from
	 * the first of them on. That first is the start of the log, except in a tail window.
	 * `false` before the first snapshot, including when resuming from a caller-supplied cursor.
	 */
	readonly hasSnapshotBase: boolean;
	/** Whether the subscription is to a tail window, so older items may be missing. */
	readonly isTailWindow: boolean;
}

/** The records of one Environment index subscription at its last committed cursor. */
export interface EnvironmentIndexState {
	readonly subscriptionId: SubscriptionId;
	/** `undefined` before the first snapshot, and `records` is empty until then. */
	readonly cursor: Cursor | undefined;
	readonly records: IndexRecords;
}

/**
 * One client state event, matching `stead-client`'s `ClientEvent` JSON shape
 * asserted on by `fixtures/protocol/`.
 */
export type ClientEvent =
	| {
			/**
			 * Steady registered the client as a new Device, because it asked to pair. The app
			 * keeps the id: with it and the same key, a later client uses `device` auth.
			 * `connected` follows.
			 */
			type: "paired";
			device_id: Ulid;
	  }
	| { type: "connected"; environment_id: Ulid }
	| { type: "disconnected" }
	| { type: "closed"; reason: CloseReason }
	| { type: "rejected"; reason: RejectReason }
	/** The client can't connect, and trying again wouldn't help, so it stops as if rejected. */
	| { type: "unreachable"; reason: string }
	| ({ type: "response"; request_id: RequestId } & (
			| { result: ResponseBody }
			| { error: RequestError }
	  ))
	| { type: "subscribed"; subscription_id: SubscriptionId }
	| {
			type: "subscribe_failed";
			subscription_id: SubscriptionId;
			error: RequestError;
	  }
	| { type: "unsubscribed"; subscription_id: SubscriptionId }
	| {
			type: "unsubscribe_failed";
			subscription_id: SubscriptionId;
			error: RequestError;
	  }
	| {
			type: "thread_log_snapshot";
			subscription_id: SubscriptionId;
			cursor: Cursor;
			items: readonly Item[];
	  }
	| {
			type: "thread_log_entry";
			subscription_id: SubscriptionId;
			cursor: Cursor;
	  }
	| {
			/** Older items `loadOlder` asked for, now before the ones the subscription held. */
			type: "thread_log_page";
			subscription_id: SubscriptionId;
			items: readonly Item[];
			/** Whether the log has items before these. */
			has_older: boolean;
	  }
	| {
			type: "thread_log_page_failed";
			subscription_id: SubscriptionId;
			error: RequestError;
	  }
	| {
			type: "environment_index_snapshot";
			subscription_id: SubscriptionId;
			cursor: Cursor;
			/** The whole index, ordered by kind and then key. */
			records: readonly IndexRecord[];
	  }
	| {
			type: "environment_index_change";
			subscription_id: SubscriptionId;
			cursor: Cursor;
			/** The change. The subscription's records may already hold later ones. */
			change: IndexChange;
	  }
	| {
			/**
			 * A View was attached to its Terminal, on this connection. The app builds a new
			 * mirror of this size from the snapshot, in place of any it has.
			 */
			type: "terminal_attached";
			subscription_id: SubscriptionId;
			/** The Terminal's size, which isn't always the View's. */
			size: TerminalSize;
			snapshot: Uint8Array;
	  }
	| {
			/**
			 * An attached Terminal's size changed, or the client read too slowly and Steady
			 * dropped some of its output. The app replaces its mirror with a new one of this
			 * size, built from the snapshot.
			 */
			type: "terminal_resync";
			subscription_id: SubscriptionId;
			size: TerminalSize;
			snapshot: Uint8Array;
	  }
	| ({
			/**
			 * The user clicked a notification, and the app is to show what it was about. It comes
			 * only to a client with the `notification_clicks` capability.
			 */
			type: "notification_clicked";
	  } & NotificationClicked)
	| {
			/** An attached Terminal's live output, which the app feeds to its mirror. */
			type: "terminal_output";
			subscription_id: SubscriptionId;
			bytes: Uint8Array;
	  };

/** Exponential reconnect backoff with jitter. */
export interface BackoffConfig {
	/** First base wait in milliseconds before jitter (default: 100). */
	initialMs: number;
	/** Longest base wait in milliseconds before jitter (default: 5000). */
	maxMs: number;
	/**
	 * Jitter factor in `[0, 1]` (default: 0.5).
	 * Draws each wait uniformly from `[base * (1 - jitter), base]`, never exceeding `maxMs`.
	 */
	jitter: number;
}

/** Default reconnect backoff: 100 ms doubling up to 5 s with 50% equal jitter. */
export const DEFAULT_BACKOFF: BackoffConfig = {
	initialMs: 100,
	maxMs: 5_000,
	jitter: 0.5,
};

/** Optional tuning hooks for `ClientSession`. */
export interface ClientSessionOptions {
	backoff?: Partial<BackoffConfig>;
	/** Random source returning `[0, 1)` for reconnect jitter (defaults to `Math.random`). */
	random?: () => number;
}

/** Something the session's owner must do, in order. */
export type SessionOutput =
	| { kind: "connect" }
	| { kind: "send"; frame: Frame }
	/**
	 * Sign `challenge` with `signer`, then hand the same array back with the signature to
	 * `authSigned`, or to `authSigningFailed`. It also stands for the connection it came from.
	 */
	| {
			kind: "sign";
			signer: DeviceSigner;
			challenge: Uint8Array<ArrayBuffer>;
	  }
	| { kind: "close" }
	| { kind: "schedule_tick"; atMs: number }
	| { kind: "event"; event: ClientEvent };

/** What the Device key has to sign on one connection. */
interface Proof {
	challenge: Uint8Array<ArrayBuffer>;
	/** The auth block that the signature completes. */
	authWith(signature: Ed25519Signature): Auth;
}

interface AwaitingSignature {
	kind: "awaiting_signature";
	environmentId: Ulid;
	proof: Proof;
}

type SessionState =
	| { kind: "idle" }
	| { kind: "connecting" }
	| { kind: "awaiting_server_hello" }
	| AwaitingSignature
	| { kind: "awaiting_welcome"; environmentId: Ulid }
	| { kind: "open" }
	| { kind: "waiting_to_reconnect"; atMs: number }
	| { kind: "rejected" }
	| { kind: "unreachable" }
	| { kind: "closed" };

interface TrackedRequest {
	body: RequestBody;
	clientRequestId: UuidV7 | undefined;
}

/** A load of the items before the oldest that a subscription holds. */
interface PageLoad {
	limit: number;
	/** The wire id of its request on the current connection, once sent. */
	wireId: number | undefined;
}

interface ThreadLogSubscription {
	type: "thread_log";
	threadId: ThreadId;
	/** How many of the last items a snapshot holds, or `undefined` for all of them. */
	tail: number | undefined;
	committed: Cursor | undefined;
	items: readonly Item[];
	hasSnapshotBase: boolean;
	/** Chunks buffered for an in-progress snapshot until `thread_log_snapshot_end`. */
	snapshot: Item[] | undefined;
	/** The load of older items that hasn't been answered. */
	page: PageLoad | undefined;
}

interface EnvironmentIndexSubscription {
	type: "environment_index";
	committed: Cursor | undefined;
	records: IndexRecords;
	/** Chunks buffered for an in-progress snapshot until `environment_index_snapshot_end`. */
	snapshot: IndexRecord[] | undefined;
}

/** A Terminal's snapshot whose bytes haven't all arrived. */
interface ArrivingSnapshot {
	kind: "snapshot";
	/** Why Steady sent it, which names the event that reports it. */
	cause: "terminal_attached" | "terminal_resync";
	size: TerminalSize;
	length: number;
	chunks: Uint8Array[];
	received: number;
}

/** A View the app has attached to a Terminal. */
interface TerminalSubscription {
	type: "terminal";
	terminalId: TerminalId;
	/** The View's size, which each new connection attaches it with. */
	size: TerminalSize;
	/**
	 * Where the View is on the current connection: not attached yet, waiting for the rest
	 * of a snapshot, or past it, so that what arrives is live output.
	 */
	state: { kind: "detached" } | ArrivingSnapshot | { kind: "live" };
}

type Subscription =
	ThreadLogSubscription | EnvironmentIndexSubscription | TerminalSubscription;

type InFlight =
	| { kind: "request"; requestId: RequestId }
	| { kind: "subscribe"; subscriptionId: SubscriptionId }
	| { kind: "unsubscribe"; subscriptionId: SubscriptionId }
	| { kind: "page"; subscriptionId: SubscriptionId }
	// Neither answer is news: a `terminal_resync` says when a Terminal's size changes, and
	// a `pong` only has to arrive.
	| { kind: "terminal_resize" }
	| { kind: "ping" };

class RetrySchedule {
	private readonly initialMs: number;
	private readonly maxMs: number;
	private readonly jitter: number;
	private readonly random: () => number;
	private nextBaseMs: number;

	constructor(
		backoff: Partial<BackoffConfig> | undefined,
		random: () => number,
	) {
		this.initialMs = Math.max(
			0,
			backoff?.initialMs ?? DEFAULT_BACKOFF.initialMs,
		);
		this.maxMs = Math.max(
			this.initialMs,
			backoff?.maxMs ?? DEFAULT_BACKOFF.maxMs,
		);
		this.jitter = Math.min(
			1,
			Math.max(0, backoff?.jitter ?? DEFAULT_BACKOFF.jitter),
		);
		this.random = random;
		this.nextBaseMs = this.initialMs;
	}

	nextDelayMs(): number {
		const base = this.nextBaseMs;
		this.nextBaseMs = Math.min(base * 2, this.maxMs);
		if (base === 0 || this.jitter === 0) {
			return Math.round(base);
		}
		const minDelay = base * (1 - this.jitter);
		const sample = Math.min(1, Math.max(0, this.random()));
		return Math.round(minDelay + sample * (base - minDelay));
	}

	reset(): void {
		this.nextBaseMs = this.initialMs;
	}
}

/**
 * Whether `body` mutates Steady's state and therefore requires a UUIDv7 `client_request_id`.
 *
 * Exhaustive over the generated `RequestBody` union so newly generated request variants
 * fail typechecking until classified.
 */
export function isMutatingRequest(body: RequestBody): boolean {
	switch (body.type) {
		case "ping":
		case "subscribe":
		case "unsubscribe":
		case "thread_log_page":
		case "terminal_resize":
		case "terminal_palette":
		case "thread_list":
		case "thread_search":
		case "file_search":
		case "directory_suggest":
		case "thread_diff":
		case "settings_schema":
		case "settings_text":
		case "secret_list":
		case "harness_list":
		case "model_list":
		case "doctor":
		case "holders_list":
		case "devices_list":
		case "project_list":
		case "project_resolve":
		case "project_trust":
		case "view_activity":
		case "view_close":
		case "usage_report":
		case "attachment_path":
		case "unsupported":
			return false;
		case "thread_create":
		case "thread_send":
		case "attachment_upload":
		case "thread_interrupt_and_send":
		case "thread_message_withdraw":
		case "thread_queue_cancel":
		case "thread_queue_edit":
		case "thread_queue_move":
		case "thread_queue_send_now":
		case "thread_stop":
		case "thread_interrupt":
		case "thread_set_options":
		case "thread_apply_profile_settings":
		case "thread_cancel_profile_switch":
		case "thread_fresh_session":
		case "thread_fork":
		case "thread_rewind":
		case "thread_rewind_before":
		case "thread_setup_retry":
		case "thread_setup_continue":
		case "thread_resume_now":
		case "thread_resume_at_reset":
		case "thread_mark_read":
		case "thread_pin":
		case "thread_unpin":
		case "thread_archive":
		case "thread_unarchive":
		case "thread_delete":
		case "thread_set_draft":
		case "thread_rename":
		case "thread_regenerate_title":
		case "thread_link":
		case "worktree_prune":
		case "migration_run":
		case "subagent_stop":
		case "subagent_background":
		case "subagent_steer":
		case "approval_answer":
		case "question_answer":
		case "question_dismiss":
		case "background_work_stop":
		case "settings_edit":
		case "settings_replace":
		case "secret_set":
		case "secret_remove":
		case "holder_kill":
		case "profile_sign_in":
		case "project_add":
		case "project_clone":
		case "project_rename":
		case "project_move":
		case "project_remove":
		case "project_delete":
		case "project_set_trust":
		case "terminal_open":
		case "terminal_close":
		case "terminal_restart":
		case "open_items_layout_edit":
		case "pair_mint":
		case "device_revoke":
		case "pair_code_revoke":
		case "steady_restart":
		case "steady_stop":
			return true;
		default: {
			const exhaustive: never = body;
			// `test_increment` exists only under stead-protocol's `test-support` feature
			// (not in the generated production schema) so fixtures and tests can exercise
			// mutating request deduplication apart from any feature.
			return (exhaustive as { type?: unknown }).type === "test_increment";
		}
	}
}

/**
 * More than the frame envelope (kind byte, `type`, `id`, optional `client_request_id`,
 * `body` tag, and field names) takes up for the bounded request variants below.
 */
const REQUEST_ENVELOPE_BOUND = 1024;

function requestTooLargeError(): RequestError {
	return {
		code: "request_too_large",
		message: `a request frame can't have more than ${MAX_FRAME_LEN} bytes`,
	};
}

/**
 * If sending `body` with `wireId` and `clientRequestId` exceeds `MAX_FRAME_LEN` in the
 * stricter (length-prefixed) framing, returns the local error response for it.
 */
function oversizedRequestError(
	wireId: number,
	clientRequestId: UuidV7 | undefined,
	body: RequestBody,
): RequestError | undefined {
	if (!requestExceedsMaxFrame(wireId, clientRequestId, body)) {
		return undefined;
	}
	return body.type === "attachment_upload"
		? {
				code: "attachment_too_large",
				message: "a file can't have more than 10485760 bytes",
			}
		: requestTooLargeError();
}

function requestExceedsMaxFrame(
	wireId: number,
	clientRequestId: UuidV7 | undefined,
	body: RequestBody,
): boolean {
	const exceedsByBounds = requestBoundsCheck(body);
	if (exceedsByBounds !== undefined) {
		return exceedsByBounds;
	}
	const frame: ControlFrame =
		clientRequestId !== undefined
			? {
					type: "request",
					id: wireId,
					client_request_id: clientRequestId,
					body,
				}
			: { type: "request", id: wireId, body };
	// Length-prefixed framing counts one kind byte before the JSON payload.
	return textExceedsByteLen(JSON.stringify(frame), MAX_FRAME_LEN - 1);
}

/**
 * Cheap bounds check for large request bodies: returns `true` when guaranteed over
 * `MAX_FRAME_LEN`, `false` when guaranteed to fit, or `undefined` to measure exactly.
 */
function requestBoundsCheck(body: RequestBody): boolean | undefined {
	let lower: number;
	let upper: () => number;
	switch (body.type) {
		case "attachment_upload":
			lower = body.bytes.length;
			upper = () => escapedUpperBound(body.name) + base64UpperBound(body.bytes);
			break;
		case "thread_send":
		case "thread_interrupt_and_send":
			lower = body.text.length;
			upper = () =>
				escapedUpperBound(body.thread_id) +
				escapedUpperBound(body.text) +
				attachmentsUpperBound(body.attachments);
			break;
		case "thread_queue_edit":
			lower = body.text.length;
			upper = () =>
				escapedUpperBound(body.thread_id) +
				escapedUpperBound(body.item_id) +
				escapedUpperBound(body.text) +
				attachmentsUpperBound(body.attachments);
			break;
		case "thread_set_draft":
			lower = body.text?.length ?? 0;
			upper = () =>
				escapedUpperBound(body.thread_id) +
				optEscapedUpperBound(body.text) +
				attachmentsUpperBound(body.attachments);
			break;
		case "subagent_steer":
			lower = body.text.length;
			upper = () =>
				escapedUpperBound(body.thread_id) +
				escapedUpperBound(body.subagent_id) +
				escapedUpperBound(body.text);
			break;
		case "settings_replace":
			lower = body.text.length;
			upper = () => escapedUpperBound(body.base) + escapedUpperBound(body.text);
			break;
		case "terminal_open": {
			let placementUpper = 0;
			if (body.placement !== undefined && body.placement !== null) {
				switch (body.placement.type) {
					case "conversation_pane":
						break;
					case "new_tab":
						if (body.placement.position?.type === "after") {
							placementUpper = escapedUpperBound(
								body.placement.position.tab_id,
							);
						}
						break;
					case "split":
						placementUpper = escapedUpperBound(body.placement.terminal_id);
						break;
					default:
						return undefined;
				}
			}
			lower =
				(body.cwd?.length ?? 0) +
				(body.command?.length ?? 0) +
				(body.input_file?.bytes.length ?? 0);
			upper = () =>
				optEscapedUpperBound(body.project_id) +
				optEscapedUpperBound(body.thread_id) +
				optEscapedUpperBound(body.cwd) +
				optEscapedUpperBound(body.command) +
				optEscapedUpperBound(body.input_file?.name) +
				(body.input_file !== undefined && body.input_file !== null
					? base64UpperBound(body.input_file.bytes)
					: 0) +
				placementUpper;
			break;
		}
		default:
			return undefined;
	}
	if (lower >= MAX_FRAME_LEN) {
		return true;
	}
	if (upper() + REQUEST_ENVELOPE_BOUND <= MAX_FRAME_LEN) {
		return false;
	}
	return undefined;
}

/**
 * Returns `text.length` when every code unit is unescaped printable ASCII (such as canonical
 * base64), or `escapedUpperBound(text)` when any character could expand under JSON/UTF-8.
 */
function base64UpperBound(text: string): number {
	for (let i = 0; i < text.length; i++) {
		const code = text.charCodeAt(i);
		if (code < 0x20 || code >= 0x7f || code === 0x22 || code === 0x5c) {
			return escapedUpperBound(text);
		}
	}
	return text.length;
}

/** JSON writes every UTF-16 code unit in at most 6 UTF-8 bytes (control chars / lone surrogates). */
function escapedUpperBound(text: string): number {
	return text.length * 6;
}

function optEscapedUpperBound(text: string | null | undefined): number {
	return text === undefined || text === null ? 0 : escapedUpperBound(text);
}

function attachmentsUpperBound(
	attachments: readonly string[] | null | undefined,
): number {
	if (attachments === undefined || attachments === null) {
		return 0;
	}
	let total = 0;
	for (const ref of attachments) {
		total += escapedUpperBound(ref) + 3;
	}
	return total;
}

/** Whether a subscription's state already includes the event at `cursor`. */
function holds(
	{ committed }: ThreadLogSubscription | EnvironmentIndexSubscription,
	cursor: Cursor,
): boolean {
	return (
		committed !== undefined &&
		committed.epoch === cursor.epoch &&
		committed.seq >= cursor.seq
	);
}

/**
 * `size` as a copy in whole cells of 1 to 65535. Steady closes the connection over any other,
 * and a View's size is sent again on every connection.
 */
function cellSize({ columns, rows }: TerminalSize): TerminalSize {
	const cells = (count: number) =>
		Math.min(MAX_CELLS, Math.max(1, Math.trunc(count) || 1));
	return { columns: cells(columns), rows: cells(rows) };
}

/** The stream a `subscribe` asks for, resuming from the committed cursor when there is one. */
function streamOf(subscription: Subscription): Stream {
	if (subscription.type === "terminal") {
		return {
			type: "terminal",
			terminal_id: subscription.terminalId,
			size: subscription.size,
		};
	}
	const { committed } = subscription;
	const cursor =
		committed !== undefined
			? { cursor: { epoch: committed.epoch, seq: committed.seq } }
			: {};
	if (subscription.type === "environment_index") {
		return { type: "environment_index", ...cursor };
	}
	return {
		type: "thread_log",
		thread_id: subscription.threadId,
		...cursor,
		...(subscription.tail !== undefined ? { tail: subscription.tail } : {}),
	};
}

/** How `auth` answers the challenge of the connection whose `server_hello` had this id and nonce. */
function proofOf(
	auth: Exclude<ClientAuth, { type: "local" }>,
	environmentId: Ulid,
	nonce: Nonce,
): Proof {
	if (auth.type === "device") {
		const { deviceId } = auth;
		return {
			challenge: deviceAuthChallenge(environmentId, nonce, deviceId),
			authWith: (signature) => ({
				type: "device",
				device_id: deviceId,
				signature,
			}),
		};
	}
	const { code, deviceName } = auth;
	const { publicKey } = auth.signer;
	return {
		challenge: pairAuthChallenge(
			environmentId,
			nonce,
			code,
			publicKey,
			deviceName,
		),
		authWith: (signature) => ({
			type: "pair",
			code,
			public_key: publicKey,
			device_name: deviceName,
			signature,
		}),
	};
}

/**
 * Sans-IO client session core.
 *
 * Frames, clock ticks, and transport events go in; transport actions, timer schedules,
 * frames, and client state events come out via `pollOutput()` / `drainOutputs()`.
 */
export class ClientSession {
	private readonly helloFrame: Omit<Hello, "auth">;
	/** `pair` auth turns into `device` auth once it has paired, because a code works once. */
	private auth: ClientAuth;
	private readonly pinnedEnvironmentId: Ulid | undefined;
	private readonly retry: RetrySchedule;
	private state: SessionState = { kind: "idle" };
	private outputs: SessionOutput[] = [];
	private nextRequestId = 1;
	private readonly requests = new Map<RequestId, TrackedRequest>();
	private readonly subscriptions = new Map<SubscriptionId, Subscription>();
	/**
	 * Subscription ids whose `unsubscribe` has not yet been answered, held back from
	 * reuse so a late frame for the old subscription cannot land in a new one.
	 */
	private readonly closing = new Map<SubscriptionId, number>();
	private nextWireId = 1;
	private readonly inFlight = new Map<number, InFlight>();

	constructor(config: ClientConfig, options?: ClientSessionOptions) {
		const capabilities = [...new Set(config.capabilities ?? [])].sort();
		this.helloFrame = {
			protocol_major: config.protocolMajor ?? PROTOCOL_MAJOR,
			build: { version: config.build.version, git_sha: config.build.git_sha },
			capabilities,
			client_kind: config.clientKind,
		};
		this.auth = config.auth;
		this.pinnedEnvironmentId = config.pinnedEnvironmentId;
		this.retry = new RetrySchedule(
			options?.backoff,
			options?.random ?? Math.random,
		);
	}

	/** Starts connecting if the session is idle. */
	start(): void {
		if (this.state.kind !== "idle") {
			return;
		}
		this.state = { kind: "connecting" };
		this.outputs.push({ kind: "connect" });
	}

	/** Notifies the session that a transport connection is now open. */
	transportConnected(): void {
		if (
			this.state.kind === "rejected" ||
			this.state.kind === "unreachable" ||
			this.state.kind === "closed"
		) {
			return;
		}
		if (
			this.state.kind === "open" ||
			this.state.kind === "awaiting_server_hello" ||
			this.state.kind === "awaiting_signature" ||
			this.state.kind === "awaiting_welcome"
		) {
			if (this.state.kind === "open") {
				this.emitEvent({ type: "disconnected" });
			}
			this.clearConnectionState(true);
		}
		this.state = { kind: "awaiting_server_hello" };
	}

	/** Notifies the session that a dial attempt failed before opening. */
	transportConnectFailed(nowMs: number): void {
		if (this.state.kind !== "connecting") {
			return;
		}
		this.scheduleReconnect(nowMs);
	}

	/** Notifies the session that the open (or handshaking) transport closed. */
	transportDisconnected(nowMs: number): void {
		switch (this.state.kind) {
			case "idle":
			case "waiting_to_reconnect":
			case "rejected":
			case "unreachable":
			case "closed":
				return;
			case "connecting":
				this.scheduleReconnect(nowMs);
				return;
			case "open":
				this.emitEvent({ type: "disconnected" });
				this.clearConnectionState(true);
				this.scheduleReconnect(nowMs);
				return;
			case "awaiting_server_hello":
			case "awaiting_signature":
			case "awaiting_welcome":
				this.clearConnectionState(true);
				this.scheduleReconnect(nowMs);
				return;
		}
	}

	/** Advances the session clock; triggers reconnect once the backoff deadline is reached. */
	tick(nowMs: number): void {
		if (
			this.state.kind === "waiting_to_reconnect" &&
			nowMs >= this.state.atMs
		) {
			this.state = { kind: "connecting" };
			this.outputs.push({ kind: "connect" });
		}
	}

	/**
	 * Skips the remaining backoff wait and starts connecting immediately when waiting to
	 * reconnect. Keeps the backoff schedule so repeated failures still back off until
	 * welcome. Does nothing in any other state.
	 */
	reconnectNow(): void {
		if (this.state.kind === "waiting_to_reconnect") {
			this.tick(this.state.atMs);
		}
	}

	/** Feeds one decoded frame from Steady. */
	handleFrame(frame: Frame): void {
		if (frame.kind === "stream") {
			if (this.state.kind === "open") {
				this.handleTerminalBytes(frame.streamId, frame.bytes);
			}
			return;
		}
		const control = frame.frame;
		if (
			this.state.kind === "awaiting_server_hello" &&
			control.type === "server_hello"
		) {
			this.answerServerHello(control);
			return;
		}
		if (this.state.kind === "awaiting_welcome" && control.type === "welcome") {
			if (control.device_id != null) {
				if (this.auth.type === "pair") {
					this.auth = {
						type: "device",
						deviceId: control.device_id,
						signer: this.auth.signer,
					};
				}
				this.emitEvent({ type: "paired", device_id: control.device_id });
			}
			this.open(this.state.environmentId);
			return;
		}
		if (this.state.kind === "awaiting_welcome" && control.type === "rejected") {
			this.state = { kind: "rejected" };
			this.emitEvent({ type: "rejected", reason: control.reason });
			this.outputs.push({ kind: "close" });
			return;
		}
		if (
			control.type === "close" &&
			(this.state.kind === "awaiting_server_hello" ||
				this.state.kind === "awaiting_signature" ||
				this.state.kind === "awaiting_welcome" ||
				this.state.kind === "open")
		) {
			this.emitEvent({ type: "closed", reason: control.reason });
			return;
		}
		if (this.state.kind === "open") {
			switch (control.type) {
				case "response":
					this.handleResponse(control);
					break;
				case "thread_log_snapshot_chunk":
					this.handleSnapshotChunk(control);
					break;
				case "thread_log_snapshot_end":
					this.handleSnapshotEnd(control);
					break;
				case "thread_log_entry":
					this.handleEntry(control);
					break;
				case "environment_index_snapshot_chunk":
					this.handleIndexSnapshotChunk(control);
					break;
				case "environment_index_snapshot_end":
					this.handleIndexSnapshotEnd(control);
					break;
				case "environment_index_change":
					this.handleIndexChange(control);
					break;
				case "terminal_resync":
					this.handleTerminalResync(control);
					break;
				case "notification_clicked":
					this.emitEvent(control);
					break;
			}
		}
	}

	/**
	 * Takes the signature that a `sign` output asked for and sends `hello` with it. Does nothing
	 * when `challenge` isn't the current connection's, whose nonce the signature must cover.
	 */
	authSigned(
		challenge: Uint8Array<ArrayBuffer>,
		signature: Ed25519Signature,
	): void {
		const waiting = this.waitingFor(challenge);
		if (waiting !== undefined) {
			this.sendHello(waiting.environmentId, waiting.proof.authWith(signature));
		}
	}

	/**
	 * Stops the session because the Device key couldn't sign `challenge`, which another attempt
	 * wouldn't change. Does nothing when `challenge` isn't the current connection's.
	 */
	authSigningFailed(challenge: Uint8Array<ArrayBuffer>, reason: string): void {
		if (this.waitingFor(challenge) !== undefined) {
			this.stopUnreachable(`the Device key can't sign: ${reason}`);
		}
	}

	/**
	 * Queues a request to send now (if open) or on the next connection, keeping it until
	 * answered with a `response` event.
	 *
	 * A request whose encoded frame exceeds `MAX_FRAME_LEN` (counting the length-prefixed
	 * framing's kind byte) is answered here with `attachment_too_large` for
	 * `attachment_upload` or `request_too_large` for any other request, without tracking or
	 * sending it.
	 */
	request(body: RequestBody, clientRequestId?: UuidV7 | null): RequestId {
		const requestId = this.nextRequestId++;
		const normalizedClientRequestId = clientRequestId ?? undefined;
		if (this.rejectIfOversized(requestId, normalizedClientRequestId, body)) {
			return requestId;
		}
		const tracked: TrackedRequest = {
			body,
			clientRequestId: normalizedClientRequestId,
		};
		this.requests.set(requestId, tracked);
		if (this.state.kind === "open") {
			this.sendRequest(requestId, tracked);
		}
		return requestId;
	}

	/**
	 * Subscribes to the Thread log of `threadId` under the lowest free subscription id,
	 * now if open or else once connected. Resumes from `cursor` when provided, and starts
	 * with a snapshot otherwise.
	 */
	subscribeThreadLog(
		threadId: ThreadId,
		cursor?: Cursor | null,
	): SubscriptionId {
		return this.addThreadLogSubscription(
			threadId,
			cursor ?? undefined,
			undefined,
		);
	}

	/**
	 * Like `subscribeThreadLog` without a cursor, but for a tail window: each snapshot holds
	 * only the last `tail` items, and `loadOlder` gets the ones before them.
	 */
	subscribeThreadLogTail(threadId: ThreadId, tail: number): SubscriptionId {
		return this.addThreadLogSubscription(threadId, undefined, tail);
	}

	/**
	 * Subscribes to the Environment index under the lowest free subscription id, now if open
	 * or else once connected. It always starts with a snapshot, so its records are the whole
	 * index from then on.
	 */
	subscribeEnvironmentIndex(): SubscriptionId {
		return this.addSubscription({
			type: "environment_index",
			committed: undefined,
			records: new Map(),
			snapshot: undefined,
		});
	}

	/**
	 * Attaches a View of `size` to a Terminal under the lowest free subscription id, now if
	 * open or else once connected. The View stays attached across connections until it is
	 * unsubscribed: each one attaches it again and reports `terminal_attached` with a fresh
	 * snapshot.
	 */
	attachTerminal(terminalId: TerminalId, size: TerminalSize): SubscriptionId {
		return this.addSubscription({
			type: "terminal",
			terminalId,
			size: cellSize(size),
			state: { kind: "detached" },
		});
	}

	/**
	 * Sends input to the Terminal attached as `subscriptionId`. It is sent at most once:
	 * without an open connection it is dropped, so keys pressed while Steady is away don't
	 * reach the program later. Does nothing when no Terminal is attached under this id.
	 */
	terminalInput(subscriptionId: SubscriptionId, bytes: Uint8Array): void {
		if (
			this.state.kind !== "open" ||
			this.terminalSubscription(subscriptionId) === undefined
		) {
			return;
		}
		for (let at = 0; at < bytes.byteLength; at += MAX_STREAM_BYTES) {
			this.outputs.push({
				kind: "send",
				frame: {
					kind: "stream",
					streamId: subscriptionId,
					// A copy, so the caller can reuse its buffer while the frame waits.
					bytes: new Uint8Array(bytes.subarray(at, at + MAX_STREAM_BYTES)),
				},
			});
		}
	}

	/**
	 * Changes the size of the View attached as `subscriptionId`, now if open or else when it
	 * is next attached. When that changes the Terminal's own size, Steady follows with a
	 * `terminal_resync`. Does nothing when no Terminal is attached under this id.
	 */
	resizeTerminal(subscriptionId: SubscriptionId, size: TerminalSize): void {
		const terminal = this.terminalSubscription(subscriptionId);
		if (terminal === undefined) {
			return;
		}
		terminal.size = cellSize(size);
		if (this.state.kind === "open") {
			this.sendWire({ kind: "terminal_resize" }, undefined, {
				type: "terminal_resize",
				subscription_id: subscriptionId,
				size: terminal.size,
			});
		}
	}

	/**
	 * Pings Steady for keepalive, if open. The app hears nothing of it, and it isn't re-sent.
	 * The session's owner, which has the clock, decides when.
	 */
	ping(): void {
		if (this.state.kind === "open") {
			this.sendWire({ kind: "ping" }, undefined, { type: "ping" });
		}
	}

	/**
	 * Loads up to `limit` items from before the oldest that a subscription holds, now if open
	 * or else once connected. A `thread_log_page` event reports them once the subscription
	 * holds them, and `thread_log_page_failed` that Steady refused. A `thread_log_snapshot`
	 * that comes first ends the load, because it replaces the items the page was to join, and
	 * neither of those events follows. Steady can also refuse the load just before such a
	 * snapshot, while it still has to send it. Does nothing when the subscription holds no items yet
	 * or is already loading some.
	 */
	loadOlder(subscriptionId: SubscriptionId, limit: number): void {
		const subscription = this.threadLogSubscription(subscriptionId);
		if (
			subscription === undefined ||
			subscription.items.length === 0 ||
			subscription.page !== undefined
		) {
			return;
		}
		subscription.page = { limit, wireId: undefined };
		if (this.state.kind === "open") {
			this.sendPageLoad(subscriptionId);
		}
	}

	private addThreadLogSubscription(
		threadId: ThreadId,
		cursor: Cursor | undefined,
		tail: number | undefined,
	): SubscriptionId {
		return this.addSubscription({
			type: "thread_log",
			threadId,
			tail,
			committed:
				cursor !== undefined
					? { epoch: cursor.epoch, seq: cursor.seq }
					: undefined,
			items: [],
			hasSnapshotBase: false,
			snapshot: undefined,
			page: undefined,
		});
	}

	private addSubscription(subscription: Subscription): SubscriptionId {
		let subscriptionId = 1;
		while (
			this.subscriptions.has(subscriptionId) ||
			this.closing.has(subscriptionId)
		) {
			subscriptionId++;
		}
		this.subscriptions.set(subscriptionId, subscription);
		if (this.state.kind === "open") {
			this.sendSubscribe(subscriptionId);
		}
		return subscriptionId;
	}

	/**
	 * Ends a subscription. The session forgets it immediately and delivers nothing more for
	 * it. If open, it sends `unsubscribe` and reports the answer; otherwise it emits
	 * `unsubscribed` straight away.
	 */
	unsubscribe(subscriptionId: SubscriptionId): void {
		this.subscriptions.delete(subscriptionId);
		if (this.state.kind !== "open") {
			this.emitEvent({ type: "unsubscribed", subscription_id: subscriptionId });
			return;
		}
		this.closing.set(
			subscriptionId,
			(this.closing.get(subscriptionId) ?? 0) + 1,
		);
		this.sendWire({ kind: "unsubscribe", subscriptionId }, undefined, {
			type: "unsubscribe",
			subscription_id: subscriptionId,
		});
	}

	/**
	 * The folded items a Thread log subscription currently holds and the cursor committed
	 * with them, or `undefined` when no such subscription is open.
	 */
	threadLog(subscriptionId: SubscriptionId): ThreadLogState | undefined {
		const subscription = this.threadLogSubscription(subscriptionId);
		if (subscription === undefined) {
			return undefined;
		}
		return {
			threadId: subscription.threadId,
			subscriptionId,
			cursor:
				subscription.committed !== undefined
					? {
							epoch: subscription.committed.epoch,
							seq: subscription.committed.seq,
						}
					: undefined,
			items: subscription.items,
			hasSnapshotBase: subscription.hasSnapshotBase,
			isTailWindow: subscription.tail !== undefined,
		};
	}

	/**
	 * The records an Environment index subscription currently holds and the cursor committed
	 * with them, or `undefined` when no such subscription is open.
	 */
	environmentIndex(
		subscriptionId: SubscriptionId,
	): EnvironmentIndexState | undefined {
		const subscription = this.indexSubscription(subscriptionId);
		if (subscription === undefined) {
			return undefined;
		}
		const { committed, records } = subscription;
		return {
			subscriptionId,
			cursor:
				committed !== undefined
					? { epoch: committed.epoch, seq: committed.seq }
					: undefined,
			records,
		};
	}

	/** Permanently closes the session so it stops reconnecting. */
	close(): void {
		if (this.state.kind === "closed") {
			return;
		}
		const hadTransport =
			this.state.kind === "connecting" ||
			this.state.kind === "awaiting_server_hello" ||
			this.state.kind === "awaiting_signature" ||
			this.state.kind === "awaiting_welcome" ||
			this.state.kind === "open";
		this.state = { kind: "closed" };
		this.clearConnectionState(false);
		if (hadTransport) {
			this.outputs.push({ kind: "close" });
		}
	}

	/** Whether the handshake has succeeded and the connection has not dropped since. */
	isOpen(): boolean {
		return this.state.kind === "open";
	}

	/** Whether Steady refused the handshake, so the session will not reconnect. */
	isRejected(): boolean {
		return this.state.kind === "rejected";
	}

	/** Whether the caller closed the session permanently. */
	isClosed(): boolean {
		return this.state.kind === "closed";
	}

	/** The timestamp (ms) of the pending reconnect tick, if waiting to reconnect. */
	nextTickAt(): number | undefined {
		return this.state.kind === "waiting_to_reconnect"
			? this.state.atMs
			: undefined;
	}

	/** Returns the next pending output, or `undefined` if none remain. */
	pollOutput(): SessionOutput | undefined {
		return this.outputs.shift();
	}

	/** Drains and returns all pending outputs in order. */
	drainOutputs(): SessionOutput[] {
		const drained = this.outputs;
		this.outputs = [];
		return drained;
	}

	/** Checks which Environment answered, and proves who the client is to it. */
	private answerServerHello({ environment_id, nonce }: ServerHello): void {
		if (
			this.pinnedEnvironmentId !== undefined &&
			environment_id !== this.pinnedEnvironmentId
		) {
			this.stopUnreachable(
				`reached Environment ${environment_id}, expected ${this.pinnedEnvironmentId}`,
			);
			return;
		}
		if (this.auth.type === "local") {
			this.sendHello(environment_id, { type: "local" });
			return;
		}
		const proof = proofOf(this.auth, environment_id, nonce);
		this.state = {
			kind: "awaiting_signature",
			environmentId: environment_id,
			proof,
		};
		this.outputs.push({
			kind: "sign",
			signer: this.auth.signer,
			challenge: proof.challenge,
		});
	}

	/** The state of the current connection, if it is waiting for the signature of `challenge`. */
	private waitingFor(
		challenge: Uint8Array<ArrayBuffer>,
	): AwaitingSignature | undefined {
		return this.state.kind === "awaiting_signature" &&
			this.state.proof.challenge === challenge
			? this.state
			: undefined;
	}

	private sendHello(environmentId: Ulid, auth: Auth): void {
		this.sendControl({ type: "hello", ...this.helloFrame, auth });
		this.state = { kind: "awaiting_welcome", environmentId };
	}

	private stopUnreachable(reason: string): void {
		this.state = { kind: "unreachable" };
		this.emitEvent({ type: "unreachable", reason });
		this.outputs.push({ kind: "close" });
	}

	private open(environmentId: Ulid): void {
		this.state = { kind: "open" };
		this.retry.reset();
		this.emitEvent({ type: "connected", environment_id: environmentId });
		const subscriptionIds = [...this.subscriptions.keys()].sort(
			(a, b) => a - b,
		);
		for (const subscriptionId of subscriptionIds) {
			this.sendSubscribe(subscriptionId);
			this.sendPageLoad(subscriptionId);
		}
		for (const [requestId, tracked] of this.requests) {
			if (
				this.rejectIfOversized(requestId, tracked.clientRequestId, tracked.body)
			) {
				this.requests.delete(requestId);
				continue;
			}
			this.sendRequest(requestId, tracked);
		}
	}

	private handleResponse(response: Response): void {
		const tracked = this.inFlight.get(response.id);
		if (tracked === undefined) {
			return;
		}
		this.inFlight.delete(response.id);
		switch (tracked.kind) {
			case "request": {
				this.requests.delete(tracked.requestId);
				if ("result" in response) {
					this.emitEvent({
						type: "response",
						request_id: tracked.requestId,
						result: response.result,
					});
				} else {
					this.emitEvent({
						type: "response",
						request_id: tracked.requestId,
						error: response.error,
					});
				}
				return;
			}
			case "subscribe": {
				if ("result" in response) {
					if (response.result.type === "terminal_attached") {
						this.startTerminalSnapshot(
							tracked.subscriptionId,
							"terminal_attached",
							response.result.size,
							response.result.snapshot_len,
						);
					} else if (
						response.result.type === "subscribed" &&
						this.subscriptions.has(tracked.subscriptionId)
					) {
						this.emitEvent({
							type: "subscribed",
							subscription_id: tracked.subscriptionId,
						});
					}
				} else if (this.subscriptions.delete(tracked.subscriptionId)) {
					this.emitEvent({
						type: "subscribe_failed",
						subscription_id: tracked.subscriptionId,
						error: response.error,
					});
				}
				return;
			}
			case "unsubscribe": {
				const waiting = this.closing.get(tracked.subscriptionId);
				if (waiting !== undefined) {
					if (waiting <= 1) {
						this.closing.delete(tracked.subscriptionId);
					} else {
						this.closing.set(tracked.subscriptionId, waiting - 1);
					}
				}
				if ("error" in response) {
					this.emitEvent({
						type: "unsubscribe_failed",
						subscription_id: tracked.subscriptionId,
						error: response.error,
					});
				} else {
					this.emitEvent({
						type: "unsubscribed",
						subscription_id: tracked.subscriptionId,
					});
				}
				return;
			}
			case "page": {
				this.handlePage(tracked.subscriptionId, response);
				return;
			}
			case "terminal_resize":
			case "ping":
				return;
		}
	}

	/**
	 * Puts a page of older items before the ones the subscription holds. Steady folded it as
	 * far as what it had sent by then, which is what the subscription has committed now.
	 */
	private handlePage(subscriptionId: SubscriptionId, response: Response): void {
		const subscription = this.threadLogSubscription(subscriptionId);
		// The wire id tells an answer to a load that a snapshot ended from the current one's.
		if (
			subscription === undefined ||
			subscription.page?.wireId !== response.id
		) {
			return;
		}
		subscription.page = undefined;
		if ("error" in response) {
			this.emitEvent({
				type: "thread_log_page_failed",
				subscription_id: subscriptionId,
				error: response.error,
			});
			return;
		}
		if (response.result.type !== "thread_log_page") {
			return;
		}
		const page = itemsFromSnapshot(response.result.items);
		subscription.items = prependPage(subscription.items, page);
		this.emitEvent({
			type: "thread_log_page",
			subscription_id: subscriptionId,
			items: page,
			has_older: response.result.has_older,
		});
	}

	private handleSnapshotChunk(chunk: ThreadLogSnapshotChunk): void {
		const subscription = this.threadLogSubscription(chunk.subscription_id);
		if (subscription === undefined) {
			return;
		}
		if (subscription.snapshot === undefined) {
			subscription.snapshot = [];
		}
		// Push in a loop rather than spreading so large chunks cannot overflow the JS call stack.
		for (const item of chunk.items) {
			subscription.snapshot.push(item);
		}
	}

	private handleSnapshotEnd(end: ThreadLogSnapshotEnd): void {
		const subscription = this.threadLogSubscription(end.subscription_id);
		if (subscription === undefined) {
			return;
		}
		const buffered = subscription.snapshot ?? [];
		subscription.snapshot = undefined;
		const items = itemsFromSnapshot(buffered);
		const cursor: Cursor = { epoch: end.cursor.epoch, seq: end.cursor.seq };
		subscription.items = items;
		subscription.hasSnapshotBase = true;
		subscription.committed = cursor;
		// A page still on its way was to join the items that are gone.
		subscription.page = undefined;
		this.emitEvent({
			type: "thread_log_snapshot",
			subscription_id: end.subscription_id,
			cursor: { epoch: cursor.epoch, seq: cursor.seq },
			items,
		});
	}

	private handleEntry(msg: ThreadLogEntry): void {
		const subscription = this.threadLogSubscription(msg.subscription_id);
		if (subscription === undefined) {
			return;
		}
		// An entry the subscription already holds changes nothing.
		if (holds(subscription, msg.cursor)) {
			return;
		}
		const cursor: Cursor = { epoch: msg.cursor.epoch, seq: msg.cursor.seq };
		subscription.items = fold(subscription.items, msg.entry);
		subscription.committed = cursor;
		this.emitEvent({
			type: "thread_log_entry",
			subscription_id: msg.subscription_id,
			cursor: { epoch: cursor.epoch, seq: cursor.seq },
		});
	}

	private handleIndexSnapshotChunk(chunk: EnvironmentIndexSnapshotChunk): void {
		const subscription = this.indexSubscription(chunk.subscription_id);
		if (subscription === undefined) {
			return;
		}
		subscription.snapshot ??= [];
		for (const record of chunk.records) {
			subscription.snapshot.push(record);
		}
	}

	private handleIndexSnapshotEnd(end: EnvironmentIndexSnapshotEnd): void {
		const subscription = this.indexSubscription(end.subscription_id);
		if (subscription === undefined) {
			return;
		}
		const records = indexRecordsFromSnapshot(subscription.snapshot ?? []);
		subscription.snapshot = undefined;
		subscription.records = records;
		subscription.committed = {
			epoch: end.cursor.epoch,
			seq: end.cursor.seq,
		};
		this.emitEvent({
			type: "environment_index_snapshot",
			subscription_id: end.subscription_id,
			cursor: { epoch: end.cursor.epoch, seq: end.cursor.seq },
			records: listIndexRecords(records),
		});
	}

	private handleIndexChange(msg: EnvironmentIndexChange): void {
		const subscription = this.indexSubscription(msg.subscription_id);
		// A change the subscription already holds changes nothing.
		if (subscription === undefined || holds(subscription, msg.cursor)) {
			return;
		}
		subscription.records = applyIndexChange(subscription.records, msg.change);
		subscription.committed = {
			epoch: msg.cursor.epoch,
			seq: msg.cursor.seq,
		};
		this.emitEvent({
			type: "environment_index_change",
			subscription_id: msg.subscription_id,
			cursor: { epoch: msg.cursor.epoch, seq: msg.cursor.seq },
			change: msg.change,
		});
	}

	private handleTerminalResync(resync: TerminalResync): void {
		const state = this.terminalSubscription(resync.subscription_id)?.state;
		if (state === undefined || state.kind === "detached") {
			return;
		}
		this.startTerminalSnapshot(
			resync.subscription_id,
			// One that replaces a snapshot the app hasn't seen reports what that one was for.
			state.kind === "snapshot" ? state.cause : "terminal_resync",
			resync.size,
			resync.snapshot_len,
		);
	}

	/**
	 * Steady says that a snapshot of `length` bytes follows for a Terminal, in place of
	 * anything still arriving for it.
	 */
	private startTerminalSnapshot(
		subscriptionId: SubscriptionId,
		cause: ArrivingSnapshot["cause"],
		size: TerminalSize,
		length: number,
	): void {
		const terminal = this.terminalSubscription(subscriptionId);
		if (terminal === undefined) {
			return;
		}
		terminal.state = {
			kind: "snapshot",
			cause,
			size: { columns: size.columns, rows: size.rows },
			length,
			chunks: [],
			received: 0,
		};
		this.finishTerminalSnapshot(subscriptionId, terminal);
	}

	/** Reports a Terminal's snapshot if all of it has arrived. */
	private finishTerminalSnapshot(
		subscriptionId: SubscriptionId,
		terminal: TerminalSubscription,
	): void {
		const { state } = terminal;
		if (state.kind !== "snapshot" || state.received < state.length) {
			return;
		}
		const snapshot = new Uint8Array(state.received);
		let at = 0;
		for (const chunk of state.chunks) {
			snapshot.set(chunk, at);
			at += chunk.byteLength;
		}
		terminal.state = { kind: "live" };
		this.emitEvent({
			type: state.cause,
			subscription_id: subscriptionId,
			size: state.size,
			snapshot,
		});
	}

	/**
	 * Takes a binary frame: some of a Terminal's snapshot, or its live output. Steady never
	 * puts both in one frame.
	 */
	private handleTerminalBytes(
		subscriptionId: SubscriptionId,
		bytes: Uint8Array,
	): void {
		const terminal = this.terminalSubscription(subscriptionId);
		if (terminal === undefined) {
			return;
		}
		const { state } = terminal;
		if (state.kind === "snapshot") {
			state.chunks.push(bytes);
			state.received += bytes.byteLength;
			this.finishTerminalSnapshot(subscriptionId, terminal);
		} else if (state.kind === "live") {
			this.emitEvent({
				type: "terminal_output",
				subscription_id: subscriptionId,
				bytes,
			});
		}
	}

	private terminalSubscription(
		subscriptionId: SubscriptionId,
	): TerminalSubscription | undefined {
		const subscription = this.subscriptions.get(subscriptionId);
		return subscription?.type === "terminal" ? subscription : undefined;
	}

	private threadLogSubscription(
		subscriptionId: SubscriptionId,
	): ThreadLogSubscription | undefined {
		const subscription = this.subscriptions.get(subscriptionId);
		return subscription?.type === "thread_log" ? subscription : undefined;
	}

	private indexSubscription(
		subscriptionId: SubscriptionId,
	): EnvironmentIndexSubscription | undefined {
		const subscription = this.subscriptions.get(subscriptionId);
		return subscription?.type === "environment_index"
			? subscription
			: undefined;
	}

	private sendSubscribe(subscriptionId: SubscriptionId): void {
		const subscription = this.subscriptions.get(subscriptionId);
		if (subscription === undefined) {
			return;
		}
		this.sendWire({ kind: "subscribe", subscriptionId }, undefined, {
			type: "subscribe",
			subscription_id: subscriptionId,
			stream: streamOf(subscription),
		});
	}

	/** Asks for the page a subscription is loading, if it is loading one. */
	private sendPageLoad(subscriptionId: SubscriptionId): void {
		const subscription = this.threadLogSubscription(subscriptionId);
		const page = subscription?.page;
		const oldest = subscription?.items[0];
		if (page === undefined || oldest === undefined) {
			return;
		}
		page.wireId = this.sendWire({ kind: "page", subscriptionId }, undefined, {
			type: "thread_log_page",
			subscription_id: subscriptionId,
			before: oldest.id,
			limit: page.limit,
		});
	}

	private sendRequest(requestId: RequestId, tracked: TrackedRequest): void {
		this.sendWire(
			{ kind: "request", requestId },
			tracked.clientRequestId,
			tracked.body,
		);
	}

	private rejectIfOversized(
		requestId: RequestId,
		clientRequestId: UuidV7 | undefined,
		body: RequestBody,
	): boolean {
		const oversizedError = oversizedRequestError(
			this.nextWireId,
			clientRequestId,
			body,
		);
		if (oversizedError === undefined) {
			return false;
		}
		this.emitEvent({
			type: "response",
			request_id: requestId,
			error: oversizedError,
		});
		return true;
	}

	private sendWire(
		inFlight: InFlight,
		clientRequestId: UuidV7 | undefined,
		body: RequestBody,
	): number {
		const wireId = this.nextWireId++;
		this.inFlight.set(wireId, inFlight);
		if (clientRequestId !== undefined) {
			this.sendControl({
				type: "request",
				id: wireId,
				client_request_id: clientRequestId,
				body,
			});
		} else {
			this.sendControl({
				type: "request",
				id: wireId,
				body,
			});
		}
		return wireId;
	}

	private clearConnectionState(emitClosingUnsubscribed: boolean): void {
		this.nextWireId = 1;
		this.inFlight.clear();
		// Frames queued for the dropped connection belong to that connection only;
		// tracked requests and subscriptions will be re-sent once the next connection is welcomed.
		this.outputs = this.outputs.filter((output) => output.kind === "event");
		const closingIds = [...this.closing.keys()].sort((a, b) => a - b);
		this.closing.clear();
		if (emitClosingUnsubscribed) {
			for (const subscriptionId of closingIds) {
				this.emitEvent({
					type: "unsubscribed",
					subscription_id: subscriptionId,
				});
			}
		}
		for (const subscription of this.subscriptions.values()) {
			if (subscription.type === "terminal") {
				subscription.state = { kind: "detached" };
				continue;
			}
			subscription.snapshot = undefined;
			if (
				subscription.type === "thread_log" &&
				subscription.page !== undefined
			) {
				subscription.page.wireId = undefined;
			}
		}
	}

	private scheduleReconnect(nowMs: number): void {
		const atMs = nowMs + this.retry.nextDelayMs();
		this.state = { kind: "waiting_to_reconnect", atMs };
		this.outputs.push({ kind: "schedule_tick", atMs });
	}

	private sendControl(frame: ControlFrame): void {
		this.outputs.push({ kind: "send", frame: { kind: "control", frame } });
	}

	private emitEvent(event: ClientEvent): void {
		this.outputs.push({ kind: "event", event });
	}
}
