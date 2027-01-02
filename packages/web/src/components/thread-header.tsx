import type { PullRequestBadge } from "@stead/client";
import { ArrowLeft } from "lucide-react";
import type { ReactNode } from "react";
import { Badge } from "./ui/badge.tsx";
import { Button } from "./ui/button.tsx";

/** The tokens in a Thread's context window, and how many it holds if known. */
export interface ContextUsage {
	readonly usedTokens: number;
	readonly windowTokens: number | undefined;
}

export interface ThreadHeaderProps {
	readonly title: string;
	readonly environment: string;
	readonly project?: string;
	readonly branch?: string;
	readonly pullRequest?: PullRequestBadge;
	/** The Run and Step that started the Thread, for a workflow's. */
	readonly runOrigin?: { readonly runId: string; readonly step: string };
	readonly context?: ContextUsage;
	readonly onBack: () => void;
}

const COMPACT = new Intl.NumberFormat("en", {
	notation: "compact",
	maximumFractionDigits: 1,
});

function ContextMeter({ usedTokens, windowTokens }: ContextUsage) {
	if (windowTokens === undefined || windowTokens <= 0) {
		return <span>{COMPACT.format(usedTokens)} tokens</span>;
	}
	return (
		<span className="inline-flex items-center gap-1.5">
			<meter
				aria-label="Context window used"
				min={0}
				max={windowTokens}
				value={usedTokens}
				className="w-16"
			/>
			{COMPACT.format(usedTokens)} / {COMPACT.format(windowTokens)}
		</span>
	);
}

function Field({
	label,
	children,
}: {
	readonly label: string;
	readonly children: ReactNode;
}) {
	return (
		<div className="flex min-w-0 max-w-full items-center gap-1">
			<dt className="shrink-0">{label}</dt>
			<dd className="min-w-0 truncate font-medium text-foreground">
				{children}
			</dd>
		</div>
	);
}

/** What a conversation is: its Thread, where that runs and how full its context is. */
export function ThreadHeader({
	title,
	environment,
	project,
	branch,
	pullRequest,
	runOrigin,
	context,
	onBack,
}: ThreadHeaderProps) {
	return (
		<header className="flex min-w-0 flex-col gap-1 border-b border-border px-4 py-2">
			<div className="flex min-w-0 items-center gap-2">
				<Button
					variant="ghost"
					size="sm"
					onClick={onBack}
					className="md:hidden"
				>
					<ArrowLeft aria-hidden="true" className="size-4" />
					Threads
				</Button>
				<h1 className="min-w-0 truncate text-base font-semibold tracking-tight">
					{title}
				</h1>
			</div>
			<dl className="flex min-w-0 flex-wrap gap-x-3 gap-y-1 text-xs text-muted-foreground">
				<Field label="Environment">{environment}</Field>
				{project !== undefined ? (
					<Field label="Project">{project}</Field>
				) : null}
				{branch !== undefined ? <Field label="Branch">{branch}</Field> : null}
				{pullRequest !== undefined ? (
					<Field label="PR">
						<Badge variant="outline">
							#{pullRequest.number} {pullRequest.state}
						</Badge>
					</Field>
				) : null}
				{runOrigin !== undefined ? (
					<Field label="Run">
						{runOrigin.runId} · step {runOrigin.step}
					</Field>
				) : null}
				{context !== undefined ? (
					<Field label="Context">
						<ContextMeter {...context} />
					</Field>
				) : null}
			</dl>
		</header>
	);
}
