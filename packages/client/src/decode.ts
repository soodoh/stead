import type {
	ApprovalOption,
	ApprovalOptionKind,
	Attachment,
	BackgroundWork,
	BackgroundWorkKind,
	Entry,
	EntryBody,
	HandoffReason,
	ImageDimensions,
	IndexChange,
	IndexRecord,
	InterruptReason,
	Item,
	ItemStatus,
	JsonValue,
	MessageSender,
	NoticeLevel,
	Origin,
	Patch,
	ProfileSwitch,
	PromptDefault,
	QuestionChoice,
	QuestionPrompt,
	Resolution,
	SteadReason,
	StoredAttachment,
	ThreadRelation,
	Todo,
	TodoStatus,
	ToolAttachment,
	ToolKind,
	TurnCause,
	TurnOutcome,
} from "./generated/protocol.ts";

export const MAX_U32 = 0xffff_ffff;

export const ITEM_COMMON_KEYS = new Set([
	"id",
	"turn_id",
	"scope",
	"session_index",
	"anchor",
	"origin",
	"rewound_by",
	"resolution",
]);

const ORIGINS = new Set<Origin>(["live", "external", "migrated"]);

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
	"stopped",
]);

const APPROVAL_OPTION_KINDS = new Set<ApprovalOptionKind>([
	"allow_once",
	"allow_always",
	"deny_once",
	"deny_always",
]);

const BACKGROUND_WORK_KINDS = new Set<BackgroundWorkKind>([
	"command",
	"monitor",
	"subagent",
	"other",
]);

const INTERRUPT_REASONS = new Set<InterruptReason>([
	"user",
	"steady_restart",
	"holder_lost",
]);

const TODO_STATUSES = new Set<TodoStatus>([
	"pending",
	"in_progress",
	"completed",
]);

const HANDOFF_REASONS = new Set<HandoffReason>([
	"profile_switch",
	"fork",
	"rewind",
	"recovery",
]);

const PROFILE_SWITCHES = new Set<ProfileSwitch>(["native", "handoff"]);

const THREAD_RELATIONS = new Set<ThreadRelation>(["delegated"]);

const NOTICE_LEVELS = new Set<NoticeLevel>(["info", "warning", "error"]);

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

export function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isU32(value: unknown): value is number {
	return (
		typeof value === "number" &&
		Number.isInteger(value) &&
		value >= 0 &&
		value <= MAX_U32
	);
}

export function isNonNegativeSafeInt(value: unknown): value is number {
	return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

export function isJsonValue(value: unknown): value is JsonValue {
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

export function cloneJson(value: JsonValue): JsonValue {
	if (value === null || typeof value !== "object") {
		return value;
	}
	if (Array.isArray(value)) {
		return value.map(cloneJson);
	}
	// `fromEntries` defines own properties, so a `__proto__` key survives the clone.
	return Object.fromEntries(
		Object.entries(value).flatMap(([k, v]) =>
			v === undefined ? [] : [[k, cloneJson(v)]],
		),
	);
}

export function decodeResolution(value: unknown): Resolution | undefined {
	if (!isRecord(value) || !Object.hasOwn(value, "answer")) {
		return undefined;
	}
	if (!isJsonValue(value.answer)) {
		return undefined;
	}
	const deviceId = decodeOptionalString(value.device_id);
	const threadId = decodeOptionalString(value.thread_id);
	if (!deviceId.ok || !threadId.ok) {
		return undefined;
	}
	const out: Resolution = { answer: cloneJson(value.answer) };
	if (deviceId.value !== undefined) {
		out.device_id = deviceId.value;
	}
	if (threadId.value !== undefined) {
		out.thread_id = threadId.value;
	}
	return out;
}

function decodeImageDimensions(value: unknown): ImageDimensions | undefined {
	if (!isRecord(value) || !isU32(value.width) || !isU32(value.height)) {
		return undefined;
	}
	return { width: value.width, height: value.height };
}

function decodeStoredAttachment(
	value: Record<string, unknown>,
): ({ type: "content" } & StoredAttachment) | undefined {
	const dimensions = decodeOptional(value.dimensions, decodeImageDimensions);
	if (
		typeof value.content_ref !== "string" ||
		typeof value.name !== "string" ||
		typeof value.media_type !== "string" ||
		!isNonNegativeSafeInt(value.size) ||
		!dimensions.ok
	) {
		return undefined;
	}
	return {
		type: "content",
		content_ref: value.content_ref,
		name: value.name,
		media_type: value.media_type,
		size: value.size,
		...(dimensions.value !== undefined ? { dimensions: dimensions.value } : {}),
	};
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
			return decodeStoredAttachment(value);
		default:
			return undefined;
	}
}

function decodeToolAttachment(value: unknown): ToolAttachment | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	switch (value.type) {
		case "content":
			return decodeStoredAttachment(value);
		case "left_out":
			return typeof value.media_type === "string" &&
				isNonNegativeSafeInt(value.size)
				? {
						type: "left_out",
						media_type: value.media_type,
						size: value.size,
					}
				: undefined;
		default:
			return undefined;
	}
}

