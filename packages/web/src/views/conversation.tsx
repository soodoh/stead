import type { Cursor, Item, ThreadParent } from "@stead/client";
import {
	memo,
	useCallback,
	useEffect,
	useMemo,
	useRef,
	useState,
	useSyncExternalStore,
} from "react";
import {
	type ContextUsage,
	ThreadHeader,
} from "../components/thread-header.tsx";
import { isShownItem, ThreadItem } from "../components/thread-items.tsx";
import { Button } from "../components/ui/button.tsx";
import { gitStatus, projectName, threadSummary } from "../records.ts";
import { useAppStore, useEnvironment } from "../store.ts";
import {
	EMPTY_THREAD_LOG_VIEW,
	type ThreadLogSubscription,
} from "../thread-log-subscription.ts";
import { useLogScroll } from "./log-scroll.ts";

/** How long a new head has shown before the Thread is marked as read up to it. */
const READ_AFTER_MS = 500;

const subscribeToNothing = () => () => {};
const noLog = () => EMPTY_THREAD_LOG_VIEW;

/** Subscribes to the Thread's log for as long as this conversation is open. */
function useThreadLog(environmentId: string, threadId: string) {
	const store = useAppStore();
	const [subscription, setSubscription] = useState<ThreadLogSubscription>();
	useEffect(() => {
		const opened = store.openThreadLog(environmentId, threadId);
		setSubscription(opened);
		return () => opened?.close();
	}, [store, environmentId, threadId]);
	const view = useSyncExternalStore(
		subscription?.subscribe ?? subscribeToNothing,
		subscription?.getSnapshot ?? noLog,
	);
	const loadOlder = useCallback(
		() => subscription?.loadOlder(),
		[subscription],
	);
	return { ...view, loadOlder };
}

/**
 * The Run and Step that started the Thread. Only the Thread itself says, not its index record,
 * and what started a Thread never changes, so it is asked for once.
 */
function useRunOrigin(
	environmentId: string,
	threadId: string,
	connected: boolean,
) {
	const store = useAppStore();
	const asked = useRef(false);
	const [parent, setParent] = useState<ThreadParent>();
	useEffect(() => {
		if (!connected || asked.current) {
			return;
		}
		asked.current = true;
		store.request(environmentId, { type: "thread_list" }).then(
			(outcome) => {
				if (outcome.ok && outcome.result.type === "thread_list") {
					const thread = outcome.result.threads.find(
						(candidate) => candidate.id === threadId,
					);
					setParent(thread?.parent ?? undefined);
				}
			},
			// The Environment stopped for good: its chip says why.
			() => {},
		);
	}, [store, environmentId, threadId, connected]);
	return parent?.type === "step"
		? { runId: parent.run_id, step: parent.step }
		: undefined;
}

function subscribeToVisibility(listener: () => void): () => void {
	document.addEventListener("visibilitychange", listener);
	return () => document.removeEventListener("visibilitychange", listener);
}
const isPageVisible = () => document.visibilityState !== "hidden";

/**
 * Moves the shared read watermark up to the head while that is on screen. A log that streams
 * is marked no more often than every `READ_AFTER_MS`.
 */
function useReadWatermark(
	environmentId: string,
	threadId: string,
	head: Cursor | undefined,
	readSeq: number | undefined,
	onScreen: boolean,
): void {
	const store = useAppStore();
	const visible = useSyncExternalStore(subscribeToVisibility, isPageVisible);
	const [marked, setMarked] = useState<Cursor>();
	const latest = useRef(head);
	latest.current = head;
	// A log that was restored has a new epoch, and what was marked before says nothing of it.
	const markedSeq =
		head !== undefined && marked?.epoch === head.epoch ? marked.seq : 0;
	// The seq read so far, while there is more than that on screen. It changes with every mark,
	// which starts the next wait if the head has already moved on.
	const unreadAfter =
		visible &&
		onScreen &&
		head !== undefined &&
		readSeq !== undefined &&
		head.seq > Math.max(readSeq, markedSeq)
			? Math.max(readSeq, markedSeq)
			: undefined;
	useEffect(() => {
		if (unreadAfter === undefined) {
			return;
		}
		const timer = setTimeout(() => {
			const at = latest.current;
			if (at === undefined) {
				return;
			}
			setMarked(at);
			store
				.request(environmentId, {
					type: "thread_mark_read",
					thread_id: threadId,
					seq: at.seq,
				})
				.catch(() => {});
		}, READ_AFTER_MS);
		return () => clearTimeout(timer);
	}, [unreadAfter, store, environmentId, threadId]);
}

