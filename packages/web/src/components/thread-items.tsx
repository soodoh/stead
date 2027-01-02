import type { Attachment, Item, NoticeLevel } from "@stead/client";
import { ChevronRight, Paperclip } from "lucide-react";
import { memo, useState } from "react";
import { cn } from "../lib/utils.ts";
import { Markdown } from "./markdown.tsx";

type ItemOfKind<K extends Item["type"]> = Extract<Item, { type: K }>;

/** Kinds that mark where something happened in the log, with nothing of their own to show. */
const UNSHOWN: ReadonlySet<Item["type"]> = new Set([
	"turn_started",
	"turn_finished",
	"context_usage",
]);

/** Whether `item` has a row in the conversation. A Subagent's items are under its start. */
export function isShownItem(item: Item): boolean {
	return item.scope == null && !UNSHOWN.has(item.type);
}

function attachmentName(attachment: Attachment): string {
	return attachment.type === "path"
		? (attachment.path.split("/").pop() ?? attachment.path)
		: attachment.name;
}

function UserBubble({ item }: { readonly item: ItemOfKind<"user_message"> }) {
	return (
		<div className="ml-auto flex w-fit max-w-[85%] min-w-0 flex-col gap-1 rounded-xl bg-secondary px-3 py-2 text-sm text-secondary-foreground">
			<p className="whitespace-pre-wrap break-words">{item.text}</p>
			{item.attachments.length > 0 ? (
				<ul aria-label="Attachments" className="flex flex-wrap gap-1">
					{item.attachments.map((attachment, index) => (
						<li
							// biome-ignore lint/suspicious/noArrayIndexKey: a message's Attachments never change, and one file can be there twice.
							key={index}
							title={
								attachment.type === "path" ? attachment.path : attachment.name
							}
							className="flex max-w-full items-center gap-1 rounded-md border border-border bg-background px-2 py-0.5 text-xs"
						>
							<Paperclip aria-hidden="true" className="size-3 shrink-0" />
							<span className="truncate">{attachmentName(attachment)}</span>
						</li>
					))}
				</ul>
			) : null}
			{item.withdrawn ? (
				<p className="text-xs text-muted-foreground">Withdrawn</p>
			) : null}
		</div>
	);
}

/** The model's reasoning, folded until asked for. */
function Reasoning({ text }: { readonly text: string }) {
	const [open, setOpen] = useState(false);
	return (
		<div className="text-muted-foreground">
			<button
				type="button"
				aria-expanded={open}
				onClick={() => setOpen(!open)}
				className="flex items-center gap-1 text-xs font-medium"
			>
				<ChevronRight
					aria-hidden="true"
					className={cn("size-3 transition-transform", open && "rotate-90")}
				/>
				Reasoning
			</button>
			{open ? <Markdown text={text} /> : null}
		</div>
	);
}

const NOTICES: Record<NoticeLevel, { label: string; className: string }> = {
	info: { label: "Info", className: "border-border text-muted-foreground" },
	warning: { label: "Warning", className: "border-warning/40 bg-warning/15" },
	error: {
		label: "Error",
		className: "border-destructive/30 bg-destructive/15 text-destructive",
	},
};

/** What the kinds that the web UI doesn't render yet are called. */
const PLACEHOLDERS: Partial<Record<Item["type"], string>> = {
	tool_call: "Tool call",
	approval_request: "Approval request",
	question: "Question",
	plan: "Plan",
	todo_list: "To-do list",
	turn_diff: "Changes",
	subagent_started: "Subagent",
	handoff: "Handoff",
	rewind: "Rewind",
	fresh_session: "Fresh session",
	profile_changed: "Profile change",
	external_catch_up: "External catch-up",
	fork_origin: "Fork",
	thread_link: "Thread link",
};

function Placeholder({ label }: { readonly label: string }) {
	return (
		<p className="rounded-md border border-dashed border-border px-2 py-1 text-xs text-muted-foreground">
			{label}
		</p>
	);
}

function ItemBody({ item }: { readonly item: Item }) {
	switch (item.type) {
		case "user_message":
			return <UserBubble item={item} />;
		case "assistant_message":
			return <Markdown text={item.text} />;
		case "reasoning":
			return <Reasoning text={item.text} />;
		case "notice":
			return (
				<p
					data-level={item.level}
					className={cn(
						"whitespace-pre-wrap break-words rounded-md border px-2 py-1 text-xs",
						NOTICES[item.level].className,
					)}
				>
					<span className="font-semibold">{NOTICES[item.level].label}: </span>
					{item.text}
				</p>
			);
		case "unknown":
			return <Placeholder label={`Unsupported item: ${item.name}`} />;
		default:
			return <Placeholder label={PLACEHOLDERS[item.type] ?? item.type} />;
	}
}

/**
 * One row of the conversation. `fold` keeps the object of an item that didn't change, so the
 * other rows don't render again while one streams.
 */
export const ThreadItem = memo(function ThreadItem({
	item,
}: {
	readonly item: Item;
}) {
	return (
		<li data-item-id={item.id} className="min-w-0">
			<ItemBody item={item} />
		</li>
	);
});
