import { ArrowLeft } from "lucide-react";
import { Button } from "../components/ui/button.tsx";

export interface ConversationViewProps {
	readonly environmentId: string;
	readonly threadId: string;
	readonly itemId?: string;
	readonly onBack: () => void;
}

/** Placeholder View for a Thread conversation (`/e/<env>/t/<thread>`). */
export function ConversationView({
	environmentId,
	threadId,
	itemId,
	onBack,
}: ConversationViewProps) {
	return (
		<section className="flex min-w-0 flex-1 flex-col gap-3 p-4">
			<div className="flex items-center gap-2">
				<Button
					variant="ghost"
					size="sm"
					onClick={onBack}
					className="md:hidden"
				>
					<ArrowLeft aria-hidden="true" className="size-4" />
					Threads
				</Button>
				<h1 className="text-xl font-semibold tracking-tight">Conversation</h1>
			</div>
			<dl className="grid min-w-0 gap-1 text-sm text-muted-foreground">
				<div className="min-w-0">
					<dt className="inline font-medium text-foreground">Environment: </dt>
					<dd className="inline break-all font-mono">{environmentId}</dd>
				</div>
				<div className="min-w-0">
					<dt className="inline font-medium text-foreground">Thread: </dt>
					<dd className="inline break-all font-mono">{threadId}</dd>
				</div>
				{itemId !== undefined ? (
					<div className="min-w-0">
						<dt className="inline font-medium text-foreground">Item: </dt>
						<dd className="inline break-all font-mono">{itemId}</dd>
					</div>
				) : null}
			</dl>
		</section>
	);
}
