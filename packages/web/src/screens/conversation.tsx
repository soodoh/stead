import { ArrowLeft } from "lucide-react";
import { Button } from "../components/ui/button.tsx";

export interface ConversationScreenProps {
	readonly environmentId: string;
	readonly threadId: string;
	readonly itemId?: string;
	readonly onBack: () => void;
}

/** Placeholder screen for a Thread conversation (`/e/<env>/t/<thread>`). */
export function ConversationScreen({
	environmentId,
	threadId,
	itemId,
	onBack,
}: ConversationScreenProps) {
	return (
		<section className="flex flex-1 flex-col gap-3 p-4">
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
			<dl className="grid gap-1 text-sm text-muted-foreground">
				<div>
					<dt className="inline font-medium text-foreground">Environment: </dt>
					<dd className="inline font-mono">{environmentId}</dd>
				</div>
				<div>
					<dt className="inline font-medium text-foreground">Thread: </dt>
					<dd className="inline font-mono">{threadId}</dd>
				</div>
				{itemId !== undefined ? (
					<div>
						<dt className="inline font-medium text-foreground">Item: </dt>
						<dd className="inline font-mono">{itemId}</dd>
					</div>
				) : null}
			</dl>
		</section>
	);
}
