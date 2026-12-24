import type { IndexRecords } from "./environment-index.ts";
import type { Cursor, ThreadId } from "./generated/protocol.ts";
import type {
	EnvironmentIndexState,
	SubscriptionId,
	ThreadLogState,
} from "./session.ts";

/** A listener notified when an external store's snapshot changes. */
export type ExternalStoreListener = () => void;

/**
 * Minimal external store interface compatible with React's `useSyncExternalStore`
 * (`useSyncExternalStore(store.subscribe, store.getSnapshot)`), with no React dependency.
 */
export interface ExternalStore<T> {
	/** Subscribes `listener` to state changes and returns an unsubscribe function. */
	subscribe(listener: ExternalStoreListener): () => void;
	/** Returns the current snapshot; returns the exact same reference between changes. */
	getSnapshot(): T;
}

/** Immutable snapshot of all Thread logs held in a `ThreadLogCache`. */
export interface ThreadLogCacheSnapshot {
	/** Folded Thread logs indexed by `ThreadId`. */
	readonly threads: ReadonlyMap<ThreadId, ThreadLogState>;
	/** Folded Thread logs indexed by `SubscriptionId`. */
	readonly subscriptions: ReadonlyMap<SubscriptionId, ThreadLogState>;
}

function cursorsEqual(a: Cursor | undefined, b: Cursor | undefined): boolean {
	if (a === b) {
		return true;
	}
	if (a === undefined || b === undefined) {
		return false;
	}
	return a.epoch === b.epoch && a.seq === b.seq;
}

function notifySet(listeners: Set<ExternalStoreListener> | undefined): void {
	if (listeners === undefined || listeners.size === 0) {
		return;
	}
	for (const listener of [...listeners]) {
		if (listeners.has(listener)) {
			listener();
		}
	}
}

/** How much of its Thread log a subscription holds: more ranks higher. */
function coverage(state: ThreadLogState): number {
	if (!state.hasSnapshotBase) {
		return 0;
	}
	return state.isTailWindow ? 1 : 2;
}

/**
 * Whether `candidate` should replace `current` as a Thread's representative. The choice
 * is sticky, so subscriptions catching up in turn cannot move the Thread backwards: only
 * a subscription that holds more of the log replaces it. A snapshot base holds more than
 * none, and the whole log more than a tail window.
 */
function replacesRepresentative(
	current: ThreadLogState | undefined,
	candidate: ThreadLogState,
): boolean {
	return current === undefined || coverage(candidate) > coverage(current);
}

/** Picks a representative subscription for `threadId` from `subscriptions`. */
function findSubscriptionForThread(
	subscriptions: ReadonlyMap<SubscriptionId, ThreadLogState>,
	threadId: ThreadId,
): ThreadLogState | undefined {
	let match: ThreadLogState | undefined;
	for (const state of subscriptions.values()) {
		if (state.threadId === threadId && replacesRepresentative(match, state)) {
			match = state;
		}
	}
	return match;
}

/**
 * In-memory synced cache of folded Thread logs with an `ExternalStore` interface
 * (`subscribe` and `getSnapshot`) that React can read through `useSyncExternalStore`.
 *
 * Nothing is persisted across launches: every instance starts empty and builds
 * state from snapshots and live entries.
 */
export class ThreadLogCache implements ExternalStore<ThreadLogCacheSnapshot> {
	private snapshot: ThreadLogCacheSnapshot = {
		threads: new Map(),
		subscriptions: new Map(),
	};
	private readonly listeners = new Set<ExternalStoreListener>();
	private readonly threadListeners = new Map<
		ThreadId,
		Set<ExternalStoreListener>
	>();

	/** Subscribes `listener` to any change in the cache; returns an unsubscribe function. */
	readonly subscribe = (listener: ExternalStoreListener): (() => void) => {
		this.listeners.add(listener);
		return () => {
			this.listeners.delete(listener);
		};
	};

	/** Returns the current immutable cache snapshot (identical reference between changes). */
	readonly getSnapshot = (): ThreadLogCacheSnapshot => {
		return this.snapshot;
	};

	/** Returns the current folded state for `threadId`, if subscribed. */
	getThread(threadId: ThreadId): ThreadLogState | undefined {
		return this.snapshot.threads.get(threadId);
	}

