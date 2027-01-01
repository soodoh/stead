export interface ThreadsScreenProps {
	/** Renders as a secondary heading when shown beside a Conversation on tablet+ screens. */
	readonly asSidebar?: boolean;
}

/** Placeholder screen for the Thread list (`/threads` and tablet split-pane sidebar). */
export function ThreadsScreen({ asSidebar = false }: ThreadsScreenProps) {
	return (
		<div className="flex flex-1 flex-col gap-3 p-4">
			{asSidebar ? (
				<h2 className="text-base font-semibold tracking-tight">Threads</h2>
			) : (
				<h1 className="text-xl font-semibold tracking-tight">Threads</h1>
			)}
			<p className="text-sm text-muted-foreground">
				Threads across connected Environments will appear here.
			</p>
		</div>
	);
}