/** Keeps a reason of an unknown type: only a newer build knows what to call it. */
function decodeSteadReason(value: unknown): SteadReason | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	const threads = decodeOptional(value.threads, (raw) =>
		decodeArray(raw, decodeString),
	);
	if (!threads.ok) {
		return undefined;
	}
	return {
		type: value.type,
		...(threads.value !== undefined && threads.value.length > 0
			? { threads: threads.value }
			: {}),
	};
}

function decodeMessageSender(value: unknown): MessageSender | undefined {
	if (!isRecord(value) || value.type !== "stead") {
		return undefined;
	}
	const reasons = decodeArray(value.reasons, decodeSteadReason);
	return reasons !== undefined ? { type: "stead", reasons } : undefined;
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
			return isOneOf(INTERRUPT_REASONS, value.reason)
				? { type: "interrupted", reason: value.reason }
				: undefined;
		default:
			return undefined;
	}
}

type DecodedOptional<T> = { ok: true; value: T | undefined } | { ok: false };

/** Decodes a value that may be absent or `null`. */
function decodeOptional<T>(
	value: unknown,
	decode: (value: unknown) => T | undefined,
): DecodedOptional<T> {
	if (value === undefined || value === null) {
		return { ok: true, value: undefined };
	}
	const decoded = decode(value);
	return decoded !== undefined ? { ok: true, value: decoded } : { ok: false };
}

function decodeOptionalString(value: unknown): DecodedOptional<string> {
	return decodeOptional(value, decodeString);
}

/** Whether `value` is one of an enum's names. */
function isOneOf<T extends string>(
	names: ReadonlySet<T>,
	value: unknown,
): value is T {
	return typeof value === "string" && (names as ReadonlySet<string>).has(value);
}

/** Decodes every element of an array, or nothing if any of them is malformed. */
function decodeArray<T>(
	value: unknown,
	decode: (element: unknown) => T | undefined,
): T[] | undefined {
	if (!Array.isArray(value)) {
		return undefined;
	}
	const out: T[] = [];
	for (const element of value) {
		const decoded = decode(element);
		if (decoded === undefined) {
			return undefined;
		}
		out.push(decoded);
	}
	return out;
}

function decodeString(value: unknown): string | undefined {
	return typeof value === "string" ? value : undefined;
}

function decodeU32(value: unknown): number | undefined {
	return isU32(value) ? value : undefined;
}

function decodeNonNegativeSafeInt(value: unknown): number | undefined {
	return isNonNegativeSafeInt(value) ? value : undefined;
}

function decodeApprovalOption(value: unknown): ApprovalOption | undefined {
	if (
		!isRecord(value) ||
		typeof value.id !== "string" ||
		!isOneOf(APPROVAL_OPTION_KINDS, value.kind) ||
		typeof value.label !== "string"
	) {
		return undefined;
	}
	return {
		id: value.id,
		kind: value.kind,
		label: value.label,
	};
}

function decodeBackgroundWork(value: unknown): BackgroundWork | undefined {
	if (
		!isRecord(value) ||
		typeof value.id !== "string" ||
		!isOneOf(BACKGROUND_WORK_KINDS, value.kind) ||
		typeof value.description !== "string"
	) {
		return undefined;
	}
	const startedAt = decodeOptionalString(value.started_at);
	if (!startedAt.ok) {
		return undefined;
	}
	return {
		id: value.id,
		kind: value.kind,
		description: value.description,
		...(startedAt.value !== undefined ? { started_at: startedAt.value } : {}),
	};
}

function decodeTurnCause(value: unknown): TurnCause | undefined {
	if (!isRecord(value) || typeof value.type !== "string") {
		return undefined;
	}
	switch (value.type) {
		case "message":
			return { type: "message" };
		case "harness":
			return { type: "harness" };
		case "background_work": {
			const finished =
				value.finished === undefined
					? []
					: decodeArray(value.finished, decodeBackgroundWork);
			return finished !== undefined
				? { type: "background_work", finished }
				: undefined;
		}
		default:
			return undefined;
	}
}

