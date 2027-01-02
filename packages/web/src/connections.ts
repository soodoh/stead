import {
	type BackoffConfig,
	type Build,
	Client,
	type Clock,
	type CloseReason,
	decodeFrame,
	type EnvironmentIndexCacheSnapshot,
	type ExternalStore,
	type ExternalStoreListener,
	type RejectReason,
	type RequestBody,
	type RequestError,
	type RequestId,
	type ResponseBody,
	type SubscriptionId,
	type ThreadId,
	type TransportDialer,
	type Ulid,
	type Upgrade,
	type UuidV7,
} from "@stead/client";
import {
	attachBrowserReconnectListeners,
	createBrowserWebSocketTransport,
} from "@stead/client/browser";
import {
	type BrowserStorage,
	type EnvironmentEntry,
	findServingEnvironment,
} from "@stead/client/browser-storage";
import { buildsEqual } from "./build.ts";
import {
	ClientThreadLogSubscription,
	type ThreadLogSubscription,
} from "./thread-log-subscription.ts";

/** Minimal `sessionStorage` surface used by the Serving Environment reload guard. */
export interface StorageLike {
	getItem(key: string): string | null;
	setItem(key: string, value: string): void;
	removeItem(key: string): void;
}

/** Live connection state for one paired Environment. */
export type ConnectionState =
	| { readonly kind: "connecting" }
	| { readonly kind: "connected"; readonly environmentId: Ulid }
	| {
			readonly kind: "offline";
			readonly error: string;
			readonly rejectReason?: RejectReason;
			readonly unreachable?: boolean;
	  }
	| {
			readonly kind: "mismatched";
			readonly upgrade: Upgrade;
			readonly serverBuild?: Build;
			readonly reason: "build_mismatch" | "major_mismatch";
	  };

/** Outcome of sending a protocol request through `EnvironmentConnections.request`. */
export type RequestOutcome =
	| { readonly ok: true; readonly result: ResponseBody }
	| { readonly ok: false; readonly error: RequestError };

/** Immutable view of one paired Environment's connection and synced index cache. */
export interface EnvironmentConnectionSnapshot {
	readonly entry: EnvironmentEntry;
	readonly isServing: boolean;
	readonly state: ConnectionState;
	readonly index: EnvironmentIndexCacheSnapshot;
	/** Whether this Environment's initial index sync has settled (snapshot, refusal, or non-connected state). */
	readonly indexSettled: boolean;
	readonly needsYouCount: number;
}

/** Immutable top-level snapshot exposed to React through `useSyncExternalStore`. */
export interface AppStoreSnapshot {
	readonly ready: boolean;
	readonly startupError: string | undefined;
	readonly hasDeviceKey: boolean;
	readonly environments: readonly EnvironmentConnectionSnapshot[];
	readonly servingEnvironmentId: Ulid | undefined;
	readonly pendingNeedsYouCount: number;
	/** Whether `/` has enough information to choose Needs you vs Threads without flashing. */
	readonly initialSyncSettled: boolean;
}

/** Options for `EnvironmentConnections`. */
export interface EnvironmentConnectionsOptions {
	readonly build: Build;
	/** Browser storage instance or lazy opener (deferred into `start()` so errors surface in UI). */
	readonly storage: BrowserStorage | (() => BrowserStorage);
	readonly pageOrigin: string;
	readonly sessionStorage?: StorageLike;
	readonly reload?: () => void;
	readonly createDialer?: (entry: EnvironmentEntry) => TransportDialer;
	readonly attachReconnect?: (
		client: Pick<Client, "reconnectNow">,
	) => () => void;
	readonly backoff?: Partial<BackoffConfig>;
	readonly clock?: Clock;
	readonly random?: () => number;
}

/** Reads `sessionStorage` safely, returning `undefined` when browser storage access is blocked. */
export function readSessionStorage(
	source: { readonly sessionStorage?: StorageLike | null } | undefined,
): StorageLike | undefined {
	if (source === undefined) {
		return undefined;
	}
	try {
		return source.sessionStorage ?? undefined;
	} catch {
		return undefined;
	}
}

