import { useCallback, useEffect } from "react";
import { AppShell, type PrimaryDestination } from "./components/app-shell.tsx";
import type { Route, Router } from "./router.ts";
import {
	type AppStore,
	AppStoreProvider,
	useAppSnapshot,
	useExternalStore,
} from "./store.ts";
import { BrowserView } from "./views/browser.tsx";
import { ConversationView } from "./views/conversation.tsx";
import { NeedsYouView } from "./views/needs-you.tsx";
import { PairView } from "./views/pair.tsx";
import { ThreadsView } from "./views/threads.tsx";

export interface AppProps {
	readonly store: AppStore;
	readonly router: Router;
}

function activeDestinationFor(
	route: Exclude<Route, { kind: "home" }>,
): PrimaryDestination | undefined {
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
	const navigate = (path: string) => router.navigate(path);
	const showThreads = useCallback(() => router.navigate("/threads"), [router]);

	useEffect(() => {
		if (!snapshot.ready || snapshot.startupError !== undefined) {
			return;
		}
		if (!hasEnvironments) {
			if (route.kind !== "pair") {
				router.navigate("/pair", { replace: true });
			}
			return;
		}
		if (route.kind === "home" && snapshot.initialSyncSettled) {
			const target =
				snapshot.pendingNeedsYouCount > 0 ? "/needs-you" : "/threads";
			router.navigate(target, { replace: true });
		}
	}, [
		snapshot.ready,
		snapshot.startupError,
		snapshot.initialSyncSettled,
		snapshot.pendingNeedsYouCount,
		hasEnvironments,
		route.kind,
		router,
	]);

	if (!snapshot.ready) {
		return (
			<AppShell
				activeDestination={undefined}
				environments={[]}
				pendingNeedsYouCount={0}
				showNavigation={false}
				onNavigate={navigate}
			>
				<div className="flex flex-1 items-center justify-center p-4 text-sm text-muted-foreground">
					Loading…
				</div>
			</AppShell>
		);
	}

	if (snapshot.startupError !== undefined) {
		return (
			<AppShell
				activeDestination={undefined}
				environments={[]}
				pendingNeedsYouCount={0}
				showNavigation={false}
				onNavigate={navigate}
			>
				<section className="mx-auto flex w-full max-w-md flex-1 flex-col justify-center gap-2 p-4">
					<h1 className="text-xl font-semibold tracking-tight">
						Browser storage unavailable
					</h1>
					<p className="text-sm text-muted-foreground">
						{snapshot.startupError}
					</p>
				</section>
			</AppShell>
		);
	}

	if (!hasEnvironments) {
		return (
			<AppShell
				activeDestination={undefined}
				environments={[]}
				pendingNeedsYouCount={0}
				showNavigation={false}
				onNavigate={navigate}
			>
				<PairView pairedCount={0} />
			</AppShell>
		);
	}

	if (route.kind === "home") {
		return (
			<AppShell
				activeDestination={undefined}
				environments={snapshot.environments}
				pendingNeedsYouCount={snapshot.pendingNeedsYouCount}
				showNavigation
				onNavigate={navigate}
			>
				<div className="flex flex-1 items-center justify-center p-4 text-sm text-muted-foreground">
					Connecting…
				</div>
			</AppShell>
		);
	}

	let surface: React.ReactNode;
	switch (route.kind) {
		case "needs_you":
			surface = (
				<NeedsYouView
					environmentId={route.environmentId}
					recordId={route.recordId}
					pendingCount={snapshot.pendingNeedsYouCount}
				/>
			);
			break;
		case "threads":
			surface = (
				<div className="flex min-h-0 flex-1 flex-col md:grid md:grid-cols-[minmax(18rem,22rem)_1fr]">
					<section className="flex min-h-0 min-w-0 flex-1 flex-col md:border-r md:border-border">
						<ThreadsView />
					</section>
					<section
						aria-label="Conversation"
						className="hidden min-w-0 items-center justify-center p-6 text-sm text-muted-foreground md:flex"
					>
						Select a Thread to read its conversation.
					</section>
				</div>
			);
			break;
		case "conversation":
			surface = (
				<div className="flex min-h-0 flex-1 flex-col md:grid md:grid-cols-[minmax(18rem,22rem)_1fr] md:grid-rows-1">
					<aside
						aria-label="Threads"
						className="hidden min-h-0 min-w-0 flex-col overflow-y-auto border-r border-border md:flex"
					>
						<ThreadsView asSidebar />
					</aside>
					<ConversationView
						key={`${route.environmentId}/${route.threadId}`}
						environmentId={route.environmentId}
						threadId={route.threadId}
						itemId={route.itemId}
						onBack={showThreads}
					/>
				</div>
			);
			break;
		case "pair":
			surface = <PairView pairedCount={snapshot.environments.length} />;
			break;
		case "browser":
			surface = <BrowserView />;
			break;
	}

	return (
		<AppShell
			activeDestination={activeDestinationFor(route)}
			environments={snapshot.environments}
			pendingNeedsYouCount={snapshot.pendingNeedsYouCount}
			showNavigation
			fillScreen={route.kind === "conversation"}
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
