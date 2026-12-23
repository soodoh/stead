import { describe, expect, test } from "bun:test";
import { ThreadLogCache } from "../src/cache.ts";
import { fold } from "../src/fold.ts";
import type { Cursor, Entry, Item } from "../src/generated/protocol.ts";
import type { ThreadLogState } from "../src/session.ts";

const THREAD_A = "01KCRT0000THREAD0000000001";
const THREAD_B = "01KCRT0000THREAD0000000002";
const EPOCH_1 = "01KCRT0000EP0CH00000000001";
const EPOCH_2 = "01KCRT0000EP0CH00000000002";
const TIMESTAMP = "2026-12-18T09:30:00.000Z";

function state(
	subscriptionId: number,
	seq: number,
	hasSnapshotBase: boolean,
	isTailWindow = false,
): ThreadLogState {
	return {
		threadId: THREAD_A,
		subscriptionId,
		cursor: { epoch: EPOCH_1, seq },
		items: [assistantItem("m1", `v${seq}`)],
		hasSnapshotBase,
		isTailWindow,
	};
}

function assistantItem(id: string, text: string): Item {
	return {
		id,
		session_index: 0,
		origin: "live",
		type: "assistant_message",
		text,
	};
}

function appendEntry(seq: number, itemId: string, text: string): Entry {
	return {
		seq,
		timestamp: TIMESTAMP,
		body: {
			type: "patch",
			item_id: itemId,
			patch: { type: "append_text", text },
		},
	};
}