const EMPTY_INDEX_SNAPSHOT: EnvironmentIndexCacheSnapshot = {
	cursor: undefined,
	records: new Map(),
};

const NEEDS_YOU_RECORD_KIND = "needs_you";
const RELOAD_GUARD_KEY = "stead.upgrade_reload";

function buildKey(build: Build): string {
	return `${build.version}@${build.git_sha}`;
}

interface PendingRequest {
	resolve(outcome: RequestOutcome): void;
	reject(error: Error): void;
}

interface ManagedEnvironment {
	entry: EnvironmentEntry;
	isServing: boolean;
	state: ConnectionState;
	final: boolean;
	indexSubscriptionFailed: boolean;
	lastCloseError: string | undefined;
	lastCloseRejectReason: RejectReason | undefined;
	client: Client | undefined;
	detachReconnect: (() => void) | undefined;
	detachIndex: (() => void) | undefined;
	pendingRequests: Map<RequestId, PendingRequest>;
	threadLogs: Map<SubscriptionId, ClientThreadLogSubscription>;
	snapshot: EnvironmentConnectionSnapshot;
}

function closeReasonInfo(reason: CloseReason): {
	error: string;
	rejectReason?: RejectReason;
} {
	switch (reason) {
		case "stopped_on_request":
			return { error: "Steady stopped" };
		case "device_revoked":
			return {
				error: "This Device was revoked; pair again to reconnect",
				rejectReason: { type: "device_revoked" },
			};
		default:
			return { error: "Steady closed the connection" };
	}
}

function rejectReasonState(reason: RejectReason): ConnectionState {
	switch (reason.type) {
		case "build_mismatch":
			return {
				kind: "mismatched",
				upgrade: reason.upgrade,
				serverBuild: reason.server_build,
				reason: "build_mismatch",
			};
		case "major_mismatch":
			return {
				kind: "mismatched",
				upgrade: "either",
				reason: "major_mismatch",
			};
		case "device_revoked":
			return {
				kind: "offline",
				error: "This Device was revoked; pair again to reconnect",
				rejectReason: reason,
			};
		case "auth_failed":
			return {
				kind: "offline",
				error: "Authentication failed; pair again to reconnect",
				rejectReason: reason,
			};
		case "pairing_code_invalid":
			return {
				kind: "offline",
				error: "Pairing code is invalid or expired",
				rejectReason: reason,
			};
		case "local_auth_not_allowed":
			return {
				kind: "offline",
				error: "Local authentication is not allowed on this Route",
				rejectReason: reason,
			};
	}
}

/**
 * Normalizes a Route URL for browser WebSockets: a URL without a path defaults to `/ws`,
 * matching `stead-client`'s `DEFAULT_PATH`.
 */
export function normalizeRouteUrl(route: string): string {
	const parsed = new URL(route);
	if (parsed.pathname === "/" && parsed.search === "") {
		parsed.pathname = "/ws";
	}
	return parsed.toString();
}

/** Creates a browser WebSocket dialer cycling through an Environment's ordered Routes. */
export function createBrowserEnvironmentDialer(
	entry: EnvironmentEntry,
): TransportDialer {
	const urls = entry.routes.map(normalizeRouteUrl);
	let nextRoute = 0;
	return (callbacks) => {
		const url = urls[nextRoute % urls.length];
		nextRoute++;
		if (url === undefined) {
			throw new Error("No Routes configured for this Environment");
		}
		return createBrowserWebSocketTransport(url)(callbacks);
	};
}

function countNeedsYou(index: EnvironmentIndexCacheSnapshot): number {
	return index.records.get(NEEDS_YOU_RECORD_KIND)?.size ?? 0;
}

function makeEnvSnapshot(
	entry: EnvironmentEntry,
	isServing: boolean,
	state: ConnectionState,
	client: Client | undefined,
	indexSubscriptionFailed: boolean,
): EnvironmentConnectionSnapshot {
	const index = client?.environmentIndex.getSnapshot() ?? EMPTY_INDEX_SNAPSHOT;
	const indexSettled =
		state.kind === "offline" ||
		state.kind === "mismatched" ||
		(state.kind === "connected" &&
			(index.cursor !== undefined || indexSubscriptionFailed));
	return {
		entry,
		isServing,
		state,
		index,
		indexSettled,
		needsYouCount: countNeedsYou(index),
	};
}