	/** Returns the current folded state for `subscriptionId`, if subscribed. */
	getSubscription(subscriptionId: SubscriptionId): ThreadLogState | undefined {
		return this.snapshot.subscriptions.get(subscriptionId);
	}

	/**
	 * Returns an `ExternalStore` scoped to a single `threadId`, notifying listeners only
	 * when that Thread's state changes. Its methods are pre-bound for `useSyncExternalStore`.
	 */
	thread(threadId: ThreadId): ExternalStore<ThreadLogState | undefined> {
		return {
			subscribe: (listener: ExternalStoreListener): (() => void) => {
				let set = this.threadListeners.get(threadId);
				if (set === undefined) {
					set = new Set();
					this.threadListeners.set(threadId, set);
				}
				set.add(listener);
				return () => {
					const current = this.threadListeners.get(threadId);
					if (current === undefined) {
						return;
					}
					current.delete(listener);
					if (current.size === 0) {
						this.threadListeners.delete(threadId);
					}
				};
			},
			getSnapshot: (): ThreadLogState | undefined => {
				return this.snapshot.threads.get(threadId);
			},
		};
	}

	/**
	 * Synchronizes one subscription's folded state into the cache.
	 * No-ops when the subscription already holds the same `threadId`, `cursor`, `items`,
	 * `hasSnapshotBase` and `isTailWindow`. The Thread's entry stays on its current
	 * subscription unless the new one holds more of the log.
	 */
	syncSubscription(state: ThreadLogState): void {
		const prev = this.snapshot.subscriptions.get(state.subscriptionId);
		if (
			prev !== undefined &&
			prev.threadId === state.threadId &&
			cursorsEqual(prev.cursor, state.cursor) &&
			prev.items === state.items &&
			prev.hasSnapshotBase === state.hasSnapshotBase &&
			prev.isTailWindow === state.isTailWindow
		) {
			return;
		}

		const nextState: ThreadLogState = {
			threadId: state.threadId,
			subscriptionId: state.subscriptionId,
			cursor:
				state.cursor !== undefined
					? { epoch: state.cursor.epoch, seq: state.cursor.seq }
					: undefined,
			items: state.items,
			hasSnapshotBase: state.hasSnapshotBase,
			isTailWindow: state.isTailWindow,
		};

		const nextSubscriptions = new Map(this.snapshot.subscriptions);
		nextSubscriptions.set(nextState.subscriptionId, nextState);

		const nextThreads = new Map(this.snapshot.threads);
		const affectedThreads = new Set<ThreadId>();

		if (prev !== undefined && prev.threadId !== nextState.threadId) {
			const prevRepresentative = nextThreads.get(prev.threadId);
			if (prevRepresentative?.subscriptionId === nextState.subscriptionId) {
				const fallback = findSubscriptionForThread(
					nextSubscriptions,
					prev.threadId,
				);
				if (fallback !== undefined) {
					nextThreads.set(prev.threadId, fallback);
				} else {
					nextThreads.delete(prev.threadId);
				}
				affectedThreads.add(prev.threadId);
			}
		}

		const currentThread = nextThreads.get(nextState.threadId);
		if (
			currentThread?.subscriptionId === nextState.subscriptionId ||
			replacesRepresentative(currentThread, nextState)
		) {
			nextThreads.set(nextState.threadId, nextState);
			affectedThreads.add(nextState.threadId);
		}

		this.commit(
			{ threads: nextThreads, subscriptions: nextSubscriptions },
			affectedThreads,
		);
	}

	/**
	 * Removes a subscription from the cache; falls back to another subscription for
	 * the same Thread if one exists.
	 */
	removeSubscription(subscriptionId: SubscriptionId): void {
		const prev = this.snapshot.subscriptions.get(subscriptionId);
		if (prev === undefined) {
			return;
		}

		const nextSubscriptions = new Map(this.snapshot.subscriptions);
		nextSubscriptions.delete(subscriptionId);

		const nextThreads = new Map(this.snapshot.threads);
		const affectedThreads = new Set<ThreadId>();
		if (nextThreads.get(prev.threadId)?.subscriptionId === subscriptionId) {
			const fallback = findSubscriptionForThread(
				nextSubscriptions,
				prev.threadId,
			);
			if (fallback !== undefined) {
				nextThreads.set(prev.threadId, fallback);
			} else {
				nextThreads.delete(prev.threadId);
			}
			affectedThreads.add(prev.threadId);
		}

		this.commit(
			{ threads: nextThreads, subscriptions: nextSubscriptions },
			affectedThreads,
		);
	}