describe("ThreadLogCache (external store)", () => {
	test("starts empty and returns the exact same snapshot reference between changes", () => {
		const cache = new ThreadLogCache();
		// Works when methods are passed unbound, as React's useSyncExternalStore does.
		const { subscribe, getSnapshot } = cache;

		const snap1 = getSnapshot();
		const snap2 = getSnapshot();
		expect(snap1).toBe(snap2);
		expect(snap1.threads.size).toBe(0);
		expect(snap1.subscriptions.size).toBe(0);

		let calls = 0;
		const unsub = subscribe(() => {
			calls++;
		});
		expect(getSnapshot()).toBe(snap1);
		expect(calls).toBe(0);

		// Removing a non-existent subscription does not change snapshot or notify.
		cache.removeSubscription(99);
		expect(getSnapshot()).toBe(snap1);
		expect(calls).toBe(0);

		unsub();
		unsub(); // idempotent
	});

	test("notifies subscribers on each change and returns a new snapshot object while keeping prior snapshots immutable", () => {
		const cache = new ThreadLogCache();
		const { subscribe, getSnapshot } = cache;

		const seen: Array<ReturnType<typeof getSnapshot>> = [];
		const unsub = subscribe(() => {
			seen.push(getSnapshot());
		});

		const initialSnap = getSnapshot();
		const cursor1: Cursor = { epoch: EPOCH_1, seq: 1 };
		const items1 = [assistantItem("m1", "Hel")];
		cache.syncSubscription({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: cursor1,
			items: items1,
			hasSnapshotBase: true,
			isTailWindow: false,
		});

		const afterSnapshot = getSnapshot();
		expect(afterSnapshot).not.toBe(initialSnap);
		expect(getSnapshot()).toBe(afterSnapshot);
		expect(seen).toEqual([afterSnapshot]);
		expect(afterSnapshot.threads.get(THREAD_A)).toEqual({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: cursor1,
			items: items1,
			hasSnapshotBase: true,
			isTailWindow: false,
		});

		// Syncing identical state is a no-op: no notification, same snapshot ref.
		cache.syncSubscription({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: cursor1,
			items: items1,
			hasSnapshotBase: true,
			isTailWindow: false,
		});
		expect(getSnapshot()).toBe(afterSnapshot);
		expect(seen).toHaveLength(1);

		// Folded update produces a new snapshot and leaves prior snapshot intact.
		const cursor2: Cursor = { epoch: EPOCH_1, seq: 2 };
		const items2 = fold(items1, appendEntry(2, "m1", "lo"));
		cache.syncSubscription({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: cursor2,
			items: items2,
			hasSnapshotBase: true,
			isTailWindow: false,
		});

		const afterEntry = getSnapshot();
		expect(afterEntry).not.toBe(afterSnapshot);
		expect(getSnapshot()).toBe(afterEntry);
		expect(seen).toHaveLength(2);
		expect(seen[1]).toBe(afterEntry);
		expect(afterEntry.threads.get(THREAD_A)?.items).toEqual([
			assistantItem("m1", "Hello"),
		]);
		// Prior snapshot was NOT mutated.
		expect(afterSnapshot.threads.get(THREAD_A)?.items).toEqual([
			assistantItem("m1", "Hel"),
		]);

		// Unsubscribing stops further notifications.
		unsub();
		cache.removeSubscription(1);
		expect(seen).toHaveLength(2);
		expect(getSnapshot().threads.get(THREAD_A)).toBeUndefined();
	});

	test("per-thread store notifies only when its thread changes and preserves reference stability across unrelated thread updates", () => {
		const cache = new ThreadLogCache();
		const storeA = cache.thread(THREAD_A);
		const storeB = cache.thread(THREAD_B);
		const { subscribe: subA, getSnapshot: getA } = storeA;
		const { subscribe: subB, getSnapshot: getB } = storeB;

		let callsA = 0;
		let callsB = 0;
		const unsubA = subA(() => {
			callsA++;
		});
		const unsubB = subB(() => {
			callsB++;
		});

		expect(getA()).toBeUndefined();
		expect(getB()).toBeUndefined();

		cache.syncSubscription({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: { epoch: EPOCH_1, seq: 1 },
			items: [assistantItem("a1", "Hi")],
			hasSnapshotBase: true,
			isTailWindow: false,
		});
		expect(callsA).toBe(1);
		expect(callsB).toBe(0);
		const snapA1 = getA();
		expect(snapA1).toBeDefined();
		expect(getA()).toBe(snapA1);

		// Updating Thread B must NOT notify Thread A or change Thread A's snapshot reference.
		cache.syncSubscription({
			threadId: THREAD_B,
			subscriptionId: 2,
			cursor: { epoch: EPOCH_2, seq: 1 },
			items: [assistantItem("b1", "Hey")],
			hasSnapshotBase: true,
			isTailWindow: false,
		});
		expect(callsA).toBe(1);
		expect(callsB).toBe(1);
		expect(getA()).toBe(snapA1);

		// Removing Thread B must NOT notify Thread A.
		cache.removeSubscription(2);
		expect(callsA).toBe(1);
		expect(callsB).toBe(2);
		expect(getB()).toBeUndefined();
		expect(getA()).toBe(snapA1);

		// Removing Thread A notifies Thread A.
		cache.removeSubscription(1);
		expect(callsA).toBe(2);
		expect(getA()).toBeUndefined();

		unsubA();
		unsubB();
	});

	test("an unsynced second subscription does not clobber an already-synced thread, and removal falls back cleanly", () => {
		const cache = new ThreadLogCache();
		const threadStore = cache.thread(THREAD_A);
		let threadNotifies = 0;
		const unsub = threadStore.subscribe(() => {
			threadNotifies++;
		});

		cache.syncSubscription({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: { epoch: EPOCH_1, seq: 2 },
			items: [assistantItem("m1", "v1")],
			hasSnapshotBase: true,
			isTailWindow: false,
		});
		const syncedSnap = threadStore.getSnapshot();
		expect(threadNotifies).toBe(1);

		// Opening a second subscription without a cursor yet must NOT clobber or notify thread A.
		cache.syncSubscription({
			threadId: THREAD_A,
			subscriptionId: 2,
			cursor: undefined,
			items: [],
			hasSnapshotBase: false,
			isTailWindow: false,
		});
		expect(threadStore.getSnapshot()).toBe(syncedSnap);
		expect(threadNotifies).toBe(1);

		// Once subscription 2 receives its snapshot, thread A still shows subscription 1.
		cache.syncSubscription(state(2, 3, true));
		expect(threadStore.getSnapshot()).toBe(syncedSnap);
		expect(threadNotifies).toBe(1);
		expect(cache.getSubscription(1)?.items).toEqual([
			assistantItem("m1", "v1"),
		]);
		expect(cache.getSubscription(2)).toEqual(state(2, 3, true));

		// Removing subscription 1 falls back to remaining subscription 2.
		cache.removeSubscription(1);
		expect(cache.getThread(THREAD_A)).toEqual(state(2, 3, true));

		// Removing the last subscription clears the thread from the cache.
		cache.removeSubscription(2);
		expect(cache.getThread(THREAD_A)).toBeUndefined();
		unsub();
	});

	test("a subscription with a snapshot base takes over from a cursor-resumed one, live and on removal", () => {
		const cache = new ThreadLogCache();
		cache.syncSubscription(state(1, 5, false));
		cache.syncSubscription(state(2, 4, false));
		expect(cache.getThread(THREAD_A)?.subscriptionId).toBe(1);

		cache.syncSubscription(state(3, 4, true));
		expect(cache.getThread(THREAD_A)?.subscriptionId).toBe(3);

		cache.syncSubscription(state(4, 4, true));
		cache.removeSubscription(3);
		expect(cache.getThread(THREAD_A)?.subscriptionId).toBe(4);
	});

	test("a whole Thread log takes over from a tail window, live and on removal", () => {
		const cache = new ThreadLogCache();
		const represented = () => cache.getThread(THREAD_A)?.subscriptionId;
		cache.syncSubscription(state(1, 5, true, true));
		cache.syncSubscription(state(2, 5, true, true));
		cache.syncSubscription(state(3, 5, true));
		expect(represented()).toBe(3);

		cache.syncSubscription(state(4, 5, true));
		cache.removeSubscription(3);
		expect(represented()).toBe(4);

		cache.syncSubscription(state(5, 5, false));
		cache.removeSubscription(4);
		expect(represented()).toBe(1);
	});

	test("handles listener unsubscribe and re-subscribe safely during notification", () => {
		const cache = new ThreadLogCache();
		let secondCalled = 0;
		let lateCalled = 0;

		let unsubSecond: (() => void) | undefined;
		cache.subscribe(() => {
			unsubSecond?.();
			cache.subscribe(() => {
				lateCalled++;
			});
		});
		unsubSecond = cache.subscribe(() => {
			secondCalled++;
		});

		cache.syncSubscription({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: { epoch: EPOCH_1, seq: 1 },
			items: [],
			hasSnapshotBase: true,
			isTailWindow: false,
		});
		// Second listener was unsubscribed by the first; late listener was added during this notify.
		expect(secondCalled).toBe(0);
		expect(lateCalled).toBe(0);

		// Next change notifies the late listener.
		cache.removeSubscription(1);
		expect(lateCalled).toBe(1);
	});
});