function createManagedEnvironment(
	entry: EnvironmentEntry,
	isServing: boolean,
	state: ConnectionState,
	final: boolean,
): ManagedEnvironment {
	return {
		entry,
		isServing,
		state,
		final,
		indexSubscriptionFailed: false,
		lastCloseError: undefined,
		lastCloseRejectReason: undefined,
		client: undefined,
		detachReconnect: undefined,
		detachIndex: undefined,
		pendingRequests: new Map(),
		threadLogs: new Map(),
		snapshot: makeEnvSnapshot(entry, isServing, state, undefined, false),
	};
}

/** Extracts the `reason` of a `protocol_error` frame the client sends before closing. */
function protocolErrorFromWire(message: unknown): string | undefined {
	if (typeof message !== "string" || !message.includes('"protocol_error"')) {
		return undefined;
	}
	try {
		const frame = decodeFrame(message);
		if (frame.kind === "control" && frame.frame.type === "protocol_error") {
			return frame.frame.reason;
		}
	} catch {
		// Ignore non-control or unparseable outbound frames.
	}
	return undefined;
}

/**
 * Manages one live `@stead/client` connection per paired Environment in storage.
 *
 * Implements `ExternalStore<AppStoreSnapshot>` so React reads connection states and
 * synced Environment indexes through `useSyncExternalStore` without holding protocol logic.
 */
export class EnvironmentConnections implements ExternalStore<AppStoreSnapshot> {
	private readonly options: EnvironmentConnectionsOptions;
	private readonly listeners = new Set<ExternalStoreListener>();
	private readonly managed = new Map<Ulid, ManagedEnvironment>();
	private disposed = false;
	private ready = false;
	private startupError: string | undefined;
	private hasDeviceKey = false;
	private servingEnvironmentId: Ulid | undefined;
	private snapshot: AppStoreSnapshot = {
		ready: false,
		startupError: undefined,
		hasDeviceKey: false,
		environments: [],
		servingEnvironmentId: undefined,
		pendingNeedsYouCount: 0,
		initialSyncSettled: false,
	};

	constructor(options: EnvironmentConnectionsOptions) {
		this.options = options;
	}

	/** Subscribes `listener` to store updates; pre-bound for `useSyncExternalStore`. */
	readonly subscribe = (listener: ExternalStoreListener): (() => void) => {
		this.listeners.add(listener);
		return () => {
			this.listeners.delete(listener);
		};
	};

	/** Returns the current immutable store snapshot; pre-bound for `useSyncExternalStore`. */
	readonly getSnapshot = (): AppStoreSnapshot => {
		return this.snapshot;
	};

	/**
	 * Sends a protocol request to `environmentId` and resolves with Steady's `ResponseBody`
	 * or `RequestError`. Rejects if the Environment has no live client or stops permanently.
	 */
	request(
		environmentId: Ulid,
		body: RequestBody,
		options?: { readonly clientRequestId?: UuidV7 | null },
	): Promise<RequestOutcome> {
		const record = this.managed.get(environmentId);
		if (record?.client === undefined || record.final || this.disposed) {
			return Promise.reject(
				new Error(`Environment ${environmentId} has no active client`),
			);
		}
		const requestId =
			options !== undefined && "clientRequestId" in options
				? record.client.requestWithClientRequestId(
						body,
						options.clientRequestId,
					)
				: record.client.request(body);
		return new Promise<RequestOutcome>((resolve, reject) => {
			record.pendingRequests.set(requestId, { resolve, reject });
		});
	}

	/**
	 * Subscribes to a tail window of one Thread's log, for one open conversation to close when it
	 * goes. Returns `undefined` when the Environment has no client to ask.
	 */
	openThreadLog(
		environmentId: Ulid,
		threadId: ThreadId,
	): ThreadLogSubscription | undefined {
		const record = this.managed.get(environmentId);
		if (record?.client === undefined || this.disposed) {
			return undefined;
		}
		const subscription: ClientThreadLogSubscription =
			new ClientThreadLogSubscription(record.client, threadId, () =>
				record.threadLogs.delete(subscription.subscriptionId),
			);
		record.threadLogs.set(subscription.subscriptionId, subscription);
		return subscription;
	}