function decodeTodo(value: unknown): Todo | undefined {
	return isRecord(value) &&
		typeof value.text === "string" &&
		isOneOf(TODO_STATUSES, value.status)
		? { text: value.text, status: value.status }
		: undefined;
}

function decodeQuestionChoice(value: unknown): QuestionChoice | undefined {
	if (
		!isRecord(value) ||
		typeof value.id !== "string" ||
		typeof value.label !== "string"
	) {
		return undefined;
	}
	const description = decodeOptionalString(value.description);
	const preview = decodeOptionalString(value.preview);
	if (!description.ok || !preview.ok) {
		return undefined;
	}
	return {
		id: value.id,
		label: value.label,
		...(description.value !== undefined
			? { description: description.value }
			: {}),
		...(preview.value !== undefined ? { preview: preview.value } : {}),
	};
}

function decodePromptDefault(value: unknown): PromptDefault | undefined {
	if (!isRecord(value)) {
		return undefined;
	}
	switch (value.type) {
		case "text":
			return typeof value.text === "string"
				? { type: "text", text: value.text }
				: undefined;
		case "choices": {
			const choices = decodeArray(value.choices, decodeString);
			return choices !== undefined ? { type: "choices", choices } : undefined;
		}
		default:
			return undefined;
	}
}

function decodeQuestionPrompt(value: unknown): QuestionPrompt | undefined {
	if (
		!isRecord(value) ||
		typeof value.id !== "string" ||
		typeof value.text !== "string" ||
		typeof value.multi_select !== "boolean" ||
		typeof value.free_text !== "boolean" ||
		typeof value.required !== "boolean"
	) {
		return undefined;
	}
	const header = decodeOptionalString(value.header);
	const choices = decodeArray(value.choices, decodeQuestionChoice);
	const preset = decodeOptional(value.default, decodePromptDefault);
	const min = decodeOptional(value.min_choices, decodeU32);
	const max = decodeOptional(value.max_choices, decodeU32);
	if (!header.ok || choices === undefined || !preset.ok || !min.ok || !max.ok) {
		return undefined;
	}
	return {
		id: value.id,
		...(header.value !== undefined ? { header: header.value } : {}),
		text: value.text,
		choices,
		multi_select: value.multi_select,
		free_text: value.free_text,
		required: value.required,
		...(preset.value !== undefined ? { default: preset.value } : {}),
		...(min.value !== undefined ? { min_choices: min.value } : {}),
		...(max.value !== undefined ? { max_choices: max.value } : {}),
	};
}

