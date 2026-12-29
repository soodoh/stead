import { describe, expect, test } from "bun:test";
import {
	attachBrowserReconnectListeners,
	type BrowserWebSocketOptions,
	createBrowserWebSocketTransport,
	type OnlineSource,
	type VisibilitySource,
	type WebSocketLike,
} from "../src/browser.ts";
import {
	Client,
	decodeFrame,
	encodeFrame,
	localClientConfig,
	PROTOCOL_MAJOR,
	type RequestBody,
	type WireMessage,
} from "../src/index.ts";
import { ManualClock } from "./manual-clock.ts";

const BUILD = {
	version: "0.1.0",
	git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be",
};

const ENV_ID = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const THREAD_ID = "01KCRT0000THREAD0000000001";
const TERMINAL_ID = "01KCRT0000TERM000000000001";
const EPOCH = "01KCRT0000EP0CH00000000001";
const NONCE = "00".repeat(32);
const UUID_V7_PATTERN =
	/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

class FakeDocument implements VisibilitySource {
	visibilityState = "visible";
	private readonly listeners = new Set<() => void>();

	addEventListener(_type: "visibilitychange", listener: () => void): void {
		this.listeners.add(listener);
	}

	removeEventListener(_type: "visibilitychange", listener: () => void): void {
		this.listeners.delete(listener);
	}

	setVisibility(state: "visible" | "hidden"): void {
		this.visibilityState = state;
		for (const listener of [...this.listeners]) {
			listener();
		}
	}

	listenerCount(): number {
		return this.listeners.size;
	}
}

class FakeWindow implements OnlineSource {
	private readonly listeners = new Set<() => void>();

	addEventListener(_type: "online", listener: () => void): void {
		this.listeners.add(listener);
	}

	removeEventListener(_type: "online", listener: () => void): void {
		this.listeners.delete(listener);
	}

	emitOnline(): void {
		for (const listener of [...this.listeners]) {
			listener();
		}
	}

	listenerCount(): number {
		return this.listeners.size;
	}
}

function shakeHands(socket: FakeWebSocket): void {
	socket.open();
	socket.receiveText(
		JSON.stringify({
			type: "server_hello",
			protocol_major: PROTOCOL_MAJOR,
			build: BUILD,
			environment_id: ENV_ID,
			capabilities: [],
			nonce: NONCE,
		}),
	);
	socket.receiveText(JSON.stringify({ type: "welcome" }));
}

class FakeWebSocket implements WebSocketLike {
	readonly url: string;
	binaryType: "blob" | "arraybuffer" = "blob";
	bufferedAmount = 0;
	readyState: "connecting" | "open" | "closed" = "connecting";
	readonly sent: Array<string | Uint8Array> = [];
	closeCalls = 0;

	private readonly openListeners = new Set<() => void>();
	private readonly closeListeners = new Set<() => void>();
	private readonly messageListeners = new Set<
		(event: { readonly data: unknown }) => void
	>();

	constructor(url: string) {
		this.url = url;
	}

	addEventListener(type: "open" | "close", listener: () => void): void;
	addEventListener(
		type: "message",
		listener: (event: { readonly data: unknown }) => void,
	): void;
	addEventListener(
		type: "open" | "close" | "message",
		listener: (() => void) | ((event: { readonly data: unknown }) => void),
	): void {
		if (type === "open") {
			this.openListeners.add(listener as () => void);
		} else if (type === "close") {
			this.closeListeners.add(listener as () => void);
		} else {
			this.messageListeners.add(
				listener as (event: { readonly data: unknown }) => void,
			);
		}
	}

	removeEventListener(type: "open" | "close", listener: () => void): void;
	removeEventListener(
		type: "message",
		listener: (event: { readonly data: unknown }) => void,
	): void;
	removeEventListener(
		type: "open" | "close" | "message",
		listener: (() => void) | ((event: { readonly data: unknown }) => void),
	): void {
		if (type === "open") {
			this.openListeners.delete(listener as () => void);
		} else if (type === "close") {
			this.closeListeners.delete(listener as () => void);
		} else {
			this.messageListeners.delete(
				listener as (event: { readonly data: unknown }) => void,
			);
		}
	}

	send(data: string | Uint8Array): void {
		if (data instanceof Uint8Array) {
			this.sent.push(new Uint8Array(data));
		} else {
			this.sent.push(data);
		}
	}