	/** Loads paired Environments and the browser Device key, then opens one connection per Environment. */
	async start(): Promise<void> {
		let entries: EnvironmentEntry[];
		let signer: Awaited<ReturnType<BrowserStorage["deviceKeys"]["load"]>>;
		try {
			const storage =
				typeof this.options.storage === "function"
					? this.options.storage()
					: this.options.storage;
			[entries, signer] = await Promise.all([
				storage.environments.list(),
				storage.deviceKeys.load(),
			]);
		} catch (error) {
			if (this.disposed) {
				return;
			}
			this.startupError =
				error instanceof Error && error.message.length > 0
					? error.message
					: "Could not open browser storage";
			this.ready = true;
			this.commit();
			return;
		}
		if (this.disposed) {
			return;
		}
		this.hasDeviceKey = signer !== undefined;
		this.servingEnvironmentId = findServingEnvironment(
			entries,
			this.options.pageOrigin,
		)?.environmentId;

		for (const entry of entries) {
			this.openEnvironment(entry, signer);
		}
		this.ready = true;
		this.commit();
	}

	/** Closes all Environment connections and detaches listeners. */
	dispose(): void {
		if (this.disposed) {
			return;
		}
		this.disposed = true;
		for (const item of this.managed.values()) {
			this.rejectPendingRequests(item, "Environment connections disposed");
			this.detachListeners(item);
			item.client?.close();
		}
		this.managed.clear();
		this.listeners.clear();
	}

