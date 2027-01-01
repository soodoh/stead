import {
	cloneJson,
	decodeItem,
	decodePatch,
	decodeResolution,
	ITEM_COMMON_KEYS,
	isJsonValue,
} from "./decode.ts";
import type {
	Entry,
	Item,
	JsonValue,
	Patch,
	Resolution,
} from "./generated/protocol.ts";

function normalizeItemForFold(item: Item): Item {
	const decoded = decodeItem(item);
	if (decoded !== undefined) {
		return decoded;
	}
	// Defensive fallback for callers constructing an item with an unrecognized shape directly.
	const rawRecord = item as unknown as Record<string, unknown>;
	const rawEntries: Array<[string, JsonValue]> = [];
	for (const [k, v] of Object.entries(rawRecord)) {
		if (!ITEM_COMMON_KEYS.has(k) && isJsonValue(v)) {
			rawEntries.push([k, cloneJson(v)]);
		}
	}
	const name = typeof rawRecord.type === "string" ? rawRecord.type : "unknown";
	return {
		id: item.id,
		...(item.turn_id != null ? { turn_id: item.turn_id } : {}),
		...(item.scope != null ? { scope: item.scope } : {}),
		session_index: item.session_index,
		...(item.anchor != null ? { anchor: item.anchor } : {}),
		origin: item.origin,
		...(item.rewound_by != null ? { rewound_by: item.rewound_by } : {}),
		...(item.resolution != null
			? { resolution: decodeResolution(item.resolution) ?? item.resolution }
			: {}),
		type: "unknown",
		name,
		raw: Object.fromEntries(rawEntries),
	};
}

function normalizePatchForFold(patch: Patch): Patch {
	const decoded = decodePatch(patch);
	if (decoded !== undefined) {
		return decoded;
	}
	const rawRecord = patch as unknown as Record<string, unknown>;
	const name = typeof rawRecord.type === "string" ? rawRecord.type : "unknown";
	return {
		type: "unknown",
		name,
		raw: isJsonValue(rawRecord) ? cloneJson(rawRecord) : { type: name },
	};
}

function insertItem(items: Item[], item: Item): void {
	const existingIndex = items.findIndex((existing) => existing.id === item.id);
	if (existingIndex !== -1) {
		items[existingIndex] = item;
	} else {
		items.push(item);
	}
}

/**
 * Builds folded items from a snapshot's item array, keeping the last of any items
 * that share an id at the first one's position, matching `stead-protocol::thread_log::Items`.
 */
export function itemsFromSnapshot(rawItems: readonly Item[]): Item[] {
	const folded: Item[] = [];
	const positions = new Map<string, number>();
	for (const rawItem of rawItems) {
		const normalized = normalizeItemForFold(rawItem);
		const existing = positions.get(normalized.id);
		if (existing !== undefined) {
			folded[existing] = normalized;
		} else {
			positions.set(normalized.id, folded.length);
			folded.push(normalized);
		}
	}
	return folded;
}

/**
 * Puts a page of older items before `items`, which stay the same objects. An item in both
 * takes its place in the page and keeps the held copy, as in `stead-protocol`: a `create`
 * for an item outside a tail window adds it at the end until its page arrives.
 */
export function prependPage(
	items: readonly Item[],
	page: readonly Item[],
): Item[] {
	const held = new Map(items.map((item) => [item.id, item]));
	const paged = new Set(page.map((item) => item.id));
	return [
		...page.map((item) => held.get(item.id) ?? item),
		...items.filter((item) => !paged.has(item.id)),
	];
}

/**
 * Applies one Thread log `entry` to `items` without mutating the input array or its items,
 * returning the new items in creation order.
 *
 * Ports `stead-protocol::thread_log::fold`:
 * - `create` adds an item after existing ones, or replaces the item with the same id in place.
 *   The item takes the entry's `turn_id` (omitted when absent).
 * - `set_turn` replaces the item's `turn_id` with the patch's, whatever the item's kind.
 * - A `patch` whose `item_id` is not present is ignored.
 * - A `patch` that does not apply to the target item's kind is ignored.
 * - An unknown item kind or unknown patch folds without error into an `unknown` placeholder
 *   (for an unknown patch, with id `${item.id}#${entry.seq}`, the item's scope, session_index
 *   and origin, and the entry's `turn_id`).
 */
