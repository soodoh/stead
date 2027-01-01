export interface NeedsYouViewProps {
	readonly environmentId?: string;
	readonly recordId?: string;
	readonly pendingCount: number;
}

/** Placeholder View for Needs you (`/needs-you` and `/needs-you/<env>/<record>`). */
export function NeedsYouView({
	environmentId,
	recordId,
	pendingCount,
}: NeedsYouViewProps) {
	if (environmentId !== undefined && recordId !== undefined) {
		return (
			<section className="flex min-w-0 flex-1 flex-col gap-3 p-4">
				<h1 className="text-xl font-semibold tracking-tight">Needs you item</h1>
				<p className="text-sm text-muted-foreground">
					Environment{" "}
					<code className="break-all font-mono">{environmentId}</code> · Record{" "}
					<code className="break-all font-mono">{recordId}</code>
				</p>
			</section>
		);
	}

	return (
		<section className="flex flex-1 flex-col gap-3 p-4">
			<h1 className="text-xl font-semibold tracking-tight">Needs you</h1>
			<p className="text-sm text-muted-foreground">
				{pendingCount > 0
					? `${pendingCount} pending item${pendingCount === 1 ? "" : "s"} waiting across connected Environments.`
					: "Nothing is waiting on you right now."}
			</p>
		</section>
	);
}