	private openEnvironment(
		entry: EnvironmentEntry,
		signer: Awaited<ReturnType<BrowserStorage["deviceKeys"]["load"]>>,
	): void {
		const isServing = entry.environmentId === this.servingEnvironmentId;
		if (signer === undefined) {
			this.managed.set(
				entry.environmentId,
				createManagedEnvironment(
					entry,
					isServing,
					{
						kind: "offline",
						error: "Device key missing; pair again to reconnect",
					},
					true,
				),
			);
			return;
		}
		if (entry.routes.length === 0) {
			this.managed.set(
				entry.environmentId,
				createManagedEnvironment(
					entry,
					isServing,
					{
						kind: "offline",
						error: "No Routes configured for this Environment",
					},
					true,
				),
			);
			return;
		}

		const createDialer =
			this.options.createDialer ?? createBrowserEnvironmentDialer;
		let baseDial: TransportDialer;
		try {
			baseDial = createDialer(entry);
		} catch (error) {
			this.managed.set(
				entry.environmentId,
				createManagedEnvironment(
					entry,
					isServing,
					{
						kind: "offline",
						error:
							error instanceof Error && error.message.length > 0
								? error.message
								: "Invalid Route configuration",
					},
					true,
				),
			);
			return;
		}

		const record = createManagedEnvironment(
			entry,
			isServing,
			{ kind: "connecting" },
			false,
		);

		const noteTransportFailure = (error: string) => {
			if (this.disposed || record.final) {
				return;
			}
			record.state = {
				kind: "offline",
				error: record.lastCloseError ?? error,
				...(record.lastCloseRejectReason !== undefined
					? { rejectReason: record.lastCloseRejectReason }
					: {}),
			};
			if (this.managed.get(entry.environmentId) === record) {
				this.refreshEnvironment(record);
			}
		};

		const observedDial: TransportDialer = (callbacks) => {
			// Clear any close reason from an earlier connection before dialing anew so a
			// pre-welcome `close` frame cannot mask errors from later reconnect attempts.
			record.lastCloseError = undefined;
			record.lastCloseRejectReason = undefined;
			let opened = false;
			let closedByClient = false;
			let lastProtocolError: string | undefined;
			let sendError: string | undefined;
			try {
				const connection = baseDial({
					onOpen: () => {
						opened = true;
						callbacks.onOpen();
					},
					onMessage: (message) => {
						callbacks.onMessage(message);
					},
					onClose: () => {
						callbacks.onClose();
						if (!closedByClient && record.state.kind !== "connected") {
							noteTransportFailure(
								opened
									? "Connection closed during handshake"
									: "Could not connect to Steady",
							);
						}
					},
				});
				return {
					send: (message) => {
						if (record.state.kind !== "connected") {
							const protocolError = protocolErrorFromWire(message);
							if (protocolError !== undefined) {
								lastProtocolError = protocolError;
							}
						}
						try {
							connection.send(message);
						} catch (error) {
							sendError =
								error instanceof Error && error.message.length > 0
									? error.message
									: "Failed to send message";
							throw error;
						}
					},
					close: () => {
						closedByClient = true;
						connection.close();
						// When `Client` drops a silent dial/handshake or a pre-welcome frame
						// error, `ClientSession` emits no `disconnected` event. Deferring by a
						// microtask lets any already-queued `rejected` or `unreachable` event
						// mark `record.final = true` first.
						if (
							!this.disposed &&
							!record.final &&
							record.state.kind !== "connected"
						) {
							const reason =
								lastProtocolError ??
								sendError ??
								(opened ? "Handshake timed out" : "Connection timed out");
							queueMicrotask(() => {
								if (
									!this.disposed &&
									!record.final &&
									record.state.kind !== "connected"
								) {
									noteTransportFailure(reason);
								}
							});
						}
					},
					get bufferedAmount() {
						return connection.bufferedAmount;
					},
				};
			} catch (error) {
				const message =
					error instanceof Error && error.message.length > 0
						? error.message
						: "Could not connect to Steady";
				noteTransportFailure(message);
				throw error;
			}
		};

		const client = Client.connect({
			config: {
				build: this.options.build,
				clientKind: "web",
				auth: {
					type: "device",
					deviceId: entry.deviceId,
					signer,
				},
				pinnedEnvironmentId: entry.environmentId,
			},
			dial: observedDial,
			backoff: this.options.backoff,
			clock: this.options.clock,
			random: this.options.random,
		});
		const indexSubscriptionId = client.subscribeEnvironmentIndex();

		record.client = client;
		record.detachIndex = client.environmentIndex.subscribe(() => {
			this.refreshEnvironment(record);
		});
		const attachReconnect =
			this.options.attachReconnect ??
			(this.options.createDialer === undefined
				? attachBrowserReconnectListeners
				: undefined);
		if (attachReconnect !== undefined) {
			record.detachReconnect = attachReconnect(client);
		}
		record.snapshot = makeEnvSnapshot(
			record.entry,
			record.isServing,
			record.state,
			record.client,
			record.indexSubscriptionFailed,
		);
		this.managed.set(entry.environmentId, record);
		void this.pumpEvents(record, client, indexSubscriptionId);
	}

