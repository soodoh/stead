import { afterEach } from "bun:test";
import {
	type BackoffConfig,
	type Build,
	type Clock,
	type CloseReason,
	type ControlFrame,
	type Cursor,
	createInMemoryTransport,
	type DeviceKeyStore,
	decodeFrame,
	type EntryBody,
	encodeFrame,
	type IndexChange,
	type IndexRecord,
	InMemoryDeviceKeyStore,
	type InMemorySteadyEnd,
	type InMemoryTransport,
	type Item,
	PROTOCOL_MAJOR,
	type RejectReason,
	type Request,
	type RequestError,
	type ResponseBody,
	type TransportDialer,
	type Ulid,
	type WireMessage,
} from "@stead/client";
import type {
	BrowserStorage,
	EnvironmentEntry,
	EnvironmentList,
} from "@stead/client/browser-storage";
import {
	act,
	type BoundFunctions,
	cleanup,
	fireEvent,
	type queries,
	type RenderResult,
	render,
	waitFor,
	within,
} from "@testing-library/react";
import { Window } from "happy-dom";
import { App } from "../src/app.tsx";
import {
	EnvironmentConnections,
	type StorageLike,
} from "../src/connections.ts";
import { createBrowserRouter, type Router } from "../src/router.ts";

/** Default build identity shared by the app and fake Steady instances in tests. */
export const TEST_BUILD: Build = {
	version: "0.1.0",
	git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
};

/** Default Serving Environment origin in component tests. */
export const TEST_ORIGIN = "https://stead.test";

const TEST_NONCE =
	"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const TEST_EPOCH = "01KCRT0000EP0CH00000000001";

const DOM_GLOBAL_KEYS = [
	"window",
	"document",
	"navigator",
	"location",
	"history",
	"HTMLElement",
	"SVGElement",
	"Element",
	"Node",
	"Text",
	"Comment",
	"DocumentFragment",
	"Event",
	"CustomEvent",
	"MouseEvent",
	"KeyboardEvent",
	"PointerEvent",
	"FocusEvent",
	"PopStateEvent",
	"MutationObserver",
	"getComputedStyle",
	"requestAnimationFrame",
	"cancelAnimationFrame",
	"HTMLAnchorElement",
	"HTMLButtonElement",
	"HTMLFormElement",
	"HTMLInputElement",
	"HTMLLabelElement",
	"HTMLSelectElement",
	"HTMLTextAreaElement",
	"IS_REACT_ACT_ENVIRONMENT",
] as const;

type GlobalRecord = Record<string, unknown>;

interface InstalledDom {
	readonly window: Window;
	restore(): void;
}

function installDom(url: string): InstalledDom {
	const saved = new Map<string, PropertyDescriptor | undefined>();
	const target = globalThis as unknown as GlobalRecord;
	for (const key of DOM_GLOBAL_KEYS) {
		saved.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
	}

	const win = new Window({ url });
	const assign = (key: string, value: unknown) => {
		Object.defineProperty(globalThis, key, {
			value,
			configurable: true,
			writable: true,
		});
	};

	const winRecord = win as unknown as GlobalRecord;
	for (const key of DOM_GLOBAL_KEYS) {
		if (key === "window") {
			assign(key, win);
		} else if (key === "IS_REACT_ACT_ENVIRONMENT") {
			assign(key, true);
		} else if (key in winRecord) {
			assign(key, winRecord[key]);
		}
	}

	let restored = false;
	return {
		window: win,
		restore() {
			if (restored) {
				return;
			}
			restored = true;
			void win.happyDOM.close();
			for (const [key, descriptor] of saved) {
				if (descriptor === undefined) {
					delete target[key];
				} else {
					Object.defineProperty(globalThis, key, descriptor);
				}
			}
		},
	};
}

/** Deterministic monotonic clock for tests exercising keepalive or reconnect timers. */
export class TestClock implements Clock {
	private currentMs: number;
	private nextId = 1;
	private readonly timers = new Map<
		number,
		{ atMs: number; callback: () => void }
	>();

	constructor(startMs = 0) {
		this.currentMs = startMs;
	}

	now(): number {
		return this.currentMs;
	}

