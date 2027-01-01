import type { Upgrade } from "@stead/client";
import type { ConnectionState } from "../connections.ts";
import { cn } from "../lib/utils.ts";
import { Badge, type BadgeProps } from "./ui/badge.tsx";

export interface ConnectionChipProps {
	readonly name: string;
	readonly state: ConnectionState;
	readonly className?: string;
}

function upgradeInstruction(upgrade: Upgrade): string {
	switch (upgrade) {
		case "client":
			return "Upgrade app";
		case "server":
			return "Upgrade Steady";
		case "either":
			return "Upgrade either";
	}
}

function chipPresentation(state: ConnectionState): {
	variant: BadgeProps["variant"];
	dotClass: string;
	statusText: string;
	detail?: string;
} {
	switch (state.kind) {
		case "connecting":
			return {
				variant: "secondary",
				dotClass: "bg-muted-foreground animate-pulse",
				statusText: "Connecting",
			};
		case "connected":
			return {
				variant: "success",
				dotClass: "bg-success",
				statusText: "Connected",
			};
		case "offline":
			return {
				variant: "destructive",
				dotClass: "bg-destructive",
				statusText: "Offline",
				detail: state.error,
			};
		case "mismatched":
			return {
				variant: "warning",
				dotClass: "bg-warning",
				statusText: "Mismatched",
				detail:
					state.reason === "major_mismatch"
						? `Protocol mismatch (${upgradeInstruction(state.upgrade)})`
						: upgradeInstruction(state.upgrade),
			};
	}
}

/** Status chip displaying one paired Environment's live connection state. */
export function ConnectionChip({
	name,
	state,
	className,
}: ConnectionChipProps) {
	const { variant, dotClass, statusText, detail } = chipPresentation(state);
	return (
		<Badge
			variant={variant}
			role="status"
			data-state={state.kind}
			className={cn(
				"min-w-0 max-w-full justify-start overflow-hidden gap-1.5 py-1 text-xs",
				className,
			)}
		>
			<span
				aria-hidden="true"
				className={cn("size-2 shrink-0 rounded-full", dotClass)}
			/>
			<span className="max-w-40 shrink-0 truncate font-semibold">{name}</span>
			<span aria-hidden="true" className="shrink-0 opacity-60">
				·
			</span>
			<span className="shrink-0">{statusText}</span>
			{detail !== undefined && detail.length > 0 ? (
				<>
					<span aria-hidden="true" className="shrink-0 opacity-60">
						·
					</span>
					<span className="min-w-0 truncate font-normal">{detail}</span>
				</>
			) : null}
		</Badge>
	);
}
