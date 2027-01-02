import { Bell, MessageSquare, Smartphone } from "lucide-react";
import type { MouseEvent, ReactNode } from "react";
import type { EnvironmentConnectionSnapshot } from "../connections.ts";
import { cn } from "../lib/utils.ts";
import { ConnectionChip } from "./connection-chip.tsx";
import { Badge } from "./ui/badge.tsx";

export type PrimaryDestination = "needs_you" | "threads" | "browser";

export interface AppShellProps {
	readonly activeDestination: PrimaryDestination | undefined;
	readonly environments: readonly EnvironmentConnectionSnapshot[];
	readonly pendingNeedsYouCount: number;
	readonly showNavigation: boolean;
	/** Holds the shell to the screen's height, for a surface that scrolls by itself. */
	readonly fillScreen?: boolean;
	readonly onNavigate: (path: string) => void;
	readonly children: ReactNode;
}

interface NavItem {
	readonly id: PrimaryDestination;
	readonly label: string;
	readonly href: string;
	readonly Icon: typeof Bell;
	readonly badgeCount?: number;
}

function isPlainLeftClick(event: MouseEvent<HTMLAnchorElement>): boolean {
	return (
		event.button === 0 &&
		!event.metaKey &&
		!event.altKey &&
		!event.ctrlKey &&
		!event.shiftKey
	);
}

/**
 * Phone-first application shell with Environment status chips and bottom navigation.
 *
 * All data arrives via props so a later Tauri shell can reuse this layout directly.
 */
export function AppShell({
	activeDestination,
	environments,
	pendingNeedsYouCount,
	showNavigation,
	fillScreen = false,
	onNavigate,
	children,
}: AppShellProps) {
	const navItems: NavItem[] = [
		{
			id: "needs_you",
			label: "Needs you",
			href: "/needs-you",
			Icon: Bell,
			badgeCount: pendingNeedsYouCount > 0 ? pendingNeedsYouCount : undefined,
		},
		{
			id: "threads",
			label: "Threads",
			href: "/threads",
			Icon: MessageSquare,
		},
		{
			id: "browser",
			label: "This browser",
			href: "/browser",
			Icon: Smartphone,
		},
	];

	return (
		<div
			className={cn(
				"flex flex-col bg-background text-foreground",
				fillScreen ? "h-dvh" : "min-h-dvh",
			)}
		>
			<header className="sticky top-0 z-10 border-b border-border bg-background/95 backdrop-blur">
				<div className="mx-auto flex w-full max-w-6xl flex-wrap items-center justify-between gap-2 px-4 py-2.5">
					<span className="shrink-0 text-sm font-semibold tracking-tight">
						Stead
					</span>
					{environments.length > 0 ? (
						<section
							aria-label="Environments"
							className="flex min-w-0 max-w-full flex-wrap items-center gap-1.5"
						>
							{environments.map((env) => (
								<ConnectionChip
									key={env.entry.environmentId}
									name={env.entry.name}
									state={env.state}
								/>
							))}
						</section>
					) : null}
				</div>
			</header>

			<main className="mx-auto flex min-h-0 w-full max-w-6xl flex-1 flex-col">
				{children}
			</main>

			{showNavigation ? (
				<nav
					aria-label="Primary"
					className="sticky bottom-0 z-10 border-t border-border bg-background/95 pb-[env(safe-area-inset-bottom)] backdrop-blur"
				>
					<div className="mx-auto grid max-w-6xl grid-cols-3">
						{navItems.map(({ id, label, href, Icon, badgeCount }) => {
							const active = activeDestination === id;
							return (
								<a
									key={id}
									href={href}
									aria-current={active ? "page" : undefined}
									onClick={(event) => {
										if (isPlainLeftClick(event)) {
											event.preventDefault();
											onNavigate(href);
										}
									}}
									className={cn(
										"flex min-h-14 flex-col items-center justify-center gap-1 px-2 py-2 text-xs font-medium transition-colors",
										active
											? "text-foreground"
											: "text-muted-foreground hover:text-foreground",
									)}
								>
									<span className="relative inline-flex items-center gap-1">
										<Icon aria-hidden="true" className="size-4" />
										{badgeCount !== undefined ? (
											<Badge
												variant="default"
												className="h-4 min-w-4 px-1 text-[10px] leading-none"
											>
												{badgeCount}
											</Badge>
										) : null}
									</span>
									<span>{label}</span>
								</a>
							);
						})}
					</div>
				</nav>
			) : null}
		</div>
	);
}
