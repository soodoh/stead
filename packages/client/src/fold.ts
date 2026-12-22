import type {
	Attachment,
	Entry,
	EntryBody,
	InterruptReason,
	Item,
	ItemStatus,
	JsonValue,
	Origin,
	Patch,
	Resolution,
	ToolKind,
	TurnOutcome,
} from "./generated/protocol.ts";

const MAX_U32 = 0xffff_ffff;

const ITEM_COMMON_KEYS = new Set([
	"id",
	"turn_id",
	"scope",
	"session_index",
	"anchor",
	"origin",
	"rewound_by",
	"resolution",
]);

const ORIGINS = new Set<Origin>([
	"live",
	"during_takeover",
	"external",
	"migrated",
]);

const TOOL_KINDS = new Set<ToolKind>([
	"command",
	"edit",
	"read",
	"search",
	"mcp",
	"other",
]);

const ITEM_STATUSES = new Set<ItemStatus>([
	"pending",
	"in_progress",
	"completed",
	"failed",
]);

const INTERRUPT_REASONS = new Set<InterruptReason>([
	"user",
	"steady_restart",
	"holder_lost",
]);

type ItemCommon = Pick<
	Item,
	| "id"
	| "turn_id"
	| "scope"
	| "session_index"
	| "anchor"
	| "origin"
	| "rewound_by"
	| "resolution"
>;

function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isU32(value: unknown): value is number {
	return (
		typeof value === "number" &&
		Number.isInteger(value) &&
		value >= 0 &&
		value <= MAX_U32
	);
}

function isNonNegativeSafeInt(value: unknown): value is number {
	return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function isJsonValue(value: unknown): value is JsonValue {
	if (value === null) {
		return true;
	}
	switch (typeof value) {
		case "boolean":
		case "string":
			return true;
		case "number":
			return Number.isFinite(value);
		case "object":
			if (Array.isArray(value)) {
				return value.every(isJsonValue);
			}
			for (const entry of Object.values(value)) {
				if (!isJsonValue(entry)) {
					return false;
				}
			}
			return true;
		default:
			return false;
	}
}

function cloneJson(value: JsonValue): JsonValue {
	if (value === null || typeof value !== "object") {
		return value;
	}
	if (Array.isArray(value)) {
		return value.map(cloneJson);
	}
	const out: { [key: string]: JsonValue } = {};
	for (const [k, v] of Object.entries(value)) {
		if (v !== undefined) {
			out[k] = cloneJson(v);
		}
	}
	return out;
}

function decodeResolution(value: unknown): Resolution | undefined {
	if (!isRecord(value) || !Object.hasOwn(value, "answer")) {
		return undefined;
	}
	if (!isJsonValue(value.answer)) {
		return undefined;
	}
	if (
		value.device_id !== undefined &&
		value.device_id !== null &&
		typeof value.device_id !== "string"
	) {
		return undefined;
	}
	const out: Resolution = { answer: cloneJson(value.answer) };
	if (typeof value.device_id === "string") {
		out.device_id = value.device_id;
	}
	return out;
}

function decodeAttachment(value: unknown): Attachment | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	switch (value.type) {
		case "path":
			return typeof value.path === "string"
				? { type: "path", path: value.path }
				: undefined;
		case "content":
			return typeof value.content_ref === "string"
				? { type: "content", content_ref: value.content_ref }
				: undefined;
		default:
			return undefined;
	}
}

function decodeTurnOutcome(value: unknown): TurnOutcome | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	switch (value.type) {
		case "completed":
			return { type: "completed" };
		case "failed":
			return { type: "failed" };
		case "interrupted":
			return typeof value.reason === "string" &&
				INTERRUPT_REASONS.has(value.reason as InterruptReason)
				? { type: "interrupted", reason: value.reason as InterruptReason }
				: undefined;
		default:
			return undefined;
	}
}

function decodeOptionalString(
	value: unknown,
): { ok: true; value: string | undefined } | { ok: false } {
	if (value === undefined || value === null) {
		return { ok: true, value: undefined };
	}
	if (typeof value === "string") {
		return { ok: true, value };
	}
	return { ok: false };
}