function decodeItemCommon(
	raw: Record<string, unknown>,
): ItemCommon | undefined {
	if (
		typeof raw.id !== "string" ||
		!isU32(raw.session_index) ||
		!isOneOf(ORIGINS, raw.origin)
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
		origin: raw.origin,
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
		case "turn_started": {
			const cause = decodeOptional(value.cause, decodeTurnCause);
			if (!cause.ok) {
				return undefined;
			}
			// Omit the default message cause so Rust and TypeScript normalize identically.
			return {
				...common,
				type: "turn_started",
				...(cause.value !== undefined && cause.value.type !== "message"
					? { cause: cause.value }
					: {}),
			};
		}
		case "turn_finished": {
			const outcome = decodeTurnOutcome(value.outcome);
			if (outcome === undefined) {
				return undefined;
			}
			return { ...common, type: "turn_finished", outcome };
		}
		case "user_message": {
			const { withdrawn = false } = value;
			const sender = decodeOptional(value.sender, decodeMessageSender);
			if (
				typeof value.text !== "string" ||
				!Array.isArray(value.attachments) ||
				typeof withdrawn !== "boolean" ||
				!sender.ok
			) {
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
				...(withdrawn ? { withdrawn } : {}),
				...(sender.value !== undefined ? { sender: sender.value } : {}),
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
			const attachments = decodeOptional(value.attachments, (raw) =>
				decodeArray(raw, decodeToolAttachment),
			);
			if (
				!attachments.ok ||
				typeof value.call_id !== "string" ||
				typeof value.tool_name !== "string" ||
				!isOneOf(TOOL_KINDS, value.tool_kind) ||
				!Object.hasOwn(value, "input") ||
				!isJsonValue(value.input) ||
				typeof value.title !== "string" ||
				typeof value.output !== "string" ||
				!isOneOf(ITEM_STATUSES, value.status)
			) {
				return undefined;
			}
			return {
				...common,
				type: "tool_call",
				call_id: value.call_id,
				tool_name: value.tool_name,
				tool_kind: value.tool_kind,
				input: cloneJson(value.input),
				title: value.title,
				output: value.output,
				...(attachments.value !== undefined && attachments.value.length > 0
					? { attachments: attachments.value }
					: {}),
				status: value.status,
			};
		}
		case "approval_request": {
			const callId = decodeOptionalString(value.call_id);
			const reason = decodeOptionalString(value.reason);
			const options = decodeOptional(value.options, (raw) =>
				decodeArray(raw, decodeApprovalOption),
			);
			if (
				typeof value.request_id !== "string" ||
				!callId.ok ||
				!reason.ok ||
				!options.ok ||
				typeof value.tool_name !== "string" ||
				!isOneOf(TOOL_KINDS, value.tool_kind) ||
				!Object.hasOwn(value, "input") ||
				!isJsonValue(value.input) ||
				typeof value.title !== "string" ||
				typeof value.can_always_allow !== "boolean"
			) {
				return undefined;
			}
			return {
				...common,
				type: "approval_request",
				request_id: value.request_id,
				...(callId.value !== undefined ? { call_id: callId.value } : {}),
				tool_name: value.tool_name,
				tool_kind: value.tool_kind,
				input: cloneJson(value.input),
				title: value.title,
				can_always_allow: value.can_always_allow,
				...(reason.value !== undefined ? { reason: reason.value } : {}),
				...(options.value !== undefined && options.value.length > 0
					? { options: options.value }
					: {}),
			};
		}
		case "question": {
			const prompts = decodeArray(value.prompts, decodeQuestionPrompt);
			// A question blocks unless it says otherwise.
			const { blocking = true } = value;
			if (
				typeof value.request_id !== "string" ||
				prompts === undefined ||
				typeof blocking !== "boolean"
			) {
				return undefined;
			}
			return {
				...common,
				type: "question",
				request_id: value.request_id,
				prompts,
				blocking,
			};
		}
		case "plan":
			return typeof value.text === "string"
				? { ...common, type: "plan", text: value.text }
				: undefined;
		case "todo_list": {
			const todos = decodeArray(value.todos, decodeTodo);
			return todos !== undefined
				? { ...common, type: "todo_list", todos }
				: undefined;
		}
		case "turn_diff":
			return typeof value.start_ref === "string" &&
				typeof value.end_ref === "string"
				? {
						...common,
						type: "turn_diff",
						start_ref: value.start_ref,
						end_ref: value.end_ref,
					}
				: undefined;
		case "context_usage": {
			const windowTokens = decodeOptional(
				value.window_tokens,
				decodeNonNegativeSafeInt,
			);
			return isNonNegativeSafeInt(value.used_tokens) && windowTokens.ok
				? {
						...common,
						type: "context_usage",
						used_tokens: value.used_tokens,
						...(windowTokens.value !== undefined
							? { window_tokens: windowTokens.value }
							: {}),
					}
				: undefined;
		}
		case "subagent_started": {
			const harnessIds = decodeArray(value.harness_ids, decodeString);
			const model = decodeOptionalString(value.model);
			const prompt = decodeOptionalString(value.prompt);
			if (
				typeof value.subagent_id !== "string" ||
				typeof value.description !== "string" ||
				harnessIds === undefined ||
				!model.ok ||
				!prompt.ok ||
				!isOneOf(ITEM_STATUSES, value.status)
			) {
				return undefined;
			}
			return {
				...common,
				type: "subagent_started",
				subagent_id: value.subagent_id,
				description: value.description,
				harness_ids: harnessIds,
				...(model.value !== undefined ? { model: model.value } : {}),
				...(prompt.value !== undefined ? { prompt: prompt.value } : {}),
				status: value.status,
			};
		}
		case "handoff":
			return (value.from_session_index == null ||
				isU32(value.from_session_index)) &&
				isU32(value.to_session_index) &&
				isOneOf(HANDOFF_REASONS, value.reason) &&
				isNonNegativeSafeInt(value.digest_tokens)
				? {
						...common,
						type: "handoff",
						...(value.from_session_index != null
							? { from_session_index: value.from_session_index }
							: {}),
						to_session_index: value.to_session_index,
						reason: value.reason,
						digest_tokens: value.digest_tokens,
					}
				: undefined;
		case "rewind":
			return typeof value.rewind_id === "string" &&
				typeof value.target_item_id === "string"
				? {
						...common,
						type: "rewind",
						rewind_id: value.rewind_id,
						target_item_id: value.target_item_id,
					}
				: undefined;
		case "profile_changed":
			return typeof value.from_profile === "string" &&
				typeof value.to_profile === "string" &&
				isOneOf(PROFILE_SWITCHES, value.switch)
				? {
						...common,
						type: "profile_changed",
						from_profile: value.from_profile,
						to_profile: value.to_profile,
						switch: value.switch,
					}
				: undefined;
		case "fresh_session":
		case "external_catch_up":
			return { ...common, type: value.type };
		case "fork_origin":
			return typeof value.parent_thread_id === "string" &&
				typeof value.parent_item_id === "string"
				? {
						...common,
						type: "fork_origin",
						parent_thread_id: value.parent_thread_id,
						parent_item_id: value.parent_item_id,
					}
				: undefined;
		case "thread_link":
			return typeof value.thread_id === "string" &&
				isOneOf(THREAD_RELATIONS, value.relation)
				? {
						...common,
						type: "thread_link",
						thread_id: value.thread_id,
						relation: value.relation,
					}
				: undefined;
		case "notice":
			return isOneOf(NOTICE_LEVELS, value.level) &&
				typeof value.text === "string"
				? { ...common, type: "notice", level: value.level, text: value.text }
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
				...common,
				type: "unknown",
				name: value.name,
				raw: cloneJson(value.raw),
			};
		}
		default: {
			// Unknown item kind: keep the common fields on the Item and preserve the type tag
			// plus all kind-specific fields in `raw`.
			const rawEntries: Array<[string, JsonValue]> = [];
			for (const [k, v] of Object.entries(value)) {
				if (ITEM_COMMON_KEYS.has(k)) {
					continue;
				}
				if (!isJsonValue(v)) {
					return undefined;
				}
				rawEntries.push([k, cloneJson(v)]);
			}
			return {
				...common,
				type: "unknown",
				name: value.type,
				raw: Object.fromEntries(rawEntries),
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
		case "add_attachments": {
			const attachments = decodeArray(value.attachments, decodeToolAttachment);
			return attachments !== undefined
				? { type: "add_attachments", attachments }
				: undefined;
		}
		case "set_status":
			return isOneOf(ITEM_STATUSES, value.status)
				? { type: "set_status", status: value.status }
				: undefined;
		case "set_plan":
			return typeof value.text === "string"
				? { type: "set_plan", text: value.text }
				: undefined;
		case "set_todos": {
			const todos = decodeArray(value.todos, decodeTodo);
			return todos !== undefined ? { type: "set_todos", todos } : undefined;
		}
		case "set_context_usage": {
			const windowTokens = decodeOptional(
				value.window_tokens,
				decodeNonNegativeSafeInt,
			);
			return isNonNegativeSafeInt(value.used_tokens) && windowTokens.ok
				? {
						type: "set_context_usage",
						used_tokens: value.used_tokens,
						...(windowTokens.value !== undefined
							? { window_tokens: windowTokens.value }
							: {}),
					}
				: undefined;
		}
		case "set_anchor":
			return typeof value.anchor === "string"
				? { type: "set_anchor", anchor: value.anchor }
				: undefined;
		case "set_turn":
			return typeof value.turn_id === "string"
				? { type: "set_turn", turn_id: value.turn_id }
				: undefined;
		case "withdraw":
			return { type: "withdraw" };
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

/** Validates and decodes one wire `IndexRecord`, whose value may be any JSON. */
export function decodeIndexRecord(value: unknown): IndexRecord | undefined {
	if (
		!isRecord(value) ||
		typeof value.kind !== "string" ||
		typeof value.key !== "string" ||
		!Object.hasOwn(value, "value") ||
		!isJsonValue(value.value)
	) {
		return undefined;
	}
	return { kind: value.kind, key: value.key, value: cloneJson(value.value) };
}

/** Validates and decodes one wire `IndexChange`. */
export function decodeIndexChange(value: unknown): IndexChange | undefined {
	if (!isRecord(value)) {
		return undefined;
	}
	switch (value.type) {
		case "upsert": {
			const record = decodeIndexRecord(value.record);
			return record !== undefined ? { type: "upsert", record } : undefined;
		}
		case "delete":
			return typeof value.kind === "string" && typeof value.key === "string"
				? { type: "delete", kind: value.kind, key: value.key }
				: undefined;
		default:
			return undefined;
	}
}