	close(): void {
		this.closeCalls++;
		this.readyState = "closed";
	}

	open(): void {
		this.readyState = "open";
		for (const listener of [...this.openListeners]) {
			listener();
		}
	}

	receiveText(text: string): void {
		for (const listener of [...this.messageListeners]) {
			listener({ data: text });
		}
	}

	receiveBinary(bytes: ArrayBuffer): void {
		for (const listener of [...this.messageListeners]) {
			listener({ data: bytes });
		}
	}

	closeFromServer(): void {
		this.readyState = "closed";
		for (const listener of [...this.closeListeners]) {
			listener();
		}
	}

	listenerCount(): number {
		return (
			this.openListeners.size +
			this.closeListeners.size +
			this.messageListeners.size
		);
	}
}

function makeFakeSockets(): {
	sockets: FakeWebSocket[];
	options: BrowserWebSocketOptions;
} {
	const sockets: FakeWebSocket[] = [];
	return {
		sockets,
		options: {
			createWebSocket: (url) => {
				const socket = new FakeWebSocket(url);
				sockets.push(socket);
				return socket;
			},
		},
	};
}

function toArrayBuffer(bytes: Uint8Array): ArrayBuffer {
	const copy = new ArrayBuffer(bytes.byteLength);
	new Uint8Array(copy).set(bytes);
	return copy;
}

describe("createBrowserWebSocketTransport", () => {
	test("sends control frames as text and stream frames as binary, and decodes both directions", async () => {
		const { sockets, options } = makeFakeSockets();
		const dial = createBrowserWebSocketTransport(
			"wss://steady.example/ws",
			options,
		);
		const client = Client.connect({
			config: localClientConfig(BUILD, "web"),
			dial,
		});

		const socket = sockets[0];
		if (socket === undefined) {
			throw new Error("expected a WebSocket to be created");
		}
		expect(socket.url).toBe("wss://steady.example/ws");
		expect(socket.binaryType).toBe("arraybuffer");

		socket.open();
		socket.receiveText(
			JSON.stringify({
				type: "server_hello",
				protocol_major: PROTOCOL_MAJOR,
				build: BUILD,
				environment_id: ENV_ID,
				capabilities: [],
				nonce: NONCE,
			}),
		);
		expect(typeof socket.sent[0]).toBe("string");
		expect(JSON.parse(socket.sent[0] as string)).toEqual({
			type: "hello",
			protocol_major: PROTOCOL_MAJOR,
			build: BUILD,
			capabilities: [],
			client_kind: "web",
			auth: { type: "local" },
		});

		socket.receiveText(JSON.stringify({ type: "welcome" }));
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		// Attach a terminal and exchange binary stream frames in both directions.
		const view = client.attachTerminal(TERMINAL_ID, { columns: 80, rows: 24 });
		const subscribeFrame = socket.sent[1];
		expect(typeof subscribeFrame).toBe("string");
		socket.receiveText(
			JSON.stringify({
				type: "response",
				id: 1,
				result: {
					type: "terminal_attached",
					size: { columns: 80, rows: 24 },
					snapshot_len: 3,
				},
			}),
		);

		const snapshotWire = encodeFrame({
			kind: "stream",
			streamId: view,
			bytes: new Uint8Array([10, 20, 30]),
		}) as Uint8Array;
		socket.receiveBinary(toArrayBuffer(snapshotWire));
		expect((await client.events.next()).value).toEqual({
			type: "terminal_attached",
			subscription_id: view,
			size: { columns: 80, rows: 24 },
			snapshot: new Uint8Array([10, 20, 30]),
		});

		const outputWire = encodeFrame({
			kind: "stream",
			streamId: view,
			bytes: new Uint8Array([65, 66]),
		}) as Uint8Array;
		socket.receiveBinary(toArrayBuffer(outputWire));
		expect((await client.events.next()).value).toEqual({
			type: "terminal_output",
			subscription_id: view,
			bytes: new Uint8Array([65, 66]),
		});

		client.terminalInput(view, new Uint8Array([13, 10]));
		const sentInput = socket.sent[2];
		expect(sentInput).toBeInstanceOf(Uint8Array);
		expect(decodeFrame(sentInput as Uint8Array)).toEqual({
			kind: "stream",
			streamId: view,
			bytes: new Uint8Array([13, 10]),
		});

		client.close();
		expect(socket.closeCalls).toBe(1);
		expect(socket.listenerCount()).toBe(0);
	});

	test("exposes bufferedAmount as a live getter", () => {
		const { sockets, options } = makeFakeSockets();
		const dial = createBrowserWebSocketTransport(
			"wss://steady.example/ws",
			options,
		);
		const connection = dial({
			onOpen() {},
			onMessage() {},
			onClose() {},
		});
		const socket = sockets[0];
		if (socket === undefined) {
			throw new Error("expected a WebSocket to be created");
		}
		expect(connection.bufferedAmount).toBe(0);
		socket.bufferedAmount = 4096;
		expect(connection.bufferedAmount).toBe(4096);
		socket.bufferedAmount = 1024;
		expect(connection.bufferedAmount).toBe(1024);
		connection.close();
	});

	test("closes a connecting socket cleanly and detaches listeners", () => {
		const { sockets, options } = makeFakeSockets();
		const dial = createBrowserWebSocketTransport(
			"wss://steady.example/ws",
			options,
		);
		const events: string[] = [];
		const messages: WireMessage[] = [];
		const connection = dial({
			onOpen: () => events.push("open"),
			onMessage: (message) => messages.push(message),
			onClose: () => events.push("close"),
		});
		const socket = sockets[0];
		if (socket === undefined) {
			throw new Error("expected a WebSocket to be created");
		}
		expect(socket.readyState).toBe("connecting");
		connection.close();
		connection.close();
		expect(socket.closeCalls).toBe(1);
		expect(socket.listenerCount()).toBe(0);

		// Late events after close are ignored.
		socket.open();
		socket.receiveText("{}");
		socket.closeFromServer();
		expect(events).toEqual([]);
		expect(messages).toEqual([]);
	});

	test("reports server close once and detaches listeners", () => {
		const { sockets, options } = makeFakeSockets();
		const dial = createBrowserWebSocketTransport(
			"wss://steady.example/ws",
			options,
		);
		let closes = 0;
		dial({
			onOpen() {},
			onMessage() {},
			onClose: () => {
				closes++;
			},
		});
		const socket = sockets[0];
		if (socket === undefined) {
			throw new Error("expected a WebSocket to be created");
		}
		socket.open();
		socket.closeFromServer();
		socket.closeFromServer();
		expect(closes).toBe(1);
		expect(socket.listenerCount()).toBe(0);
	});

	test("throws when no WebSocket constructor is available", () => {
		const original = globalThis.WebSocket;
		try {
			(globalThis as { WebSocket?: unknown }).WebSocket = undefined;
			expect(() =>
				createBrowserWebSocketTransport("wss://steady.example/ws"),
			).toThrow("WebSocket is not available");
		} finally {
			globalThis.WebSocket = original;
		}
	});
});