function decodeItemCommon(
	raw: Record<string, unknown>,
): ItemCommon | undefined {
	if (
		typeof raw.id !== "string" ||
		!isU32(raw.session_index) ||
		typeof raw.origin !== "string" ||
		!ORIGINS.has(raw.origin as Origin)
	) {
		return undefined;
	}
	const turnId = decodeOptionalString(raw.turn_id);
	const scope = decodeOptionalString(raw.scope);
	const anchor = decodeOptionalString(raw.anchor);
	const rewoundBy = decodeOptionalString(raw.rewound_by);
	if (!turnId.ok || !scope.ok || !anchor.ok || !rewoundBy.ok) {
		return undefined;
	}

	let resolution: Resolution | undefined;
	if (raw.resolution !== undefined && raw.resolution !== null) {
		resolution = decodeResolution(raw.resolution);
		if (resolution === undefined) {
			return undefined;
		}
	}

	const common: ItemCommon = {
		id: raw.id,
		session_index: raw.session_index,
		origin: raw.origin as Origin,
	};
	if (turnId.value !== undefined) {
		common.turn_id = turnId.value;
	}
	if (scope.value !== undefined) {
		common.scope = scope.value;
	}
	if (anchor.value !== undefined) {
		common.anchor = anchor.value;
	}
	if (rewoundBy.value !== undefined) {
		common.rewound_by = rewoundBy.value;
	}
	if (resolution !== undefined) {
		common.resolution = resolution;
	}
	return common;
}

/**
 * Validates and decodes one wire `Item`, converting any unrecognized `type` into
 * `{ ...common, type: "unknown", name, raw }`, matching `stead-protocol::thread_log::Item`.
 * Returns `undefined` when common fields or a known kind's required fields are malformed.
 */
export function decodeItem(value: unknown): Item | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	const common = decodeItemCommon(value);
	if (common === undefined) {
		return undefined;
	}

	switch (value.type) {
		case "turn_started":
			return { ...common, type: "turn_started" };
		case "turn_finished": {
			const outcome = decodeTurnOutcome(value.outcome);
			if (outcome === undefined) {
				return undefined;
			}
			return { ...common, type: "turn_finished", outcome };
		}
		case "user_message": {
			if (typeof value.text !== "string" || !Array.isArray(value.attachments)) {
				return undefined;
			}
			const attachments: Attachment[] = [];
			for (const rawAttachment of value.attachments) {
				const attachment = decodeAttachment(rawAttachment);
				if (attachment === undefined) {
					return undefined;
				}
				attachments.push(attachment);
			}
			return {
				...common,
				type: "user_message",
				text: value.text,
				attachments,
			};
		}
		case "assistant_message":
			return typeof value.text === "string"
				? { ...common, type: "assistant_message", text: value.text }
				: undefined;
		case "reasoning":
			return typeof value.text === "string"
				? { ...common, type: "reasoning", text: value.text }
				: undefined;
		case "tool_call": {
			if (
				typeof value.call_id !== "string" ||
				typeof value.tool_name !== "string" ||
				typeof value.tool_kind !== "string" ||
				!TOOL_KINDS.has(value.tool_kind as ToolKind) ||
				!Object.hasOwn(value, "input") ||
				!isJsonValue(value.input) ||
				typeof value.title !== "string" ||
				typeof value.output !== "string" ||
				typeof value.status !== "string" ||
				!ITEM_STATUSES.has(value.status as ItemStatus)
			) {
				return undefined;
			}
			return {
				...common,
				type: "tool_call",
				call_id: value.call_id,
				tool_name: value.tool_name,
				tool_kind: value.tool_kind as ToolKind,
				input: cloneJson(value.input),
				title: value.title,
				output: value.output,
				status: value.status as ItemStatus,
			};
		}
		case "unknown": {
			if (
				typeof value.name !== "string" ||
				!Object.hasOwn(value, "raw") ||
				!isJsonValue(value.raw)
			) {
				return undefined;
			}
			return {
				...common,
				type: "unknown",
				name: value.name,
				raw: cloneJson(value.raw),
			};
		}
		default: {
			// Unknown item kind: keep the common fields on the Item and preserve the type tag
			// plus all kind-specific fields in `raw`.
			const rawKind: { [key: string]: JsonValue } = {};
			for (const [k, v] of Object.entries(value)) {
				if (ITEM_COMMON_KEYS.has(k)) {
					continue;
				}
				if (!isJsonValue(v)) {
					return undefined;
				}
				rawKind[k] = cloneJson(v);
			}
			return {
				...common,
				type: "unknown",
				name: value.type,
				raw: rawKind,
			};
		}
	}
}