/** The latest size of the Thread's own context window, not a Subagent's. */
function contextUsage(items: readonly Item[]): ContextUsage | undefined {
	const item = items.findLast(
		(candidate) =>
			candidate.type === "context_usage" &&
			candidate.scope == null &&
			candidate.rewound_by == null,
	);
	return item?.type === "context_usage"
		? {
				usedTokens: item.used_tokens,
				windowTokens: item.window_tokens ?? undefined,
			}
		: undefined;
}

export interface ConversationViewProps {
	readonly environmentId: string;
	readonly threadId: string;
	/** The item to open at, instead of the latest. */
	readonly itemId?: string;
	readonly onBack: () => void;
}

/**
 * One Thread's conversation (`/e/<env>/t/<thread>`). Give it a `key` of the Thread, so that
 * another one starts afresh.
 */
export const ConversationView = memo(function ConversationView({
	environmentId,
	threadId,
	itemId,
	onBack,
}: ConversationViewProps) {
	const environment = useEnvironment(environmentId);
	const { log, hasOlder, loadingOlder, pageError, error, loadOlder } =
		useThreadLog(environmentId, threadId);
	const connected = environment?.state.kind === "connected";
	const runOrigin = useRunOrigin(environmentId, threadId, connected);

	const items = log?.items;
	const shown = useMemo(() => items?.filter(isShownItem), [items]);
	const context = useMemo(
		() => (items === undefined ? undefined : contextUsage(items)),
		[items],
	);
	const { scroller, onScroll, showsHead } = useLogScroll({
		items,
		targetId: itemId,
		hasOlder,
		loadingOlder,
		pageFailed: pageError !== undefined,
		loadOlder,
	});

	const index = environment?.index;
	const thread = index && threadSummary(index, threadId);
	const git = index && gitStatus(index, threadId);
	useReadWatermark(
		environmentId,
		threadId,
		log?.cursor,
		thread?.readSeq,
		connected && showsHead,
	);

	let emptyText: string | undefined;
	if (environment === undefined) {
		emptyText = "This browser isn't paired with this Thread's Environment.";
	} else if (error !== undefined) {
		emptyText = `Couldn't open this Thread: ${error}`;
	} else if (shown === undefined) {
		const { kind } = environment.state;
		emptyText =
			kind === "offline" || kind === "mismatched"
				? `Not connected to ${environment.entry.name}.`
				: "Loading…";
	} else if (shown.length === 0 && !hasOlder) {
		emptyText = "Nothing here yet.";
	}

	return (
		<section className="flex min-h-0 min-w-0 flex-1 flex-col">
			<ThreadHeader
				title={thread?.title ?? "Untitled Thread"}
				environment={environment?.entry.name ?? environmentId}
				project={
					thread?.projectId === undefined || index === undefined
						? undefined
						: projectName(index, thread.projectId)
				}
				branch={git?.branch ?? undefined}
				pullRequest={git?.pull_request ?? undefined}
				runOrigin={runOrigin}
				context={context}
				onBack={onBack}
			/>
			<div
				ref={scroller}
				onScroll={onScroll}
				data-testid="thread-log"
				// The browser's own anchoring would move the place a second time.
				className="relative min-h-0 flex-1 overflow-y-auto overflow-x-hidden [overflow-anchor:none]"
			>
				<div className="flex flex-col gap-3 p-4">
					{loadingOlder ? (
						<p className="text-center text-xs text-muted-foreground">
							Loading older items…
						</p>
					) : null}
					{pageError !== undefined ? (
						<div className="flex flex-col items-center gap-1 text-xs">
							<p className="text-destructive">
								Couldn't load older items: {pageError}
							</p>
							<Button variant="outline" size="sm" onClick={loadOlder}>
								Try again
							</Button>
						</div>
					) : null}
					{emptyText !== undefined ? (
						<p className="text-sm text-muted-foreground">{emptyText}</p>
					) : null}
					<ol aria-label="Conversation items" className="flex flex-col gap-3">
						{shown?.map((item) => (
							<ThreadItem key={item.id} item={item} />
						))}
					</ol>
				</div>
			</div>
		</section>
	);
});
