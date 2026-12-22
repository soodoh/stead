import type { WireMessage } from "./codec.ts";

/** One open transport connection carrying text and binary WebSocket messages. */
export interface TransportConnection {
	/** Sends one encoded wire message to Steady. */
	send(message: WireMessage): void;
	/** Closes this connection. */
	close(): void;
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

/** Clock and timer abstraction so reconnect backoff can run against real or fake time. */
export interface Clock {
	now(): number;
	setTimeout(callback: () => void, delayMs: number): unknown;
	clearTimeout(handle: unknown): void;
}

/** Default clock backed by `Date.now` and global timers. */
export const systemClock: Clock = {
	now: () => Date.now(),
	setTimeout: (callback, delayMs) => globalThis.setTimeout(callback, delayMs),
	clearTimeout: (handle) => {
		globalThis.clearTimeout(handle as ReturnType<typeof setTimeout>);
	},
};
