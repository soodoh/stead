import {
	type BackoffConfig,
	type Build,
	Client,
	type Clock,
	type CloseReason,
	type EnvironmentIndexCacheSnapshot,
	type ExternalStore,
	type ExternalStoreListener,
	type RejectReason,
	type TransportDialer,
	type Ulid,
	type Upgrade,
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

/** Immutable view of one paired Environment's connection and synced index cache. */
export interface EnvironmentConnectionSnapshot {
	readonly entry: EnvironmentEntry;
	readonly isServing: boolean;
	readonly state: ConnectionState;
	readonly index: EnvironmentIndexCacheSnapshot;
	readonly needsYouCount: number;
}

/** Immutable top-level snapshot exposed to React through `useSyncExternalStore`. */
export interface AppStoreSnapshot {
	readonly ready: boolean;
	readonly hasDeviceKey: boolean;
	readonly environments: readonly EnvironmentConnectionSnapshot[];
	readonly servingEnvironmentId: Ulid | undefined;
	readonly pendingNeedsYouCount: number;
}

/** Options for `EnvironmentConnections`. */
export interface EnvironmentConnectionsOptions {
	readonly build: Build;
	readonly storage: BrowserStorage;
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

const EMPTY_INDEX_SNAPSHOT: EnvironmentIndexCacheSnapshot = {
	cursor: undefined,
	records: new Map(),
};

const NEEDS_YOU_RECORD_KIND = "needs_you";
const RELOAD_GUARD_KEY = "stead.upgrade_reload";

function buildKey(build: Build): string {
	return `${build.version}@${build.git_sha}`;
}

interface ManagedEnvironment {
	entry: EnvironmentEntry;
	isServing: boolean;
	state: ConnectionState;
	final: boolean;
	lastCloseError: string | undefined;
	lastCloseRejectReason: RejectReason | undefined;
	client: Client | undefined;
	detachReconnect: (() => void) | undefined;
	detachIndex: (() => void) | undefined;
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
	managed: Pick<ManagedEnvironment, "entry" | "isServing" | "state" | "client">,
): EnvironmentConnectionSnapshot {
	const index =
		managed.client?.environmentIndex.getSnapshot() ?? EMPTY_INDEX_SNAPSHOT;
	return {
		entry: managed.entry,
		isServing: managed.isServing,
		state: managed.state,
		index,
		needsYouCount: countNeedsYou(index),
	};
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
	private hasDeviceKey = false;
	private servingEnvironmentId: Ulid | undefined;
	private snapshot: AppStoreSnapshot = {
		ready: false,
		hasDeviceKey: false,
		environments: [],
		servingEnvironmentId: undefined,
		pendingNeedsYouCount: 0,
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

	/** Returns the live `Client` for `environmentId`, if one is open. */
	clientFor(environmentId: Ulid): Client | undefined {
		return this.managed.get(environmentId)?.client;
	}

	/** Loads paired Environments and the browser Device key, then opens one connection per Environment. */
	async start(): Promise<void> {
		const [entries, signer] = await Promise.all([
			this.options.storage.environments.list(),
			this.options.storage.deviceKeys.load(),
		]);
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
			item.detachReconnect?.();
			item.detachIndex?.();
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
			const record: ManagedEnvironment = {
				entry,
				isServing,
				state: {
					kind: "offline",
					error: "Device key missing; pair again to reconnect",
				},
				final: true,
				lastCloseError: undefined,
				lastCloseRejectReason: undefined,
				client: undefined,
				detachReconnect: undefined,
				detachIndex: undefined,
				snapshot: undefined as unknown as EnvironmentConnectionSnapshot,
			};
			record.snapshot = makeEnvSnapshot(record);
			this.managed.set(entry.environmentId, record);
			return;
		}
		if (entry.routes.length === 0) {
			const record: ManagedEnvironment = {
				entry,
				isServing,
				state: {
					kind: "offline",
					error: "No Routes configured for this Environment",
				},
				final: true,
				lastCloseError: undefined,
				lastCloseRejectReason: undefined,
				client: undefined,
				detachReconnect: undefined,
				detachIndex: undefined,
				snapshot: undefined as unknown as EnvironmentConnectionSnapshot,
			};
			record.snapshot = makeEnvSnapshot(record);
			this.managed.set(entry.environmentId, record);
			return;
		}

		const record: ManagedEnvironment = {
			entry,
			isServing,
			state: { kind: "connecting" },
			final: false,
			lastCloseError: undefined,
			lastCloseRejectReason: undefined,
			client: undefined,
			detachReconnect: undefined,
			detachIndex: undefined,
			snapshot: undefined as unknown as EnvironmentConnectionSnapshot,
		};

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

		const createDialer =
			this.options.createDialer ?? createBrowserEnvironmentDialer;
		let baseDial: TransportDialer;
		try {
			baseDial = createDialer(entry);
		} catch (error) {
			record.final = true;
			record.state = {
				kind: "offline",
				error:
					error instanceof Error && error.message.length > 0
						? error.message
						: "Invalid Route configuration",
			};
			record.snapshot = makeEnvSnapshot(record);
			this.managed.set(entry.environmentId, record);
			return;
		}
		const observedDial: TransportDialer = (callbacks) => {
			let opened = false;
			let closedByClient = false;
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
					send: (message) => connection.send(message),
					close: () => {
						closedByClient = true;
						connection.close();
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
		client.subscribeEnvironmentIndex();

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
		record.snapshot = makeEnvSnapshot(record);
		this.managed.set(entry.environmentId, record);
		void this.pumpEvents(record, client);
	}

	private async pumpEvents(
		record: ManagedEnvironment,
		client: Client,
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
					this.refreshEnvironment(record);
					break;
			}
		}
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
		record.snapshot = makeEnvSnapshot(record);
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
		this.snapshot = {
			ready: this.ready,
			hasDeviceKey: this.hasDeviceKey,
			environments,
			servingEnvironmentId: this.servingEnvironmentId,
			pendingNeedsYouCount,
		};
		for (const listener of [...this.listeners]) {
			if (this.listeners.has(listener)) {
				listener();
			}
		}
	}
}
