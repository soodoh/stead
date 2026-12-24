import type {
	IndexChange,
	IndexRecord,
	JsonValue,
} from "./generated/protocol.ts";

/**
 * The records of the Environment index, by kind and then key. The maps are in no particular
 * order; `listIndexRecords` sorts them. A change makes a new map for the records as a whole
 * and for the kind it touches, so every other kind keeps its map.
 */
export type IndexRecords = ReadonlyMap<string, ReadonlyMap<string, JsonValue>>;

/** The records a snapshot holds. The last one wins where several share a kind and key. */
export function indexRecordsFromSnapshot(
	snapshot: readonly IndexRecord[],
): IndexRecords {
	const records = new Map<string, Map<string, JsonValue>>();
	for (const { kind, key, value } of snapshot) {
		let ofKind = records.get(kind);
		if (ofKind === undefined) {
			ofKind = new Map();
			records.set(kind, ofKind);
		}
		ofKind.set(key, value);
	}
	return records;
}

/**
 * `records` after `change`: an upsert replaces the whole value, and a delete of a record
 * that isn't there changes nothing.
 */
export function applyIndexChange(
	records: IndexRecords,
	change: IndexChange,
): IndexRecords {
	const { kind, key } = change.type === "upsert" ? change.record : change;
	if (change.type === "delete" && !records.get(kind)?.has(key)) {
		return records;
	}
	const ofKind = new Map(records.get(kind));
	if (change.type === "upsert") {
		ofKind.set(key, change.record.value);
	} else {
		ofKind.delete(key);
	}
	const next = new Map(records);
	if (ofKind.size === 0) {
		next.delete(kind);
	} else {
		next.set(kind, ofKind);
	}
	return next;
}

/**
 * Orders strings as `stead-client` does, by code point. `<` compares UTF-16 code units,
 * which differs past U+FFFF.
 */
function compareCodePoints(a: string, b: string): number {
	let index = 0;
	while (index < a.length && index < b.length) {
		const left = a.codePointAt(index) as number;
		const right = b.codePointAt(index) as number;
		if (left !== right) {
			return left - right;
		}
		index += left > 0xffff ? 2 : 1;
	}
	return a.length - b.length;
}

function sortedByKey<T>(map: ReadonlyMap<string, T>): [string, T][] {
	return [...map].sort(([a], [b]) => compareCodePoints(a, b));
}

/** The records as a list, ordered by kind and then key. */
export function listIndexRecords(records: IndexRecords): IndexRecord[] {
	return sortedByKey(records).flatMap(([kind, ofKind]) =>
		sortedByKey(ofKind).map(([key, value]) => ({ kind, key, value })),
	);
}
