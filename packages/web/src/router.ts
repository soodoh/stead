import type { ExternalStore, ExternalStoreListener } from "@stead/client";

/** Every URL route the web app shell handles. */
export type Route =
	| { readonly kind: "home" }
	| {
			readonly kind: "needs_you";
			readonly environmentId?: string;
			readonly recordId?: string;
	  }
	| { readonly kind: "threads" }
	| {
			readonly kind: "conversation";
			readonly environmentId: string;
			readonly threadId: string;
			readonly itemId?: string;
	  }
	| { readonly kind: "pair" }
	| { readonly kind: "browser" };

/** Minimal snapshot of browser location parts. */
export interface LocationSnapshot {
	readonly pathname: string;
	readonly search: string;
	readonly hash: string;
}

/** Minimal browser `window` subset required by `createBrowserRouter`. */
export interface RouterWindow {
	readonly location: LocationSnapshot;
	readonly history: {
		pushState(data: unknown, unused: string, url?: string | URL | null): void;
		replaceState(
			data: unknown,
			unused: string,
			url?: string | URL | null,
		): void;
	};
	addEventListener(type: "popstate", listener: () => void): void;
	removeEventListener(type: "popstate", listener: () => void): void;
}

/** Reactive route store backed by browser history or a test adapter. */
export interface Router extends ExternalStore<Route> {
	/** Returns the current pathname, search and hash. */
	location(): LocationSnapshot;
	/** Navigates to a route or path string without reloading the page. */
	navigate(to: string | Route, options?: { replace?: boolean }): void;
	/** Detaches any history event listeners. */
	dispose(): void;
}

function safeDecode(segment: string): string {
	try {
		return decodeURIComponent(segment);
	} catch {
		return segment;
	}
}

/** Parses a URL pathname and query string into a typed `Route`. */
export function parseRoute(pathname: string, search = ""): Route {
	const normalized =
		pathname.length > 1 && pathname.endsWith("/")
			? pathname.slice(0, -1)
			: pathname;

	if (normalized === "" || normalized === "/") {
		return { kind: "home" };
	}

	const segments = normalized.slice(1).split("/");

	if (segments[0] === "needs-you") {
		if (segments.length === 1) {
			return { kind: "needs_you" };
		}
		if (
			segments.length === 3 &&
			segments[1] !== undefined &&
			segments[1].length > 0 &&
			segments[2] !== undefined &&
			segments[2].length > 0
		) {
			return {
				kind: "needs_you",
				environmentId: safeDecode(segments[1]),
				recordId: safeDecode(segments[2]),
			};
		}
		return { kind: "needs_you" };
	}

	if (segments[0] === "threads" && segments.length === 1) {
		return { kind: "threads" };
	}

	if (
		segments[0] === "e" &&
		segments[2] === "t" &&
		segments.length === 4 &&
		segments[1] !== undefined &&
		segments[1].length > 0 &&
		segments[3] !== undefined &&
		segments[3].length > 0
	) {
		const item = new URLSearchParams(search).get("item");
		return {
			kind: "conversation",
			environmentId: safeDecode(segments[1]),
			threadId: safeDecode(segments[3]),
			...(item !== null && item.length > 0 ? { itemId: item } : {}),
		};
	}

	if (segments[0] === "pair" && segments.length === 1) {
		return { kind: "pair" };
	}

	if (segments[0] === "browser" && segments.length === 1) {
		return { kind: "browser" };
	}

	return { kind: "home" };
}

/** Formats a typed `Route` back into an absolute path (plus query string when present). */
export function formatRoute(route: Route): string {
	switch (route.kind) {
		case "home":
			return "/";
		case "needs_you":
			if (route.environmentId !== undefined && route.recordId !== undefined) {
				return `/needs-you/${encodeURIComponent(route.environmentId)}/${encodeURIComponent(route.recordId)}`;
			}
			return "/needs-you";
		case "threads":
			return "/threads";
		case "conversation": {
			const base = `/e/${encodeURIComponent(route.environmentId)}/t/${encodeURIComponent(route.threadId)}`;
			if (route.itemId !== undefined && route.itemId.length > 0) {
				return `${base}?item=${encodeURIComponent(route.itemId)}`;
			}
			return base;
		}
		case "pair":
			return "/pair";
		case "browser":
			return "/browser";
	}
}

/** Creates a `Router` bound to `win.location`, `win.history`, and `popstate`. */
export function createBrowserRouter(win: RouterWindow = window): Router {
	const listeners = new Set<ExternalStoreListener>();
	let lastKey = `${win.location.pathname}${win.location.search}`;
	let current = parseRoute(win.location.pathname, win.location.search);

	const notify = () => {
		const nextKey = `${win.location.pathname}${win.location.search}`;
		if (nextKey === lastKey) {
			return;
		}
		lastKey = nextKey;
		current = parseRoute(win.location.pathname, win.location.search);
		for (const listener of [...listeners]) {
			if (listeners.has(listener)) {
				listener();
			}
		}
	};

	const onPopState = () => {
		notify();
	};
	win.addEventListener("popstate", onPopState);

	return {
		subscribe(listener) {
			listeners.add(listener);
			return () => {
				listeners.delete(listener);
			};
		},
		getSnapshot() {
			return current;
		},
		location() {
			return {
				pathname: win.location.pathname,
				search: win.location.search,
				hash: win.location.hash,
			};
		},
		navigate(to, options) {
			const target = typeof to === "string" ? to : formatRoute(to);
			const currentFull = `${win.location.pathname}${win.location.search}${win.location.hash}`;
			if (target === currentFull) {
				return;
			}
			if (options?.replace) {
				win.history.replaceState(null, "", target);
			} else {
				win.history.pushState(null, "", target);
			}
			notify();
		},
		dispose() {
			win.removeEventListener("popstate", onPopState);
			listeners.clear();
		},
	};
}
