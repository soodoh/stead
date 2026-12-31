import { EnvironmentIndexCache, ThreadLogCache } from "./cache.ts";
import {
	CodecError,
	decodeFrame,
	encodeFrame,
	type WireMessage,
} from "./codec.ts";
import type { DeviceSigner } from "./device-key.ts";
import type {
	Cursor,
	RequestBody,
	TerminalId,
	TerminalSize,
	ThreadId,
	UuidV7,
} from "./generated/protocol.ts";
import {
	type BackoffConfig,
	type ClientConfig,
	type ClientEvent,
	ClientSession,
	DEAD_AFTER_MS,
	isMutatingRequest,
	PING_AFTER_MS,
	type RequestId,
	type SubscriptionId,
	type ThreadLogState,
} from "./session.ts";
import {
	type Clock,
	systemClock,
	type TransportConnection,
	type TransportDialer,
} from "./transport.ts";
import { newUuidV7 } from "./uuid.ts";

/** Buffered single-consumer async stream of `ClientEvent`s in the order they happened. */
export interface ClientEventStream
	extends AsyncIterableIterator<ClientEvent, undefined> {
	/** Pops the next buffered event without waiting, or `undefined` if empty. */
	tryNext(): ClientEvent | undefined;
}

class EventQueue implements ClientEventStream {
	private readonly buffer: ClientEvent[] = [];
	private readonly waiters: Array<
		(result: IteratorResult<ClientEvent, undefined>) => void
	> = [];
	private closed = false;

	tryNext(): ClientEvent | undefined {
		return this.buffer.shift();
	}

	next(): Promise<IteratorResult<ClientEvent, undefined>> {
		const queued = this.buffer.shift();
		if (queued !== undefined) {
			return Promise.resolve({ value: queued, done: false });
		}
		if (this.closed) {
			return Promise.resolve({ value: undefined, done: true });
		}
		return new Promise((resolve) => {
			this.waiters.push(resolve);
		});
	}

	[Symbol.asyncIterator](): AsyncIterableIterator<ClientEvent, undefined> {
		return this;
	}

	push(event: ClientEvent): void {
		if (this.closed) {
			return;
		}
		const waiter = this.waiters.shift();
		if (waiter !== undefined) {
			waiter({ value: event, done: false });
		} else {
			this.buffer.push(event);
		}
	}

	close(): void {
		if (this.closed) {
			return;
		}
		this.closed = true;
		while (this.waiters.length > 0) {
			const waiter = this.waiters.shift();
			waiter?.({ value: undefined, done: true });
		}
	}
}

/** Configuration for connecting a `Client`. */
export interface ClientOptions {
	config: ClientConfig;
	dial: TransportDialer;
	backoff?: Partial<BackoffConfig>;
	clock?: Clock;
	random?: () => number;
}

interface LiveConnection {
	generation: number;
	connection: TransportConnection;
	opened: boolean;
	/** When the connection last showed that it isn't dead. */
	heardAt: number;
	/** When the client last sent on it, which the next ping counts from. */
	sentAt: number;
	/** The transport's `bufferedAmount` when last looked at. */
	buffered: number;
}

/**
 * Protocol client wrapping the sans-IO `ClientSession` with a transport, a clock for
 * reconnect and keepalive, and in-memory synced caches of Thread logs and the Environment index.
 *
 * The public interface is small: connect over a transport, send requests, subscribe to
 * Thread logs and the Environment index, read the synced caches, and consume one stream of
 * `ClientEvent`s.
 */
export class Client {
	private readonly eventQueue = new EventQueue();
	/** The client's one stream of state events, in the order they happened. */
	readonly events: ClientEventStream = this.eventQueue;
	/** In-memory synced cache of all subscribed Thread logs, readable via `ExternalStore`. */
	readonly threadLogs = new ThreadLogCache();
	/** In-memory synced cache of the Environment index, readable via `ExternalStore`. */
	readonly environmentIndex = new EnvironmentIndexCache();

	private readonly session: ClientSession;
	private readonly dial: TransportDialer;
	private readonly clock: Clock;
	private generation = 0;
	private live: LiveConnection | null = null;
	private cancelTick: (() => void) | null = null;
	private cancelKeepalive: (() => void) | null = null;
	private flushing = false;

	private constructor(options: ClientOptions) {
		this.session = new ClientSession(options.config, {
			backoff: options.backoff,
			random: options.random,
		});
		this.dial = options.dial;
		this.clock = options.clock ?? systemClock;
		this.session.start();
		this.flushOutputs();
	}

	/** Connects to Steady over `options.dial`, reconnecting with backoff until closed, rejected or unreachable. */
	static connect(options: ClientOptions): Client {
		return new Client(options);
	}

