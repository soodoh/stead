import type { WireMessage } from "./codec.ts";
import type { TransportCallbacks, TransportDialer } from "./transport.ts";

class AsyncQueue<T> {
	private readonly items: T[] = [];
	private readonly waiters: Array<(item: T | undefined) => void> = [];
	private closed = false;

	push(item: T): void {
		if (this.closed) {
			return;
		}
		const waiter = this.waiters.shift();
		if (waiter !== undefined) {
			waiter(item);
		} else {
			this.items.push(item);
		}
	}

	tryShift(): T | undefined {
		return this.items.shift();
	}

	shift(): Promise<T | undefined> {
		const queued = this.items.shift();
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

	close(): void {
		if (this.closed) {
			return;
		}
		this.closed = true;
		while (this.waiters.length > 0) {
			const waiter = this.waiters.shift();
			waiter?.(undefined);
		}
	}
}

/** Steady's end of one in-memory transport connection, for tests and fixture playback. */
export class InMemorySteadyEnd {
	private readonly callbacks: TransportCallbacks;
	private readonly inbox = new AsyncQueue<WireMessage>();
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
		return this.inbox.tryShift();
	}

	/** Waits for the next wire message from the client, or `undefined` once closed. */
	nextMessage(): Promise<WireMessage | undefined> {
		return this.inbox.shift();
	}

	/** Whether either end has closed this connection. */
	isClosed(): boolean {
		return this.closed;
	}

	/** Closes this connection from Steady's side. */
	close(): void {
		if (this.closed) {
			return;
		}
		this.closed = true;
		this.inbox.close();
		this.callbacks.onClose();
	}

	deliverFromClient(message: WireMessage): void {
		if (!this.closed) {
			this.inbox.push(message);
		}
	}

	closeFromClient(): void {
		if (this.closed) {
			return;
		}
		this.closed = true;
		this.inbox.close();
	}
}

/** An in-memory transport pair for tests and the client-mode fixture runner. */
export interface InMemoryTransport {
	readonly dial: TransportDialer;
	accept(): InMemorySteadyEnd | undefined;
	nextConnection(): Promise<InMemorySteadyEnd>;
}

/** Creates an in-memory transport pair. */
export function createInMemoryTransport(): InMemoryTransport {
	const accepted = new AsyncQueue<InMemorySteadyEnd>();

	const dial: TransportDialer = (callbacks) => {
		const steady = new InMemorySteadyEnd(callbacks);
		accepted.push(steady);
		callbacks.onOpen();
		return {
			send(message) {
				if (steady.isClosed()) {
					throw new Error("transport is closed");
				}
				steady.deliverFromClient(message);
			},
			close() {
				steady.closeFromClient();
			},
		};
	};

	return {
		dial,
		accept() {
			return accepted.tryShift();
		},
		async nextConnection() {
			const conn = await accepted.shift();
			if (conn === undefined) {
				throw new Error("in-memory transport closed");
			}
			return conn;
		},
	};
}
