import type { Item } from "@stead/client";
import { type RefObject, useLayoutEffect, useRef, useState } from "react";
import { isShownItem } from "../components/thread-items.tsx";

/** How near the top, in pixels, asks for older items. */
const NEAR_TOP = 200;
/** How near the bottom, in pixels, still shows the head. */
const NEAR_BOTTOM = 32;

function showsBottom(element: HTMLElement): boolean {
	const below = element.scrollHeight - element.scrollTop - element.clientHeight;
	return below <= NEAR_BOTTOM;
}

function rowOf(element: HTMLElement, itemId: string): HTMLElement | undefined {
	for (const row of element.querySelectorAll<HTMLElement>("[data-item-id]")) {
		if (row.dataset.itemId === itemId) {
			return row;
		}
	}
	return undefined;
}

/**
 * The id of the row that stands for the item `targetId`, or `undefined` while it isn't held.
 * A Subagent's items are under its start, and a boundary has the row that follows it.
 */
function rowIdFor(
	items: readonly Item[],
	targetId: string,
): string | undefined {
	let item = items.find((candidate) => candidate.id === targetId);
	while (item?.scope != null) {
		const scope: string = item.scope;
		item = items.find(
			(candidate) =>
				candidate.type === "subagent_started" &&
				candidate.subagent_id === scope,
		);
	}
	if (item === undefined) {
		return undefined;
	}
	const at = items.indexOf(item);
	return (
		items.slice(at).find(isShownItem) ??
		items.slice(0, at).findLast(isShownItem)
	)?.id;
}

export interface LogScrollOptions {
	/** Every item held, or `undefined` before the first snapshot. */
	readonly items: readonly Item[] | undefined;
	/** The item to open at, instead of the latest. */
	readonly targetId: string | undefined;
	readonly hasOlder: boolean;
	readonly loadingOlder: boolean;
	readonly pageFailed: boolean;
	readonly loadOlder: () => void;
}

export interface LogScroll {
	readonly scroller: RefObject<HTMLDivElement | null>;
	readonly onScroll: () => void;
	/** Whether the head of the log is on screen. */
	readonly showsHead: boolean;
}

/**
 * Keeps a conversation's place: it opens at the latest items or at `targetId`, follows new ones
 * while the bottom shows, stays put when older ones arrive above, and asks for those near the top.
 */
export function useLogScroll({
	items,
	targetId,
	hasOlder,
	loadingOlder,
	pageFailed,
	loadOlder,
}: LogScrollOptions): LogScroll {
	const scroller = useRef<HTMLDivElement>(null);
	/** The target that the View has been put at: `""` for the latest items. */
	const placedAt = useRef<string>(undefined);
	const follows = useRef(true);
	/** The first row, and where it was, to hold it still when something arrives above it. */
	const anchor = useRef<{ id: string; top: number }>(undefined);
	const [showsHead, setShowsHead] = useState(false);

	const canLoad = hasOlder && !loadingOlder && !pageFailed;

	useLayoutEffect(() => {
		const element = scroller.current;
		if (element === null || items === undefined) {
			return;
		}
		const wanted = targetId ?? "";
		if (placedAt.current !== wanted) {
			const rowId =
				targetId === undefined ? undefined : rowIdFor(items, targetId);
			const row = rowId === undefined ? undefined : rowOf(element, rowId);
			if (row !== undefined) {
				row.scrollIntoView({ block: "start" });
				follows.current = showsBottom(element);
			} else if (targetId !== undefined && hasOlder) {
				// After a page failed it waits by the reason, to be asked to try again.
				follows.current = false;
				setShowsHead(false);
				if (!pageFailed) {
					loadOlder();
				}
				return;
			} else {
				element.scrollTop = element.scrollHeight;
				follows.current = true;
			}
			placedAt.current = wanted;
		} else if (follows.current) {
			element.scrollTop = element.scrollHeight;
		} else if (anchor.current !== undefined) {
			const row = rowOf(element, anchor.current.id);
			if (row !== undefined) {
				element.scrollTop += row.offsetTop - anchor.current.top;
			}
		}

		const first = element.querySelector<HTMLElement>("[data-item-id]");
		anchor.current =
			first?.dataset.itemId === undefined
				? undefined
				: { id: first.dataset.itemId, top: first.offsetTop };
		setShowsHead(follows.current);
		// A page that doesn't fill the screen leaves nothing to scroll for the next one. Without a
		// height there is no screen to fill.
		if (canLoad && element.clientHeight > 0 && element.scrollTop < NEAR_TOP) {
			loadOlder();
		}
	});

	const onScroll = () => {
		const element = scroller.current;
		if (element === null || placedAt.current === undefined) {
			return;
		}
		follows.current = showsBottom(element);
		setShowsHead(follows.current);
		if (canLoad && element.scrollTop < NEAR_TOP) {
			loadOlder();
		}
	};

	// Rows also grow without a render here, as when a code block is highlighted, and the
	// phone's keyboard shrinks the screen.
	useLayoutEffect(() => {
		const element = scroller.current;
		const content = element?.firstElementChild;
		if (!element || !content || typeof ResizeObserver === "undefined") {
			return;
		}
		const observer = new ResizeObserver(() => {
			if (follows.current && placedAt.current !== undefined) {
				element.scrollTop = element.scrollHeight;
			}
		});
		observer.observe(element);
		observer.observe(content);
		return () => observer.disconnect();
	}, []);

	return { scroller, onScroll, showsHead };
}