/**
 * Validates and decodes one wire `Patch`, converting any unrecognized `type` into
 * `{ type: "unknown", name, raw }`, matching `stead-protocol::thread_log::Patch`.
 * Returns `undefined` when a known patch type's required fields are malformed.
 */
export function decodePatch(value: unknown): Patch | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	switch (value.type) {
		case "append_text":
			return typeof value.text === "string"
				? { type: "append_text", text: value.text }
				: undefined;
		case "append_output":
			return typeof value.output === "string"
				? { type: "append_output", output: value.output }
				: undefined;
		case "set_status":
			return typeof value.status === "string" &&
				ITEM_STATUSES.has(value.status as ItemStatus)
				? { type: "set_status", status: value.status as ItemStatus }
				: undefined;
		case "set_anchor":
			return typeof value.anchor === "string"
				? { type: "set_anchor", anchor: value.anchor }
				: undefined;
		case "resolve": {
			const resolution = decodeResolution(value.resolution);
			return resolution !== undefined
				? { type: "resolve", resolution }
				: undefined;
		}
		case "mark_rewound":
			return typeof value.rewind_id === "string"
				? { type: "mark_rewound", rewind_id: value.rewind_id }
				: undefined;
		case "unknown": {
			if (
				typeof value.name !== "string" ||
				!Object.hasOwn(value, "raw") ||
				!isJsonValue(value.raw)
			) {
				return undefined;
			}
			return {
				type: "unknown",
				name: value.name,
				raw: cloneJson(value.raw),
			};
		}
		default: {
			if (!isJsonValue(value)) {
				return undefined;
			}
			return {
				type: "unknown",
				name: value.type,
				raw: cloneJson(value),
			};
		}
	}
}

/**
 * Validates and decodes one wire `Entry`, normalizing unknown item kinds and unknown patches.
 * Returns `undefined` when the entry envelope or a known variant is malformed.
 */
export function decodeEntry(value: unknown): Entry | undefined {
	if (
		!isRecord(value) ||
		!isNonNegativeSafeInt(value.seq) ||
		typeof value.timestamp !== "string" ||
		!isRecord(value.body) ||
		typeof value.body.type !== "string"
	) {
		return undefined;
	}
	const turnId = decodeOptionalString(value.turn_id);
	if (!turnId.ok) {
		return undefined;
	}

	let body: EntryBody;
	switch (value.body.type) {
		case "create": {
			const item = decodeItem(value.body.item);
			if (item === undefined) {
				return undefined;
			}
			body = { type: "create", item };
			break;
		}
		case "patch": {
			if (typeof value.body.item_id !== "string") {
				return undefined;
			}
			const patch = decodePatch(value.body.patch);
			if (patch === undefined) {
				return undefined;
			}
			body = { type: "patch", item_id: value.body.item_id, patch };
			break;
		}
		default:
			return undefined;
	}

	const entry: Entry = {
		seq: value.seq,
		timestamp: value.timestamp,
		body,
	};
	if (turnId.value !== undefined) {
		entry.turn_id = turnId.value;
	}
	return entry;
}

function normalizeItemForFold(item: Item): Item {
	const decoded = decodeItem(item);
	if (decoded !== undefined) {
		return decoded;
	}
	// Defensive fallback for callers constructing an item with an unrecognized shape directly.
	const rawRecord = item as unknown as Record<string, unknown>;
	const rawKind: { [key: string]: JsonValue } = {};
	for (const [k, v] of Object.entries(rawRecord)) {
		if (!ITEM_COMMON_KEYS.has(k) && isJsonValue(v)) {
			rawKind[k] = cloneJson(v);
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
		raw: rawKind,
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
 * Applies one Thread log `entry` to `items` without mutating the input array or its items,
 * returning the new items in creation order.
 *
 * Ports `stead-protocol::thread_log::fold`:
 * - `create` adds an item after existing ones, or replaces the item with the same id in place.
 *   The item takes the entry's `turn_id` (omitted when absent).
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
		case "set_status": {
			if (target.type !== "tool_call") {
				return [...items];
			}
			const next = [...items];
			next[at] = { ...target, status: patch.status };
			return next;
		}
		case "set_anchor": {
			const next = [...items];
			next[at] = { ...target, anchor: patch.anchor };
			return next;
		}
		case "resolve": {
			const next = [...items];
			const resolution: Resolution = {
				answer: cloneJson(patch.resolution.answer),
				...(patch.resolution.device_id != null
					? { device_id: patch.resolution.device_id }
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
