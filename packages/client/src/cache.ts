import { fold, itemsFromSnapshot } from "./fold.ts";
import type { Cursor, Entry, Item, ThreadId } from "./generated/protocol.ts";
import type { SubscriptionId, ThreadLogState } from "./session.ts";

/** A listener notified when an external store's snapshot changes. */
export type StoreListener = () => void;

/**
 * Minimal external store interface compatible with React's `useSyncExternalStore`
 * (`useSyncExternalStore(store.subscribe, store.getSnapshot)`), with no React dependency.
 */
export interface Store<T> {
	/** Subscribes `listener` to state changes and returns an unsubscribe function. */
	subscribe(listener: StoreListener): () => void;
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

function notifySet(listeners: Set<StoreListener> | undefined): void {
	if (listeners === undefined || listeners.size === 0) {
		return;
	}
	for (const listener of [...listeners]) {
		if (listeners.has(listener)) {
			listener();
		}
	}
}

/**
 * In-memory synced cache of folded Thread logs with a `Store` interface
 * (`subscribe` and `getSnapshot`) that React can read through `useSyncExternalStore`.
 *
 * Nothing is persisted across launches: every instance starts empty and builds
 * state from snapshots and live entries.
 */
export class ThreadLogCache implements Store<ThreadLogCacheSnapshot> {
	private snapshot: ThreadLogCacheSnapshot = {
		threads: new Map(),
		subscriptions: new Map(),
	};
	private readonly listeners = new Set<StoreListener>();
	private readonly threadListeners = new Map<ThreadId, Set<StoreListener>>();
	private readonly subscriptionListeners = new Map<
		SubscriptionId,
		Set<StoreListener>
	>();

	/** Subscribes `listener` to any change in the cache; returns an unsubscribe function. */
	readonly subscribe = (listener: StoreListener): (() => void) => {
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
	 * Returns a `Store` scoped to a single `threadId`, notifying listeners only when
	 * that Thread's state changes. Its methods are pre-bound for `useSyncExternalStore`.
	 */
	threadStore(threadId: ThreadId): Store<ThreadLogState | undefined> {
		return {
			subscribe: (listener: StoreListener): (() => void) => {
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
	 * Returns a `Store` scoped to a single `subscriptionId`, notifying listeners only
	 * when that subscription's state changes. Its methods are pre-bound for `useSyncExternalStore`.
	 */
	subscriptionStore(
		subscriptionId: SubscriptionId,
	): Store<ThreadLogState | undefined> {
		return {
			subscribe: (listener: StoreListener): (() => void) => {
				let set = this.subscriptionListeners.get(subscriptionId);
				if (set === undefined) {
					set = new Set();
					this.subscriptionListeners.set(subscriptionId, set);
				}
				set.add(listener);
				return () => {
					const current = this.subscriptionListeners.get(subscriptionId);
					if (current === undefined) {
						return;
					}
					current.delete(listener);
					if (current.size === 0) {
						this.subscriptionListeners.delete(subscriptionId);
					}
				};
			},
			getSnapshot: (): ThreadLogState | undefined => {
				return this.snapshot.subscriptions.get(subscriptionId);
			},
		};
	}

	/**
	 * Synchronizes one subscription's already-folded state into the cache.
	 * No-ops when the subscription already holds the same `threadId`, `cursor`, and `items`.
	 */
	syncSubscription(state: ThreadLogState): void {
		const prev = this.snapshot.subscriptions.get(state.subscriptionId);
		if (
			prev !== undefined &&
			prev.threadId === state.threadId &&
			cursorsEqual(prev.cursor, state.cursor) &&
			prev.items === state.items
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
		};

		const nextSubscriptions = new Map(this.snapshot.subscriptions);
		nextSubscriptions.set(nextState.subscriptionId, nextState);

		const nextThreads = new Map(this.snapshot.threads);
		const affectedThreads = new Set<ThreadId>([nextState.threadId]);
		if (prev !== undefined && prev.threadId !== nextState.threadId) {
			affectedThreads.add(prev.threadId);
			const fallback = findSubscriptionForThread(
				nextSubscriptions,
				prev.threadId,
			);
			if (fallback !== undefined) {
				nextThreads.set(prev.threadId, fallback);
			} else {
				nextThreads.delete(prev.threadId);
			}
		}
		nextThreads.set(nextState.threadId, nextState);

		this.commit(
			{ threads: nextThreads, subscriptions: nextSubscriptions },
			nextState.subscriptionId,
			affectedThreads,
		);
	}

	/** Replaces a subscription's items and cursor with a committed snapshot. */
	applySnapshot(
		subscriptionId: SubscriptionId,
		threadId: ThreadId,
		cursor: Cursor,
		items: readonly Item[],
	): void {
		this.syncSubscription({
			threadId,
			subscriptionId,
			cursor: { epoch: cursor.epoch, seq: cursor.seq },
			items: itemsFromSnapshot(items),
		});
	}

	/**
	 * Folds one entry into a subscription's items and advances its cursor.
	 * Ignores entries already at or behind the subscription's committed cursor in the same epoch.
	 */
	applyEntry(
		subscriptionId: SubscriptionId,
		threadId: ThreadId,
		cursor: Cursor,
		entry: Entry,
	): void {
		const prev = this.snapshot.subscriptions.get(subscriptionId);
		if (
			prev?.cursor !== undefined &&
			prev.cursor.epoch === cursor.epoch &&
			prev.cursor.seq >= cursor.seq
		) {
			return;
		}
		const baseItems = prev !== undefined ? prev.items : [];
		this.syncSubscription({
			threadId,
			subscriptionId,
			cursor: { epoch: cursor.epoch, seq: cursor.seq },
			items: fold(baseItems, entry),
		});
	}

	/** Removes a subscription from the cache; falls back to another subscription for the same Thread if one exists. */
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
			subscriptionId,
			affectedThreads,
		);
	}

	private commit(
		nextSnapshot: ThreadLogCacheSnapshot,
		subscriptionId: SubscriptionId,
		affectedThreads: ReadonlySet<ThreadId>,
	): void {
		this.snapshot = nextSnapshot;
		notifySet(this.listeners);
		notifySet(this.subscriptionListeners.get(subscriptionId));
		for (const threadId of affectedThreads) {
			notifySet(this.threadListeners.get(threadId));
		}
	}
}

function findSubscriptionForThread(
	subscriptions: ReadonlyMap<SubscriptionId, ThreadLogState>,
	threadId: ThreadId,
): ThreadLogState | undefined {
	let match: ThreadLogState | undefined;
	for (const state of subscriptions.values()) {
		if (state.threadId === threadId) {
			match = state;
		}
	}
	return match;
}
