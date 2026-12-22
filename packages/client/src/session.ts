import type { Frame } from "./codec.ts";
import type {
	Auth,
	Build,
	ClientKind,
	ControlFrame,
	Hello,
	RejectReason,
	RequestBody,
	RequestError,
	Response,
	ResponseBody,
	Ulid,
	UuidV7,
} from "./generated/protocol.ts";

/** The protocol major this build speaks. Stays 0 until the v1 release. */
export const PROTOCOL_MAJOR = 0;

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
	auth: Auth;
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
 * One client state event, matching `stead-client`'s `ClientEvent` JSON shape
 * asserted on by `fixtures/protocol/`.
 */
export type ClientEvent =
	| { type: "connected"; environment_id: Ulid }
	| { type: "disconnected" }
	| { type: "rejected"; reason: RejectReason }
	| ({ type: "response"; request_id: RequestId } & (
			| { result: ResponseBody }
			| { error: RequestError }
	  ));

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
	| { kind: "close" }
	| { kind: "schedule_tick"; atMs: number }
	| { kind: "event"; event: ClientEvent };

type SessionState =
	| { kind: "idle" }
	| { kind: "connecting" }
	| { kind: "awaiting_server_hello" }
	| { kind: "awaiting_welcome"; environmentId: Ulid }
	| { kind: "open" }
	| { kind: "waiting_to_reconnect"; atMs: number }
	| { kind: "rejected" }
	| { kind: "closed" };

interface TrackedRequest {
	body: RequestBody;
	clientRequestId: UuidV7 | undefined;
}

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
		case "unsupported":
			return false;
		default: {
			const exhaustive: never = body;
			// `test_increment` exists only under stead-protocol's `test-support` feature
			// (not in the generated production schema) so fixtures and tests can exercise
			// mutating request deduplication before feature specs add real mutations.
			return (exhaustive as { type?: unknown }).type === "test_increment";
		}
	}
}

/**
 * Sans-IO client session core.
 *
 * Frames, clock ticks, and transport events go in; transport actions, timer schedules,
 * frames, and client state events come out via `pollOutput()` / `drainOutputs()`.
 */
export class ClientSession {
	private readonly helloFrame: Hello;
	private readonly retry: RetrySchedule;
	private state: SessionState = { kind: "idle" };
	private outputs: SessionOutput[] = [];
	private nextRequestId = 1;
	private readonly requests = new Map<RequestId, TrackedRequest>();
	private nextWireId = 1;
	private readonly inFlight = new Map<number, RequestId>();

	constructor(config: ClientConfig, options?: ClientSessionOptions) {
		const capabilities = [...new Set(config.capabilities ?? [])].sort();
		this.helloFrame = {
			protocol_major: config.protocolMajor ?? PROTOCOL_MAJOR,
			build: { version: config.build.version, git_sha: config.build.git_sha },
			capabilities,
			client_kind: config.clientKind,
			auth: config.auth,
		};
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
		if (this.state.kind === "rejected" || this.state.kind === "closed") {
			return;
		}
		if (
			this.state.kind === "open" ||
			this.state.kind === "awaiting_server_hello" ||
			this.state.kind === "awaiting_welcome"
		) {
			if (this.state.kind === "open") {
				this.emitEvent({ type: "disconnected" });
			}
			this.clearConnectionState();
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
			case "closed":
				return;
			case "connecting":
				this.scheduleReconnect(nowMs);
				return;
			case "open":
				this.emitEvent({ type: "disconnected" });
				this.clearConnectionState();
				this.scheduleReconnect(nowMs);
				return;
			case "awaiting_server_hello":
			case "awaiting_welcome":
				this.clearConnectionState();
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

	/** Feeds one decoded frame from Steady. */
	handleFrame(frame: Frame): void {
		if (frame.kind !== "control") {
			// No M1 stream carries binary frames yet.
			return;
		}
		const control = frame.frame;
		if (
			this.state.kind === "awaiting_server_hello" &&
			control.type === "server_hello"
		) {
			this.sendControl({ type: "hello", ...this.helloFrame });
			this.state = {
				kind: "awaiting_welcome",
				environmentId: control.environment_id,
			};
			return;
		}
		if (this.state.kind === "awaiting_welcome" && control.type === "welcome") {
			this.open(this.state.environmentId);
			return;
		}
		if (this.state.kind === "awaiting_welcome" && control.type === "rejected") {
			this.state = { kind: "rejected" };
			this.emitEvent({ type: "rejected", reason: control.reason });
			this.outputs.push({ kind: "close" });
			return;
		}
		if (this.state.kind === "open" && control.type === "response") {
			this.handleResponse(control);
		}
	}

	/**
	 * Queues a request to send now (if open) or on the next connection, keeping it until
	 * answered with a `response` event.
	 */
	request(body: RequestBody, clientRequestId?: UuidV7 | null): RequestId {
		const requestId = this.nextRequestId++;
		const tracked: TrackedRequest = {
			body,
			clientRequestId: clientRequestId ?? undefined,
		};
		this.requests.set(requestId, tracked);
		if (this.state.kind === "open") {
			this.sendRequest(requestId, tracked);
		}
		return requestId;
	}

	/** Permanently closes the session so it stops reconnecting. */
	close(): void {
		if (this.state.kind === "closed") {
			return;
		}
		const hadTransport =
			this.state.kind === "connecting" ||
			this.state.kind === "awaiting_server_hello" ||
			this.state.kind === "awaiting_welcome" ||
			this.state.kind === "open";
		this.state = { kind: "closed" };
		this.clearConnectionState();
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

	private open(environmentId: Ulid): void {
		this.state = { kind: "open" };
		this.retry.reset();
		this.emitEvent({ type: "connected", environment_id: environmentId });
		for (const [requestId, tracked] of this.requests) {
			this.sendRequest(requestId, tracked);
		}
	}

	private handleResponse(response: Response): void {
		const requestId = this.inFlight.get(response.id);
		if (requestId === undefined) {
			return;
		}
		this.inFlight.delete(response.id);
		this.requests.delete(requestId);
		if ("result" in response) {
			this.emitEvent({
				type: "response",
				request_id: requestId,
				result: response.result,
			});
		} else {
			this.emitEvent({
				type: "response",
				request_id: requestId,
				error: response.error,
			});
		}
	}

	private sendRequest(requestId: RequestId, tracked: TrackedRequest): void {
		const wireId = this.nextWireId++;
		this.inFlight.set(wireId, requestId);
		if (tracked.clientRequestId !== undefined) {
			this.sendControl({
				type: "request",
				id: wireId,
				client_request_id: tracked.clientRequestId,
				body: tracked.body,
			});
		} else {
			this.sendControl({
				type: "request",
				id: wireId,
				body: tracked.body,
			});
		}
	}

	private clearConnectionState(): void {
		this.nextWireId = 1;
		this.inFlight.clear();
		// Frames queued for the dropped connection belong to that connection only;
		// tracked requests will be re-sent once the next connection is welcomed.
		this.outputs = this.outputs.filter((output) => output.kind === "event");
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