	private commit(
		nextSnapshot: ThreadLogCacheSnapshot,
		affectedThreads: ReadonlySet<ThreadId>,
	): void {
		this.snapshot = nextSnapshot;
		notifySet(this.listeners);
		for (const threadId of affectedThreads) {
			notifySet(this.threadListeners.get(threadId));
		}
	}
}

/** Immutable snapshot of the Environment index held in an `EnvironmentIndexCache`. */
export interface EnvironmentIndexCacheSnapshot {
	/** `undefined` until a snapshot of the index has arrived. */
	readonly cursor: Cursor | undefined;
	/** Every record, by kind and then key. */
	readonly records: IndexRecords;
}

const EMPTY_INDEX: EnvironmentIndexCacheSnapshot = {
	cursor: undefined,
	records: new Map(),
};

/**
 * The subscription furthest along its stream: of those in the first one's epoch, the one with
 * the highest seq. Seqs from two epochs can't be compared.
 */
function furthestAlong(
	states: Iterable<EnvironmentIndexState>,
): EnvironmentIndexState | undefined {
	let best: EnvironmentIndexState | undefined;
	for (const state of states) {
		if (state.cursor === undefined) {
			continue;
		}
		if (
			best?.cursor === undefined ||
			(state.cursor.epoch === best.cursor.epoch &&
				state.cursor.seq > best.cursor.seq)
		) {
			best = state;
		}
	}
	return best;
}

/**
 * In-memory synced cache of the Environment index with the same `ExternalStore` interface as
 * `ThreadLogCache`. A kind's map keeps its reference until one of its records changes or a
 * new snapshot replaces them all, so `getSnapshot().records.get(kind)` suits
 * `useSyncExternalStore` too.
 */
export class EnvironmentIndexCache
	implements ExternalStore<EnvironmentIndexCacheSnapshot>
{
	private snapshot = EMPTY_INDEX;
	private readonly listeners = new Set<ExternalStoreListener>();
	private readonly subscriptions = new Map<
		SubscriptionId,
		EnvironmentIndexState
	>();
	/** The subscription whose records the snapshot shows. */
	private shown: SubscriptionId | undefined;

	/** Subscribes `listener` to any change in the cache; returns an unsubscribe function. */
	readonly subscribe = (listener: ExternalStoreListener): (() => void) => {
		this.listeners.add(listener);
		return () => {
			this.listeners.delete(listener);
		};
	};

	/** Returns the current immutable cache snapshot (identical reference between changes). */
	readonly getSnapshot = (): EnvironmentIndexCacheSnapshot => {
		return this.snapshot;
	};

	/** Synchronizes one subscription's records into the cache. */
	syncSubscription(state: EnvironmentIndexState): void {
		this.subscriptions.set(state.subscriptionId, state);
		this.refresh();
	}

	/**
	 * Removes a subscription from the cache; falls back to the one furthest along, and is
	 * empty when none holds a snapshot.
	 */
	removeSubscription(subscriptionId: SubscriptionId): void {
		if (this.subscriptions.delete(subscriptionId)) {
			this.refresh();
		}
	}

	/**
	 * Shows one subscription's records, and keeps to it while it lasts, so that others
	 * catching up in turn cannot move the index backwards.
	 */
	private refresh(): void {
		let state =
			this.shown !== undefined ? this.subscriptions.get(this.shown) : undefined;
		if (state?.cursor === undefined) {
			state = furthestAlong(this.subscriptions.values());
		}
		this.shown = state?.subscriptionId;
		const next =
			state === undefined
				? EMPTY_INDEX
				: { cursor: state.cursor, records: state.records };
		if (
			next.records === this.snapshot.records &&
			cursorsEqual(next.cursor, this.snapshot.cursor)
		) {
			return;
		}
		this.snapshot = next;
		notifySet(this.listeners);
	}
}