export function fold(items: readonly Item[], entry: Entry): Item[] {
	if (entry.body.type === "create") {
		const next = [...items];
		const created = normalizeItemForFold(entry.body.item);
		if (entry.turn_id != null) {
			created.turn_id = entry.turn_id;
		} else {
			delete created.turn_id;
		}
		insertItem(next, created);
		return next;
	}

	const { item_id, patch: rawPatch } = entry.body;
	const at = items.findIndex((item) => item.id === item_id);
	if (at === -1) {
		return [...items];
	}
	const target = items[at];
	if (target === undefined) {
		return [...items];
	}

	const patch = normalizePatchForFold(rawPatch);
	switch (patch.type) {
		case "append_text": {
			if (target.type !== "assistant_message" && target.type !== "reasoning") {
				return [...items];
			}
			const next = [...items];
			next[at] = { ...target, text: target.text + patch.text };
			return next;
		}
		case "append_output": {
			if (target.type !== "tool_call") {
				return [...items];
			}
			const next = [...items];
			next[at] = { ...target, output: target.output + patch.output };
			return next;
		}
		case "add_attachments": {
			if (target.type !== "tool_call" || patch.attachments.length === 0) {
				return [...items];
			}
			const next = [...items];
			next[at] = {
				...target,
				attachments: [...(target.attachments ?? []), ...patch.attachments],
			};
			return next;
		}
		case "set_status": {
			if (target.type !== "tool_call" && target.type !== "subagent_started") {
				return [...items];
			}
			const next = [...items];
			next[at] = { ...target, status: patch.status };
			return next;
		}
		case "set_plan": {
			if (target.type !== "plan") {
				return [...items];
			}
			const next = [...items];
			next[at] = { ...target, text: patch.text };
			return next;
		}
		case "set_todos": {
			if (target.type !== "todo_list") {
				return [...items];
			}
			const next = [...items];
			next[at] = { ...target, todos: patch.todos };
			return next;
		}
		case "set_context_usage": {
			if (target.type !== "context_usage") {
				return [...items];
			}
			const next = [...items];
			const updated = { ...target, used_tokens: patch.used_tokens };
			if (patch.window_tokens != null) {
				updated.window_tokens = patch.window_tokens;
			} else {
				delete updated.window_tokens;
			}
			next[at] = updated;
			return next;
		}
		case "set_anchor": {
			const next = [...items];
			next[at] = { ...target, anchor: patch.anchor };
			return next;
		}
		case "withdraw": {
			if (target.type !== "user_message") {
				return [...items];
			}
			const next = [...items];
			next[at] = { ...target, withdrawn: true };
			return next;
		}
		case "set_turn": {
			const next = [...items];
			next[at] = { ...target, turn_id: patch.turn_id };
			return next;
		}
		case "resolve": {
			const next = [...items];
			const resolution: Resolution = {
				answer: cloneJson(patch.resolution.answer),
				...(patch.resolution.device_id != null
					? { device_id: patch.resolution.device_id }
					: {}),
				...(patch.resolution.thread_id != null
					? { thread_id: patch.resolution.thread_id }
					: {}),
			};
			next[at] = { ...target, resolution };
			return next;
		}
		case "mark_rewound": {
			const next = [...items];
			next[at] = { ...target, rewound_by: patch.rewind_id };
			return next;
		}
		case "unknown": {
			const next = [...items];
			const placeholder: Item = {
				id: `${target.id}#${entry.seq}`,
				...(entry.turn_id != null ? { turn_id: entry.turn_id } : {}),
				...(target.scope != null ? { scope: target.scope } : {}),
				session_index: target.session_index,
				origin: target.origin,
				type: "unknown",
				name: patch.name,
				raw: cloneJson(patch.raw),
			};
			insertItem(next, placeholder);
			return next;
		}
	}
}

/** Folds a sequence of entries in order onto `initial`. */
export function foldEntries(
	initial: readonly Item[],
	entries: readonly Entry[],
): Item[] {
	let current = itemsFromSnapshot(initial);
	for (const entry of entries) {
		current = fold(current, entry);
	}
	return current;
}
