import type {
	Client,
	ClientEvent,
	ExternalStore,
	ExternalStoreListener,
	SubscriptionId,
	ThreadId,
	ThreadLogState,
} from "@stead/client";

/** How many items a conversation opens with, and how many each older page asks for. */
export const THREAD_LOG_TAIL = 100;

/** One open conversation's view of its Thread log. */
export interface ThreadLogView {
	/** `undefined` until the first snapshot has arrived. */
	readonly log: ThreadLogState | undefined;
	/** Whether the log may have items before the oldest held. */
	readonly hasOlder: boolean;
	readonly loadingOlder: boolean;
	/** Why Steady refused the last page of older items. */
	readonly pageError: string | undefined;
	/** Why Steady refused the subscription. */
	readonly error: string | undefined;
}

/** What a conversation shows before its first snapshot. */
export const EMPTY_THREAD_LOG_VIEW: ThreadLogView = {
	log: undefined,
	hasOlder: false,
	loadingOlder: false,
	pageError: undefined,
	error: undefined,
};

/** One conversation's subscription to a tail window of its Thread log. */
export interface ThreadLogSubscription extends ExternalStore<ThreadLogView> {
	/** Asks for the items before the oldest held, unless there are none or they are on the way. */
	loadOlder(): void;
	/** Ends the subscription. */
	close(): void;
}

/** A `ThreadLogSubscription` over one `Client`, fed the events of its subscription. */
export class ClientThreadLogSubscription implements ThreadLogSubscription {
	readonly subscriptionId: SubscriptionId;
	private readonly client: Client;
	private readonly onClose: () => void;
	private readonly listeners = new Set<ExternalStoreListener>();
	private closed = false;
	private view = EMPTY_THREAD_LOG_VIEW;

	constructor(client: Client, threadId: ThreadId, onClose: () => void) {
		this.client = client;
		this.onClose = onClose;
		this.subscriptionId = client.subscribeThreadLogTail(
			threadId,
			THREAD_LOG_TAIL,
		);
	}

	readonly subscribe = (listener: ExternalStoreListener): (() => void) => {
		this.listeners.add(listener);
		return () => {
			this.listeners.delete(listener);
		};
	};

	readonly getSnapshot = (): ThreadLogView => this.view;

	loadOlder(): void {
		const { log, hasOlder, loadingOlder } = this.view;
		if (this.closed || loadingOlder || !hasOlder || !log?.items.length) {
			return;
		}
		this.update({ loadingOlder: true, pageError: undefined });
		this.client.loadOlder(this.subscriptionId, THREAD_LOG_TAIL);
	}

	close(): void {
		if (this.closed) {
			return;
		}
		this.closed = true;
		this.listeners.clear();
		this.onClose();
		this.client.unsubscribe(this.subscriptionId);
	}

	/**
	 * Takes an event of the client's stream that names this subscription. The view moves only
	 * with these, not with the cache, so that its items and what is said of them agree.
	 */
	handleEvent(event: ClientEvent): void {
		switch (event.type) {
			case "thread_log_entry":
				this.update({});
				break;
			case "thread_log_snapshot":
				// A snapshot ends a load that was under way. Fewer items than the window holds are
				// all there are.
				this.update({
					hasOlder: event.items.length >= THREAD_LOG_TAIL,
					loadingOlder: false,
					pageError: undefined,
					error: undefined,
				});
				break;
			case "thread_log_page":
				this.update({ hasOlder: event.has_older, loadingOlder: false });
				break;
			case "thread_log_page_failed":
				this.update({ loadingOlder: false, pageError: event.error.message });
				break;
			case "subscribe_failed":
				this.update({ error: event.error.message });
				break;
		}
	}

	private update(changes: Partial<ThreadLogView>): void {
		const state = this.client.threadLog(this.subscriptionId);
		const next: ThreadLogView = {
			...this.view,
			...changes,
			log: state?.hasSnapshotBase ? state : undefined,
		};
		const keys = Object.keys(next) as (keyof ThreadLogView)[];
		if (keys.every((key) => next[key] === this.view[key])) {
			return;
		}
		this.view = next;
		for (const listener of [...this.listeners]) {
			listener();
		}
	}
}
