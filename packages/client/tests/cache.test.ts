import { describe, expect, test } from "bun:test";
import { ThreadLogCache } from "../src/cache.ts";
import type { Cursor, Entry, Item } from "../src/generated/protocol.ts";

const THREAD_A = "01KCRT0000THREAD0000000001";
const THREAD_B = "01KCRT0000THREAD0000000002";
const EPOCH_1 = "01KCRT0000EP0CH00000000001";
const EPOCH_2 = "01KCRT0000EP0CH00000000002";
const TIMESTAMP = "2026-12-18T09:30:00.000Z";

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
		cache.applySnapshot(1, THREAD_A, cursor1, [assistantItem("m1", "Hel")]);

		const afterSnapshot = getSnapshot();
		expect(afterSnapshot).not.toBe(initialSnap);
		expect(getSnapshot()).toBe(afterSnapshot);
		expect(seen).toEqual([afterSnapshot]);
		expect(afterSnapshot.threads.get(THREAD_A)).toEqual({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: cursor1,
			items: [assistantItem("m1", "Hel")],
		});

		// Duplicate entry (same epoch, seq <= committed) is a no-op: no notification, same snapshot ref.
		cache.applyEntry(1, THREAD_A, cursor1, appendEntry(1, "m1", "DUP"));
		expect(getSnapshot()).toBe(afterSnapshot);
		expect(seen).toHaveLength(1);

		// New entry folds in, updates snapshot, and leaves prior snapshot intact.
		const cursor2: Cursor = { epoch: EPOCH_1, seq: 2 };
		cache.applyEntry(1, THREAD_A, cursor2, appendEntry(2, "m1", "lo"));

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
		const storeA = cache.threadStore(THREAD_A);
		const storeB = cache.threadStore(THREAD_B);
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

		cache.applySnapshot(1, THREAD_A, { epoch: EPOCH_1, seq: 1 }, [
			assistantItem("a1", "Hi"),
		]);
		expect(callsA).toBe(1);
		expect(callsB).toBe(0);
		const snapA1 = getA();
		expect(snapA1).toBeDefined();
		expect(getA()).toBe(snapA1);

		// Updating Thread B must NOT notify Thread A or change Thread A's snapshot reference.
		cache.applySnapshot(2, THREAD_B, { epoch: EPOCH_2, seq: 1 }, [
			assistantItem("b1", "Hey"),
		]);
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

	test("handles multiple subscriptions to the same thread and falls back cleanly when one ends", () => {
		const cache = new ThreadLogCache();
		cache.applySnapshot(1, THREAD_A, { epoch: EPOCH_1, seq: 2 }, [
			assistantItem("m1", "v1"),
		]);
		cache.applySnapshot(2, THREAD_A, { epoch: EPOCH_1, seq: 3 }, [
			assistantItem("m1", "v2"),
		]);

		expect(cache.getThread(THREAD_A)?.subscriptionId).toBe(2);
		expect(cache.getSubscription(1)?.items).toEqual([
			assistantItem("m1", "v1"),
		]);
		expect(cache.getSubscription(2)?.items).toEqual([
			assistantItem("m1", "v2"),
		]);

		// Removing subscription 2 falls back to remaining subscription 1.
		cache.removeSubscription(2);
		expect(cache.getThread(THREAD_A)).toEqual({
			threadId: THREAD_A,
			subscriptionId: 1,
			cursor: { epoch: EPOCH_1, seq: 2 },
			items: [assistantItem("m1", "v1")],
		});

		// Removing the last subscription clears the thread from the cache.
		cache.removeSubscription(1);
		expect(cache.getThread(THREAD_A)).toBeUndefined();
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

		cache.applySnapshot(1, THREAD_A, { epoch: EPOCH_1, seq: 1 }, []);
		// Second listener was unsubscribed by the first; late listener was added during this notify.
		expect(secondCalled).toBe(0);
		expect(lateCalled).toBe(0);

		// Next change notifies the late listener.
		cache.removeSubscription(1);
		expect(lateCalled).toBe(1);
	});
});