	setTimeout(callback: () => void, delayMs: number): () => void {
		const id = this.nextId++;
		this.timers.set(id, {
			atMs: this.currentMs + Math.max(0, delayMs),
			callback,
		});
		return () => {
			this.timers.delete(id);
		};
	}

	/** Advances time by `deltaMs`, firing every due timer in chronological order inside `act`. */
	async advanceBy(deltaMs: number): Promise<void> {
		const targetMs = this.currentMs + deltaMs;
		await act(async () => {
			while (true) {
				let dueId: number | undefined;
				let dueAt = Number.POSITIVE_INFINITY;
				for (const [id, timer] of this.timers) {
					if (timer.atMs <= targetMs && timer.atMs < dueAt) {
						dueAt = timer.atMs;
						dueId = id;
					}
				}
				if (dueId === undefined) {
					break;
				}
				const timer = this.timers.get(dueId);
				this.timers.delete(dueId);
				this.currentMs = dueAt;
				timer?.callback();
				await Promise.resolve();
			}
			this.currentMs = targetMs;
			await Promise.resolve();
		});
	}
}

/** In-memory `EnvironmentList` for component tests. */
export class InMemoryEnvironmentList implements EnvironmentList {
	private readonly entries = new Map<Ulid, EnvironmentEntry>();

	constructor(initial: readonly EnvironmentEntry[] = []) {
		for (const entry of initial) {
			this.entries.set(entry.environmentId, entry);
		}
	}

	async list(): Promise<EnvironmentEntry[]> {
		return [...this.entries.values()].sort((a, b) =>
			a.environmentId.localeCompare(b.environmentId),
		);
	}

	async put(entry: EnvironmentEntry): Promise<void> {
		this.entries.set(entry.environmentId, entry);
	}
}

/** In-memory `sessionStorage` adapter for testing reload guards across simulated reloads. */
export class InMemorySessionStorage implements StorageLike {
	private readonly values = new Map<string, string>();

	getItem(key: string): string | null {
		return this.values.get(key) ?? null;
	}

	setItem(key: string, value: string): void {
		this.values.set(key, value);
	}

	removeItem(key: string): void {
		this.values.delete(key);
	}
}

/** One scripted connection on a `FakeSteady` instance, speaking generated protocol frames. */
export class FakeSteadyConnection {
	private readonly end: InMemorySteadyEnd;
	private readonly received: ControlFrame[] = [];

	constructor(end: InMemorySteadyEnd) {
		this.end = end;
	}

	/** Every control frame received from the client on this connection so far. */
	get receivedFrames(): readonly ControlFrame[] {
		return this.received;
	}

	/** Sends a generated protocol `ControlFrame` to the client. */
	send(frame: ControlFrame): void {
		act(() => {
			this.end.send(encodeFrame({ kind: "control", frame }));
		});
	}

	/** Sends a raw wire message (for testing malformed frames). */
	sendRaw(message: WireMessage): void {
		act(() => {
			this.end.send(message);
		});
	}

	/** Awaits and decodes the next control frame sent by the client. */
	async nextControlFrame(): Promise<ControlFrame> {
		const raw = await this.end.nextMessage();
		if (raw === undefined) {
			throw new Error("connection closed before next control frame arrived");
		}
		const decoded = decodeFrame(raw);
		if (decoded.kind !== "control") {
			throw new Error(
				"expected a control frame, received a binary stream frame",
			);
		}
		this.received.push(decoded.frame);
		return decoded.frame;
	}

	/** Awaits the next `request` control frame from the client. */
	async nextRequest(): Promise<Request> {
		const frame = await this.nextControlFrame();
		if (frame.type !== "request") {
			throw new Error(`expected a request frame, received "${frame.type}"`);
		}
		const { type: _, ...request } = frame;
		return request;
	}

	/** Answers a client request with a `ResponseBody`. */
	respond(id: number, result: ResponseBody): void {
		this.send({ type: "response", id, result });
	}

	/** Answers a client request with a `RequestError`. */
	respondError(id: number, error: RequestError): void {
		this.send({ type: "response", id, error });
	}

	/** Sends an Environment index snapshot (one chunk when non-empty, then snapshot end). */
	sendIndexSnapshot(
		subscriptionId: number,
		records: readonly IndexRecord[],
		cursor: Cursor = { epoch: TEST_EPOCH, seq: records.length },
	): void {
		if (records.length > 0) {
			this.send({
				type: "environment_index_snapshot_chunk",
				subscription_id: subscriptionId,
				records: [...records],
			});
		}
		this.send({
			type: "environment_index_snapshot_end",
			subscription_id: subscriptionId,
			cursor,
		});
	}