	/**
	 * Sends `body`, now or on the next connection, re-sending until answered.
	 * Mutating requests automatically receive a fresh UUIDv7 `client_request_id`
	 * that is preserved across reconnects.
	 */
	request(body: RequestBody): RequestId {
		const clientRequestId = isMutatingRequest(body) ? newUuidV7() : undefined;
		return this.requestWithClientRequestId(body, clientRequestId);
	}

	/**
	 * Like `request`, with a caller-chosen `clientRequestId` (or none when omitted/null).
	 */
	requestWithClientRequestId(
		body: RequestBody,
		clientRequestId?: UuidV7 | null,
	): RequestId {
		const id = this.session.request(body, clientRequestId);
		this.flushOutputs();
		return id;
	}

	/**
	 * Subscribes to the Thread log of `threadId`, resuming from `cursor` when provided
	 * and starting with a snapshot otherwise. Survives reconnects by resuming from the
	 * last committed cursor.
	 */
	subscribeThreadLog(
		threadId: ThreadId,
		cursor?: Cursor | null,
	): SubscriptionId {
		const subscriptionId = this.session.subscribeThreadLog(threadId, cursor);
		this.syncThreadLog(subscriptionId);
		this.flushOutputs();
		return subscriptionId;
	}

	/**
	 * Subscribes to a tail window of the Thread log of `threadId`: the snapshot holds only
	 * the last `tail` items, so that a long Thread opens quickly, and `loadOlder` gets the
	 * ones before them. Survives reconnects like any other subscription, keeping the older
	 * items it has loaded unless Steady has to send a new snapshot.
	 */
	subscribeThreadLogTail(threadId: ThreadId, tail: number): SubscriptionId {
		const subscriptionId = this.session.subscribeThreadLogTail(threadId, tail);
		this.syncThreadLog(subscriptionId);
		this.flushOutputs();
		return subscriptionId;
	}

	/**
	 * Subscribes to the Environment index, which starts with a snapshot of all of it.
	 * Survives reconnects by resuming from the last committed cursor, with a new snapshot
	 * when Steady can't resume from it.
	 */
	subscribeEnvironmentIndex(): SubscriptionId {
		const subscriptionId = this.session.subscribeEnvironmentIndex();
		this.flushOutputs();
		return subscriptionId;
	}

	/**
	 * Attaches a View of `size` to a Terminal. Its snapshot and output come as
	 * `terminal_attached`, `terminal_resync` and `terminal_output` events, for the app to keep
	 * a mirror from; `unsubscribe` detaches it. See `ClientSession.attachTerminal`.
	 */
	attachTerminal(terminalId: TerminalId, size: TerminalSize): SubscriptionId {
		const subscriptionId = this.session.attachTerminal(terminalId, size);
		this.flushOutputs();
		return subscriptionId;
	}

	/** Sends input to an attached Terminal, or drops it while there is no connection. */
	terminalInput(subscriptionId: SubscriptionId, bytes: Uint8Array): void {
		this.session.terminalInput(subscriptionId, bytes);
		this.flushOutputs();
	}

	/** Changes the size of a View of a Terminal; see `ClientSession.resizeTerminal`. */
	resizeTerminal(subscriptionId: SubscriptionId, size: TerminalSize): void {
		this.session.resizeTerminal(subscriptionId, size);
		this.flushOutputs();
	}

	/**
	 * Loads up to `limit` items from before the oldest that a subscription holds, into the
	 * synced cache; see `ClientSession.loadOlder`.
	 */
	loadOlder(subscriptionId: SubscriptionId, limit: number): void {
		this.session.loadOlder(subscriptionId, limit);
		this.flushOutputs();
	}

	/** Ends a subscription and removes it from the synced cache. */
	unsubscribe(subscriptionId: SubscriptionId): void {
		this.session.unsubscribe(subscriptionId);
		this.threadLogs.removeSubscription(subscriptionId);
		this.environmentIndex.removeSubscription(subscriptionId);
		this.flushOutputs();
	}

	/**
	 * Returns the current folded state of `subscriptionId`, or `undefined` when no such
	 * subscription is open.
	 */
	threadLog(subscriptionId: SubscriptionId): ThreadLogState | undefined {
		return this.threadLogs.getSubscription(subscriptionId);
	}

	/**
	 * Reconnects immediately when waiting in backoff (for example when a page returns to the
	 * foreground or regains connectivity). If the live connection has been silent past
	 * `DEAD_AFTER_MS` before its keepalive timer fired (and is not draining an upload), drops
	 * it and reconnects right away. Does nothing while connected and healthy, rejected,
	 * unreachable, or closed.
	 */
	reconnectNow(): void {
		const live = this.live;
		if (live !== null) {
			if (this.clock.now() - live.heardAt < DEAD_AFTER_MS) {
				return;
			}
			// A suspended page can wake before its throttled keepalive timer notices the
			// socket went silent past DEAD_AFTER_MS.
			if (!this.dropIfDead(live)) {
				return;
			}
		}
		this.session.reconnectNow();
		this.flushOutputs();
	}

