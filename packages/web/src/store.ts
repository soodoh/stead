import type {
	Client,
	EnvironmentIndexCacheSnapshot,
	ExternalStore,
	ThreadId,
	ThreadLogState,
	Ulid,
} from "@stead/client";
import {
	createContext,
	createElement,
	type ReactNode,
	useContext,
	useMemo,
	useSyncExternalStore,
} from "react";
import type { AppStoreSnapshot } from "./connections.ts";

/** Public client store interface consumed by React components (reusable by a Tauri shell). */
export interface AppStore extends ExternalStore<AppStoreSnapshot> {
	clientFor(environmentId: Ulid): Client | undefined;
}

const AppStoreContext = createContext<AppStore | null>(null);

const NOOP_SUBSCRIBE = () => () => {};
const EMPTY_INDEX: EnvironmentIndexCacheSnapshot = {
	cursor: undefined,
	records: new Map(),
};
const EMPTY_INDEX_STORE: ExternalStore<EnvironmentIndexCacheSnapshot> = {
	subscribe: NOOP_SUBSCRIBE,
	getSnapshot: () => EMPTY_INDEX,
};
const EMPTY_THREAD_LOG_STORE: ExternalStore<ThreadLogState | undefined> = {
	subscribe: NOOP_SUBSCRIBE,
	getSnapshot: () => undefined,
};

/** Provides an `AppStore` to descendant React components. */
export function AppStoreProvider({
	store,
	children,
}: {
	store: AppStore;
	children: ReactNode;
}) {
	return createElement(AppStoreContext.Provider, { value: store }, children);
}

/** Reads the `AppStore` from context. */
export function useAppStore(): AppStore {
	const store = useContext(AppStoreContext);
	if (store === null) {
		throw new Error("useAppStore must be used inside an AppStoreProvider");
	}
	return store;
}

/** Subscribes a component to any `@stead/client` `ExternalStore` via `useSyncExternalStore`. */
export function useExternalStore<T>(store: ExternalStore<T>): T {
	return useSyncExternalStore(store.subscribe, store.getSnapshot);
}

/** Reads the top-level connection and index summary snapshot via `useSyncExternalStore`. */
export function useAppSnapshot(): AppStoreSnapshot {
	return useExternalStore(useAppStore());
}

/** Reads one Environment's synced index cache directly via `useSyncExternalStore`. */
export function useEnvironmentIndex(
	environmentId: Ulid | undefined,
): EnvironmentIndexCacheSnapshot {
	const store = useAppStore();
	// Subscribe to top-level changes so a newly opened client is picked up.
	useAppSnapshot();
	const client =
		environmentId !== undefined ? store.clientFor(environmentId) : undefined;
	const indexStore = useMemo(
		() => client?.environmentIndex ?? EMPTY_INDEX_STORE,
		[client],
	);
	return useExternalStore(indexStore);
}

/** Reads one Thread's folded log cache directly via `useSyncExternalStore`. */
export function useThreadLog(
	environmentId: Ulid | undefined,
	threadId: ThreadId | undefined,
): ThreadLogState | undefined {
	const store = useAppStore();
	useAppSnapshot();
	const client =
		environmentId !== undefined ? store.clientFor(environmentId) : undefined;
	const threadStore = useMemo(
		() =>
			client !== undefined && threadId !== undefined
				? client.threadLogs.thread(threadId)
				: EMPTY_THREAD_LOG_STORE,
		[client, threadId],
	);
	return useExternalStore(threadStore);
}