	/** Sends one live Environment index change. */
	sendIndexChange(
		subscriptionId: number,
		change: IndexChange,
		cursor: Cursor,
	): void {
		this.send({
			type: "environment_index_change",
			subscription_id: subscriptionId,
			cursor,
			change,
		});
	}

	/** Sends a Thread log snapshot of `items`, folded up to the entry `seq`. */
	async sendThreadSnapshot(
		subscriptionId: number,
		items: readonly Item[],
		seq: number = items.length,
	): Promise<void> {
		// Async, so that what the app does with the client's events is rendered too.
		await act(async () => {
			if (items.length > 0) {
				this.send({
					type: "thread_log_snapshot_chunk",
					subscription_id: subscriptionId,
					items: [...items],
				});
			}
			this.send({
				type: "thread_log_snapshot_end",
				subscription_id: subscriptionId,
				cursor: { epoch: TEST_EPOCH, seq },
			});
		});
	}

	/** Sends one live Thread log entry at `seq`. */
	async sendThreadEntry(
		subscriptionId: number,
		seq: number,
		body: EntryBody,
	): Promise<void> {
		await act(async () => {
			this.send({
				type: "thread_log_entry",
				subscription_id: subscriptionId,
				cursor: { epoch: TEST_EPOCH, seq },
				entry: { seq, timestamp: "2027-01-01T00:00:00Z", body },
			});
		});
	}

	/** Closes the connection from Steady's side, optionally sending a `close` frame first. */
	close(reason?: CloseReason): void {
		act(() => {
			if (reason !== undefined) {
				this.end.send(
					encodeFrame({ kind: "control", frame: { type: "close", reason } }),
				);
			}
			this.end.close();
		});
	}
}

export interface FakeSteadyOptions {
	readonly name: string;
	readonly environmentId: Ulid;
	readonly deviceId?: Ulid;
	readonly routes?: readonly `wss://${string}`[];
	readonly build?: Build;
	/** When true, every dial attempt closes immediately before opening. */
	readonly offline?: boolean;
	/** Optional error message thrown synchronously by the dialer to simulate a dial error. */
	readonly dialError?: string;
}

/**
 * A scripted fake Steady wired to `@stead/client`'s in-memory transport.
 *
 * Tests script Steady's frames using generated protocol types and inspect the exact
 * control and request frames the real client sends.
 */
export class FakeSteady {
	readonly entry: EnvironmentEntry;
	readonly build: Build;
	private readonly transport: InMemoryTransport;
	private offline: boolean;
	private dialError: string | undefined;

	constructor(options: FakeSteadyOptions) {
		this.entry = {
			name: options.name,
			environmentId: options.environmentId,
			deviceId: options.deviceId ?? "01KCRT0000DEVC000000000001",
			routes: options.routes ?? [`wss://${options.name}.example.test`],
		};
		this.build = options.build ?? TEST_BUILD;
		this.transport = createInMemoryTransport();
		this.offline = options.offline ?? false;
		this.dialError = options.dialError;
	}

	/** Updates whether subsequent dial attempts throw synchronously with `error`. */
	setDialError(error: string | undefined): void {
		this.dialError = error;
	}

	/** Updates whether subsequent dial attempts close immediately before opening. */
	setOffline(offline: boolean): void {
		this.offline = offline;
	}

	/** `TransportDialer` passed into `EnvironmentConnections` for this Environment. */
	readonly dial: TransportDialer = (callbacks) => {
		if (this.dialError !== undefined) {
			throw new Error(this.dialError);
		}
		if (this.offline) {
			queueMicrotask(() => {
				act(() => {
					callbacks.onClose();
				});
			});
			return {
				send() {
					throw new Error("transport is closed");
				},
				close() {},
			};
		}
		return this.transport.dial(callbacks);
	};

	/** Awaits the next client connection on the in-memory transport. */
	async acceptConnection(): Promise<FakeSteadyConnection> {
		return new FakeSteadyConnection(await this.transport.nextConnection());
	}