	/** Closes the active connection, stops reconnecting, and ends the event stream. */
	close(): void {
		this.clearTickTimer();
		this.session.close();
		this.flushOutputs();
		this.eventQueue.close();
	}

	private flushOutputs(): void {
		if (this.flushing) {
			return;
		}
		this.flushing = true;
		try {
			while (true) {
				const output = this.session.pollOutput();
				if (output === undefined) {
					return;
				}
				switch (output.kind) {
					case "connect":
						this.tryConnect();
						break;
					case "send":
						this.sendFrame(output.frame);
						break;
					case "sign":
						void this.sign(output.signer, output.challenge);
						break;
					case "close":
						this.closeLive();
						break;
					case "schedule_tick":
						this.scheduleTick(output.atMs);
						break;
					case "event":
						this.syncCacheForEvent(output.event);
						this.eventQueue.push(output.event);
						break;
				}
			}
		} finally {
			this.flushing = false;
		}
	}

	private tryConnect(): void {
		this.clearTickTimer();
		const generation = ++this.generation;
		let dialing = true;
		let openedSync = false;
		let closedSync = false;
		let connection: TransportConnection;
		try {
			connection = this.dial({
				onOpen: () => {
					if (dialing) {
						openedSync = true;
						return;
					}
					this.handleOpen(generation);
				},
				onMessage: (message) => {
					this.handleMessage(generation, message);
				},
				onClose: () => {
					if (dialing) {
						closedSync = true;
						return;
					}
					this.handleClose(generation);
				},
			});
		} catch {
			this.session.transportConnectFailed(this.clock.now());
			return;
		}
		dialing = false;
		const now = this.clock.now();
		this.live = {
			generation,
			connection,
			opened: false,
			heardAt: now,
			sentAt: now,
			buffered: 0,
		};
		this.armKeepalive();
		if (openedSync) {
			this.handleOpen(generation);
		}
		if (closedSync) {
			this.handleClose(generation);
		}
	}

	private handleOpen(generation: number): void {
		if (this.live === null || this.live.generation !== generation) {
			return;
		}
		this.live.opened = true;
		// The handshake has its whole time from here, however long the dial took.
		this.live.heardAt = this.clock.now();
		this.armKeepalive();
		this.session.transportConnected();
		this.flushOutputs();
	}

	private handleMessage(generation: number, message: WireMessage): void {
		if (this.live === null || this.live.generation !== generation) {
			return;
		}
		// Whatever arrives counts, not only a `pong` or a frame that decodes.
		this.live.heardAt = this.clock.now();
		let frame: ReturnType<typeof decodeFrame>;
		try {
			frame = decodeFrame(message);
		} catch (error) {
			if (error instanceof CodecError) {
				try {
					const closing = encodeFrame({
						kind: "control",
						frame: error.closingFrame(),
					});
					this.live.connection.send(closing);
				} catch {
					// Best effort before closing.
				}
			}
			this.closeLive();
			this.session.transportDisconnected(this.clock.now());
			this.flushOutputs();
			return;
		}
		const wasOpen = this.session.isOpen();
		this.session.handleFrame(frame);
		this.flushOutputs();
		// Pings start once the handshake succeeds.
		if (!wasOpen && this.session.isOpen()) {
			this.armKeepalive();
		}
	}

	private handleClose(generation: number): void {
		if (this.live === null || this.live.generation !== generation) {
			return;
		}
		const wasOpened = this.live.opened;
		this.live = null;
		this.generation++;
		this.clearKeepaliveTimer();
		this.reportLoss(wasOpened);
	}

	/** Tells the session that its connection is gone, so that it reconnects. */
	private reportLoss(wasOpened: boolean): void {
		if (wasOpened) {
			this.session.transportDisconnected(this.clock.now());
		} else {
			this.session.transportConnectFailed(this.clock.now());
		}
		this.flushOutputs();
	}

	private sendFrame(frame: Parameters<typeof encodeFrame>[0]): void {
		if (this.live === null) {
			return;
		}
		let encoded: WireMessage;
		try {
			encoded = encodeFrame(frame);
		} catch {
			// A frame over the 16 MiB limit cannot be sent; Steady would refuse it.
			return;
		}
		const live = this.live;
		this.noteDrain(live);
		try {
			live.connection.send(encoded);
		} catch {
			this.closeLive();
			this.session.transportDisconnected(this.clock.now());
			return;
		}
		live.sentAt = this.clock.now();
		live.buffered = live.connection.bufferedAmount ?? 0;
	}

