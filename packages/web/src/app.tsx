import { useEffect } from "react";
import { AppShell, type PrimaryTab } from "./components/app-shell.tsx";
import type { Route, Router } from "./router.ts";
import { BrowserScreen } from "./screens/browser.tsx";
import { ConversationScreen } from "./screens/conversation.tsx";
import { NeedsYouScreen } from "./screens/needs-you.tsx";
import { PairScreen } from "./screens/pair.tsx";
import { ThreadsScreen } from "./screens/threads.tsx";
import {
	type AppStore,
	AppStoreProvider,
	useAppSnapshot,
	useExternalStore,
} from "./store.ts";

export interface AppProps {
	readonly store: AppStore;
	readonly router: Router;
}

function resolveRoute(
	route: Route,
	hasEnvironments: boolean,
	pendingNeedsYouCount: number,
): Exclude<Route, { kind: "home" }> {
	if (!hasEnvironments) {
		return { kind: "pair" };
	}
	if (route.kind === "home") {
		return pendingNeedsYouCount > 0
			? { kind: "needs_you" }
			: { kind: "threads" };
	}
	return route;
}

function activeTabFor(
	route: Exclude<Route, { kind: "home" }>,
): PrimaryTab | undefined {
	switch (route.kind) {
		case "needs_you":
			return "needs_you";
		case "threads":
		case "conversation":
			return "threads";
		case "browser":
			return "browser";
		case "pair":
			return undefined;
	}
}

function AppContent({ router }: { readonly router: Router }) {
	const snapshot = useAppSnapshot();
	const route = useExternalStore(router);
	const hasEnvironments = snapshot.environments.length > 0;

	useEffect(() => {
		if (snapshot.ready && !hasEnvironments && route.kind !== "pair") {
			router.navigate("/pair", { replace: true });
		}
	}, [snapshot.ready, hasEnvironments, route.kind, router]);

	if (!snapshot.ready) {
		return (
			<AppShell
				activeTab={undefined}
				environments={[]}
				pendingNeedsYouCount={0}
				showNavigation={false}
				onNavigate={(path) => router.navigate(path)}
			>
				<div className="flex flex-1 items-center justify-center p-4 text-sm text-muted-foreground">
					Loading…
				</div>
			</AppShell>
		);
	}

	const resolved = resolveRoute(
		route,
		hasEnvironments,
		snapshot.pendingNeedsYouCount,
	);
	const navigate = (path: string) => router.navigate(path);

	let surface: React.ReactNode;
	switch (resolved.kind) {
		case "needs_you":
			surface = (
				<NeedsYouScreen
					environmentId={resolved.environmentId}
					recordId={resolved.recordId}
					pendingCount={snapshot.pendingNeedsYouCount}
				/>
			);
			break;
		case "threads":
			surface = (
				<div className="flex min-h-0 flex-1 flex-col md:grid md:grid-cols-[minmax(18rem,22rem)_1fr]">
					<section className="flex min-h-0 flex-1 flex-col md:border-r md:border-border">
						<ThreadsScreen />
					</section>
					<section
						aria-label="Conversation"
						className="hidden items-center justify-center p-6 text-sm text-muted-foreground md:flex"
					>
						Select a Thread to read its conversation.
					</section>
				</div>
			);
			break;
		case "conversation":
			surface = (
				<div className="flex min-h-0 flex-1 flex-col md:grid md:grid-cols-[minmax(18rem,22rem)_1fr]">
					<aside
						aria-label="Threads"
						className="hidden min-h-0 flex-col border-r border-border md:flex"
					>
						<ThreadsScreen asSidebar />
					</aside>
					<ConversationScreen
						environmentId={resolved.environmentId}
						threadId={resolved.threadId}
						itemId={resolved.itemId}
						onBack={() => navigate("/threads")}
					/>
				</div>
			);
			break;
		case "pair":
			surface = <PairScreen pairedCount={snapshot.environments.length} />;
			break;
		case "browser":
			surface = <BrowserScreen />;
			break;
	}

	return (
		<AppShell
			activeTab={activeTabFor(resolved)}
			environments={snapshot.environments}
			pendingNeedsYouCount={snapshot.pendingNeedsYouCount}
			showNavigation={hasEnvironments}
			onNavigate={navigate}
		>
			{surface}
		</AppShell>
	);
}

/** Root web UI application component, parameterized by `store` and `router`. */
export function App({ store, router }: AppProps) {
	return (
		<AppStoreProvider store={store}>
			<AppContent router={router} />
		</AppStoreProvider>
	);
}
