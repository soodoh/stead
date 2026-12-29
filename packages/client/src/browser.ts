import type { Client } from "./client.ts";
import type { WireMessage } from "./codec.ts";
import type { TransportConnection, TransportDialer } from "./transport.ts";

/** Subset of the browser `WebSocket` API used by the transport. */
export interface WebSocketLike {
	binaryType: "blob" | "arraybuffer";
	readonly bufferedAmount: number;
	send(data: string | Uint8Array<ArrayBuffer>): void;
	close(): void;
	addEventListener(type: "open" | "close", listener: () => void): void;
	addEventListener(
		type: "message",
		listener: (event: { readonly data: unknown }) => void,
	): void;
	removeEventListener(type: "open" | "close", listener: () => void): void;
	removeEventListener(
		type: "message",
		listener: (event: { readonly data: unknown }) => void,
	): void;
}

/** Options for `createBrowserWebSocketTransport`. */
export interface BrowserWebSocketOptions {
	/** Factory returning a `WebSocket` for `url`; defaults to `globalThis.WebSocket`. */
	createWebSocket?: (url: string) => WebSocketLike;
}

/** Subset of the browser `document` API used for foreground reconnects. */
export interface VisibilitySource {
	readonly visibilityState: string;
	addEventListener(type: "visibilitychange", listener: () => void): void;
	removeEventListener(type: "visibilitychange", listener: () => void): void;
}

/** Subset of the browser `window` API used for online reconnects. */
export interface OnlineSource {
	addEventListener(type: "online", listener: () => void): void;
	removeEventListener(type: "online", listener: () => void): void;
}

/** Options for `attachBrowserReconnectListeners`. */
export interface BrowserReconnectOptions {
	/** Source of `visibilitychange` events; defaults to `globalThis.document`. */
	document?: VisibilitySource;
	/** Source of `online` events; defaults to `globalThis.window`. */
	window?: OnlineSource;
}

interface BrowserGlobals {
	readonly WebSocket?: new (url: string) => WebSocketLike;
	readonly document?: VisibilitySource;
	readonly window?: OnlineSource;
}

/**
 * Returns a `TransportDialer` backed by a browser `WebSocket`.
 *
 * Control frames travel as text messages and stream frames as binary messages
 * (`binaryType = "arraybuffer"`). Keepalive lives in `Client`, so this transport
 * exposes `socket.bufferedAmount` as a live getter and manages no timers of its own.
 */
export function createBrowserWebSocketTransport(
	url: string,
	options?: BrowserWebSocketOptions,
): TransportDialer {
	let createWebSocket = options?.createWebSocket;
	if (createWebSocket === undefined) {
		const WebSocketCtor = (globalThis as BrowserGlobals).WebSocket;
		if (typeof WebSocketCtor !== "function") {
			throw new Error("WebSocket is not available in this environment");
		}
		createWebSocket = (targetUrl) => new WebSocketCtor(targetUrl);
	}

	return (callbacks): TransportConnection => {
		const socket = createWebSocket(url);
		socket.binaryType = "arraybuffer";
		let closed = false;

		const handleOpen = () => {
			if (closed) {
				return;
			}
			callbacks.onOpen();
		};
		const handleMessage = (event: { readonly data: unknown }) => {
			if (closed) {
				return;
			}
			const { data } = event;
			if (typeof data === "string") {
				callbacks.onMessage(data);
			} else if (data instanceof ArrayBuffer) {
				callbacks.onMessage(new Uint8Array(data));
			}
		};
		const detach = () => {
			socket.removeEventListener("open", handleOpen);
			socket.removeEventListener("message", handleMessage);
			socket.removeEventListener("close", handleClose);
		};
		const markClosed = (): boolean => {
			if (closed) {
				return false;
			}
			closed = true;
			detach();
			return true;
		};
		const handleClose = () => {
			if (markClosed()) {
				callbacks.onClose();
			}
		};

		socket.addEventListener("open", handleOpen);
		socket.addEventListener("message", handleMessage);
		socket.addEventListener("close", handleClose);

		return {
			send(message: WireMessage) {
				if (typeof message === "string") {
					socket.send(message);
				} else if (message.buffer instanceof ArrayBuffer) {
					socket.send(message as Uint8Array<ArrayBuffer>);
				} else {
					socket.send(new Uint8Array(message));
				}
			},
			close() {
				if (markClosed()) {
					socket.close();
				}
			},
			get bufferedAmount() {
				return socket.bufferedAmount;
			},
		};
	};
}

/**
 * Triggers `client.reconnectNow()` whenever the page becomes visible or the browser
 * reports `online`. Returns a function that removes both listeners.
 */
export function attachBrowserReconnectListeners(
	client: Pick<Client, "reconnectNow">,
	options?: BrowserReconnectOptions,
): () => void {
	const globals = globalThis as BrowserGlobals;
	const doc = options?.document ?? globals.document;
	const win = options?.window ?? globals.window;

	const onVisibilityChange = () => {
		if (doc?.visibilityState === "visible") {
			client.reconnectNow();
		}
	};
	const onOnline = () => {
		client.reconnectNow();
	};

	doc?.addEventListener("visibilitychange", onVisibilityChange);
	win?.addEventListener("online", onOnline);

	return () => {
		doc?.removeEventListener("visibilitychange", onVisibilityChange);
		win?.removeEventListener("online", onOnline);
	};
}
