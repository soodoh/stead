export interface PairViewProps {
	readonly pairedCount: number;
}

/** Placeholder View for browser pairing (`/pair`). */
export function PairView({ pairedCount }: PairViewProps) {
	return (
		<section className="mx-auto flex w-full max-w-md flex-1 flex-col justify-center gap-3 p-4">
			<h1 className="text-xl font-semibold tracking-tight">
				Pair this browser
			</h1>
			<p className="text-sm text-muted-foreground">
				{pairedCount === 0
					? "No Environments are paired with this browser yet. Open a pairing link from `stead pair` to get started."
					: "Open a pairing link from `stead pair` to add another Environment."}
			</p>
		</section>
	);
}