describe("attachBrowserReconnectListeners", () => {
	test("reconnects on visibilitychange to visible and online, ignores hidden and connected, and resumes cleanly", async () => {
		const clock = new ManualClock(1_000);
		const { sockets, options } = makeFakeSockets();
		const fakeDocument = new FakeDocument();
		const fakeWindow = new FakeWindow();

		const client = Client.connect({
			config: localClientConfig(BUILD, "web"),
			dial: createBrowserWebSocketTransport("wss://steady.example/ws", options),
			clock,
			backoff: { initialMs: 5_000, maxMs: 5_000, jitter: 0 },
		});
		const detach = attachBrowserReconnectListeners(client, {
			document: fakeDocument,
			window: fakeWindow,
		});

		const first = sockets[0];
		if (first === undefined) {
			throw new Error("expected first socket");
		}
		shakeHands(first);
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});

		// Connected: visibilitychange to visible and online do nothing.
		fakeDocument.setVisibility("hidden");
		fakeDocument.setVisibility("visible");
		fakeWindow.emitOnline();
		expect(sockets).toHaveLength(1);
		expect(first.closeCalls).toBe(0);

		// Subscribe and send an unanswered mutating request.
		const subId = client.subscribeThreadLog(THREAD_ID);
		first.receiveText(
			JSON.stringify({
				type: "thread_log_snapshot_chunk",
				subscription_id: subId,
				items: [
					{
						id: "m1",
						session_index: 0,
						origin: "live",
						type: "assistant_message",
						text: "Hel",
					},
				],
			}),
		);
		first.receiveText(
			JSON.stringify({
				type: "thread_log_snapshot_end",
				subscription_id: subId,
				cursor: { epoch: EPOCH, seq: 2 },
			}),
		);
		expect((await client.events.next()).value?.type).toBe(
			"thread_log_snapshot",
		);

		client.request({
			type: "test_increment",
		} as unknown as RequestBody);
		const firstReq = JSON.parse(first.sent.at(-1) as string) as {
			type: string;
			id: number;
			client_request_id: string;
			body: { type: string };
		};
		expect(firstReq.client_request_id).toMatch(UUID_V7_PATTERN);

		// Disconnect: visibilitychange to hidden does not reconnect.
		first.closeFromServer();
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});
		fakeDocument.setVisibility("hidden");
		expect(sockets).toHaveLength(1);

		// visibilitychange to visible reconnects immediately and resumes without duplicates.
		fakeDocument.setVisibility("visible");
		expect(sockets).toHaveLength(2);
		const second = sockets[1];
		if (second === undefined) {
			throw new Error("expected second socket");
		}
		shakeHands(second);
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});
		expect(JSON.parse(second.sent[1] as string)).toEqual({
			type: "request",
			id: 1,
			body: {
				type: "subscribe",
				subscription_id: subId,
				stream: {
					type: "thread_log",
					thread_id: THREAD_ID,
					cursor: { epoch: EPOCH, seq: 2 },
				},
			},
		});
		expect(JSON.parse(second.sent[2] as string)).toEqual({
			...firstReq,
			id: 2,
		});
		second.receiveText(
			JSON.stringify({
				type: "thread_log_entry",
				subscription_id: subId,
				cursor: { epoch: EPOCH, seq: 2 },
				entry: {
					seq: 2,
					timestamp: "2026-12-18T09:30:00.000Z",
					body: {
						type: "patch",
						item_id: "m1",
						patch: { type: "append_text", text: "DUP" },
					},
				},
			}),
		);
		second.receiveText(
			JSON.stringify({
				type: "thread_log_entry",
				subscription_id: subId,
				cursor: { epoch: EPOCH, seq: 3 },
				entry: {
					seq: 3,
					timestamp: "2026-12-18T09:30:01.000Z",
					body: {
						type: "patch",
						item_id: "m1",
						patch: { type: "append_text", text: "lo" },
					},
				},
			}),
		);
		expect((await client.events.next()).value).toEqual({
			type: "thread_log_entry",
			subscription_id: subId,
			cursor: { epoch: EPOCH, seq: 3 },
		});
		expect(client.threadLog(subId)?.items).toMatchObject([{ text: "Hello" }]);

		// Disconnect again: online reconnects immediately and re-sends the unanswered request.
		second.closeFromServer();
		expect((await client.events.next()).value).toEqual({
			type: "disconnected",
		});
		fakeWindow.emitOnline();
		expect(sockets).toHaveLength(3);
		const third = sockets[2];
		if (third === undefined) {
			throw new Error("expected third socket");
		}
		shakeHands(third);
		expect((await client.events.next()).value).toEqual({
			type: "connected",
			environment_id: ENV_ID,
		});
		expect(JSON.parse(third.sent[1] as string)).toEqual({
			type: "request",
			id: 1,
			body: {
				type: "subscribe",
				subscription_id: subId,
				stream: {
					type: "thread_log",
					thread_id: THREAD_ID,
					cursor: { epoch: EPOCH, seq: 3 },
				},
			},
		});
		expect(JSON.parse(third.sent[2] as string)).toEqual({
			...firstReq,
			id: 2,
		});

		// Cleanup removes both listeners so future events do not trigger reconnects.
		detach();
		expect(fakeDocument.listenerCount()).toBe(0);
		expect(fakeWindow.listenerCount()).toBe(0);
		third.closeFromServer();
		fakeDocument.setVisibility("visible");
		fakeWindow.emitOnline();
		expect(sockets).toHaveLength(3);

		client.close();
	});

	test("no-ops safely when document and window are unavailable", () => {
		let calls = 0;
		const detach = attachBrowserReconnectListeners({
			reconnectNow: () => {
				calls++;
			},
		});
		detach();
		expect(calls).toBe(0);
	});
});
