import type { WireMessage } from "./codec.ts";
import type { TransportCallbacks, TransportDialer } from "./transport.ts";

/** The server end of one in-memory transport connection. */
export class InMemoryServerEnd {
	private readonly callbacks: TransportCallbacks;
	private readonly inbox: WireMessage[] = [];
	private readonly waiters: Array<(message: WireMessage | undefined) => void> =
		[];
	private closed = false;

	constructor(callbacks: TransportCallbacks) {
		this.callbacks = callbacks;
	}

	/** Sends a raw wire message (text JSON or binary stream bytes) to the client. */
	send(message: WireMessage): void {
		if (this.closed) {
			return;
		}
		this.callbacks.onMessage(message);
	}

	/** Sends a JSON value as a text control frame to the client. */
	sendJson(frame: unknown): void {
		this.send(JSON.stringify(frame));
	}

	/** Pops the next wire message sent by the client, or `undefined` if none is queued. */
	receive(): WireMessage | undefined {
		return this.inbox.shift();
	}

	/**
	 * Waits for the next wire message sent by the client, or resolves to `undefined`
	 * once the connection closes with no remaining messages.
	 */
	nextMessage(): Promise<WireMessage | undefined> {
		const queued = this.inbox.shift();
		if (queued !== undefined) {
			return Promise.resolve(queued);
		}
		if (this.closed) {
			return Promise.resolve(undefined);
		}
		return new Promise((resolve) => {
			this.waiters.push(resolve);
		});
	}

	/** Whether either end has closed this connection. */
	isClosed(): boolean {
		return this.closed;
	}

	/** Closes this connection from the server side. */
	close(): void {
		if (this.closed) {
			return;
		}
		this.closed = true;
		this.flushWaiters();
		this.callbacks.onClose();
	}

	/** @internal Delivers a message from the client end. */
	deliverFromClient(message: WireMessage): void {
		if (this.closed) {
			return;
		}
		const waiter = this.waiters.shift();
		if (waiter !== undefined) {
			waiter(message);
		} else {
			this.inbox.push(message);
		}
	}

	/** @internal Closes this connection from the client side. */
	closeFromClient(): void {
		if (this.closed) {
			return;
		}
		this.closed = true;
		this.flushWaiters();
	}

	private flushWaiters(): void {
		while (this.waiters.length > 0) {
			const waiter = this.waiters.shift();
			waiter?.(undefined);
		}
	}
}

export interface InMemoryTransport {
	/** Dialer passed to `Client.connect({ dial })`. */
	readonly dial: TransportDialer;
	/** Pops the next accepted server-end connection, or `undefined` if none is waiting. */
	accept(): InMemoryServerEnd | undefined;
	/** Resolves with the next accepted server-end connection. */
	nextConnection(): Promise<InMemoryServerEnd>;
}

/** Creates an in-memory transport pair for tests and the protocol fixture runner. */
export function createInMemoryTransport(): InMemoryTransport {
	const accepted: InMemoryServerEnd[] = [];
	const waiters: Array<(server: InMemoryServerEnd) => void> = [];

	const dial: TransportDialer = (callbacks) => {
		const server = new InMemoryServerEnd(callbacks);
		const waiter = waiters.shift();
		if (waiter !== undefined) {
			waiter(server);
		} else {
			accepted.push(server);
		}
		callbacks.onOpen();
		return {
			send(message) {
				if (server.isClosed()) {
					throw new Error("transport is closed");
				}
				server.deliverFromClient(message);
			},
			close() {
				server.closeFromClient();
			},
		};
	};

	return {
		dial,
		accept() {
			return accepted.shift();
		},
		nextConnection() {
			const existing = accepted.shift();
			if (existing !== undefined) {
				return Promise.resolve(existing);
			}
			return new Promise((resolve) => {
				waiters.push(resolve);
			});
		},
	};
}