	/** Runs `server_hello` -> client `hello`, then calls `finish` inside `act`. */
	private async acceptHandshake(
		finish: (conn: FakeSteadyConnection) => void,
		options?: {
			environmentId?: Ulid;
			build?: Build;
			nonce?: string;
		},
	): Promise<FakeSteadyConnection> {
		const conn = await this.acceptConnection();
		await act(async () => {
			conn.send({
				type: "server_hello",
				protocol_major: PROTOCOL_MAJOR,
				build: options?.build ?? this.build,
				environment_id: options?.environmentId ?? this.entry.environmentId,
				capabilities: [],
				nonce: options?.nonce ?? TEST_NONCE,
			});
			const hello = await conn.nextControlFrame();
			if (hello.type !== "hello") {
				throw new Error(`expected "hello", received "${hello.type}"`);
			}
			finish(conn);
			await Promise.resolve();
		});
		return conn;
	}

	/** Completes `server_hello` -> `hello` -> `welcome` and returns the open connection. */
	acceptAndWelcome(options?: {
		environmentId?: Ulid;
		build?: Build;
		nonce?: string;
	}): Promise<FakeSteadyConnection> {
		return this.acceptHandshake((conn) => {
			conn.send({ type: "welcome" });
		}, options);
	}

	/** Sends `server_hello`, receives `hello`, replies with `rejected`, and closes. */
	acceptAndReject(
		reason: RejectReason,
		options?: { build?: Build; nonce?: string },
	): Promise<FakeSteadyConnection> {
		return this.acceptHandshake((conn) => {
			conn.send({ type: "rejected", reason });
			conn.close();
		}, options);
	}

	/**
	 * Completes the handshake, accepts the app's `environment_index` subscription,
	 * and delivers the initial snapshot of `records`.
	 */
	async acceptAndSyncIndex(
		records: readonly IndexRecord[] = [],
		cursor?: Cursor,
	): Promise<{
		connection: FakeSteadyConnection;
		subscriptionId: number;
		subscribeRequest: Request;
	}> {
		const connection = await this.acceptAndWelcome();
		const subscribeRequest = await connection.nextRequest();
		if (
			subscribeRequest.body.type !== "subscribe" ||
			subscribeRequest.body.stream.type !== "environment_index"
		) {
			throw new Error(
				`expected environment_index subscribe request, received ${JSON.stringify(subscribeRequest.body)}`,
			);
		}
		const subscriptionId = subscribeRequest.body.subscription_id;
		await act(async () => {
			connection.respond(subscribeRequest.id, { type: "subscribed" });
			connection.sendIndexSnapshot(subscriptionId, records, cursor);
			await Promise.resolve();
		});
		return { connection, subscriptionId, subscribeRequest };
	}
}

export interface RenderAppOptions {
	/** Scripted Environments seeded into the in-memory Environment list. */
	readonly environments?: readonly FakeSteady[];
	/** Initial URL path/query/hash (defaults to `"/"`). */
	readonly url?: string;
	/** Page origin used to identify the Serving Environment (defaults to `TEST_ORIGIN`). */
	readonly origin?: string;
	/** Build identity the app was served with (defaults to `TEST_BUILD`). */
	readonly build?: Build;
	/** Optional storage override (or throwing factory) instead of the default in-memory storage. */
	readonly storage?: BrowserStorage | (() => BrowserStorage);
	/** Device key store; defaults to an `InMemoryDeviceKeyStore` initialized when Environments exist. */
	readonly keyStore?: DeviceKeyStore;
	/** Session storage for the Serving Environment upgrade-reload guard. */
	readonly sessionStorage?: StorageLike;
	readonly attachReconnect?: (client: { reconnectNow(): void }) => () => void;
	readonly backoff?: Partial<BackoffConfig>;
	readonly clock?: Clock;
}

export { act, fireEvent, waitFor, within };

export type ScreenQueries = BoundFunctions<typeof queries>;

export interface RenderedApp {
	readonly store: EnvironmentConnections;
	readonly router: Router;
	readonly sessionStorage: StorageLike;
	readonly renderResult: RenderResult;
	/** Testing Library queries bound to this test's isolated happy-dom `document.body`. */
	readonly screen: ScreenQueries;
	/** How many times the app triggered a page reload. */
	readonly reloadCount: number;
	/** Current browser pathname + search + hash in happy-dom. */
	currentPath(): string;
	unmount(): void;
}