	private async sign(
		signer: DeviceSigner,
		challenge: Uint8Array<ArrayBuffer>,
	): Promise<void> {
		try {
			this.session.authSigned(challenge, await signer.sign(challenge));
		} catch (error) {
			const reason = error instanceof Error ? error.message : String(error);
			this.session.authSigningFailed(challenge, reason);
		}
		this.flushOutputs();
	}

	private closeLive(): void {
		const live = this.live;
		this.live = null;
		this.generation++;
		this.clearKeepaliveTimer();
		if (live !== null) {
			try {
				live.connection.close();
			} catch {
				// Already closed.
			}
		}
	}

	private scheduleTick(atMs: number): void {
		this.clearTickTimer();
		const delayMs = Math.max(0, atMs - this.clock.now());
		this.cancelTick = this.clock.setTimeout(() => {
			this.cancelTick = null;
			this.session.tick(this.clock.now());
			this.flushOutputs();
			// Guard against early timer wakeups so reconnect never stalls.
			const remainingAt = this.session.nextTickAt();
			if (this.cancelTick === null && remainingAt !== undefined) {
				this.scheduleTick(remainingAt);
			}
		}, delayMs);
	}

	/**
	 * Wakes when the live connection is next due a ping or is to be taken for dead. What is
	 * sent or received meanwhile only moves those later, so the timer needs no resetting.
	 */
	private armKeepalive(): void {
		this.clearKeepaliveTimer();
		const live = this.live;
		if (live === null) {
			return;
		}
		let atMs = live.heardAt + DEAD_AFTER_MS;
		if (this.session.isOpen()) {
			atMs = Math.min(atMs, live.sentAt + PING_AFTER_MS);
		}
		this.cancelKeepalive = this.clock.setTimeout(
			() => {
				this.cancelKeepalive = null;
				this.keepAlive(live);
			},
			Math.max(0, atMs - this.clock.now()),
		);
	}

	/** Drops `live` if it is dead, and otherwise pings over it if it is due. */
	private keepAlive(live: LiveConnection): void {
		if (this.live !== live) {
			return;
		}
		if (this.dropIfDead(live)) {
			return;
		}
		if (
			this.session.isOpen() &&
			this.clock.now() - live.sentAt >= PING_AFTER_MS
		) {
			this.session.ping();
			this.flushOutputs();
		}
		// A failed send drops the connection, which then has no keepalive to arm.
		if (this.live === live) {
			this.armKeepalive();
		}
	}

	/** Checks whether `live` went silent past `DEAD_AFTER_MS` (accounting for draining uploads) and drops it if so. */
	private dropIfDead(live: LiveConnection): boolean {
		this.noteDrain(live);
		if (this.clock.now() - live.heardAt >= DEAD_AFTER_MS) {
			this.closeLive();
			this.reportLoss(live.opened);
			return true;
		}
		return false;
	}

	/**
	 * Counts a long message that is still going out as a sign of life. The end of one doesn't
	 * count, and so a ping doesn't: a dead connection takes that much too.
	 */
	private noteDrain(live: LiveConnection): void {
		const buffered = live.connection.bufferedAmount ?? 0;
		if (buffered > 0 && buffered < live.buffered) {
			live.heardAt = this.clock.now();
		}
		live.buffered = buffered;
	}

	private syncCacheForEvent(event: ClientEvent): void {
		switch (event.type) {
			case "thread_log_snapshot":
			case "thread_log_entry":
			case "thread_log_page":
				this.syncThreadLog(event.subscription_id);
				break;
			case "environment_index_snapshot":
			case "environment_index_change":
				this.syncEnvironmentIndex(event.subscription_id);
				break;
			case "subscribe_failed":
			case "unsubscribed":
				// A queued event can outlive its subscription, whose id may already be reused.
				if (this.session.threadLog(event.subscription_id) === undefined) {
					this.threadLogs.removeSubscription(event.subscription_id);
				}
				if (
					this.session.environmentIndex(event.subscription_id) === undefined
				) {
					this.environmentIndex.removeSubscription(event.subscription_id);
				}
				break;
		}
	}

	private syncThreadLog(subscriptionId: SubscriptionId): void {
		const state = this.session.threadLog(subscriptionId);
		if (state !== undefined) {
			this.threadLogs.syncSubscription(state);
		}
	}

	private syncEnvironmentIndex(subscriptionId: SubscriptionId): void {
		const state = this.session.environmentIndex(subscriptionId);
		if (state !== undefined) {
			this.environmentIndex.syncSubscription(state);
		}
	}

	private clearKeepaliveTimer(): void {
		this.cancelKeepalive?.();
		this.cancelKeepalive = null;
	}

	private clearTickTimer(): void {
		const cancel = this.cancelTick;
		if (cancel === null) {
			return;
		}
		this.cancelTick = null;
		cancel();
	}
}
