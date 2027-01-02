import type {
	ExternalStore,
	RequestBody,
	ThreadId,
	Ulid,
	UuidV7,
} from "@stead/client";
import {
	createContext,
	createElement,
	type ReactNode,
	useContext,
	useSyncExternalStore,
} from "react";
import type {
	AppStoreSnapshot,
	EnvironmentConnectionSnapshot,
	RequestOutcome,
} from "./connections.ts";
import type { ThreadLogSubscription } from "./thread-log-subscription.ts";

/** Public client store interface consumed by React Views (reusable by a Tauri shell). */
export interface AppStore extends ExternalStore<AppStoreSnapshot> {
	request(
		environmentId: Ulid,
		body: RequestBody,
		options?: { readonly clientRequestId?: UuidV7 | null },
	): Promise<RequestOutcome>;
	openThreadLog(
		environmentId: Ulid,
		threadId: ThreadId,
	): ThreadLogSubscription | undefined;
}

const AppStoreContext = createContext<AppStore | null>(null);

/** Provides an `AppStore` to descendant React Views. */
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

/** Reads one Environment's snapshot, re-rendering only when that Environment changes. */
export function useEnvironment(
	environmentId: Ulid,
): EnvironmentConnectionSnapshot | undefined {
	const store = useAppStore();
	return useSyncExternalStore(store.subscribe, () =>
		store
			.getSnapshot()
			.environments.find((env) => env.entry.environmentId === environmentId),
	);
}