	private async pumpEvents(
		record: ManagedEnvironment,
		client: Client,
		indexSubscriptionId: number,
	): Promise<void> {
		for await (const event of client.events) {
			if (
				this.disposed ||
				this.managed.get(record.entry.environmentId) !== record
			) {
				return;
			}
			switch (event.type) {
				case "connected":
					record.lastCloseError = undefined;
					record.lastCloseRejectReason = undefined;
					record.state = {
						kind: "connected",
						environmentId: event.environment_id,
					};
					if (record.isServing) {
						this.clearReloadGuard();
					}
					this.refreshEnvironment(record);
					break;
				case "closed": {
					const info = closeReasonInfo(event.reason);
					record.lastCloseError = info.error;
					record.lastCloseRejectReason = info.rejectReason;
					if (!record.final) {
						record.state = {
							kind: "offline",
							error: info.error,
							...(info.rejectReason !== undefined
								? { rejectReason: info.rejectReason }
								: {}),
						};
						this.refreshEnvironment(record);
					}
					break;
				}
				case "disconnected":
					if (!record.final) {
						record.state = {
							kind: "offline",
							error: record.lastCloseError ?? "Connection lost",
							...(record.lastCloseRejectReason !== undefined
								? { rejectReason: record.lastCloseRejectReason }
								: {}),
						};
						record.lastCloseError = undefined;
						record.lastCloseRejectReason = undefined;
						this.refreshEnvironment(record);
					}
					break;
				case "rejected":
					record.final = true;
					record.state = rejectReasonState(event.reason);
					this.detachListeners(record);
					this.rejectPendingRequests(
						record,
						`Environment ${record.entry.environmentId} rejected connection`,
					);
					this.refreshEnvironment(record);
					if (
						record.isServing &&
						event.reason.type === "build_mismatch" &&
						!buildsEqual(event.reason.server_build, this.options.build)
					) {
						this.reloadOnceForUpgrade(event.reason.server_build);
					}
					break;
				case "unreachable":
					record.final = true;
					record.state = {
						kind: "offline",
						error: event.reason,
						unreachable: true,
					};
					this.detachListeners(record);
					this.rejectPendingRequests(record, event.reason);
					this.refreshEnvironment(record);
					break;
				case "subscribe_failed":
					if (event.subscription_id === indexSubscriptionId) {
						record.indexSubscriptionFailed = true;
						this.refreshEnvironment(record);
					}
					record.threadLogs.get(event.subscription_id)?.handleEvent(event);
					break;
				case "thread_log_snapshot":
				case "thread_log_entry":
				case "thread_log_page":
				case "thread_log_page_failed":
					record.threadLogs.get(event.subscription_id)?.handleEvent(event);
					break;
				case "response": {
					const pending = record.pendingRequests.get(event.request_id);
					if (pending !== undefined) {
						record.pendingRequests.delete(event.request_id);
						if ("result" in event) {
							pending.resolve({ ok: true, result: event.result });
						} else {
							pending.resolve({ ok: false, error: event.error });
						}
					}
					break;
				}
			}
		}
	}

	private detachListeners(record: ManagedEnvironment): void {
		record.detachReconnect?.();
		record.detachReconnect = undefined;
		record.detachIndex?.();
		record.detachIndex = undefined;
	}

	private rejectPendingRequests(
		record: ManagedEnvironment,
		message: string,
	): void {
		for (const pending of record.pendingRequests.values()) {
			pending.reject(new Error(message));
		}
		record.pendingRequests.clear();
	}

	private reloadOnceForUpgrade(serverBuild: Build): void {
		const storage = this.options.sessionStorage;
		const reload = this.options.reload;
		if (storage === undefined || reload === undefined) {
			return;
		}
		const token = `${buildKey(this.options.build)}->${buildKey(serverBuild)}`;
		try {
			if (storage.getItem(RELOAD_GUARD_KEY) === token) {
				return;
			}
			storage.setItem(RELOAD_GUARD_KEY, token);
		} catch {
			return;
		}
		reload();
	}

	private clearReloadGuard(): void {
		try {
			this.options.sessionStorage?.removeItem(RELOAD_GUARD_KEY);
		} catch {
			// Ignore restricted storage.
		}
	}

	private refreshEnvironment(record: ManagedEnvironment): void {
		record.snapshot = makeEnvSnapshot(
			record.entry,
			record.isServing,
			record.state,
			record.client,
			record.indexSubscriptionFailed,
		);
		this.commit();
	}

	private commit(): void {
		const environments = [...this.managed.values()].map(
			(item) => item.snapshot,
		);
		let pendingNeedsYouCount = 0;
		for (const env of environments) {
			if (env.state.kind === "connected") {
				pendingNeedsYouCount += env.needsYouCount;
			}
		}
		const initialSyncSettled =
			this.ready &&
			(pendingNeedsYouCount > 0 ||
				environments.every((env) => env.indexSettled));
		this.snapshot = {
			ready: this.ready,
			startupError: this.startupError,
			hasDeviceKey: this.hasDeviceKey,
			environments,
			servingEnvironmentId: this.servingEnvironmentId,
			pendingNeedsYouCount,
			initialSyncSettled,
		};
		for (const listener of [...this.listeners]) {
			if (this.listeners.has(listener)) {
				listener();
			}
		}
	}
}
