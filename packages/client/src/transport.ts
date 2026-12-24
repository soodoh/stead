import type { WireMessage } from "./codec.ts";

/** One open transport connection carrying text and binary WebSocket messages. */
export interface TransportConnection {
	/** Sends one encoded wire message to Steady. */
	send(message: WireMessage): void;
	/** Closes this connection. */
	close(): void;
	/**
	 * How many bytes of sent messages have yet to go out, as `WebSocket.bufferedAmount` counts
	 * them. With it, keepalive sees that a long message still going out is alive, although
	 * Steady has nothing to answer until it has all of it.
	 */
	readonly bufferedAmount?: number;
}

/** Callbacks a transport invokes for one connection's lifecycle. */
export interface TransportCallbacks {
	onOpen(): void;
	onMessage(message: WireMessage): void;
	onClose(): void;
}

/**
 * Opens one transport connection to Steady.
 *
 * The dialer invokes `callbacks` as the connection opens, receives messages, and closes.
 * Returning a handle lets the client send once open or close at any time.
 */
export type TransportDialer = (
	callbacks: TransportCallbacks,
) => TransportConnection;

/** Monotonic clock and timer abstraction so backoff and keepalive work with real or fake time. */
export interface Clock {
	/** Returns a monotonic timestamp in milliseconds for reconnect and keepalive timing. */
	now(): number;
	/** Schedules `callback` after `delayMs` milliseconds and returns a cancel function. */
	setTimeout(callback: () => void, delayMs: number): () => void;
}

/** Default monotonic clock backed by `performance.now` and global timers. */
export const systemClock: Clock = {
	now: () => Math.floor(performance.now()),
	setTimeout: (callback, delayMs) => {
		const handle = globalThis.setTimeout(callback, delayMs);
		return () => {
			globalThis.clearTimeout(handle);
		};
	},
};