const activeHandles: Array<() => void> = [];

afterEach(() => {
	// Tear down in LIFO order so nested renders restore previous globals cleanly.
	while (activeHandles.length > 0) {
		const teardown = activeHandles.pop();
		teardown?.();
	}
});

/**
 * Renders `<App>` inside happy-dom, wired to the real `@stead/client` over in-memory
 * transports and an in-memory key store. Cleaned up automatically after each test.
 */
export async function renderApp(
	options: RenderAppOptions = {},
): Promise<RenderedApp> {
	const origin = options.origin ?? TEST_ORIGIN;
	const url = new URL(options.url ?? "/", origin).toString();
	const dom = installDom(url);

	let renderResult: RenderResult | undefined;
	let router: Router | undefined;
	let store: EnvironmentConnections | undefined;
	let cleaned = false;

	const teardown = () => {
		if (cleaned) {
			return;
		}
		cleaned = true;
		const idx = activeHandles.indexOf(teardown);
		if (idx !== -1) {
			activeHandles.splice(idx, 1);
		}
		renderResult?.unmount();
		cleanup();
		router?.dispose();
		store?.dispose();
		dom.restore();
	};
	activeHandles.push(teardown);

	try {
		const environments = options.environments ?? [];
		const dialersByEnv = new Map<Ulid, TransportDialer>(
			environments.map((env) => [env.entry.environmentId, env.dial]),
		);

		let keyStore = options.keyStore;
		if (keyStore === undefined) {
			const inMemoryKeys = new InMemoryDeviceKeyStore();
			if (environments.length > 0) {
				await inMemoryKeys.loadOrGenerate();
			}
			keyStore = inMemoryKeys;
		}

		const storage: BrowserStorage | (() => BrowserStorage) =
			options.storage ?? {
				deviceKeys: keyStore,
				environments: new InMemoryEnvironmentList(
					environments.map((env) => env.entry),
				),
			};
		const sessionStorage =
			options.sessionStorage ?? new InMemorySessionStorage();
		let reloadCount = 0;

		store = new EnvironmentConnections({
			build: options.build ?? TEST_BUILD,
			storage,
			pageOrigin: origin,
			sessionStorage,
			reload: () => {
				reloadCount++;
			},
			createDialer: (entry) => {
				const dialer = dialersByEnv.get(entry.environmentId);
				if (dialer === undefined) {
					throw new Error(
						`no fake Steady registered for ${entry.environmentId}`,
					);
				}
				return dialer;
			},
			attachReconnect: options.attachReconnect,
			backoff: options.backoff ?? {
				initialMs: 60_000,
				maxMs: 60_000,
				jitter: 0,
			},
			clock: options.clock,
		});

		router = createBrowserRouter(
			dom.window as unknown as Parameters<typeof createBrowserRouter>[0],
		);
		renderResult = render(<App store={store} router={router} />);
		await act(async () => {
			await store?.start();
		});
		const screen = within(dom.window.document.body as unknown as HTMLElement);

		const boundStore = store;
		const boundRouter = router;
		const boundRenderResult = renderResult;

		return {
			store: boundStore,
			router: boundRouter,
			sessionStorage,
			renderResult: boundRenderResult,
			screen,
			get reloadCount() {
				return reloadCount;
			},
			currentPath() {
				const loc = boundRouter.location();
				return `${loc.pathname}${loc.search}${loc.hash}`;
			},
			unmount: teardown,
		};
	} catch (error) {
		teardown();
		throw error;
	}
}

/** Creates a `needs_you` Environment index record matching Steady's schema. */
export function makeNeedsYouRecord(
	id: string,
	overrides?: {
		kind?: string;
		title?: string;
		summary?: string;
		threadId?: string;
	},
): IndexRecord {
	return {
		kind: "needs_you",
		key: id,
		value: {
			kind: overrides?.kind ?? "approval",
			title: overrides?.title ?? `Approval ${id}`,
			...(overrides?.summary !== undefined
				? { summary: overrides.summary }
				: {}),
			...(overrides?.threadId !== undefined
				? { thread_id: overrides.threadId }
				: {}),
			created_at: "2027-01-01T00:00:00Z",
			state: "open",
		},
	};
}
