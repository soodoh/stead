/** Placeholder screen for browser-local Environments and Notifications (`/browser`). */
export function BrowserScreen() {
	return (
		<section className="flex flex-1 flex-col gap-6 p-4">
			<h1 className="text-xl font-semibold tracking-tight">This browser</h1>
			<div className="grid gap-4 sm:grid-cols-2">
				<div className="rounded-lg border border-border bg-card p-4 text-card-foreground">
					<h2 className="text-sm font-semibold">Environments</h2>
					<p className="mt-1 text-sm text-muted-foreground">
						Paired Environments and pairing shortcuts will appear here.
					</p>
				</div>
				<div className="rounded-lg border border-border bg-card p-4 text-card-foreground">
					<h2 className="text-sm font-semibold">Notifications</h2>
					<p className="mt-1 text-sm text-muted-foreground">
						Web Push settings for this browser will appear here.
					</p>
				</div>
			</div>
		</section>
	);
}
